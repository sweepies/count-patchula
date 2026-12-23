use crate::origins::Named;
use crate::*;
use patchula_versioning::Ecosystem;
use toml_edit::{Document, Item};

/// Cargo manifests and configurations, each parsed once per extraction:
/// a manifest the Count cannot parse is kept as its error, so the lookups
/// it shapes fail for that reason.
#[derive(Default)]
pub(crate) struct Parsed<'a> {
    /// Every `Cargo.toml` and `Cargo.lock` in the manifests, by path.
    pub manifests: BTreeMap<&'a str, Result<Document<&'a str>, String>>,
    /// Every Cargo configuration in the files, by path.
    pub configs: BTreeMap<&'a str, Result<toml_edit::DocumentMut, ()>>,
}

impl<'a> Parsed<'a> {
    /// The manifest or lockfile at `path`, when it parsed.
    pub(crate) fn document(&self, path: &str) -> Option<&Document<&'a str>> {
        self.manifests.get(path)?.as_ref().ok()
    }
    /// Every manifest and lockfile that parsed, by path.
    pub(crate) fn documents(&self) -> impl Iterator<Item = (&'a str, &Document<&'a str>)> {
        self.manifests
            .iter()
            .filter_map(|(path, doc)| Some((*path, doc.as_ref().ok()?)))
    }
}

