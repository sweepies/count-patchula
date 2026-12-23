use crate::origins::{Named, Origin, Origins};
use crate::*;
use jsonc_parser::{
    ast::{Object, Value},
    common::Ranged,
};
use std::collections::BTreeSet;

pub(crate) fn ast(text: &str, jsonc: bool) -> Result<Value<'_>, String> {
    crate::jsonc_ast(text, jsonc)
}
pub(super) fn locks(files: &Files) -> Result<BTreeMap<&str, Value<'_>>, String> {
    files
        .iter()
        .filter(|(path, _)| {
            use crate::roles::{BUN_LOCK, PACKAGE_LOCK, SHRINKWRAP};
            matches!(
                crate::roles::leaf(path),
                PACKAGE_LOCK | SHRINKWRAP | BUN_LOCK
            )
        })
        .map(|(path, text)| {
            // An unread lock is no lock at all: extraction fails.
            let text = text
                .read()
                .map_err(|_| format!("{path}: the Count could not read this lockfile"))?;
            Ok((path.as_str(), ast(text, path.ends_with("bun.lock"))?))
        })
        .collect()
}
fn escape(name: &str) -> String {
    pointer_token(name)
}
fn alias<'a>(name: &'a str, value: &'a str) -> (&'a str, &'a str) {
    value
        .strip_prefix("npm:")
        .and_then(|v| v.rsplit_once('@'))
        .unwrap_or((name, value))
}
/// Whether `value` names a registry version: a version, range or dist-tag,
/// or an `npm:name@version` alias of one. Anything else is not, and fails
/// closed: every other `scheme:` (git, forge shorthands such as `gitlab:`,
/// URLs, local protocols, `patch:`), the `owner/repo` GitHub shorthand, a
/// path, or a tarball file. Looking such a dependency up by its name on the
/// public registry would find someone else's package.
fn registry(value: &str) -> bool {
    let spec = match value.strip_prefix("npm:") {
        Some(alias) => match alias.rsplit_once('@') {
            Some((name, version)) if !name.is_empty() => version,
            _ => return false,
        },
        None => value,
    };
    let lower = spec.to_ascii_lowercase();
    // A scheme, a path (`~/x`, `owner/repo`, `C:\x`) or an environment
    // variable; `~1.2` is a range.
    let source = spec.contains([':', '/', '\\']) || spec.starts_with(['$', '.']);
    let tarball =
        [".tgz", ".tar"].iter().any(|ext| lower.ends_with(ext)) || lower.ends_with(".tar.gz");
    !source && !tarball
}

/// The fields of a manifest that declare dependencies, with their kinds.
const DEPENDENCY_FIELDS: [(&str, DependencyKind); 4] = [
    ("dependencies", DependencyKind::Production),
    ("devDependencies", DependencyKind::Development),
    ("peerDependencies", DependencyKind::Peer),
    ("optionalDependencies", DependencyKind::Optional),
];

pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    manager: Manager,
    files: &BTreeMap<&str, Resolution>,
    catalogs: &Catalogs,
) -> Result<Vec<Dependency>, String> {
    let root = ast(text, false)?;
    let object = root.as_object().ok_or("package.json must be an object")?;
    let mut deps = Vec::new();
    for (field, kind) in DEPENDENCY_FIELDS {
        if let Some(values) = object.get_object(field) {
            collect(
                path,
                text,
                manager,
                values,
                kind,
                &format!("/{field}"),
                false,
                &mut deps,
            );
            // A `catalog:` specifier inherits the catalog entry's range.
            for prop in &values.properties {
                let name = prop.name.as_str();
                let Some(value) = prop.value.as_string_lit() else {
                    continue;
                };
                let Some(catalog) = value.value.strip_prefix("catalog:") else {
                    continue;
                };
                let Some(entry) = catalogs.entry(path, catalog, name) else {
                    continue;
                };
                deps.push(Dependency {
                    cooldown: None,
                    manager,
                    file: path.into(),
                    location: Location::new(
                        text,
                        value.start(),
                        value.end(),
                        format!("/{field}/{}", escape(name)),
                    ),
                    form: EditForm::Inherited {
                        file: entry.file.clone(),
                        pointer: entry.pointer.clone(),
                    },
                    name: name.into(),
                    package: entry.package.clone(),
                    kind,
                    current: entry.current.clone(),
                    resolved: None,
                    digest: None,
                    source: Source::Npm,
                    scheme: Scheme::Semver,
                    extract: None,
                    lockfiles: Vec::new(),
                    subpath: None,
                    registry: None,
                });
            }
        }
    }
    for field in ["overrides", "resolutions"] {
        if let Some(values) = object.get_object(field) {
            collect(
                path,
                text,
                manager,
                values,
                DependencyKind::Production,
                &format!("/{field}"),
                true,
                &mut deps,
            );
        }
    }
    // Bun declares catalogs in the root manifest, at the top level or under
    // `workspaces`; members refer to them with `catalog:` specifiers.
    let workspaces = object.get_object("workspaces");
    for (parent, base) in [(Some(object), ""), (workspaces, "/workspaces")] {
        let Some(parent) = parent else { continue };
        if let Some(values) = parent.get_object("catalog") {
            let pointer = format!("{base}/catalog");
            collect(
                path,
                text,
                manager,
                values,
                DependencyKind::Production,
                &pointer,
                false,
                &mut deps,
            );
        }
        if let Some(catalogs) = parent.get_object("catalogs") {
            for prop in &catalogs.properties {
                if let Some(values) = prop.value.as_object() {
                    let pointer = format!("{base}/catalogs/{}", escape(prop.name.as_str()));
                    collect(
                        path,
                        text,
                        manager,
                        values,
                        DependencyKind::Production,
                        &pointer,
                        false,
                        &mut deps,
                    );
                }
            }
        }
    }
    if let Some(pm) = object.get_string("packageManager")
        && let Some((name, value)) = pm.value.rsplit_once('@')
    {
        let (version, hash) = value
            .split_once('+')
            .map_or((value, None), |(v, h)| (v, Some(h.to_owned())));
        deps.push(Dependency {
            cooldown: None,
            manager,
            file: path.into(),
            location: Location::new(text, pm.start(), pm.end(), "/packageManager".into()),
            form: EditForm::Scalar(Syntax::Json),
            name: name.into(),
            package: if name == "bun" { "oven-sh/bun" } else { name }.into(),
            kind: DependencyKind::Tool,
            current: version.into(),
            resolved: Some(version.into()),
            digest: hash,
            source: if name == "bun" {
                Source::GithubReleases
            } else {
                Source::Npm
            },
            scheme: Scheme::Semver,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: None,
        });
    }
    if let Some(version) = object
        .get_object("engines")
        .and_then(|engines| engines.get_string("node"))
    {
        deps.push(Dependency {
            cooldown: None,
            manager,
            file: path.into(),
            location: Location::new(text, version.start(), version.end(), "/engines/node".into()),
            form: EditForm::Scalar(Syntax::Json),
            name: "node".into(),
            package: "node".into(),
            kind: DependencyKind::Toolchain,
            current: version.value.to_string(),
            resolved: None,
            digest: None,
            source: Source::Mise,
            scheme: Scheme::Semver,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: None,
        });
    }
    for dep in &mut deps {
        if dep.resolved.is_none() && dep.kind != DependencyKind::Toolchain {
            dep.resolved = resolved(path, &dep.name, files)?;
        }
    }
    Ok(deps)
}
#[allow(clippy::too_many_arguments)]
fn collect(
    path: &str,
    text: &Lines<'_>,
    manager: Manager,
    object: &Object<'_>,
    kind: DependencyKind,
    pointer: &str,
    nested: bool,
    deps: &mut Vec<Dependency>,
) {
    for prop in &object.properties {
        let name = prop.name.as_str();
        let ptr = format!("{pointer}/{}", escape(name));
        if let Some(value) = prop.value.as_string_lit() {
            if !registry(&value.value) {
                continue;
            }
            let override_name = if name == "." {
                crate::roles::leaf(pointer)
            } else {
                name
            };
            let override_name = override_name
                .rsplit_once('@')
                .filter(|(n, _)| !n.is_empty())
                .map_or(override_name, |(n, _)| n);
            let (package, current) = alias(override_name, &value.value);
            deps.push(Dependency {
                cooldown: None,
                manager,
                file: path.into(),
                location: Location::new(text, value.start(), value.end(), ptr),
                form: EditForm::Scalar(Syntax::Json),
                name: if nested {
                    override_name.into()
                } else {
                    name.into()
                },
                package: package.into(),
                kind,
                current: current.into(),
                resolved: None,
                digest: None,
                source: Source::Npm,
                scheme: Scheme::Semver,
                extract: None,
                lockfiles: Vec::new(),
                subpath: None,
                registry: None,
            });
        } else if nested && let Some(object) = prop.value.as_object() {
            collect(path, text, manager, object, kind, &ptr, true, deps);
        }
    }
}
/// One lockfile's versions by key, read once so each manifest dependency
/// is a lookup rather than a scan of every locked package. Each map holds
/// the first property of each name, as `Object::get_*` finds it, with the
/// version it gives, if any.
#[derive(Default)]
pub(super) struct Resolution {
    /// `packages`, by path (`node_modules/x`) in `package-lock.json` and by
    /// name in `bun.lock`; `None` when the lock has no such object.
    packages: Option<std::collections::HashMap<String, Option<String>>>,
    /// `package-lock.json`'s v1 `dependencies`, by name.
    dependencies: Option<std::collections::HashMap<String, Option<String>>>,
}

/// The [`Resolution`] of each lockfile in `locks`.
pub(super) fn resolutions<'a>(
    locks: &BTreeMap<&'a str, Value<'_>>,
) -> BTreeMap<&'a str, Resolution> {
    fn index(
        object: Option<&jsonc_parser::ast::Object<'_>>,
        version: impl Fn(&Value<'_>) -> Option<String>,
    ) -> Option<std::collections::HashMap<String, Option<String>>> {
        let mut out = std::collections::HashMap::new();
        for prop in &object?.properties {
            out.entry(prop.name.as_str().to_owned())
                .or_insert_with(|| version(&prop.value));
        }
        Some(out)
    }
    let lock_version = |value: &Value<'_>| {
        value
            .as_object()?
            .get_string("version")
            .map(|v| v.value.to_string())
    };
    let bun_version = |value: &Value<'_>| {
        let value = value.as_array()?.elements.first()?.as_string_lit()?;
        value.value.rsplit_once('@').map(|(_, v)| v.to_owned())
    };
    locks
        .iter()
        .map(|(path, root)| {
            let root = root.as_object();
            let field = |name| root.and_then(|v| v.get_object(name));
            let resolution = if path.ends_with("bun.lock") {
                Resolution {
                    packages: index(field("packages"), bun_version),
                    dependencies: None,
                }
            } else {
                Resolution {
                    packages: index(field("packages"), lock_version),
                    dependencies: index(field("dependencies"), lock_version),
                }
            };
            (*path, resolution)
        })
        .collect()
}

fn resolved(
    path: &str,
    name: &str,
    files: &BTreeMap<&str, Resolution>,
) -> Result<Option<String>, String> {
    let found = |index: &Option<std::collections::HashMap<String, Option<String>>>, key: &str| {
        index
            .as_ref()
            .and_then(|index| index.get(key))
            .cloned()
            .flatten()
    };
    let mut directory = path.rsplit_once('/').map_or("", |(p, _)| p);
    loop {
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        // npm reads a shrinkwrap over a `package-lock.json` beside it.
        if let Some(lock) = [crate::roles::SHRINKWRAP, crate::roles::PACKAGE_LOCK]
            .iter()
            .find_map(|leaf| files.get(format!("{prefix}{leaf}").as_str()))
        {
            if lock.packages.is_some() {
                let relative = path
                    .strip_prefix(&prefix)
                    .unwrap_or(path)
                    .strip_suffix("package.json")
                    .unwrap_or("");
                for candidate in [
                    format!("{relative}node_modules/{name}"),
                    format!("node_modules/{name}"),
                ] {
                    if let Some(version) = found(&lock.packages, &candidate) {
                        return Ok(Some(version));
                    }
                }
            }
            if let Some(version) = found(&lock.dependencies, name) {
                return Ok(Some(version));
            }
        }
        if let Some(lock) = files.get(format!("{prefix}bun.lock").as_str())
            && lock.packages.is_some()
        {
            for key in [
                name.to_owned(),
                format!(
                    "{}/{name}",
                    path.strip_suffix("/package.json").unwrap_or("")
                ),
            ] {
                if let Some(version) = found(&lock.packages, &key) {
                    return Ok(Some(version));
                }
            }
        }
        if directory.is_empty() {
            break;
        }
        directory = directory.rsplit_once('/').map_or("", |(p, _)| p);
    }
    Ok(None)
}

