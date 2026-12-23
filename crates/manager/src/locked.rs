//! Packages a lockfile records that no manifest declares. They are not
//! dependencies to update, only versions to check for advisories.
use crate::*;
use jsonc_parser::ast::Value;
use toml_edit::Item;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Locked {
    pub manager: Manager,
    /// The lockfile.
    pub file: String,
    pub package: String,
    pub version: String,
    pub location: Location,
    /// The registry its lockfile's project looks it up in, when it is not the
    /// public one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    /// The committed publish-age cooldown its lockfile's project carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown: Option<Cooldown>,
    /// The syntax the located version text is spelled in.
    pub syntax: Syntax,
    /// The direct dependencies whose graph pulls it in, as its lockfile
    /// records them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<String>,
}
impl Locked {
    /// The package as a `transitive` dependency of its lockfile.
    pub fn dependency(&self) -> Dependency {
        Dependency {
            manager: self.manager,
            file: self.file.clone(),
            location: self.location.clone(),
            form: EditForm::Scalar(self.syntax),
            name: self.package.clone(),
            package: self.package.clone(),
            kind: DependencyKind::Transitive,
            current: self.version.clone(),
            resolved: Some(self.version.clone()),
            digest: None,
            source: match ecosystem(self.manager).locked_source() {
                Some(source) => source,
                None => unreachable!("{} records no locked packages", self.manager),
            },
            scheme: Scheme::Semver,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: self.registry.clone(),
            cooldown: self.cooldown.clone(),
        }
    }
}

/// The manifests that declare each package at each resolved version, for
/// one manager, indexed once rather than scanned per lockfile entry.
struct Direct<'a>(BTreeMap<(&'a str, &'a str), Vec<&'a str>>);