/// Parse the selected manifests and every configuration file once.
pub(crate) fn parsed<'a>(files: &'a Files, keep: impl Fn(&str) -> bool) -> Parsed<'a> {
    Parsed {
        manifests: files
            .iter()
            .filter(|(p, _)| keep(p) && matches!(roles::leaf(p), "Cargo.toml" | "Cargo.lock"))
            // One the Count could not read fails its crates' lookups
            // instead; see `replaced`.
            .filter_map(|(p, t)| Some((p, t.read().ok()?)))
            .map(|(p, t)| {
                (
                    p.as_str(),
                    Document::parse(t).map_err(|e| format!("{p}: {e}")),
                )
            })
            .collect(),
        configs: files
            .iter()
            .filter(|(p, _)| config_file(p))
            .map(|(p, t)| {
                (
                    p.as_str(),
                    t.read()
                        .ok()
                        .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
                        .ok_or(()),
                )
            })
            .collect(),
    }
}
pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    files: &Parsed<'_>,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Dependency>, String> {
    if roles::leaf(path) != "Cargo.toml" {
        return Ok(Vec::new());
    }
    let Some(doc) = files.document(path) else {
        return Ok(Vec::new());
    };
    let base = path.strip_suffix("Cargo.toml").expect("manifest suffix");
    // The nearest ancestor workspace supplies inherited declarations. Their
    // version belongs to the workspace root's entry, scanned once there; a
    // member's reference moves only with it.
    let workspace = files
        .documents()
        .filter(|(p, _)| {
            roles::leaf(p) == "Cargo.toml"
                && base.starts_with(p.strip_suffix("Cargo.toml").unwrap_or(p))
        })
        .filter_map(|(p, root)| {
            root.get("workspace")
                .and_then(|v| v.get("dependencies"))
                .and_then(Item::as_table_like)
                .map(|deps| Workspace {
                    file: p,
                    dependencies: deps.iter().collect(),
                })
        })
        .max_by_key(|workspace| workspace.file.len());
    let mut out = Vec::new();
    let mut alternates = Vec::new();
    walk(
        path,
        text,
        doc.as_table(),
        "",
        workspace.as_ref(),
        &mut out,
        &mut alternates,
        skipped,
    );
    for (at, alternate) in alternates {
        out[at].registry = alternate_registry(files, path, &alternate).registry();
    }
    // A lockfile resolves direct manifest declarations only; never emit its
    // transitive packages as independent dependencies.
    let lock = files
        .documents()
        .filter(|(p, _)| {
            p.ends_with("Cargo.lock") && base.starts_with(p.strip_suffix("Cargo.lock").unwrap())
        })
        .max_by_key(|(p, _)| p.len());
    if let Some((_, lock)) = lock
        && let Some(packages) = lock.get("package").and_then(Item::as_array_of_tables)
    {
        // The lock records what a package depends on. Only the dependency
        // edges of the packages that declare this manifest's dependencies say
        // which locked version is the declaration's: the same crate may also be
        // locked for a transitive dependent, or a path dependency outside the
        // workspace, at another version a wide requirement would match too.
        let declaring = declaring_packages(files, doc, base);
        let releases = Releases::new(packages);
        let members: Vec<_> = packages
            .iter()
            .filter(|p| p.get("source").is_none())
            .filter(|p| named(p).is_some_and(|name| declaring.contains(name)))
            .collect();
        for dep in &mut out {
            let mut candidates: Vec<_> = members
                .iter()
                .filter_map(|member| member.get("dependencies")?.as_array())
                .flatten()
                .filter_map(|edge| registry_edge(&releases, edge.as_str()?, dep))
                .filter_map(|v| Some((Ecosystem::Cargo.parse(v).ok()?, v)))
                .filter(|(v, _)| Ecosystem::Cargo.matches(&dep.current, v).unwrap_or(false))
                .collect();
            candidates.sort_by(|a, b| Ecosystem::Cargo.order(&a.0, &b.0));
            dep.resolved = candidates.last().map(|(_, v)| (*v).into());
        }
    }
    Ok(out)
}
/// The names of the lock packages whose dependency edges belong to this
/// manifest's declarations: its own package, and for a workspace root also
/// every member. A path dependency that is not a member is not one of them.
pub(crate) fn declaring_packages<'a>(
    files: &'a Parsed<'_>,
    doc: &'a Document<&str>,
    base: &str,
) -> BTreeSet<&'a str> {
    let package = |doc: &'a Document<&str>| {
        doc.get("package")
            .and_then(|p| p.get("name"))
            .and_then(Item::as_str)
    };
    let mut names: BTreeSet<&str> = package(doc).into_iter().collect();
    let Some(workspace) = doc.get("workspace") else {
        return names;
    };
    let patterns = |key: &str| -> Vec<&str> {
        workspace
            .get(key)
            .and_then(Item::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect()
    };
    // Cargo's `**` also matches the directory it follows, so `crates/**` covers
    // `crates` itself; globset's needs one more component, so that directory is
    // matched on its own too.
    let compile = |key: &str| -> Vec<globset::GlobMatcher> {
        patterns(key)
            .into_iter()
            .flat_map(|pattern| {
                let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
                [Some(pattern), pattern.strip_suffix("/**")]
            })
            .flatten()
            .filter_map(path_glob)
            .collect()
    };
    let (members, excluded) = (compile("members"), compile("exclude"));
    for (path, member) in files.documents() {
        let Some(directory) = path
            .strip_prefix(base)
            .and_then(|rest| rest.strip_suffix("/Cargo.toml"))
        else {
            continue;
        };
        if members.iter().any(|pattern| pattern.is_match(directory))
            && !excluded.iter().any(|pattern| pattern.is_match(directory))
            && let Some(name) = package(member)
        {
            names.insert(name);
        }
    }
    names
}
/// The locked version a dependency edge names, when it is a release of
/// `dep`'s package from `dep`'s registry: crates.io, or the sparse index it
/// records. An edge is `name`, `name version` or `name version (source)`;
/// the source is kept, because a git dependency can be the same crate at the
/// same version.
fn registry_edge<'a>(releases: &Releases<'a>, edge: &str, dep: &Dependency) -> Option<&'a str> {
    let package = dep.package.as_str();
    let mut words = edge.split_whitespace();
    if words.next()? != package {
        return None;
    }
    let version = words.next();
    let source = words.next().map(|s| s.trim_matches(['(', ')']));
    let from = |locked: &str| match &dep.registry {
        None => crates_io(locked),
        Some(registry) => {
            registry.recorded().starts_with("sparse+")
                && locked.trim_end_matches('/') == registry.recorded().trim_end_matches('/')
        }
    };
    releases
        .0
        .get(package)?
        .iter()
        .filter(|p| p.get("source").and_then(Item::as_str).is_some_and(from))
        .filter(|p| version.is_none_or(|v| p.get("version").and_then(Item::as_str) == Some(v)))
        .filter(|p| source.is_none_or(|s| p.get("source").and_then(Item::as_str) == Some(s)))
        .find_map(|p| p.get("version")?.as_str())
}
/// A lock's registry packages by name, in lock order, so an edge finds its
/// package without scanning the whole lock.
struct Releases<'a>(std::collections::HashMap<&'a str, Vec<&'a toml_edit::Table>>);