/// A catalog entry a `catalog:` specifier inherits from: the file and
/// pointer of its range, and the package and range it names.
pub(super) struct CatalogEntry {
    file: String,
    pointer: String,
    package: String,
    current: String,
}
/// The folders a workspace definition makes members: its `packages` or
/// `workspaces` globs, relative to its own folder, `!` negating.
struct Members {
    include: Vec<globset::GlobMatcher>,
    exclude: Vec<globset::GlobMatcher>,
}
impl Members {
    fn new<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Self {
        let (mut include, mut exclude) = (Vec::new(), Vec::new());
        for pattern in patterns {
            match pattern.strip_prefix('!') {
                Some(pattern) => exclude.extend(path_glob(pattern)),
                None => include.extend(path_glob(pattern)),
            }
        }
        Self { include, exclude }
    }
    /// Whether the folder `dir`, relative to the definition, is a member.
    fn covers(&self, dir: &str) -> bool {
        self.include.iter().any(|glob| glob.is_match(dir))
            && !self.exclude.iter().any(|glob| glob.is_match(dir))
    }
}
/// Workspace definitions by folder; `None` for one whose file the Count
/// could not read or parse, which may cover any folder.
type Workspaces = BTreeMap<String, Option<Members>>;

/// The folder holding `dir`, or `None` for the repository root.
fn parent(dir: &str) -> Option<&str> {
    (!dir.is_empty()).then(|| dir.rsplit_once('/').map_or("", |(dir, _)| dir))
}
fn join(dir: &str, leaf: &str) -> String {
    if dir.is_empty() {
        leaf.to_owned()
    } else {
        format!("{dir}/{leaf}")
    }
}
/// The workspace root of the folder `dir`: the outermost folder above it
/// whose own globs make it a member, or `dir` itself when none does. pnpm
/// and Bun hold only the folders a root's own globs match, so a member's
/// definition neither applies (pnpm warns that its settings do not) nor
/// makes the folders it lists members of the root. Yarn's workspaces add
/// the folders their own `workspaces` list (`transitive`), so for Yarn the
/// search climbs again from the root it found until no definition covers
/// it. `None` when an unread definition could change the answer.
fn workspace_root<'a>(definitions: &Workspaces, dir: &'a str, transitive: bool) -> Option<&'a str> {
    let mut root = dir;
    loop {
        let mut outer = None;
        let mut up = root;
        while let Some(next) = parent(up) {
            up = next;
            let relative = if up.is_empty() {
                root
            } else {
                &root[up.len() + 1..]
            };
            match definitions.get(up) {
                Some(None) => return None,
                Some(Some(members)) if members.covers(relative) => outer = Some(up),
                _ => {}
            }
        }
        match outer {
            Some(outer) if transitive => root = outer,
            Some(outer) => return Some(outer),
            None => return Some(root),
        }
    }
}

