//! Which direct dependencies pull a lockfile package in, read from the
//! dependency graph the lockfile itself records. Read on demand, once per
//! lockfile, for the packages a report or a pull request names.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// A lockfile's dependency graph, walked from a package up to the direct
/// dependencies of the projects the lock holds.
#[derive(Default)]
pub struct Via {
    /// Each node to the nodes that depend on it.
    dependents: BTreeMap<String, Vec<String>>,
    /// Each node a project depends on directly, to the names it is declared
    /// under.
    direct: BTreeMap<String, BTreeSet<String>>,
    /// `(package, version)` to the nodes that install it.
    entries: BTreeMap<(String, String), Vec<String>>,
}

impl Via {
    /// The graph of the Node lockfile at `path`, or `None` for a lockfile
    /// whose graph the Count does not read or that does not parse. A
    /// `Cargo.lock` is read with [`Via::cargo`], which needs its workspace.
    pub fn read(path: &str, text: &str) -> Option<Self> {
        match crate::roles::leaf(path) {
            "package-lock.json" => npm(text),
            "aube-lock.yaml" => aube(text),
            _ => None,
        }
    }
    /// The graph of a `Cargo.lock`, walked up to `members`: the packages of
    /// the workspace the lock belongs to.
    pub fn cargo(text: &str, members: &BTreeSet<&str>) -> Option<Self> {
        cargo(text, members)
    }
    /// The direct dependencies whose graph reaches `package` at `version`,
    /// sorted, without the package itself.
    pub fn of(&self, package: &str, version: &str) -> Vec<String> {
        let mut queue: VecDeque<&str> = self
            .entries
            .get(&(package.to_owned(), version.to_owned()))
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut seen = BTreeSet::new();
        let mut out = BTreeSet::new();
        while let Some(node) = queue.pop_front() {
            // Lock graphs have cycles.
            if !seen.insert(node) {
                continue;
            }
            if let Some(names) = self.direct.get(node) {
                out.extend(names.iter().map(String::as_str));
            }
            if let Some(dependents) = self.dependents.get(node) {
                queue.extend(dependents.iter().map(String::as_str));
            }
        }
        out.remove(package);
        out.into_iter().map(str::to_owned).collect()
    }
    /// [`Via::of`] for every package the lock installs at once, keyed by
    /// `(package, version)`: one walk down from each direct dependency
    /// rather than one walk up per package.
    pub fn all(&self) -> BTreeMap<(String, String), Vec<String>> {
        let mut dependencies = BTreeMap::<&str, Vec<&str>>::new();
        for (node, dependents) in &self.dependents {
            for dependent in dependents {
                dependencies
                    .entry(dependent.as_str())
                    .or_default()
                    .push(node.as_str());
            }
        }
        let mut reached = BTreeMap::<&str, BTreeSet<&str>>::new();
        for (start, names) in &self.direct {
            let mut seen = BTreeSet::new();
            let mut queue = VecDeque::from([start.as_str()]);
            while let Some(node) = queue.pop_front() {
                if !seen.insert(node) {
                    continue;
                }
                reached
                    .entry(node)
                    .or_default()
                    .extend(names.iter().map(String::as_str));
                if let Some(next) = dependencies.get(node) {
                    queue.extend(next.iter().copied());
                }
            }
        }
        self.entries
            .iter()
            .map(|((package, version), nodes)| {
                let mut names: BTreeSet<&str> = nodes
                    .iter()
                    .filter_map(|node| reached.get(node.as_str()))
                    .flatten()
                    .copied()
                    .collect();
                names.remove(package.as_str());
                (
                    (package.clone(), version.clone()),
                    names.into_iter().map(str::to_owned).collect(),
                )
            })
            .collect()
    }
    fn entry(&mut self, package: &str, version: &str, node: &str) {
        self.entries
            .entry((package.to_owned(), version.to_owned()))
            .or_default()
            .push(node.to_owned());
    }
    fn edge(&mut self, from: &str, to: String) {
        self.dependents.entry(to).or_default().push(from.to_owned());
    }
    fn root(&mut self, name: &str, to: String) {
        self.direct.entry(to).or_default().insert(name.to_owned());
    }
}

/// The fields of a lock entry that name what it depends on.
const NPM_EDGES: [&str; 4] = [
    "dependencies",
    "optionalDependencies",
    "peerDependencies",
    "devDependencies",
];