impl<'a> Releases<'a> {
    fn new(packages: &'a toml_edit::ArrayOfTables) -> Self {
        let mut by_name = std::collections::HashMap::<_, Vec<_>>::new();
        for package in packages.iter().filter(|p| {
            p.get("source")
                .and_then(Item::as_str)
                .is_some_and(|source| {
                    source.starts_with("registry+") || source.starts_with("sparse+")
                })
        }) {
            if let Some(name) = named(package) {
                by_name.entry(name).or_default().push(package);
            }
        }
        Self(by_name)
    }
}
fn named(p: &toml_edit::Table) -> Option<&str> {
    p.get("name").and_then(Item::as_str)
}
/// Another registry a manifest takes a dependency from.
enum Alternate {
    /// `registry = "<name>"`, defined in a Cargo configuration.
    Name(String),
    /// `registry-index = "<url>"`.
    Index(String),
}
/// The workspace root a manifest inherits declarations from: its path and
/// its `[workspace.dependencies]`.
struct Workspace<'a> {
    file: &'a str,
    dependencies: BTreeMap<&'a str, &'a Item>,
}
/// The pointer of a workspace root's entry for `name`, as `walk` locates it.
fn workspace_pointer(name: &str) -> String {
    format!("/workspace/dependencies/{name}")
}

#[allow(clippy::too_many_arguments)]
fn walk(
    path: &str,
    text: &Lines<'_>,
    table: &dyn toml_edit::TableLike,
    pointer: &str,
    workspace: Option<&Workspace<'_>>,
    out: &mut Vec<Dependency>,
    alternates: &mut Vec<(usize, Alternate)>,
    skipped: &mut Vec<Skipped>,
) {
    for (key, item) in table.iter() {
        let next = format!("{pointer}/{key}");
        if matches!(
            key,
            "dependencies" | "dev-dependencies" | "build-dependencies"
        ) {
            let Some(deps) = item.as_table_like() else {
                continue;
            };
            for (name, value) in deps.iter() {
                let inherited = value.get("workspace").and_then(Item::as_bool) == Some(true);
                let declared = value;
                // A reference names its root entry; without one (no
                // workspace above, or no entry of that name) Cargo refuses
                // the manifest, and nothing is extracted.
                let root = if inherited {
                    let Some((workspace, root)) =
                        workspace.and_then(|w| w.dependencies.get(name).map(|root| (w, *root)))
                    else {
                        continue;
                    };
                    Some((workspace.file, root))
                } else {
                    None
                };
                let location = root.and_then(|_| value.get("workspace").and_then(Item::span));
                let value = root.map_or(value, |(_, root)| root);
                let skip = |reason: String| Skipped {
                    manager: Manager::Cargo,
                    file: path.into(),
                    line: declared
                        .span()
                        .map(|span| Location::new(text, span.start, span.end, String::new()).line),
                    value: name.into(),
                    reason,
                };
                // A path or git dependency is not on crates.io. One that also
                // names a version is worth a skip: the version is for publishing.
                let local = ["path", "git"].into_iter().find(|k| value.get(k).is_some());
                if let Some(kind) = local {
                    if value.get("version").is_some() {
                        skipped.push(skip(format!(
                            "a {kind} dependency, not looked up on crates.io"
                        )));
                    }
                    continue;
                }
                // `crates-io` is Cargo's reserved name for crates.io itself.
                // Any other registry is followed (`alternate_registry`); a
                // value that is no string fails the lookup as one the Count
                // cannot read.
                let alternate = match (value.get("registry"), value.get("registry-index")) {
                    (Some(registry), _) if registry.as_str() == Some("crates-io") => None,
                    (Some(registry), _) => Some(Alternate::Name(
                        registry.as_str().unwrap_or_default().to_owned(),
                    )),
                    (None, Some(index)) => Some(Alternate::Index(
                        index.as_str().unwrap_or_default().to_owned(),
                    )),
                    (None, None) => None,
                };
                let version = if value.is_str() {
                    Some(value)
                } else {
                    value.get("version")
                };
                let Some(version) = version else {
                    continue;
                };
                let Some(current) = version.as_str() else {
                    continue;
                };
                let Some(span) = location.or_else(|| version.span()) else {
                    continue;
                };
                let package = value.get("package").and_then(Item::as_str).unwrap_or(name);
                if let Some(alternate) = alternate {
                    alternates.push((out.len(), alternate));
                }
                out.push(Dependency {
                    cooldown: None,
                    manager: Manager::Cargo,
                    file: path.into(),
                    location: Location::new(text, span.start, span.end, format!("{next}/{name}")),
                    form: match root {
                        Some((file, _)) => EditForm::Inherited {
                            file: file.into(),
                            pointer: workspace_pointer(name),
                        },
                        None => EditForm::Scalar(Syntax::Toml),
                    },
                    name: name.into(),
                    package: package.into(),
                    kind: match key {
                        "dev-dependencies" => DependencyKind::Development,
                        "build-dependencies" => DependencyKind::Build,
                        _ => DependencyKind::Production,
                    },
                    current: current.into(),
                    resolved: None,
                    digest: None,
                    source: Source::Crates,
                    scheme: Scheme::Semver,
                    extract: None,
                    lockfiles: Vec::new(),
                    subpath: None,
                    registry: None,
                });
            }
        } else if let Some(table) = item.as_table_like() {
            walk(
                path, text, table, &next, workspace, out, alternates, skipped,
            );
        }
    }
}