/// Every catalog the repository declares, and the workspace definitions
/// that decide which one a `catalog:` specifier reads. pnpm reads catalogs
/// only from the root `pnpm-workspace.yaml`, Bun only from the root
/// `package.json`, and Yarn from the `.yarnrc.yml` at the project root and
/// those above it, the nearest listing a package winning. A catalog file
/// inside a member is never read.
#[derive(Default)]
pub(super) struct Catalogs {
    /// Each entry by its file, its catalog's name (`default` for the
    /// default catalog) and the package key.
    entries: BTreeMap<(String, String, String), Vec<CatalogEntry>>,
    /// pnpm's `pnpm-workspace.yaml` definitions.
    pnpm: Workspaces,
    /// The `workspaces` of each `package.json` declaring them, which Yarn
    /// and Bun share.
    workspaces: Workspaces,
    /// Each `.yarnrc.yml` by folder, and whether the Count read it.
    yarnrc: BTreeMap<String, bool>,
}
impl Catalogs {
    pub(super) fn new(files: &Files, manager: Manager) -> Self {
        let none = Self::default();
        let mut out = Self::default();
        for (path, text) in files {
            let leaf = crate::roles::leaf(path);
            let dir = parent(path).unwrap_or_default().to_owned();
            let text = text.read().ok();
            let lines = text.map(Lines::new);
            let deps = match leaf {
                // A file whose catalogs the Count cannot parse or locate is
                // unread: it could decide any reference below it.
                "pnpm-workspace.yaml" => {
                    let deps = lines
                        .as_ref()
                        .and_then(|lines| catalogs(path, lines, manager).ok());
                    let packages = lines.as_ref().filter(|_| deps.is_some()).and_then(|lines| {
                        let documents = lines.yaml_documents().ok()?;
                        let packages = documents
                            .first()
                            .and_then(|document| document.get("packages"))
                            .and_then(serde_yaml_ng::Value::as_sequence)
                            .into_iter()
                            .flatten()
                            .filter_map(serde_yaml_ng::Value::as_str);
                        Some(Members::new(packages))
                    });
                    out.pnpm.insert(dir, packages);
                    deps
                }
                ".yarnrc.yml" => {
                    let deps = lines
                        .as_ref()
                        .and_then(|lines| catalogs(path, lines, manager).ok());
                    out.yarnrc.insert(dir, deps.is_some());
                    deps
                }
                "package.json" => {
                    match text {
                        None => {
                            out.workspaces.insert(dir, None);
                        }
                        Some(text) if text.contains("workspaces") => match workspaces(text) {
                            Ok(Some(members)) => {
                                out.workspaces.insert(dir, Some(members));
                            }
                            Ok(None) => {}
                            Err(()) => {
                                out.workspaces.insert(dir, None);
                            }
                        },
                        Some(_) => {}
                    }
                    lines
                        .filter(|_| text.is_some_and(|text| text.contains("catalog")))
                        .map(|lines| {
                            extract(path, &lines, manager, &BTreeMap::new(), &none)
                                .unwrap_or_default()
                        })
                }
                _ => continue,
            };
            for dep in deps.into_iter().flatten() {
                let tokens: Vec<&str> = dep.location.pointer.split('/').skip(1).collect();
                // pnpm reads `catalogs.default` as the default catalog.
                let catalog = match tokens.as_slice() {
                    ["0" | "workspaces", "catalog", _] | ["catalog", _] => "default".to_owned(),
                    ["0" | "workspaces", "catalogs", name, _] | ["catalogs", name, _] => {
                        name.replace("~1", "/").replace("~0", "~")
                    }
                    _ => continue,
                };
                out.entries
                    .entry((dep.file.clone(), catalog, dep.name.clone()))
                    .or_default()
                    .push(CatalogEntry {
                        file: dep.file,
                        pointer: dep.location.pointer,
                        package: dep.package,
                        current: dep.current,
                    });
            }
        }
        out
    }
    /// The entries `file`'s `catalog` lists for `name`.
    fn listed(&self, file: String, catalog: &str, name: &str) -> &[CatalogEntry] {
        self.entries
            .get(&(file, catalog.to_owned(), name.to_owned()))
            .map_or(&[], Vec::as_slice)
    }
    /// The entry the `catalog:` specifier naming `catalog` gives `name` in
    /// the manifest at `path`, read from its workspace root as each tool
    /// reads it. Two entries that could both apply, or an unread file that
    /// could decide, leave the specifier unlinked rather than guessed at.
    fn entry(&self, path: &str, catalog: &str, name: &str) -> Option<&CatalogEntry> {
        let catalog = if catalog.is_empty() {
            "default"
        } else {
            catalog
        };
        let dir = parent(path).unwrap_or_default();
        let mut found = Vec::new();
        let root = workspace_root(&self.pnpm, dir, false)?;
        match self.pnpm.get(root) {
            Some(None) => return None,
            Some(Some(_)) => {
                found.extend(self.listed(join(root, "pnpm-workspace.yaml"), catalog, name))
            }
            None => {}
        }
        let root = workspace_root(&self.workspaces, dir, false)?;
        match self.workspaces.get(root) {
            Some(None) => return None,
            // Bun reads catalogs only from a root that declares workspaces.
            Some(Some(_)) => found.extend(self.listed(join(root, "package.json"), catalog, name)),
            None => {}
        }
        let root = workspace_root(&self.workspaces, dir, true)?;
        let mut up = Some(root);
        while let Some(dir) = up {
            match self.yarnrc.get(dir) {
                Some(false) => return None,
                Some(true) => {
                    let listed = self.listed(join(dir, ".yarnrc.yml"), catalog, name);
                    if !listed.is_empty() {
                        found.extend(listed);
                        break;
                    }
                }
                None => {}
            }
            up = parent(dir);
        }
        match found.as_slice() {
            [entry] => Some(entry),
            _ => None,
        }
    }
}
/// A `package.json`'s package manager, from `packageManager` or
/// `devEngines.packageManager`: its name and version.
fn package_manager(text: &str) -> Option<(String, String)> {
    let manifest: serde_json::Value = serde_json::from_str(text).ok()?;
    if let Some(field) = manifest["packageManager"].as_str() {
        let (name, version) = field.split_once('@')?;
        return Some((name.to_owned(), version.to_owned()));
    }
    let engine = &manifest["devEngines"]["packageManager"];
    Some((
        engine["name"].as_str()?.to_owned(),
        engine["version"].as_str().unwrap_or_default().to_owned(),
    ))
}
/// The lockfile the package manager `name` keeps, or `None` for one whose
/// lockfile the Count does not write: pnpm before 9 reads an older format.
fn lockfile_of(name: &str, version: &str) -> Option<&'static str> {
    let major = version
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok());
    match name {
        "npm" => Some(roles::PACKAGE_LOCK),
        "pnpm" => major
            .is_none_or(|major| major >= 9)
            .then_some(roles::PNPM_LOCK),
        "yarn" => Some(roles::YARN_LOCK),
        "bun" => Some(roles::BUN_LOCK),
        "aube" => Some(roles::AUBE_LOCK),
        _ => None,
    }
}
/// Whether a setting beside the project in `dir` or above it keeps its tool
/// from writing the lockfile `lock`.
fn locks_off(files: &Files, dir: &str, lock: &str) -> bool {
    let read = |dir: &str, leaf: &str| files.get(&join(dir, leaf)).and_then(|t| t.read().ok());
    let mut up = Some(dir);
    while let Some(dir) = up {
        up = parent(dir);
        let off = match lock {
            roles::PACKAGE_LOCK | roles::PNPM_LOCK | roles::AUBE_LOCK => {
                read(dir, roles::NPMRC).is_some_and(|text| {
                    text.lines()
                        .filter_map(|line| line.split_once('='))
                        .any(|(key, value)| {
                            matches!(key.trim(), "package-lock" | "lockfile")
                                && value.trim() == "false"
                        })
                }) || read(dir, roles::PNPM_WORKSPACE)
                    .and_then(|text| serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text).ok())
                    .is_some_and(|doc| doc.get("lockfile") == Some(&false.into()))
            }
            roles::BUN_LOCK => read(dir, roles::BUNFIG)
                .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
                .and_then(|doc| doc.get("install")?.get("lockfile")?.get("save")?.as_bool())
                .is_some_and(|save| !save),
            _ => false,
        };
        if off {
            return true;
        }
    }
    false
}
/// The lockfile of the project whose `package.json` at `path` declares
/// dependencies: at its workspace's root, in the format of the package
/// manager the root names, has settings of, or the repository's other
/// lockfiles are of. npm, which Node ships, when nothing says.
fn lockfile(files: &Files, catalogs: &Catalogs, path: &str) -> Option<(Manager, String)> {
    let dir = parent(path).unwrap_or_default();
    let pnpm = workspace_root(&catalogs.pnpm, dir, false)?;
    let (root, lock) = if catalogs.pnpm.contains_key(pnpm) {
        let manifest = files.get(&join(pnpm, roles::PACKAGE_JSON));
        let named = manifest
            .and_then(|text| text.read().ok())
            .and_then(package_manager);
        let lock = match named {
            Some((name, version)) => lockfile_of(&name, &version)?,
            None => roles::PNPM_LOCK,
        };
        (pnpm, lock)
    } else {
        let root = workspace_root(&catalogs.workspaces, dir, true)?;
        // As Corepack looks for it: in the nearest manifest above too.
        let mut up = Some(root);
        let mut named = None;
        while let Some(dir) = up.filter(|_| named.is_none()) {
            if let Some(text) = files.get(&join(dir, roles::PACKAGE_JSON)) {
                named = package_manager(text.read().ok()?);
            }
            up = parent(dir);
        }
        let lock = if let Some((name, version)) = named {
            lockfile_of(&name, &version)?
        } else if files.contains_key(&join(root, roles::YARNRC)) {
            roles::YARN_LOCK
        } else if files.contains_key(&join(root, roles::BUNFIG)) {
            roles::BUN_LOCK
        } else {
            let known = [
                roles::PACKAGE_LOCK,
                roles::PNPM_LOCK,
                roles::YARN_LOCK,
                roles::BUN_LOCK,
                roles::AUBE_LOCK,
            ];
            let used: BTreeSet<_> = files
                .keys()
                .filter_map(|path| known.into_iter().find(|lock| *lock == roles::leaf(path)))
                .collect();
            match used.into_iter().collect::<Vec<_>>().as_slice() {
                [] => roles::PACKAGE_LOCK,
                [lock] => lock,
                _ => return None,
            }
        };
        // pnpm run below a workspace that leaves the project out installs
        // the workspace, so no lockfile of its own would be read.
        let mut up = parent(root);
        while let Some(dir) = up.filter(|_| lock == roles::PNPM_LOCK) {
            if catalogs.pnpm.contains_key(dir) {
                return None;
            }
            up = parent(dir);
        }
        (root, lock)
    };
    let manager = if lock == roles::BUN_LOCK {
        Manager::Bun
    } else {
        Manager::Npm
    };
    (!locks_off(files, root, lock)).then(|| (manager, join(root, lock)))
}
/// The member globs of a `package.json`'s `workspaces`, an array or an
/// object's `packages` array: `Ok(None)` when it declares none, `Err` when
/// the manifest does not parse.
fn workspaces(text: &str) -> Result<Option<Members>, ()> {
    let root = ast(text, false).map_err(|_| ())?;
    let object = root.as_object().ok_or(())?;
    let Some(prop) = object.get("workspaces") else {
        return Ok(None);
    };
    let patterns = match &prop.value {
        Value::Array(array) => Some(array),
        Value::Object(object) => object.get_array("packages"),
        _ => None,
    };
    Ok(Some(Members::new(
        patterns
            .into_iter()
            .flat_map(|array| &array.elements)
            .filter_map(|value| value.as_string_lit())
            .map(|value| value.value.as_ref()),
    )))
}