impl<'a> Direct<'a> {
    fn new(dependencies: &'a [Dependency], manager: Manager) -> Self {
        let mut index = BTreeMap::<_, Vec<_>>::new();
        for dep in dependencies.iter().filter(|d| d.manager == manager) {
            if let Some(resolved) = dep.resolved.as_deref() {
                index
                    .entry((dep.package.as_str(), resolved))
                    .or_default()
                    .push(dep.file.as_str());
            }
        }
        Self(index)
    }
    /// Whether a manifest under the lockfile's directory declares the
    /// package at this version.
    fn contains(&self, lock: &str, package: &str, version: &str) -> bool {
        let root = lock.rsplit_once('/').map_or("", |(dir, _)| dir);
        self.0.get(&(package, version)).is_some_and(|files| {
            files.iter().any(|file| {
                root.is_empty()
                    || file
                        .strip_prefix(root)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        })
    }
}

/// crates.io packages in each `Cargo.lock`.
pub(crate) fn cargo(
    files: &Files,
    parsed: &crate::cargo::Parsed<'_>,
    dependencies: &[Dependency],
) -> Vec<Locked> {
    let direct = Direct::new(dependencies, Manager::Cargo);
    let mut out = Vec::new();
    for (path, doc) in parsed
        .documents()
        .filter(|(p, _)| p.ends_with("Cargo.lock"))
    {
        let Some(packages) = doc.get("package").and_then(Item::as_array_of_tables) else {
            continue;
        };
        let lines = Lines::new(read_text(files, path));
        for package in packages {
            let (Some(name), Some(version)) = (
                package.get("name").and_then(Item::as_str),
                package.get("version"),
            ) else {
                continue;
            };
            let registry = package
                .get("source")
                .and_then(Item::as_str)
                .is_some_and(crate::cargo::crates_io);
            let (Some(text), Some(span)) = (version.as_str(), version.span()) else {
                continue;
            };
            if !registry || direct.contains(path, name, text) {
                continue;
            }
            out.push(Locked {
                via: Vec::new(),
                cooldown: None,
                registry: None,
                manager: Manager::Cargo,
                file: (*path).into(),
                package: name.into(),
                version: text.into(),
                syntax: Syntax::Toml,
                location: Location::new(
                    &lines,
                    span.start,
                    span.end,
                    format!("/package/{name}@{text}"),
                ),
            });
        }
    }
    with_via(&mut out, |lock| {
        // The workspace a lock belongs to is the manifest beside it.
        let dir = lock.strip_suffix("Cargo.lock")?;
        let root = parsed.document(&format!("{dir}Cargo.toml"))?;
        let members = crate::cargo::declaring_packages(parsed, root, dir);
        crate::Via::cargo(read_text(files, lock), &members)
    });
    out
}

/// Registry packages under `node_modules` in each `package-lock.json`.
/// A package is from a registry when its entry names no `resolved` URL, or
/// one on the public registry or on the registry its `.npmrc` names for it
/// (or its settings cannot be read, so its lookup fails rather than
/// guess). Any other URL is a tarball or git source whose name may be
/// someone else's on the public registry.
pub(crate) fn npm(
    files: &Files,
    locks: &BTreeMap<&str, Value<'_>>,
    dependencies: &[Dependency],
    npmrcs: &BTreeMap<&str, crate::npm::Npmrc>,
) -> Vec<Locked> {
    let direct = Direct::new(dependencies, Manager::Npm);
    let mut out = Vec::new();
    for (path, root) in locks
        .iter()
        .filter(|(p, _)| p.ends_with("package-lock.json"))
    {
        let Some(packages) = root.as_object().and_then(|v| v.get_object("packages")) else {
            continue;
        };
        let lines = Lines::new(read_text(files, path));
        let mut seen = std::collections::BTreeSet::new();
        for entry in &packages.properties {
            let key = entry.name.as_str();
            let Some((_, name)) = key.rsplit_once("node_modules/") else {
                continue;
            };
            let Some(object) = entry.value.as_object() else {
                continue;
            };
            let Some(version) = object.get_string("version") else {
                continue;
            };
            let from_registry = object.get_string("resolved").is_none_or(|resolved| {
                crate::npm::NPM.is_public(&resolved.value)
                    || match crate::npm::named_for(path, name, npmrcs) {
                        crate::origins::Named::Public => false,
                        crate::origins::Named::Url(registry) => under(&resolved.value, &registry),
                        crate::origins::Named::Unusable(_) => true,
                    }
            });
            if object.get_boolean("link").is_some_and(|l| l.value)
                || !from_registry
                || direct.contains(path, name, &version.value)
                || !seen.insert((name, version.value.to_string()))
            {
                continue;
            }
            out.push(Locked {
                via: Vec::new(),
                cooldown: None,
                registry: None,
                manager: Manager::Npm,
                file: (*path).into(),
                package: name.into(),
                version: version.value.to_string(),
                syntax: Syntax::Json,
                location: Location::new(
                    &lines,
                    version.range.start,
                    version.range.end,
                    format!("/packages/{}", pointer_token(key)),
                ),
            });
        }
    }
    with_via(&mut out, |lock| {
        crate::Via::read(lock, read_text(files, lock))
    });
    out
}

/// Gives each entry the direct dependencies its lockfile's graph reaches it
/// from, reading each lockfile's graph once with `read`.
fn with_via(entries: &mut [Locked], read: impl Fn(&str) -> Option<crate::Via>) {
    let mut graphs = BTreeMap::<String, Option<BTreeMap<(String, String), Vec<String>>>>::new();
    for entry in entries {
        let reach = graphs
            .entry(entry.file.clone())
            .or_insert_with(|| read(&entry.file).map(|via| via.all()));
        if let Some(names) = reach
            .as_ref()
            .and_then(|reach| reach.get(&(entry.package.clone(), entry.version.clone())))
        {
            entry.via = names.clone();
        }
    }
}

/// Whether `url` is on the registry at `registry` (a URL with no trailing
/// slash): the same host, and a path under the registry's own.
fn under(url: &str, registry: &str) -> bool {
    let path = |u: &str| u.splitn(4, '/').nth(3).unwrap_or("").to_owned();
    let base = path(registry);
    crate::web_host(url).is_some_and(|host| crate::web_host(registry) == Some(host))
        && (base.is_empty() || path(url).starts_with(&format!("{base}/")))
}

/// What the locks in pnpm's format record: the version each importer's
/// manifest dependency resolved to, and the packages under it.
#[derive(Default)]
struct Aube {
    /// `(manifest, dependency name)` to the locked version.
    direct: BTreeMap<(String, String), String>,
    installed: Installed,
    /// The registry packages of each `aube-lock.yaml`.
    transitive: Vec<(String, String, String, Location)>,
}

/// Every version each package is locked at, by the lock's folder and the
/// package.
#[derive(Default)]
struct Installed(BTreeMap<(String, String), std::collections::BTreeSet<String>>);

impl Installed {
    fn add(&mut self, dir: &str, package: &str, version: &str) {
        self.0
            .entry((dir.to_owned(), package.to_owned()))
            .or_default()
            .insert(version.to_owned());
    }
    /// The version an override holds its package at. No lock ties the two
    /// together, so it is known only when the lock records the version the
    /// override names, or a single one.
    fn overriding(&self, dep: &Dependency) -> Option<String> {
        let overrides = ["/overrides/", "/resolutions/"]
            .iter()
            .any(|field| dep.location.pointer.starts_with(field));
        if !overrides {
            return None;
        }
        let mut dir = crate::roles::directory(&dep.file);
        loop {
            if let Some(versions) = self.0.get(&(dir.to_owned(), dep.package.clone())) {
                return versions
                    .get(&dep.current)
                    .or_else(|| versions.first().filter(|_| versions.len() == 1))
                    .cloned();
            }
            if dir.is_empty() {
                return None;
            }
            dir = crate::roles::directory(dir);
        }
    }
}

/// The version in an importer entry or a `packages` key, without peer
/// suffixes such as `(astro@7.4.2)`, and the real version of an alias
/// (`string-width@4.2.3`).
fn plain(version: &str) -> &str {
    let version = version.split('(').next().unwrap_or(version);
    if version.starts_with(|c: char| c.is_ascii_digit()) {
        version
    } else {
        version.rsplit_once('@').map_or(version, |(_, v)| v)
    }
}

/// Where a lockfile's text first writes each key, indexed in one pass: the
/// first `'key':` anywhere, else the first `key:` after a newline and two
/// spaces. A lookup per package from the start of a multi-megabyte lock
/// would scan it once for every package.
struct KeyStarts<'t> {
    /// Each text between one `'` and the next, where that one is followed
    /// by `:`, to the offset after the first `'`.
    quoted: std::collections::HashMap<&'t str, usize>,
    /// Each text from after a newline and two spaces to any `:` on that
    /// line, to its offset.
    plain: std::collections::HashMap<&'t str, usize>,
}

impl<'t> KeyStarts<'t> {
    fn new(text: &'t str) -> Self {
        let mut quoted = std::collections::HashMap::new();
        let quotes: Vec<usize> = text.match_indices('\'').map(|(n, _)| n).collect();
        for pair in quotes.windows(2) {
            let (open, close) = (pair[0], pair[1]);
            if text.as_bytes().get(close + 1) == Some(&b':') {
                quoted.entry(&text[open + 1..close]).or_insert(open + 1);
            }
        }
        let mut plain = std::collections::HashMap::new();
        for (n, _) in text.match_indices("\n  ") {
            let start = n + 3;
            let line = &text[start..];
            let line = &line[..line.find('\n').unwrap_or(line.len())];
            for (colon, _) in line.match_indices(':') {
                plain.entry(&line[..colon]).or_insert(start);
            }
        }
        Self { quoted, plain }
    }
    /// The offset `key` starts at, as `text.find` on either form finds it.
    /// A key holding a `'` is never one the quoted index splits out, so it
    /// is searched for.
    fn start(&self, text: &str, key: &str) -> Option<usize> {
        let quoted = if key.contains('\'') {
            text.find(&format!("'{key}':")).map(|n| n + 1)
        } else {
            self.quoted.get(key).copied()
        };
        quoted.or_else(|| self.plain.get(key).copied())
    }
}

/// Reads every `aube-lock.yaml` and `pnpm-lock.yaml` (pnpm's v9 format:
/// `importers` for each manifest, `packages` for what they resolve to). Where
/// a folder has both, `aube-lock.yaml` comes first and wins, as in aube.
fn read(files: &Files) -> Result<Aube, String> {
    let mut out = Aube::default();
    for (path, text) in files.iter() {
        let leaf = crate::roles::leaf(path);
        let aube = leaf == crate::roles::AUBE_LOCK;
        if !aube && leaf != crate::roles::PNPM_LOCK {
            continue;
        }
        // An unread lock is no lock at all, as with npm's.
        let Ok(text) = text.read() else {
            return Err(format!("{path}: the Count could not read this lockfile"));
        };
        // pnpm 11 can write a first document for its own configuration
        // dependencies; the project's is the last.
        let mut lock = serde_yaml_ng::Value::Null;
        for document in serde_yaml_ng::Deserializer::from_str(text) {
            lock =
                serde_yaml_ng::Value::deserialize(document).map_err(|e| format!("{path}: {e}"))?;
        }
        let located = aube.then(|| (Lines::new(text), KeyStarts::new(text)));
        let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let join = |importer: &str| match (dir, importer) {
            ("", ".") => "package.json".to_owned(),
            ("", importer) => format!("{importer}/package.json"),
            (dir, ".") => format!("{dir}/package.json"),
            (dir, importer) => format!("{dir}/{importer}/package.json"),
        };
        if let Some(importers) = lock.get("importers").and_then(|v| v.as_mapping()) {
            for (importer, entry) in importers {
                let Some(importer) = importer.as_str() else {
                    continue;
                };
                for field in ["dependencies", "devDependencies", "optionalDependencies"] {
                    let Some(deps) = entry.get(field).and_then(|v| v.as_mapping()) else {
                        continue;
                    };
                    for (name, locked) in deps {
                        let version = locked
                            .get("version")
                            .or(Some(locked))
                            .and_then(|v| v.as_str());
                        // A workspace `link:`, `file:` or Git entry is no version.
                        if let (Some(name), Some(version)) = (name.as_str(), version)
                            && plain(version).starts_with(|c: char| c.is_ascii_digit())
                        {
                            out.direct
                                .entry((join(importer), name.into()))
                                .or_insert_with(|| plain(version).into());
                        }
                    }
                }
            }
        }
        if let Some(packages) = lock.get("packages").and_then(|v| v.as_mapping()) {
            for (key, entry) in packages {
                let Some(key) = key.as_str() else { continue };
                let registry = entry.get("resolution").is_some_and(|r| {
                    r.get("integrity").is_some()
                        && r.get("type").is_none()
                        && r.get("tarball").is_none()
                });
                // `name@version`, where a scoped name starts with `@`.
                let Some((name, version)) = key
                    .char_indices()
                    .skip(1)
                    .find(|(_, c)| *c == '@')
                    .map(|(n, _)| (&key[..n], &key[n + 1..]))
                else {
                    continue;
                };
                if !registry {
                    continue;
                }
                out.installed.add(dir, name, plain(version));
                let Some((lines, keys)) = &located else {
                    continue;
                };
                if let Some(start) = keys.start(text, key) {
                    out.transitive.push((
                        (*path).clone(),
                        name.into(),
                        plain(version).into(),
                        Location::new(
                            lines,
                            start,
                            start + key.len(),
                            format!("/packages/{}", pointer_token(key)),
                        ),
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// Gives each manifest dependency the version an `aube-lock.yaml` or
/// `pnpm-lock.yaml` beside it locked, unless another lockfile already did, and
/// lists the registry packages an `aube-lock.yaml` records that no manifest
/// declares.
pub(crate) fn aube(
    files: &Files,
    dependencies: &mut [Dependency],
    manager: Manager,
    transitive: bool,
) -> Result<Vec<Locked>, String> {
    let lock = read(files)?;
    for dep in dependencies
        .iter_mut()
        .filter(|d| d.manager == manager && d.resolved.is_none())
    {
        dep.resolved = lock
            .direct
            .get(&(dep.file.clone(), dep.name.clone()))
            .cloned()
            .or_else(|| lock.installed.overriding(dep));
    }
    if !transitive {
        return Ok(Vec::new());
    }
    let direct = Direct::new(dependencies, manager);
    let mut out: Vec<Locked> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (file, package, version, location) in lock.transitive {
        if direct.contains(&file, &package, &version)
            || !seen.insert((file.clone(), package.clone(), version.clone()))
        {
            continue;
        }
        out.push(Locked {
            via: Vec::new(),
            cooldown: None,
            registry: None,
            manager,
            file,
            package,
            version,
            syntax: Syntax::Yaml,
            location,
        });
    }
    with_via(&mut out, |lock| {
        crate::Via::read(lock, read_text(files, lock))
    });
    Ok(out)
}

/// Gives each manifest dependency the version the `yarn.lock` at or above it
/// locked, unless another lockfile already did. Yarn records a version for
/// each `name@range` its projects ask for, `name@npm:range` in Berry's format,
/// rather than for each project.
pub(crate) fn yarn(
    files: &Files,
    dependencies: &mut [Dependency],
    manager: Manager,
) -> Result<(), String> {
    let mut asked = BTreeMap::<(String, String), String>::new();
    let mut installed = Installed::default();
    for (path, text) in files
        .iter()
        .filter(|(p, _)| crate::roles::leaf(p) == crate::roles::YARN_LOCK)
    {
        let Ok(text) = text.read() else {
            return Err(format!("{path}: the Count could not read this lockfile"));
        };
        let dir = crate::roles::directory(path);
        let mut names = Vec::new();
        for line in text.lines() {
            if let Some(version) = line.strip_prefix("  version") {
                let version = version.trim_start_matches(':').trim().trim_matches('"');
                for name in std::mem::take(&mut names) {
                    if let Some(package) = crate::releases::package_of(name) {
                        installed.add(dir, package, version);
                    }
                    asked.insert((dir.to_owned(), name.to_owned()), version.to_owned());
                }
            } else if !line.starts_with([' ', '#'])
                && let Some(key) = line.strip_suffix(':')
            {
                // Berry quotes a whole key, Classic each name in it.
                names = key
                    .split(", ")
                    .map(|name| name.trim_matches('"'))
                    .filter(|name| !name.is_empty())
                    .collect();
            }
        }
    }
    if asked.is_empty() {
        return Ok(());
    }
    for dep in dependencies
        .iter_mut()
        .filter(|d| d.manager == manager && d.resolved.is_none())
    {
        let names = if dep.name == dep.package {
            vec![
                format!("{}@npm:{}", dep.name, dep.current),
                format!("{}@{}", dep.name, dep.current),
            ]
        } else {
            vec![format!("{}@npm:{}@{}", dep.name, dep.package, dep.current)]
        };
        let mut dir = crate::roles::directory(&dep.file);
        dep.resolved = loop {
            let found = names
                .iter()
                .find_map(|name| asked.get(&(dir.to_owned(), name.clone())));
            if found.is_some() || dir.is_empty() {
                break found.cloned();
            }
            dir = crate::roles::directory(dir);
        }
        .or_else(|| installed.overriding(dep));
    }
    Ok(())
}

/// Gives each shared entry, such as a pnpm catalog's, the version its
/// references are locked at. Locks record the manifests that refer to an
/// entry, never the file that declares it.
pub(crate) fn shared(dependencies: &mut [Dependency], manager: Manager) {
    let mut locked = BTreeMap::<(String, String), Option<String>>::new();
    for dep in dependencies.iter().filter(|d| d.manager == manager) {
        if let (EditForm::Inherited { file, pointer }, Some(resolved)) = (&dep.form, &dep.resolved)
        {
            locked
                .entry((file.clone(), pointer.clone()))
                .and_modify(|known| {
                    // References at two versions leave the entry at neither.
                    if known.as_ref() != Some(resolved) {
                        *known = None;
                    }
                })
                .or_insert_with(|| Some(resolved.clone()));
        }
    }
    for dep in dependencies.iter_mut().filter(|d| {
        d.manager == manager
            && d.resolved.is_none()
            && !matches!(d.form, EditForm::Inherited { .. })
    }) {
        if let Some(Some(version)) = locked.get(&(dep.file.clone(), dep.location.pointer.clone())) {
            dep.resolved = Some(version.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::KeyStarts;

    /// The index answers what searching the text for each form answers.
    #[test]
    fn key_starts_find_what_a_search_finds() {
        let text = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      foo:\n        version: 1.0.0\npackages:\n  '@scope/a@1.0.0':\n    resolution: {integrity: sha512-x}\n  foo@1.0.0:\n    resolution: {integrity: sha512-y}\n  b@2.0.0(peer@1.0.0):\n    resolution: {tarball: 'https://x/b.tgz'}\nsnapshots:\n  foo@1.0.0: {}\n  'it''s@1.0.0':\n    {}\n";
        let keys = KeyStarts::new(text);
        for key in [
            "@scope/a@1.0.0",
            "foo@1.0.0",
            "b@2.0.0(peer@1.0.0)",
            "it''s@1.0.0",
            "it's@1.0.0",
            "missing@1.0.0",
            "9.0",
            ".",
            "resolution",
        ] {
            let searched = text
                .find(&format!("'{key}':"))
                .map(|n| n + 1)
                .or_else(|| text.find(&format!("\n  {key}:")).map(|n| n + 3));
            assert_eq!(keys.start(text, key), searched, "{key}");
        }
    }
}