/// Whether `path` is a Cargo configuration file in the repository.
pub(crate) fn config_file(path: &str) -> bool {
    [".cargo/config.toml", ".cargo/config"].iter().any(|name| {
        path.strip_suffix(name)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
    })
}

/// Whether `value` — a `Cargo.lock` `source` or a registry `index` — names
/// crates.io: its git index, its sparse index, or a URL on the index or
/// site host. The one answer `locked`, the mise cargo backend and `CRATES`
/// share; a lookalike host or a `registry+`/`sparse+` prefix on anything
/// else does not count.
pub fn crates_io(value: &str) -> bool {
    let value = value
        .strip_prefix("registry+")
        .or_else(|| value.strip_prefix("sparse+"))
        .unwrap_or(value);
    value.trim_end_matches('/') == "https://github.com/rust-lang/crates.io-index"
        || CRATES.on_host(value)
}

/// Where a manifest's dependency from another registry is looked up: that
/// registry's sparse index (`sparse+https://…/`), which a
/// `[registries.<name>]` table in the Cargo configurations in the file's
/// folder or above names, or `registry-index` gives outright. A registry no
/// configuration in the repository defines (Cargo would read it from the
/// user's own configuration or the environment), one defined differently in
/// two of them, one a `[source]` table replaces, a Git index, which the
/// Count does not read, and anything but `https` fail the lookup. crates.io
/// named by its index is crates.io.
fn alternate_registry(parsed: &Parsed, path: &str, alternate: &Alternate) -> Named {
    let index = match alternate {
        Alternate::Index(index) => index.clone(),
        Alternate::Name(name) => {
            let shown = crate::origins::shown(name).map_or_else(
                || "a registry".to_owned(),
                |name| format!("the registry `{name}`"),
            );
            // Cargo reads the configurations in the folder it runs in and
            // above: the manifest's for a build there, the workspace root's
            // for the lockfile, where the Count runs it too. A sibling
            // member's configuration never defines the registry for this
            // file.
            let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
            let mut found: Vec<(&str, &str)> = Vec::new();
            for (config, document) in configs(parsed, path)
                .into_iter()
                .filter(|(config, _)| dir.starts_with(config_folder(config)))
            {
                let Ok(document) = document else {
                    return Named::Unusable(Unread::Failed.reason(config));
                };
                if document
                    .get("source")
                    .and_then(|sources| sources.get(name))
                    .is_some()
                {
                    return Named::Unusable(format!("{shown}, which {config} replaces"));
                }
                let Some(entry) = document
                    .get("registries")
                    .and_then(|registries| registries.get(name))
                else {
                    continue;
                };
                match entry.get("index").and_then(Item::as_str) {
                    Some(index) => found.push((config, index)),
                    None => {
                        return Named::Unusable(format!(
                            "{shown}, which {config} defines without an index the Count reads"
                        ));
                    }
                }
            }
            match found.as_slice() {
                [] => {
                    return Named::Unusable(format!(
                        "{shown}, which no Cargo configuration in the repository defines"
                    ));
                }
                [(_, index), rest @ ..] if rest.iter().all(|(_, other)| other == index) => {
                    (*index).to_owned()
                }
                _ => {
                    let configs: Vec<&str> = found.iter().map(|(config, _)| *config).collect();
                    return Named::Unusable(format!(
                        "{shown}, which {} define differently",
                        configs.join(" and ")
                    ));
                }
            }
        }
    };
    if crates_io(&index) {
        return Named::Public;
    }
    match index.strip_prefix("sparse+").and_then(crate::registry_url) {
        Some(url) => Named::Url(format!("sparse+{url}/")),
        None if index.starts_with("sparse+") => Named::Unusable(patchula_mise::redacted(&index)),
        None => Named::Unusable(
            "a Git registry index, which the Count does not read: he reads Cargo's sparse protocol (`sparse+https://…`)".into(),
        ),
    }
}