/// pnpm (`pnpm-workspace.yaml`) and Yarn (`.yarnrc.yml`) declare a default
/// `catalog` and named `catalogs` of package ranges for `catalog:` specifiers.
pub(super) fn catalogs(
    path: &str,
    text: &Lines<'_>,
    manager: Manager,
) -> Result<Vec<Dependency>, String> {
    let locations = text.yaml_locations()?;
    let Some(document) = text.yaml_documents()?.first() else {
        return Ok(Vec::new());
    };
    let mut groups = Vec::new();
    if let Some(catalog) = document.get("catalog").and_then(|v| v.as_mapping()) {
        groups.push(("/0/catalog".to_string(), catalog));
    }
    if let Some(named) = document.get("catalogs").and_then(|v| v.as_mapping()) {
        for (name, catalog) in named {
            if let (Some(name), Some(catalog)) = (name.as_str(), catalog.as_mapping()) {
                groups.push((format!("/0/catalogs/{}", escape(name)), catalog));
            }
        }
    }
    let mut deps = Vec::new();
    for (pointer, catalog) in groups {
        for (name, value) in catalog {
            let (Some(name), Some(value)) = (name.as_str(), value.as_str()) else {
                continue;
            };
            if !registry(value) {
                continue;
            }
            let pointer = format!("{pointer}/{}", escape(name));
            let location = locations
                .get(&pointer)
                .cloned()
                .ok_or_else(|| format!("cannot locate catalog entry {pointer}"))?;
            let (package, current) = alias(name, value);
            deps.push(Dependency {
                cooldown: None,
                manager,
                file: path.into(),
                location,
                form: EditForm::Scalar(Syntax::Yaml),
                name: name.into(),
                package: package.into(),
                kind: DependencyKind::Production,
                current: current.into(),
                resolved: None,
                digest: None,
                source: Source::Npm,
                scheme: Scheme::Semver,
                extract: None,
                lockfiles: Vec::new(),
                subpath: None,
                registry: None,
            });
        }
    }
    Ok(deps)
}

/// `.nvmrc` and `.node-version` pin Node with a single version, optionally
/// `v`-prefixed. Aliases such as `lts/*` or `node` are not versions.
pub(super) fn node_version(path: &str, text: &Lines<'_>, manager: Manager) -> Vec<Dependency> {
    let Some(token) = text.split_whitespace().next() else {
        return Vec::new();
    };
    let version = token.strip_prefix('v').unwrap_or(token);
    if version.is_empty()
        || !version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Vec::new();
    }
    let start = text.find(token).expect("token from text") + (token.len() - version.len());
    vec![Dependency {
        cooldown: None,
        manager,
        file: path.into(),
        location: Location::new(text, start, start + version.len(), "/node".into()),
        form: EditForm::Scalar(Syntax::Bare),
        name: "node".into(),
        package: "node".into(),
        kind: DependencyKind::Toolchain,
        current: version.into(),
        resolved: Some(version.into()),
        digest: None,
        source: Source::Mise,
        scheme: Scheme::Loose,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }]
}

