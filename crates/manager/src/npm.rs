use crate::origins::{Named, Origin, Origins};
use crate::*;
use jsonc_parser::{
    ast::{Object, Value},
    common::Ranged,
};

pub(crate) fn ast(text: &str, jsonc: bool) -> Result<Value<'_>, String> {
    crate::jsonc_ast(text, jsonc)
}
pub(super) fn locks(files: &Files) -> Result<BTreeMap<&str, Value<'_>>, String> {
    files
        .iter()
        .filter(|(path, _)| path.ends_with("package-lock.json") || path.ends_with("bun.lock"))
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

pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    manager: Manager,
    files: &BTreeMap<&str, Resolution>,
) -> Result<Vec<Dependency>, String> {
    let root = ast(text, false)?;
    let object = root.as_object().ok_or("package.json must be an object")?;
    let mut deps = Vec::new();
    for (field, kind) in [
        ("dependencies", DependencyKind::Production),
        ("devDependencies", DependencyKind::Development),
        ("peerDependencies", DependencyKind::Peer),
        ("optionalDependencies", DependencyKind::Optional),
    ] {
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
            included_by: None,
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
            included_by: None,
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
                included_by: None,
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
        if let Some(lock) = files.get(format!("{prefix}package-lock.json").as_str()) {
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
                included_by: None,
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
        included_by: None,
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

/// The node ecosystem: npm and bun share its files; bun extracts only when
/// npm is disabled.
pub(crate) struct Descriptor {
    pub(crate) manager: Manager,
}

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            range: match dep.kind {
                DependencyKind::Peer => Range::Peer,
                DependencyKind::Toolchain
                    if patchula_versioning::Ecosystem::of(dep.scheme, dep.source)
                        .supports_ranges() =>
                {
                    Range::Support
                }
                _ => Range::Installed,
            },
            runtime_toolchain: dep.kind == DependencyKind::Toolchain,
            lock: Lock {
                lock_resolved: true,
                ..Proposing::BASE.lock
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        let leaf = crate::roles::leaf(path);
        matches!(
            leaf,
            "package.json"
                | "package-lock.json"
                | "aube-lock.yaml"
                | "bun.lock"
                | "pnpm-workspace.yaml"
                | ".yarnrc.yml"
                | ".nvmrc"
                | ".node-version"
                | ".npmrc"
        )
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
        Ok(Prepared {
            extract: Some(Box::new(move |path, text, out| {
                let result = if path.ends_with("package.json") {
                    extract(path, text, manager, &extract_locks)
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
                if npm {
                    out.locked
                        .extend(locked::npm(files, &finish_locks, &out.dependencies, npmrcs));
                }
                assign_registries(&mut out.dependencies, &mut out.locked, npmrcs);
                Ok(())
            })),
        })
    }
}