/// The folder of the workspace `dir` belongs to: the nearest folder at or
/// above it whose manifest has a `[workspace]` table; `dir` itself outside
/// one.
fn workspace_root<'a>(parsed: &Parsed<'a>, dir: &'a str) -> &'a str {
    let mut folder = dir;
    loop {
        let declares = parsed
            .manifests
            .get(format!("{folder}Cargo.toml").as_str())
            .is_some_and(|doc| doc.as_ref().is_ok_and(|doc| doc.get("workspace").is_some()));
        if declares {
            return folder;
        }
        if folder.is_empty() {
            return dir;
        }
        let parent = folder.trim_end_matches('/');
        folder = &parent[..parent.rfind('/').map_or(0, |i| i + 1)];
    }
}

/// The folder whose `Cargo.lock` locks the package in `dir`: its workspace's
/// root, or `dir` itself when no workspace takes it in. Cargo reads `exclude`
/// as paths, not globs.
fn lock_root<'a>(parsed: &'a Parsed<'a>, dir: &'a str) -> &'a str {
    let root = workspace_root(parsed, dir);
    let member = dir[root.len()..].trim_end_matches('/');
    let excluded = parsed
        .document(&format!("{root}Cargo.toml"))
        .and_then(|doc| doc.get("workspace")?.get("exclude")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str())
        .any(|path| std::path::Path::new(member).starts_with(path.trim_start_matches("./")));
    if excluded && !member.is_empty() {
        dir
    } else {
        root
    }
}

/// The folder a Cargo configuration at `config` sits in, `""` at the root.
fn config_folder(config: &str) -> &str {
    config
        .strip_suffix(".cargo/config.toml")
        .or_else(|| config.strip_suffix(".cargo/config"))
        .unwrap_or("")
}

/// The Cargo configurations that can apply to the manifest or lockfile at
/// `path`, parsed: those in its folder or above, and, since Cargo reads them
/// from wherever it runs, those anywhere in its workspace.
fn configs<'a>(
    parsed: &'a Parsed<'a>,
    path: &str,
) -> Vec<(&'a str, &'a Result<toml_edit::DocumentMut, ()>)> {
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    let root = workspace_root(parsed, dir);
    parsed
        .configs
        .iter()
        .filter(|(config, _)| {
            let folder = config_folder(config);
            dir.starts_with(folder) || folder.starts_with(root)
        })
        .map(|(config, document)| (*config, document))
        .collect()
}

/// The seconds in one of Cargo's `months`: the average 30.436875 days its
/// `maybe_parse_time_span` uses.
const MONTH_SECONDS: u64 = 2_629_746;

/// The publish age `value` commits, in Cargo 1.100's `maybe_parse_time_span`
/// grammar — `0`, or digits, an optional single space, and one lowercase
/// unit, singular or plural — as whole hours rounded up.
fn publish_age_hours(value: &str) -> Option<u32> {
    if value == "0" {
        return Some(0);
    }
    let right = value.find(|c: char| !c.is_ascii_digit())?;
    let (count, mut unit) = value.split_at(right);
    if let Some(rest) = unit.strip_prefix(' ') {
        unit = rest;
    }
    let count: u64 = count.parse().ok()?;
    let factor: u64 = match unit {
        "second" | "seconds" => 1,
        "minute" | "minutes" => 60,
        "hour" | "hours" => 60 * 60,
        "day" | "days" => 24 * 60 * 60,
        "week" | "weeks" => 7 * 24 * 60 * 60,
        "month" | "months" => MONTH_SECONDS,
        _ => return None,
    };
    let seconds = factor.saturating_mul(count);
    Some(u32::try_from(seconds.div_ceil(3600)).unwrap_or(u32::MAX))
}