/// What a registry setting names, parsed the way every ecosystem's are.
fn named(value: &str) -> Named {
    Named::parse(value, &NPM)
}

/// An npm registry an extractor names, as a dependency records it.
pub(super) fn extracted_registry(value: &str) -> Option<Registry> {
    named(value).registry()
}

/// The registries a project's `.npmrc`, `.yarnrc.yml` or `bunfig.toml`
/// names.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Npmrc {
    default: Option<Named>,
    scopes: BTreeMap<String, Named>,
    /// Why the file may name any registry for any scope: it was not read,
    /// or not understood. The packages under it record this as their
    /// registry, so their lookups fail.
    uncertain: Option<String>,
}

impl Npmrc {
    fn names_any(&self) -> bool {
        self.uncertain.is_some() || self.default.is_some() || !self.scopes.is_empty()
    }
    /// Every registry it names, public or not.
    fn values(&self) -> impl Iterator<Item = &Named> {
        self.default.iter().chain(self.scopes.values())
    }
}

/// A warning for each `.npmrc`, `.yarnrc.yml` or `bunfig.toml` registry
/// that names an environment variable the Count does not have, and for
/// each `bunfig.toml` the Count cannot read: their packages' lookups still
/// fail, but the file's name and why are said once.
pub(super) fn registry_warnings(files: &crate::Files) -> Vec<Warning> {
    let mut out = Vec::new();
    for (path, text) in files {
        let leaf = crate::roles::leaf(path);
        let Ok(text) = text.read() else {
            continue;
        };
        let npmrc = match leaf {
            ".npmrc" => npmrc(text),
            ".yarnrc.yml" => yarnrc(text),
            "bunfig.toml" => match crate::bunfig::registries(text) {
                Ok(_) => bunfig(text),
                Err(why) => {
                    out.push(Warning::new(
                        Scope::Source {
                            source: Source::Npm,
                        },
                        format!(
                            "{path}: the Count cannot read its registries: {why}; the npm lookups it steers fail"
                        ),
                    ));
                    continue;
                }
            },
            _ => continue,
        };
        for value in npmrc.values() {
            if let Named::Unusable(value) = value
                && value.contains('$')
            {
                // Every npm lookup the file steers is uncertain; which
                // ones it steers is the lookup's business, not this one's.
                out.push(Warning::new(
                    Scope::Source {
                        source: Source::Npm,
                    },
                    format!(
                        "{path}: registry {value} depends on an environment variable the Count does not have"
                    ),
                ));
            }
        }
    }
    out
}

/// One `.npmrc` line, as the lookup origin, the public verdict and the
/// credential scan all read it, so the three agree on which lines set a
/// registry.
pub(crate) enum NpmrcLine<'a> {
    /// Blank, or a `#` or `;` comment.
    Ignored,
    /// `registry=` (no scope) or `@scope:registry=`: the trimmed key and
    /// the value as written after the first `=`.
    Registry {
        key: &'a str,
        scope: Option<&'a str>,
        value: &'a str,
    },
    /// Any other `key=value` setting, with the same parts.
    Setting { key: &'a str, value: &'a str },
    /// A line with no `=`, trimmed.
    Other(&'a str),
}

/// The lines of an `.npmrc`.
pub(crate) fn npmrc_lines(text: &str) -> impl Iterator<Item = NpmrcLine<'_>> {
    text.lines().map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            return NpmrcLine::Ignored;
        }
        let Some((key, value)) = line.split_once('=') else {
            return NpmrcLine::Other(line);
        };
        let key = key.trim();
        let scope = key
            .strip_suffix(":registry")
            .filter(|scope| scope.starts_with('@') && scope.len() > 1);
        if key == "registry" || scope.is_some() {
            NpmrcLine::Registry { key, scope, value }
        } else {
            NpmrcLine::Setting { key, value }
        }
    })
}

/// `registry=` and `@scope:registry=` from an `.npmrc`.
pub(super) fn npmrc(text: &str) -> Npmrc {
    let mut npmrc = Npmrc::default();
    for line in npmrc_lines(text) {
        let NpmrcLine::Registry { scope, value, .. } = line else {
            continue;
        };
        // An empty value sets nothing.
        if value.trim().trim_matches(['"', '\'']).is_empty() {
            continue;
        }
        match scope {
            None => npmrc.default = Some(named(value)),
            Some(scope) => {
                npmrc.scopes.insert(scope.to_owned(), named(value));
            }
        }
    }
    npmrc
}

/// Yarn Berry's `npmRegistryServer` in `.yarnrc.yml`, at the top level and
/// under `npmScopes`. A file that does not parse may say anything, so its
/// packages' lookups fail rather than fall back to the public registry.
pub(super) fn yarnrc(text: &str) -> Npmrc {
    let mut npmrc = Npmrc::default();
    let Ok(value) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text) else {
        npmrc.default = Some(Named::Unusable(
            "(a .yarnrc.yml the Count cannot read)".into(),
        ));
        return npmrc;
    };
    let server = |value: &serde_yaml_ng::Value| {
        value
            .get("npmRegistryServer")
            .and_then(serde_yaml_ng::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(named)
    };
    npmrc.default = server(&value);
    if let Some(scopes) = value
        .get("npmScopes")
        .and_then(serde_yaml_ng::Value::as_mapping)
    {
        for (scope, settings) in scopes {
            if let (Some(scope), Some(named)) = (scope.as_str(), server(settings))
                && !scope.is_empty()
            {
                npmrc.scopes.insert(format!("@{scope}"), named);
            }
        }
    }
    npmrc
}