/// `package-lock.json` v2 and v3: `packages` keyed by install path. A
/// project is a key outside `node_modules` (the root `""` or a workspace
/// directory); a name resolves as Node resolves it, from the nearest
/// `node_modules` up through every directory above.
fn npm(text: &str) -> Option<Via> {
    let lock: serde_json::Value = serde_json::from_str(text).ok()?;
    let packages = lock.get("packages")?.as_object()?;
    let mut via = Via::default();
    for (key, entry) in packages {
        let link = entry.get("link").and_then(serde_json::Value::as_bool) == Some(true);
        if let Some((_, name)) = key.rsplit_once("node_modules/")
            && !link
            && let Some(version) = entry.get("version").and_then(serde_json::Value::as_str)
        {
            via.entry(name, version, key);
        }
        let project = !key.contains("node_modules/");
        for field in NPM_EDGES {
            let Some(names) = entry.get(field).and_then(serde_json::Value::as_object) else {
                continue;
            };
            for name in names.keys() {
                let Some(target) = npm_resolve(packages, key, name) else {
                    continue;
                };
                if project {
                    via.root(name, target);
                } else {
                    via.edge(key, target);
                }
            }
        }
    }
    Some(via)
}

/// Where Node finds `name` from the package installed at `from`: the
/// `node_modules/<name>` in the nearest of `from` and each directory above
/// it, skipping directories that are themselves `node_modules`, through a
/// workspace link to the directory it points at.
fn npm_resolve(
    packages: &serde_json::Map<String, serde_json::Value>,
    from: &str,
    name: &str,
) -> Option<String> {
    let mut dir = from;
    loop {
        if dir.rsplit('/').next() != Some("node_modules") {
            let candidate = if dir.is_empty() {
                format!("node_modules/{name}")
            } else {
                format!("{dir}/node_modules/{name}")
            };
            if let Some(entry) = packages.get(&candidate) {
                let link = entry.get("link").and_then(serde_json::Value::as_bool) == Some(true);
                return match entry.get("resolved").and_then(serde_json::Value::as_str) {
                    Some(resolved) if link => Some(resolved.to_owned()),
                    _ => Some(candidate),
                };
            }
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

/// `aube-lock.yaml` in pnpm's v9 format: `importers` for each project and
/// `snapshots` keyed `name@version(peers)` for what they resolve to.
fn aube(text: &str) -> Option<Via> {
    let lock: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).ok()?;
    let mut via = Via::default();
    let fields = ["dependencies", "devDependencies", "optionalDependencies"];
    if let Some(importers) = lock.get("importers").and_then(|v| v.as_mapping()) {
        for entry in importers.values() {
            for field in fields {
                let Some(deps) = entry.get(field).and_then(|v| v.as_mapping()) else {
                    continue;
                };
                for (name, locked) in deps {
                    let version = locked
                        .get("version")
                        .or(Some(locked))
                        .and_then(|v| v.as_str());
                    if let (Some(name), Some(version)) = (name.as_str(), version)
                        && let Some(node) = snapshot_key(name, version)
                    {
                        via.root(name, node);
                    }
                }
            }
        }
    }
    if let Some(snapshots) = lock.get("snapshots").and_then(|v| v.as_mapping()) {
        for (key, entry) in snapshots {
            let Some(key) = key.as_str() else { continue };
            if let Some((name, version)) = split_key(key) {
                via.entry(name, version, key);
            }
            for field in fields {
                let Some(deps) = entry.get(field).and_then(|v| v.as_mapping()) else {
                    continue;
                };
                for (name, version) in deps {
                    if let (Some(name), Some(version)) = (name.as_str(), version.as_str())
                        && let Some(node) = snapshot_key(name, version)
                    {
                        via.edge(key, node);
                    }
                }
            }
        }
    }
    Some(via)
}

/// The `snapshots` key a dependency on `name` at the locked `version`
/// points at: `name@version(peers)`, or an alias's own `real@version`. A
/// `link:` or `file:` entry is no snapshot.
fn snapshot_key(name: &str, version: &str) -> Option<String> {
    if version.starts_with(|c: char| c.is_ascii_digit()) {
        Some(format!("{name}@{version}"))
    } else if split_key(version).is_some() && !version.contains(':') {
        Some(version.to_owned())
    } else {
        None
    }
}

/// A `name@version(peers)` key as its name and plain version.
pub(crate) fn split_key(key: &str) -> Option<(&str, &str)> {
    let (n, _) = key.char_indices().skip(1).find(|(_, c)| *c == '@')?;
    let version = &key[n + 1..];
    let version = version.split('(').next().unwrap_or(version);
    version
        .starts_with(|c: char| c.is_ascii_digit())
        .then_some((&key[..n], version))
}

/// `Cargo.lock`: the dependencies of a workspace member, a package without
/// a `source` named in `members`, are the direct ones. A path dependency
/// outside the workspace has no `source` either, but it is one of the
/// packages a member pulls in. A dependency is written `name`,
/// `name version` or `name version (source)`, as narrow as the lock needs
/// to tell same-named packages apart.
fn cargo(text: &str, members: &BTreeSet<&str>) -> Option<Via> {
    let lock = toml_edit::Document::parse(text).ok()?;
    let packages = lock.get("package")?.as_array_of_tables()?;
    let node = |name: &str, version: &str, source: Option<&str>| {
        format!("{name} {version} {}", source.unwrap_or(""))
    };
    let all: Vec<(&str, &str, Option<&str>)> = packages
        .iter()
        .filter_map(|p| {
            Some((
                p.get("name")?.as_str()?,
                p.get("version")?.as_str()?,
                p.get("source").and_then(toml_edit::Item::as_str),
            ))
        })
        .collect();
    let mut via = Via::default();
    for package in packages {
        let (Some(name), Some(version)) = (
            package.get("name").and_then(toml_edit::Item::as_str),
            package.get("version").and_then(toml_edit::Item::as_str),
        ) else {
            continue;
        };
        let source = package.get("source").and_then(toml_edit::Item::as_str);
        let from = node(name, version, source);
        if source.is_some_and(crate::cargo::crates_io) {
            via.entry(name, version, &from);
        }
        let Some(deps) = package
            .get("dependencies")
            .and_then(toml_edit::Item::as_array)
        else {
            continue;
        };
        for spec in deps.iter().filter_map(|d| d.as_str()) {
            let mut parts = spec.splitn(3, ' ');
            let dep = parts.next().unwrap_or("");
            let want_version = parts.next();
            let want_source = parts
                .next()
                .map(|s| s.trim_start_matches('(').trim_end_matches(')'));
            let mut matches = all.iter().filter(|(n, v, s)| {
                *n == dep
                    && want_version.is_none_or(|w| w == *v)
                    && want_source.is_none_or(|w| Some(w) == *s)
            });
            let (Some((n, v, s)), None) = (matches.next(), matches.next()) else {
                continue;
            };
            let target = node(n, v, *s);
            if source.is_none() && members.contains(name) {
                via.root(dep, target);
            } else {
                via.edge(&from, target);
            }
        }
    }
    Some(via)
}

#[cfg(test)]
mod tests {
    use super::Via;

    #[test]
    fn a_package_lock_names_every_direct_dependency_that_reaches_a_package() {
        let lock = serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": {"dependencies": {"mkdirp": "0.5.1", "rc": "1.2.8", "chalk": "4"},
                     "devDependencies": {"tool": "1"}},
                "node_modules/mkdirp": {"version": "0.5.1", "dependencies": {"minimist": "0.0.8"}},
                "node_modules/minimist": {"version": "0.0.8"},
                "node_modules/rc": {"version": "1.2.8", "dependencies": {"minimist": "^1.2.0", "deep": "1"}},
                "node_modules/rc/node_modules/minimist": {"version": "1.2.5"},
                "node_modules/deep": {"version": "1.0.0", "dependencies": {"minimist": "0.0.8"}},
                "node_modules/tool": {"version": "1.0.0", "dependencies": {"deep": "1"}},
                "node_modules/chalk": {"version": "4.1.0"},
                "packages/ws": {"dependencies": {"cyc": "1"}},
                "node_modules/ws": {"resolved": "packages/ws", "link": true},
                "node_modules/cyc": {"version": "1.0.0", "dependencies": {"cyc2": "1"}},
                "node_modules/cyc2": {"version": "1.0.0", "dependencies": {"cyc": "1"}}
            }
        })
        .to_string();
        let via = Via::read("web/package-lock.json", &lock).unwrap();
        // The nested copy is rc's own. The hoisted one serves mkdirp and
        // `deep`, which rc and the dev tool pull in.
        assert_eq!(via.of("minimist", "1.2.5"), ["rc"]);
        assert_eq!(via.of("minimist", "0.0.8"), ["mkdirp", "rc", "tool"]);
        assert_eq!(via.of("deep", "1.0.0"), ["rc", "tool"]);
        // A workspace's own dependencies count, and a cycle ends.
        assert_eq!(via.of("cyc2", "1.0.0"), ["cyc"]);
        assert!(via.of("absent", "1.0.0").is_empty());
        for ((package, version), names) in via.all() {
            assert_eq!(names, via.of(&package, &version), "{package}@{version}");
        }
    }

    #[test]
    fn a_nested_workspace_resolves_through_every_ancestor_node_modules() {
        // `packages/app/sub` sits inside the `packages/app` workspace, so
        // Node finds its `lib` in `packages/app/node_modules` before the
        // root's.
        let lock = serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": {"dependencies": {"lib": "1"}, "workspaces": ["packages/app", "packages/app/sub"]},
                "node_modules/lib": {"version": "1.0.0"},
                "packages/app": {"dependencies": {"other": "1"}},
                "node_modules/other": {"version": "1.0.0"},
                "packages/app/sub": {"dependencies": {"lib": "2"}},
                "packages/app/node_modules/lib": {"version": "2.0.0", "dependencies": {"leaf": "1"}},
                "node_modules/leaf": {"version": "1.0.0"}
            }
        })
        .to_string();
        let via = Via::read("package-lock.json", &lock).unwrap();
        assert_eq!(via.of("leaf", "1.0.0"), ["lib"]);
        for ((package, version), names) in via.all() {
            assert_eq!(names, via.of(&package, &version), "{package}@{version}");
        }
    }

    #[test]
    fn an_aube_lock_walks_snapshots_up_to_its_importers() {
        let lock = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      astro:\n        specifier: ^7.0.0\n        version: 7.4.2(react@18.3.1)\n      react:\n        specifier: ^18\n        version: 18.3.1\n  packages/web:\n    devDependencies:\n      alias:\n        specifier: npm:string-width@4.2.3\n        version: string-width@4.2.3\npackages:\n  ansi-regex@5.0.1:\n    resolution: {integrity: sha512-x}\nsnapshots:\n  astro@7.4.2(react@18.3.1):\n    dependencies:\n      vite: 6.0.0\n  vite@6.0.0:\n    dependencies:\n      ansi-regex: 5.0.1\n  string-width@4.2.3:\n    dependencies:\n      ansi-regex: 5.0.1\n  ansi-regex@5.0.1: {}\n  react@18.3.1: {}\n";
        let via = Via::read("aube-lock.yaml", lock).unwrap();
        assert_eq!(via.of("ansi-regex", "5.0.1"), ["alias", "astro"]);
        assert_eq!(via.of("vite", "6.0.0"), ["astro"]);
    }

    #[test]
    fn a_cargo_lock_walks_up_to_the_workspace_members() {
        let crates = "registry+https://github.com/rust-lang/crates.io-index";
        let lock = format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"hyper\", \"time 0.3.20\", \"vendored\"]\n\n[[package]]\nname = \"cli\"\nversion = \"0.1.0\"\ndependencies = [\"app\", \"time 0.1.45 ({crates})\"]\n\n[[package]]\nname = \"vendored\"\nversion = \"0.1.0\"\ndependencies = [\"itoa\"]\n\n[[package]]\nname = \"hyper\"\nversion = \"1.0.0\"\nsource = \"{crates}\"\ndependencies = [\"time 0.3.20\"]\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.0\"\nsource = \"{crates}\"\n\n[[package]]\nname = \"time\"\nversion = \"0.3.20\"\nsource = \"{crates}\"\n\n[[package]]\nname = \"time\"\nversion = \"0.1.45\"\nsource = \"{crates}\"\n"
        );
        let via = Via::cargo(&lock, &["app", "cli"].into()).unwrap();
        // 0.3.20 reaches `app` directly and through `hyper`; the package
        // itself is left out. 0.1.45 is `cli`'s own direct dependency.
        assert_eq!(via.of("time", "0.3.20"), ["hyper"]);
        assert_eq!(via.of("time", "0.1.45"), Vec::<String>::new());
        // A path dependency outside the workspace has no source either,
        // but it is what pulls its own dependencies in, not a member.
        assert_eq!(via.of("itoa", "1.0.0"), ["vendored"]);
    }

    #[test]
    fn locks_without_a_graph_read_none() {
        assert!(Via::read("yarn.lock", "").is_none());
        assert!(Via::read("Cargo.lock", "version = 4\n").is_none());
        assert!(Via::read("package-lock.json", "{not json").is_none());
    }
}