/// The publish-age cooldown the manifest or lockfile at `path` commits, from
/// the configurations `configs` selects: `Some(Err)` when one Cargo could
/// read for `path` — a configuration at or above its folder — cannot be read
/// or sets a value outside Cargo's grammar, Cargo itself failing the same
/// way, and `Some(Ok)` of the strictest committed value otherwise. A sibling
/// member's configuration still counts toward the maximum, but Cargo never
/// reads it for `path`, so one that cannot be read is ignored, not fatal.
///
/// The maximum of every `registry.global-min-publish-age`,
/// `registry.min-publish-age` and `registries.*.min-publish-age` wins rather
/// than Cargo's exact merge: over-reading can only hold releases longer, and
/// `registry.min-publish-age` is an unused key today that a later Cargo may
/// honour. A committed `resolver.incompatible-publish-age` never loosens
/// what the Count reads.
pub(crate) fn cooldown(parsed: &Parsed, path: &str) -> Option<Result<Cooldown, String>> {
    let mut strictest: Option<Cooldown> = None;
    let mut unread = None;
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    for (config, document) in configs(parsed, path) {
        let read = dir.starts_with(config_folder(config));
        let Ok(document) = document else {
            if read {
                unread = unread.or(Some(Unread::Failed.reason(config)));
            }
            continue;
        };
        // A configuration that includes others can commit a cooldown the
        // Count does not read.
        if document.get("include").is_some() {
            if read {
                unread = unread.or(Some(Unread::Failed.reason(config)));
            }
            continue;
        }
        let mut values: Vec<(String, &Item)> = Vec::new();
        if let Some(registry) = document.get("registry").and_then(Item::as_table_like) {
            for key in ["global-min-publish-age", "min-publish-age"] {
                if let Some(item) = registry.get(key) {
                    values.push((format!("registry.{key}"), item));
                }
            }
        }
        if let Some(registries) = document.get("registries").and_then(Item::as_table_like) {
            for (name, entry) in registries.iter() {
                if let Some(item) = entry
                    .as_table_like()
                    .and_then(|entry| entry.get("min-publish-age"))
                {
                    values.push((format!("registries.{name}.min-publish-age"), item));
                }
            }
        }
        for (key, item) in values {
            let Some((value, hours)) = item
                .as_str()
                .and_then(|value| publish_age_hours(value).map(|hours| (value, hours)))
            else {
                if read {
                    return Some(Err(format!(
                        "{config}'s `{key}`, which the Count cannot read"
                    )));
                }
                continue;
            };
            if strictest.as_ref().is_none_or(|c| c.hours <= hours) {
                strictest = Some(Cooldown {
                    hours,
                    value: value.to_owned(),
                    file: config.to_owned(),
                });
            }
        }
    }
    if let Some(reason) = unread {
        return Some(Err(reason));
    }
    strictest.map(Ok)
}

/// Why the crates.io lookups of the manifest or lockfile at `path` cannot be
/// taken to be crates.io's: a Cargo configuration in its folder or above
/// that replaces crates.io with another source, or one the Count cannot
/// read. `Cargo.lock` records crates.io for a replaced crate all the same,
/// so it cannot say. A replacement by a vendored `directory` source keeps
/// crates.io's crates, as `cargo vendor` copied them.
///
/// Every definition of a source in any configuration that applies counts,
/// so one a closer configuration overrides can only make lookups fail. An
/// unreadable sibling member's configuration cannot fail `path`'s lookups:
/// Cargo never reads it for them.
pub(crate) fn replaced(files: &Files, parsed: &Parsed, path: &str) -> Option<String> {
    let source = |name: &str| {
        crate::origins::shown(name)
            .map_or_else(|| "a source".into(), |name| format!("the source `{name}`"))
    };
    // A patch from another registry, in any manifest at or above the crate's
    // folder (its workspace's included) or any applying configuration, may
    // stand for any crate, under any of the names Cargo takes for it.
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    let mut manifests = Vec::new();
    let mut folder = dir;
    loop {
        if let Some((name, _)) = files.get_key_value(&format!("{folder}Cargo.toml")) {
            let document = parsed.manifests.get(name.as_str());
            let Some(Ok(document)) = document else {
                return Some(Unread::Failed.reason(name));
            };
            manifests.push((name.as_str(), document.as_table()));
        }
        if folder.is_empty() {
            break;
        }
        let parent = folder.trim_end_matches('/');
        folder = &parent[..parent.rfind('/').map_or(0, |i| i + 1)];
    }
    let mut sources: Vec<(String, toml_edit::Table)> = Vec::new();
    let configs = configs(parsed, path);
    let mut documents = Vec::new();
    for (config, document) in configs {
        let read = dir.starts_with(config_folder(config));
        let Ok(document) = document else {
            if read {
                return Some(Unread::Failed.reason(config));
            }
            continue;
        };
        documents.push((config, document.as_table()));
    }
    for (file, document) in manifests.iter().chain(&documents) {
        let elsewhere = |entries: Option<&dyn toml_edit::TableLike>| {
            entries.is_some_and(|entries| {
                entries.iter().any(|(_, entry)| {
                    entry.get("registry").is_some() || entry.get("registry-index").is_some()
                })
            })
        };
        let patches = document.get("patch").and_then(Item::as_table_like);
        let patched = patches.is_some_and(|patches| {
            patches
                .iter()
                .any(|(_, source)| elsewhere(source.as_table_like()))
        });
        if patched || elsewhere(document.get("replace").and_then(Item::as_table_like)) {
            return Some(format!("a patch in {file} from another registry"));
        }
    }
    for (config, document) in &documents {
        let read = dir.starts_with(config_folder(config));
        let unread = || Some(Unread::Failed.reason(config));
        // A configuration that includes others says things the Count does
        // not read.
        if document.get("include").is_some() {
            if read {
                return unread();
            }
            continue;
        }
        let Some(table) = document.get("source") else {
            continue;
        };
        let Some(table) = table.as_table_like() else {
            if read {
                return unread();
            }
            continue;
        };
        for (name, source) in table.iter() {
            let Some(source) = source.as_table_like() else {
                if read {
                    return unread();
                }
                continue;
            };
            let mut owned = toml_edit::Table::new();
            for (key, value) in source.iter() {
                owned.insert(key, value.clone());
            }
            sources.push((name.to_owned(), owned));
        }
    }
    // Follow every replacement of crates.io to where it ends.
    let mut queue = vec!["crates-io".to_owned()];
    let mut seen = BTreeSet::new();
    while let Some(name) = queue.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let definitions: Vec<&toml_edit::Table> = sources
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, table)| table)
            .collect();
        if definitions.is_empty() {
            // crates.io itself, unreplaced, needs no definition; any other
            // source is defined outside the repository.
            if name == "crates-io" {
                continue;
            }
            return Some(format!(
                "crates.io replaced by {}, which the repository does not define",
                source(&name)
            ));
        }
        for table in definitions {
            let keys: Vec<&str> = table.iter().map(|(key, _)| key).collect();
            match (
                table.get("replace-with").and_then(Item::as_str),
                keys.as_slice(),
            ) {
                (Some(next), _) => queue.push(next.to_owned()),
                (None, ["directory"]) => {}
                // crates.io's own definition holds nothing else to follow.
                (None, _) if name == "crates-io" => {}
                (None, _) => {
                    return Some(format!(
                        "crates.io replaced by {}, which the Count does not read",
                        source(&name)
                    ));
                }
            }
        }
    }
    None
}