/// Bun's `install.registry` and `install.scopes` in `bunfig.toml`. A file
/// [`crate::bunfig::registries`] cannot read may say anything, so every
/// package under it fails its lookup. A default registry table without a
/// `url` is Bun's default, npm's public registry.
pub(super) fn bunfig(text: &str) -> Npmrc {
    let Ok(registries) = crate::bunfig::registries(text) else {
        return Npmrc {
            uncertain: Some("(a bunfig.toml the Count cannot read)".into()),
            ..Npmrc::default()
        };
    };
    Npmrc {
        default: registries
            .default
            .map(|registry| registry.url.as_deref().map_or(Named::Public, named)),
        scopes: registries
            .scopes
            .into_iter()
            .filter_map(|(scope, registry)| Some((scope, named(registry.url.as_deref()?))))
            .collect(),
        uncertain: None,
    }
}

/// The registries each directory's `.npmrc`, `.yarnrc.yml` and
/// `bunfig.toml` name, keyed by directory ("" at the root). A file that
/// names none is left out, so it does not hide one further up. Where
/// several name the same, the later in that order wins: Bun reads
/// `bunfig.toml` over `.npmrc`.
pub(super) fn npmrcs(files: &crate::Files) -> BTreeMap<&str, Npmrc> {
    let mut found: BTreeMap<&str, Npmrc> = BTreeMap::new();
    for (leaf, parse) in [
        (".npmrc", npmrc as fn(&str) -> Npmrc),
        (".yarnrc.yml", yarnrc),
        ("bunfig.toml", bunfig),
    ] {
        for (path, text) in files {
            let directory = match path.rsplit_once('/') {
                Some((directory, name)) if name == leaf => directory,
                None if path == leaf => "",
                _ => continue,
            };
            let read = match text.read() {
                Ok(text) => parse(text),
                Err(_) => Npmrc {
                    uncertain: Some("(an npm settings file the Count could not read)".into()),
                    ..Npmrc::default()
                },
            };
            if !read.names_any() {
                continue;
            }
            let entry = found.entry(directory).or_default();
            if entry.uncertain.is_none() {
                entry.uncertain = read.uncertain;
            }
            if read.default.is_some() {
                entry.default = read.default;
            }
            entry.scopes.extend(read.scopes);
        }
    }
    found
}

/// The registry `package` in `file` names: the nearest setting for its
/// scope at or above the file, else the nearest `registry=` there, else the
/// public registry.
pub(super) fn named_for(file: &str, package: &str, npmrcs: &BTreeMap<&str, Npmrc>) -> Named {
    let mut directories = Vec::new();
    let mut directory = file.rsplit_once('/').map_or("", |(d, _)| d);
    loop {
        directories.push(directory);
        if directory.is_empty() {
            break;
        }
        directory = directory.rsplit_once('/').map_or("", |(d, _)| d);
    }
    let settings: Vec<&Npmrc> = directories.iter().filter_map(|d| npmrcs.get(d)).collect();
    // A settings file the Count did not read or understand may set this
    // package's registry, so its lookup fails rather than guessing past it.
    if let Some(why) = settings.iter().find_map(|s| s.uncertain.as_ref()) {
        return Named::Unusable(why.clone());
    }
    let scope = package
        .split_once('/')
        .map(|(scope, _)| scope)
        .filter(|scope| scope.starts_with('@'));
    scope
        .and_then(|scope| settings.iter().find_map(|s| s.scopes.get(scope)))
        .or_else(|| settings.iter().find_map(|s| s.default.as_ref()))
        .cloned()
        .unwrap_or(Named::Public)
}

/// Give each npm-source dependency and each npm or bun locked package the
/// registry its `.npmrc`, `.yarnrc.yml` or `bunfig.toml` names, through the shared
/// `Origins`. `packageManager` stays on the public registry, since Corepack
/// does not read them.
pub(super) fn assign_registries(
    deps: &mut Vec<Dependency>,
    locked: &mut [crate::locked::Locked],
    npmrcs: &BTreeMap<&str, Npmrc>,
) {
    if npmrcs.is_empty() {
        return;
    }
    let mut origins = Origins::default();
    for (file, package) in deps
        .iter()
        .filter(|dep| {
            dep.source == Source::Npm
                && matches!(dep.manager, Manager::Npm | Manager::Bun)
                && dep.location.pointer != "/packageManager"
        })
        .map(|dep| (dep.file.as_str(), dep.package.as_str()))
        .chain(
            locked
                .iter()
                .filter(|entry| matches!(entry.manager, Manager::Npm | Manager::Bun))
                .map(|entry| (entry.file.as_str(), entry.package.as_str())),
        )
    {
        origins.local.entry(file.to_owned()).or_default().insert(
            package.to_owned(),
            Origin::Index(named_for(file, package, npmrcs)),
        );
    }
    let dropped = origins.assign(deps, &NPM);
    debug_assert!(dropped.is_empty());
    for entry in locked
        .iter_mut()
        .filter(|entry| matches!(entry.manager, Manager::Npm | Manager::Bun))
    {
        entry.registry = origins.recorded(&entry.file, &entry.package, &NPM);
    }
}

/// npm's public registry, for `crate::origins` and cache partitioning.
pub(crate) const NPM: crate::origins::Public = crate::origins::Public {
    source: Source::Npm,
    label: "npm",
    hosts: &["registry.npmjs.org", "registry.yarnpkg.com"],
};

/// Whether a project installs its dependencies of `kind` itself.
fn installed(kind: DependencyKind) -> bool {
    match kind {
        DependencyKind::Production
        | DependencyKind::Development
        | DependencyKind::Optional
        | DependencyKind::Build => true,
        DependencyKind::Peer
        | DependencyKind::Transitive
        | DependencyKind::Tool
        | DependencyKind::Toolchain
        | DependencyKind::GoDirective
        | DependencyKind::Action
        | DependencyKind::ReusableWorkflow
        | DependencyKind::Runner
        | DependencyKind::ContainerImage
        | DependencyKind::Provider
        | DependencyKind::Module
        | DependencyKind::Chart
        | DependencyKind::Template
        | DependencyKind::ReferenceData
        | DependencyKind::FlakeInput => false,
    }
}