/// crates.io, for `crate::origins` and cache partitioning.
pub(crate) const CRATES: crate::origins::Public = crate::origins::Public {
    source: Source::Crates,
    label: "crates.io",
    hosts: &["index.crates.io", "crates.io"],
};

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            lock: Lock {
                keeps_ranges: true,
                movable: dep.source == Source::Crates,
                transitive_movable: dep.kind == DependencyKind::Transitive
                    && dep.source == Source::Crates,
                ..Proposing::BASE.lock
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        use crate::roles::{CARGO_LOCK, CARGO_TOML, RUST_TOOLCHAINS};
        let leaf = crate::roles::leaf(path);
        matches!(leaf, CARGO_TOML | CARGO_LOCK) || RUST_TOOLCHAINS.contains(&leaf)
    }
    fn locked_source(&self) -> Option<Source> {
        Some(Source::Crates)
    }
    fn more<'a>(&self, _config: &Config, files: &'a Files) -> Option<crate::PathPredicate<'a>> {
        // The manifests above a crate's, which can patch it as its
        // workspace, whatever `exclude` leaves out.
        let ancestors: std::collections::BTreeSet<String> = files
            .keys()
            .filter(|p| matches!(roles::leaf(p), roles::CARGO_TOML | roles::CARGO_LOCK))
            .flat_map(|p| {
                let mut out = Vec::new();
                let mut dir = &p[..p.rfind('/').map_or(0, |i| i + 1)];
                // The manifest beside a lockfile, then those above.
                out.push(format!("{dir}Cargo.toml"));
                while !dir.is_empty() {
                    let parent = dir.trim_end_matches('/');
                    dir = &parent[..parent.rfind('/').map_or(0, |i| i + 1)];
                    out.push(format!("{dir}Cargo.toml"));
                }
                out
            })
            .collect();
        Some(Box::new(move |path| ancestors.contains(path)))
    }
    fn prepare<'a>(
        &self,
        scanner: &'a Scanner,
        files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        // Only the manifests and lockfiles Cargo's selection takes: one read
        // only for its patches, above a selected crate, does not shape
        // extraction.
        let parsed = parsed(files, |path| scanner.selected(Manager::Cargo, path));
        // A manifest the Count cannot parse fails the whole extraction, so
        // every one extraction reads below parsed.
        if let Some(error) = parsed.manifests.values().find_map(|r| r.as_ref().err()) {
            return Err(error.clone());
        }
        let state = std::rc::Rc::new(parsed);
        let extract_state = state.clone();
        Ok(Prepared {
            also: None,
            extract: Some(Box::new(move |path, text, out| {
                let result = if path.ends_with("rust-toolchain")
                    || path.ends_with("rust-toolchain.toml")
                {
                    toolchains::rust(path, text)
                } else {
                    extract(path, text, &extract_state, &mut out.skipped).map(|mut deps| {
                        // A committed cooldown the Count cannot read fails
                        // the manifest's crates.io lookups the way a
                        // replacement it cannot read does.
                        let held = cooldown(&extract_state, path);
                        let unusable = match &held {
                            Some(Err(reason)) => Some(reason.clone()),
                            _ => replaced(files, &extract_state, path),
                        };
                        for dep in deps.iter_mut().filter(|d| d.source == Source::Crates) {
                            if let Some(reason) = &unusable {
                                dep.registry = origins::Named::Unusable(reason.clone()).registry();
                            }
                            if let Some(Ok(cooldown)) = &held {
                                dep.cooldown = Some(cooldown.clone());
                            }
                        }
                        deps
                    })
                };
                file_result(out, path, result);
                Ok(())
            })),
            finish: Some(Box::new(move |out| {
                out.locked
                    .extend(locked::cargo(files, &state, &out.dependencies));
                let mut memo = BTreeMap::new();
                for locked in out
                    .locked
                    .iter_mut()
                    .filter(|l| l.manager == Manager::Cargo)
                {
                    let (replaced, held) = memo.entry(locked.file.clone()).or_insert_with(|| {
                        (
                            replaced(files, &state, &locked.file),
                            cooldown(&state, &locked.file),
                        )
                    });
                    if let Some(reason) = match held {
                        Some(Err(reason)) => Some(reason.as_str()),
                        _ => replaced.as_deref(),
                    } {
                        locked.registry = Some(Registry::Named(reason.to_owned()));
                    }
                    if let Some(Ok(held)) = held {
                        locked.cooldown = Some(held.clone());
                    }
                }
                for dep in &out.dependencies {
                    if let Some(dir) = dep.file.strip_suffix("Cargo.toml") {
                        out.lockable.insert((
                            Manager::Cargo,
                            format!("{}{}", lock_root(&state, dir), roles::CARGO_LOCK),
                        ));
                    }
                }
                // Each Cargo directory's committed cooldown, for the
                // lockfile run's Cargo environment: every manifest and
                // lockfile directory reports the strictest value its
                // applying configurations set, or the reason it is unread.
                for path in state.manifests.keys() {
                    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
                    if out.cargo_cooldowns.contains_key(dir) {
                        continue;
                    }
                    if let Some(held) = cooldown(&state, path) {
                        out.cargo_cooldowns.insert(
                            dir.to_owned(),
                            match held {
                                Ok(held) => CargoCooldown::Set(held),
                                Err(reason) => CargoCooldown::Unread(reason),
                            },
                        );
                    }
                }
                Ok(())
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::path_glob;

    /// Cargo reads `members` as path globs: `*` and `?` stop at `/`, `**`
    /// crosses directories.
    #[test]
    fn member_globs_follow_cargos_path_semantics() {
        for (pattern, path, expected) in [
            ("crates/*", "crates/app", true),
            ("crates/*", "crates/app/sub", false),
            ("crates/*", "crates", false),
            ("./crates/*/", "crates/app", true),
            ("crates/**", "crates/app/sub", true),
            ("crates/**/lib", "crates/lib", true),
            ("crates/**/lib", "crates/a/b/lib", true),
            ("crates/a?p", "crates/app", true),
            ("crates/a?p", "crates/ap", false),
            ("crates/[ab]pp", "crates/bpp", true),
            ("crates/[!ab]pp", "crates/bpp", false),
            ("*", "app", true),
            ("*", "crates/app", false),
            ("app", "app", true),
            ("app", "application", false),
        ] {
            let matched = path_glob(pattern).is_some_and(|glob| glob.is_match(path));
            assert_eq!(matched, expected, "{pattern} against {path}");
        }
        assert!(path_glob("crates/[").is_none());
    }

    /// The repository controls `members`, so matching must not take exponential
    /// time in the number of stars; this finishes at once, and would not
    /// backtracking over every split.
    #[test]
    fn a_hostile_member_glob_matches_in_linear_time() {
        let pattern = "*a".repeat(60) + "*b";
        let path = "a".repeat(200);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let matched = path_glob(&pattern).is_some_and(|glob| glob.is_match(&path));
            let _ = sender.send(matched);
        });
        let matched = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("matching a hostile glob timed out");
        assert!(!matched);
    }
}