/// The node ecosystem: npm and bun share its files; bun extracts only when
/// npm is disabled.
pub(crate) struct Descriptor {
    pub(crate) manager: Manager,
}

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        // A `package-lock.json` entry moves to an exact version through npm
        // itself, which re-checks every dependent's range. aube keeps a
        // pnpm-format entry its dependents' ranges exclude, so
        // `aube-lock.yaml` entries are reported but not moved.
        let transitive_movable = dep.kind == DependencyKind::Transitive
            && dep.source == Source::Npm
            && crate::roles::leaf(&dep.file) == "package-lock.json";
        // What a project installs directly moves through any of its locks. A
        // peer range describes what its consumers may install, and
        // `packageManager`, `engines` and the version files are in no lock.
        let installed = installed(dep.kind);
        Proposing {
            range: match dep.kind {
                DependencyKind::Peer => Range::Peer,
                DependencyKind::Toolchain
                    if patchula_versioning::Ecosystem::of(dep.scheme, dep.source)
                        .supports_ranges() =>
                {
                    Range::Support
                }
                DependencyKind::Production
                | DependencyKind::Development
                | DependencyKind::Optional
                | DependencyKind::Build
                | DependencyKind::Action
                | DependencyKind::ReusableWorkflow
                | DependencyKind::Runner
                | DependencyKind::ContainerImage
                | DependencyKind::Tool
                | DependencyKind::GoDirective
                | DependencyKind::Toolchain
                | DependencyKind::Provider
                | DependencyKind::Module
                | DependencyKind::Chart
                | DependencyKind::Template
                | DependencyKind::ReferenceData
                | DependencyKind::Transitive
                | DependencyKind::FlakeInput => Range::Installed,
            },
            runtime_toolchain: dep.kind == DependencyKind::Toolchain,
            lock: Lock {
                keeps_ranges: installed || dep.kind == DependencyKind::Peer,
                lock_resolved: true,
                movable: installed || transitive_movable,
                transitive_movable,
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        use crate::roles::{
            AUBE_LOCK, BUN_LOCK, NODE_UNLOCKED, NPMRC, PACKAGE_JSON, PACKAGE_LOCK, PNPM_LOCK,
            PNPM_WORKSPACE, SHRINKWRAP, YARN_LOCK, YARNRC,
        };
        let leaf = crate::roles::leaf(path);
        matches!(
            leaf,
            PACKAGE_JSON
                | PACKAGE_LOCK
                | SHRINKWRAP
                | AUBE_LOCK
                | PNPM_LOCK
                | YARN_LOCK
                | BUN_LOCK
                | PNPM_WORKSPACE
                | YARNRC
                | NPMRC
        ) || NODE_UNLOCKED.contains(&leaf)
    }
    fn locked_source(&self) -> Option<Source> {
        Some(Source::Npm)
    }
    fn declared_form(
        &self,
        dep: &Dependency,
        current: &str,
        value: &str,
    ) -> Result<Option<String>, String> {
        if dep.location.pointer == "/packageManager" {
            if current
                != format!(
                    "{}@{}{}",
                    dep.name,
                    dep.current,
                    dep.digest
                        .as_ref()
                        .map_or(String::new(), |d| format!("+{d}"))
                )
            {
                return Err("packageManager location mismatch".into());
            }
            if dep.digest.is_some() {
                return Err("packageManager integrity requires lockfile tooling".into());
            }
            return Ok(Some(format!("{}@{value}", dep.name)));
        }
        if current.starts_with("npm:") {
            if current != format!("npm:{}@{}", dep.package, dep.current) {
                return Err("npm alias location mismatch".into());
            }
            return Ok(Some(format!("npm:{}@{value}", dep.package)));
        }
        Ok(None)
    }
    fn prepare<'a>(
        &self,
        scanner: &'a Scanner,
        files: &'a Files,
        shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        // package.json shared by npm/bun is scanned once, preferring bun only
        // when npm is disabled. Lockfiles provide resolution, never transitive
        // deps.
        let node = if scanner.enabled(Manager::Npm) {
            Manager::Npm
        } else {
            Manager::Bun
        };
        if self.manager != node {
            return Ok(Prepared::default());
        }
        let lock_files = locks(files)?;
        let npmrcs = &shared.npmrcs;
        let manager = self.manager;
        let npm = manager == Manager::Npm;
        let extract_locks = resolutions(&lock_files);
        let finish_locks = lock_files;
        let entries = std::rc::Rc::new(Catalogs::new(files, manager));
        let workspaces = entries.clone();
        Ok(Prepared {
            also: None,
            extract: Some(Box::new(move |path, text, out| {
                let result = if path.ends_with("package.json") {
                    extract(path, text, manager, &extract_locks, &entries)
                } else if path.ends_with("pnpm-workspace.yaml") || path.ends_with(".yarnrc.yml") {
                    catalogs(path, text, manager)
                } else if path.ends_with(".nvmrc") || path.ends_with(".node-version") {
                    Ok(node_version(path, text, manager))
                } else {
                    // `.npmrc` is read for the registries of the manifests
                    // beside and below it; lockfiles resolve, never extract.
                    Ok(Vec::new())
                };
                file_result(out, path, result);
                Ok(())
            })),
            finish: Some(Box::new(move |out| {
                out.locked
                    .extend(locked::aube(files, &mut out.dependencies, manager, npm)?);
                locked::yarn(files, &mut out.dependencies, manager)?;
                locked::shared(&mut out.dependencies, manager);
                if npm {
                    out.locked
                        .extend(locked::npm(files, &finish_locks, &out.dependencies, npmrcs));
                }
                assign_registries(&mut out.dependencies, &mut out.locked, npmrcs);
                let manifests: BTreeSet<_> = out
                    .dependencies
                    .iter()
                    .filter(|dep| {
                        crate::roles::leaf(&dep.file) == roles::PACKAGE_JSON && installed(dep.kind)
                    })
                    .map(|dep| dep.file.as_str())
                    .collect();
                let locks: Vec<_> = manifests
                    .into_iter()
                    .filter_map(|path| lockfile(files, &workspaces, path))
                    .collect();
                out.lockable.extend(locks);
                Ok(())
            })),
        })
    }
}
