//! Resolution of a repository's mise layout: includes, task files,
//! memberships, merge order and lockfile ownership, with no I/O.

use crate::{keys, paths};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
};
use toml_edit::{Document, Value};

/// A repository tree as the resolver sees it: every path it can name, and
/// the text of the paths already read. A path without text is unknown to
/// the layout, never implicitly empty.
pub trait Tree {
    /// Every path in the tree.
    fn paths(&self) -> Vec<&str>;
    /// The text already read at `path`, if any.
    fn text(&self, path: &str) -> Option<&str>;
    /// What `path` is in the tree. Directories are the prefixes of the
    /// tree's paths rather than entries of their own.
    fn kind(&self, path: &str) -> EntryKind {
        if self.paths().contains(&path) {
            EntryKind::File
        } else if path.is_empty()
            || self
                .paths()
                .iter()
                .any(|candidate| candidate.starts_with(&format!("{path}/")))
        {
            EntryKind::Dir
        } else {
            EntryKind::Missing
        }
    }
}

/// What a path in a repository tree is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Link,
    Missing,
}

impl Tree for BTreeMap<String, String> {
    fn paths(&self) -> Vec<&str> {
        self.keys().map(String::as_str).collect()
    }
    fn text(&self, path: &str) -> Option<&str> {
        self.get(path).map(String::as_str)
    }
}

/// `include` joined lexically onto `directory`, as a repository path.
/// `..` removes one lexical component wherever it appears, and a path that
/// leaves the repository or starts at a root names nothing.
pub fn join_lexical(directory: &str, include: &str) -> Option<String> {
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for component in Path::new(include).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str().unwrap_or_default()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

/// What kind of path one include entry must end at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Final {
    File,
    FileOrDir,
}

/// Join `include` onto `directory` the way the filesystem does, as far as a
/// Git tree can tell: every intermediate component must be a directory, a
/// symlink anywhere on the path refuses, and the end must be the kind mise
/// requires. `..` is lexical only after the components before it exist as
/// directories, which is what makes `file.toml/../x` impossible though the
/// lexical answer exists.
fn join_tree(
    tree: &impl Tree,
    directory: &str,
    include: &str,
    final_kind: Final,
) -> Result<String, String> {
    // The path reached so far comes from the entry, which may hold a secret.
    let at = |path: &str| shown(path);
    if include.starts_with(['/', '~']) || include.contains('\\') {
        return Err("a path outside the repository".into());
    }
    let trailing = include.len() > 1 && include.ends_with('/');
    let components: Vec<Component<'_>> = Path::new(include).components().collect();
    let mut current = directory.trim_end_matches('/').to_owned();
    let normal_count = components
        .iter()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let mut seen_normal = 0;
    for (index, component) in components.iter().enumerate() {
        match component {
            Component::Normal(part) => {
                seen_normal += 1;
                let part = part.to_str().unwrap_or_default();
                current = if current.is_empty() {
                    part.to_owned()
                } else {
                    format!("{current}/{part}")
                };
                let intermediate = index + 1 < components.len() || trailing;
                if intermediate || seen_normal < normal_count {
                    match tree.kind(&current) {
                        EntryKind::Dir => {}
                        EntryKind::Link => {
                            return Err(format!("a symlink at {}", at(&current)));
                        }
                        EntryKind::File => {
                            return Err(format!(
                                "{}, which is a file, not a directory",
                                at(&current)
                            ));
                        }
                        EntryKind::Missing => {
                            return Err(format!("{}, which is missing", at(&current)));
                        }
                    }
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if current.is_empty() {
                    return Err("a path that leaves the repository".into());
                }
                current = current
                    .rsplit_once('/')
                    .map_or("", |(parent, _)| parent)
                    .to_owned();
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("a path outside the repository".into());
            }
        }
    }
    match (tree.kind(&current), final_kind, trailing) {
        (EntryKind::Link, _, _) => Err(format!("a symlink at {}", at(&current))),
        (EntryKind::File, Final::File, false) => Ok(current),
        (EntryKind::File, Final::FileOrDir, false) => Ok(current),
        (EntryKind::Dir, Final::FileOrDir, _) => Ok(current),
        (EntryKind::Dir, Final::File, false) => {
            Err(format!("{}, which is a directory", at(&current)))
        }
        (_, Final::File, true) => Err(format!("{}, which is no file", at(&current))),
        (EntryKind::Missing, _, _) => Err(format!("{}, which is missing", at(&current))),
        (kind, _, _) => Err(format!("{}, which is {kind:?}", at(&current))),
    }
}

/// An include entry, or a path one names, as a report may show it: a
/// remote source's scheme kept, and any user, password, query or fragment
/// removed (`redacted`), so a credential written into the entry never
/// reaches a lookup failure or a lockfile error.
pub fn shown(entry: &str) -> String {
    let (scheme, rest) = ["git::", "oci::", "zip::"]
        .iter()
        .find_map(|prefix| Some((*prefix, entry.strip_prefix(prefix)?)))
        .unwrap_or(("", entry));
    format!("{scheme}{}", crate::redacted(rest))
}

fn globbed(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

/// The TOML files in `tree` that `include` names for a config in
/// `directory`, and why an entry cannot be followed faithfully. A literal
/// file or directory must exist with the filesystem's own component-wise
/// resolution. A glob is reproduced only when every `..` leads it.
pub fn included_files(
    tree: &impl Tree,
    directory: &str,
    include: &str,
) -> (Vec<String>, Option<String>) {
    let refuse = |why: String| (Vec::new(), Some(format!("{}: {why}", shown(include))));
    if templated(include) || include.contains("://") || include.contains("::") {
        return refuse("not a literal local path".into());
    }
    let has_glob = globbed(include);
    // A leading `..` climbs from the configuration's own directory, whose
    // components a Git tree holds as directories; one after a named
    // component depends on what that component is.
    let climbs_back = Path::new(include)
        .components()
        .skip_while(|component| matches!(component, Component::ParentDir | Component::CurDir))
        .any(|component| matches!(component, Component::ParentDir));
    if has_glob && climbs_back {
        return refuse("a glob with `..` after a named folder".into());
    }
    if !has_glob {
        return match join_tree(tree, directory, include, Final::FileOrDir) {
            Ok(root) => {
                let mut out = Vec::new();
                if tree.kind(&root) == EntryKind::File {
                    if root.ends_with(".toml") {
                        out.push(root);
                    }
                } else {
                    out.extend(
                        tree.paths()
                            .into_iter()
                            .filter(|path| {
                                path.ends_with(".toml")
                                    && paths::walked(&root, path).is_some()
                                    && (root.split('/').any(|part| part.starts_with('.'))
                                        || !path.split('/').any(|part| part.starts_with('.')))
                                    && !paths::walk_config(path)
                            })
                            .map(str::to_owned),
                    );
                    out.sort_by_key(|path| (path.matches('/').count(), path.clone()));
                }
                (out, None)
            }
            Err(why) if why.contains("symlink") || why.contains("leaves the repository") => {
                refuse(why)
            }
            // mise's include glob simply matches nothing when a component is
            // missing or a file where a directory would be; the inline tasks
            // of the configuration still load.
            Err(_) => (Vec::new(), None),
        };
    }
    let Some(pattern) = join_lexical(directory, include) else {
        return refuse("a path that leaves the repository".into());
    };
    // Every literal component before the first glob must exist as a
    // directory. After that the glob matches tree entries directly.
    // The component holding the glob is matched, not checked.
    let literal = pattern.split(['*', '?', '[']).next().unwrap_or("");
    let prefix = literal.rsplit_once('/').map_or("", |(prefix, _)| prefix);
    if !prefix.is_empty() {
        let mut check = String::new();
        for part in prefix.split('/') {
            check = if check.is_empty() {
                part.to_owned()
            } else {
                format!("{check}/{part}")
            };
            match tree.kind(&check) {
                EntryKind::Dir => {}
                EntryKind::Link => return refuse(format!("a symlink at {}", shown(&check))),
                _ => return refuse(format!("{}, which is no directory", shown(&check))),
            }
        }
    }
    let Some(matcher) = globset::GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher())
    else {
        return refuse("a glob the Count does not read".into());
    };
    // A directory the glob matches is walked, as a named one is.
    let below = globset::GlobBuilder::new(&format!("{pattern}/**"))
        .literal_separator(true)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher());
    (
        tree.paths()
            .into_iter()
            .filter(|path| {
                path.ends_with(".toml")
                    && tree.kind(path) == EntryKind::File
                    && (matcher.is_match(path)
                        || below.as_ref().is_some_and(|below| below.is_match(path)))
                    && !path.split('/').any(|part| part.starts_with('.'))
                    && !paths::walk_config(path)
            })
            .map(str::to_owned)
            .collect(),
        None,
    )
}

/// The task files a configuration rooted at `directory` reads from `tree`,
/// and why one of its explicit includes cannot be followed faithfully.
pub fn task_files_of(
    tree: &impl Tree,
    directory: &str,
    includes: Option<&[&str]>,
) -> (Vec<String>, Vec<String>) {
    let below = |root: &str, tomls: bool| -> Vec<String> {
        tree.paths()
            .into_iter()
            .filter(|path| {
                (tomls || !path.ends_with(".toml"))
                    && tree.kind(path) == EntryKind::File
                    && paths::walked(root, path).is_some()
            })
            .map(str::to_owned)
            .collect()
    };
    let mut out = BTreeSet::new();
    let mut refusals = Vec::new();
    match includes {
        Some(includes) => {
            for include in includes {
                if !globbed(include)
                    && let Ok(root) = join_tree(tree, directory, include, Final::FileOrDir)
                    && tree.kind(&root) == EntryKind::Dir
                {
                    out.extend(below(&root, false));
                }
                let (tomls, refusal) = included_files(tree, directory, include);
                out.extend(tomls);
                if let Some(refusal) = refusal {
                    refusals.push(format!("{directory} includes {refusal}"));
                }
            }
        }
        None => {
            for dir in paths::TASK_DIRECTORIES {
                if let Some(root) = join_lexical(directory, dir) {
                    out.extend(below(&root, true));
                }
            }
        }
    }
    (out.into_iter().collect(), refusals)
}

/// Whether mise would render `text` as a template.
pub fn templated(text: &str) -> bool {
    text.contains("{{") || text.contains("{%") || text.contains("{#")
}

/// The file one `include` entry of the configuration at `path` names, as a
/// repository path, or why the Count does not follow it, naming the entry.
///
/// mise 2026.12.5 (`src/config/remote_include.rs`) merges each included
/// file into the configuration that includes it, below its own entries. An
/// entry is a `git::`, `oci::` or `zip::` source, which mise fetches, or a
/// local path: absolute, below the home folder (`~`), or relative to the
/// folder that holds the including file, whatever directory that file
/// configures. mise renders the entry as a template first. A local entry
/// must name a file: no glob, no directory.
///
/// The Count follows a literal relative path that stays in the repository,
/// resolving `..` by name as `included_files` does for task includes.
pub fn include_target(tree: &impl Tree, path: &str, include: &str) -> Result<String, String> {
    // A remote source may hold a login, which never reaches a report.
    let refuse = |why: &str| Err(format!("{path} includes {}, {why}", shown(include)));
    if ["git::", "oci::", "zip::"]
        .iter()
        .any(|scheme| include.starts_with(scheme))
        || include.contains("://")
    {
        return refuse("a remote source, which the Count does not fetch");
    }
    if templated(include) {
        return refuse("a templated path, which the Count does not render");
    }
    if include.starts_with(['/', '~']) || include.contains('\\') {
        return refuse("a path outside the repository");
    }
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    match join_tree(tree, folder, include, Final::File) {
        Ok(target) => Ok(target),
        Err(why) => refuse(&why),
    }
}

/// What the `include` of the configuration at `path` names, entry by entry
/// in the order written: the repository path of a file the Count follows,
/// or why he does not (`include_target`). mise takes one string or a list
/// of strings (`deserialize_arr`); anything else it refuses.
fn include_values(doc: &toml_edit::Table) -> Option<Option<Vec<&str>>> {
    let include = doc.get("include")?;
    Some(match include.as_value() {
        Some(Value::String(one)) => Some(vec![one.value().as_str()]),
        Some(Value::Array(many)) => many.iter().map(Value::as_str).collect(),
        _ => None,
    })
}

pub fn config_includes(
    tree: &impl Tree,
    path: &str,
    doc: &toml_edit::Table,
) -> Vec<Result<String, String>> {
    let Some(entries) = include_values(doc) else {
        return Vec::new();
    };
    match entries {
        Some(entries) => entries
            .into_iter()
            .map(|entry| include_target(tree, path, entry))
            .collect(),
        None => vec![Err(format!(
            "{path} sets `include` to something other than a list of paths"
        ))],
    }
}

/// The `[task_config] includes` item of a configuration document.
pub fn task_include_item(doc: &toml_edit::Table) -> Option<&toml_edit::Item> {
    doc.get("task_config")?.get("includes")
}

/// The entries of `[task_config] includes` that are strings, when the key
/// is an array. Non-string entries are dropped, as the Count's readers
/// have always dropped them.
pub fn task_includes(doc: &toml_edit::Table) -> Option<Vec<String>> {
    Some(
        task_include_item(doc)?
            .as_array()?
            .iter()
            .filter_map(|include| include.as_str().map(str::to_owned))
            .collect(),
    )
}

/// The directories mise may resolve the includes and `config_roots` of the
/// configuration at `path` from: the directory it configures, its own
/// root (a `conf.d` folder's own folder), and the folder that holds it.
pub fn bases(path: &str) -> Vec<&str> {
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    let mut out: Vec<&str> = [
        paths::config_root(path),
        paths::owner_root(path),
        Some(folder),
    ]
    .into_iter()
    .flatten()
    .map(|base| base.trim_end_matches('/'))
    .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Whether `path`, a path an include list or `config_roots` names, stays
/// inside the repository resolved lexically from each of `bases`, the
/// directories mise may resolve it from: no template, URL, remote source,
/// absolute or home path, and no `..` that climbs above the repository. A
/// glob before a `..` (`**/..`) or a brace alternative (`{..,x}`) could climb
/// any distance, so neither passes. mise reads a path that leaves the
/// repository from wherever it lands, outside the tree the Count wrote, so
/// such a path names nothing here, as it names no task file to the mise
/// manager.
pub fn inside(bases: &[&str], path: &str) -> bool {
    if templated(path)
        || path.contains("://")
        || path.contains("::")
        || path.contains(['{', '}', '\\'])
        || path.starts_with('~')
    {
        return false;
    }
    bases.iter().all(|base| {
        let mut depth = base.split('/').filter(|part| !part.is_empty()).count();
        let mut glob = false;
        for component in Path::new(path).components() {
            match component {
                Component::Normal(part) => {
                    glob |= part
                        .to_str()
                        .is_none_or(|part| part.contains(['*', '?', '[']));
                    depth += 1;
                }
                Component::CurDir => {}
                Component::ParentDir if !glob && depth > 0 => depth -= 1,
                _ => return false,
            }
        }
        join_lexical(base, path).is_some()
    })
}

/// Whether `path`, resolved from any of `bases`, lies in mise's sidecar
/// directory, or may name one of `files`: the file itself, a directory
/// above it, or a glob, which may match anything below its literal part.
pub fn reaches(bases: &[&str], path: &str, files: &BTreeSet<String>) -> bool {
    bases.iter().any(|base| {
        let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
        for component in Path::new(path).components() {
            match component {
                Component::Normal(part) => {
                    let part = part.to_str().unwrap_or("*");
                    if part.contains(['*', '?', '[']) {
                        break;
                    }
                    parts.push(part);
                }
                Component::ParentDir => {
                    parts.pop();
                }
                _ => {}
            }
        }
        let literal = parts.join("/");
        if paths::sidecar(&format!("{literal}/_")) {
            return true;
        }
        files.iter().any(|file| {
            literal.is_empty() || *file == literal || file.starts_with(&format!("{literal}/"))
        })
    })
}

/// The paths an include list or `config_roots` names that stay inside the
/// repository from every one of `bases` (`inside`).
pub fn local_paths(
    paths: &toml_edit::Item,
    bases: &[&str],
    sidecars: &BTreeSet<String>,
) -> Option<toml_edit::Item> {
    let mut out = toml_edit::Array::new();
    for path in paths
        .as_array()?
        .iter()
        .filter_map(toml_edit::Value::as_str)
    {
        if inside(bases, path) && !reaches(bases, path, sidecars) {
            out.push(path);
        }
    }
    Some(toml_edit::value(out))
}

/// The paths a partial tree's readable configurations name for a later
/// fetch round.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// Files named in top-level `include`.
    pub fragments: BTreeSet<String>,
    /// Files named in `[task_config] includes`.
    pub task_files: BTreeSet<String>,
}

/// The paths later fetch rounds must read, from the configurations whose
/// text `tree` already has.
pub fn wanted(tree: &impl Tree) -> Wanted {
    let layout = resolve(tree);
    let mut out = Wanted::default();
    for (path, config) in &layout.configs {
        if !paths::tools_file(path) {
            continue;
        }
        out.fragments
            .extend(config.includes.iter().flatten().cloned());
        let Some(includes) = &config.task_includes else {
            continue;
        };
        let includes: Vec<&str> = includes.iter().map(String::as_str).collect();
        let mut roots = vec![config.root.as_str(), config.owner_root.as_str()];
        roots.sort_unstable();
        roots.dedup();
        for root in roots {
            out.task_files
                .extend(task_files_of(tree, root, Some(&includes)).0);
        }
    }
    out
}

/// What one parsed TOML document contributes to the layout.
struct DocumentLayout {
    tools: BTreeSet<String>,
    fragment_refusal: Option<String>,
}

/// A configuration's own layout facts.
pub struct ConfigLayout {
    /// The directory it configures, as `paths::config_root` spells it.
    pub root: String,
    /// The root mise keeps its tool requests under.
    pub owner_root: String,
    /// Its top-level include entries as written.
    pub include_entries: Vec<String>,
    /// Its top-level includes, in the order written.
    pub includes: Vec<Result<String, String>>,
    /// Its `[task_config] includes`, when the key is an array.
    pub task_includes: Option<Vec<String>>,
    /// The TOML parse error, when the file has text but does not parse.
    pub parse_error: Option<String>,
    monorepo_root: Option<bool>,
    monorepo_lockfile: Option<bool>,
    monorepo_config_roots: Option<Vec<String>>,
}

/// A TOML file that may include task files.
pub struct TaskIncluder {
    /// The directory its includes resolve from.
    pub directory: String,
    /// Its explicit includes, or `None` for mise's default task directories.
    pub includes: Option<Vec<String>>,
    /// The task files it names in the tree.
    pub files: Vec<String>,
    /// Whether the file is unreadable or does not parse.
    pub broken: bool,
    /// Why its explicit task includes cannot be followed faithfully.
    pub include_refusals: Vec<String>,
    /// The TOML parse error, when the file has text but does not parse.
    pub parse_error: Option<String>,
}

/// How a file belongs to a configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Membership {
    /// The configuration names the file in top-level `include`. `shadowed`
    /// is the set of the file's tool declarations overridden by the
    /// configuration or a later include.
    Fragment {
        config: String,
        shadowed: BTreeSet<String>,
    },
    /// The configuration reads the file as a TOML task file or file task.
    TaskFile { config: String },
}

/// The first configuration membership extraction uses for an included
/// file, with the declarations dead in every configuration that includes
/// it.
pub struct FragmentRole {
    pub config: String,
    pub shadowed: BTreeSet<String>,
}

/// The resolved layout of a tree.
pub struct Layout {
    paths: BTreeSet<String>,
    links: BTreeSet<String>,
    documents: BTreeMap<String, DocumentLayout>,
    /// Every configuration-shaped file, including local and `.miserc.toml`
    /// files. Which of them a consumer follows is its own decision.
    configs: BTreeMap<String, ConfigLayout>,
    includers: BTreeMap<String, TaskIncluder>,
    memberships: BTreeMap<String, Vec<Membership>>,
}

impl Layout {
    /// The configuration facts of `path`, when it is configuration-shaped.
    pub fn config(&self, path: &str) -> Option<&ConfigLayout> {
        self.configs.get(path)
    }

    /// Every configuration-shaped path and its facts, in path order.
    pub fn configs(&self) -> impl Iterator<Item = (&str, &ConfigLayout)> {
        self.configs
            .iter()
            .map(|(path, config)| (path.as_str(), config))
    }

    /// The tool names the parsed `[tools]` table of `path` declares.
    pub fn declarations(&self, path: &str) -> Option<&BTreeSet<String>> {
        self.documents.get(path).map(|doc| &doc.tools)
    }

    /// Every task includer, in path order.
    pub fn task_includers(&self) -> impl Iterator<Item = (&str, &TaskIncluder)> {
        self.includers
            .iter()
            .map(|(path, includer)| (path.as_str(), includer))
    }

    /// The memberships of `path`: the configurations that include it, as a
    /// fragment, a TOML task file or a file task.
    pub fn memberships(&self, path: &str) -> &[Membership] {
        self.memberships.get(path).map_or(&[], Vec::as_slice)
    }

    /// Every task file among the includers `include` admits, with each
    /// includer that reads it: mise run beside any one of them reads the
    /// file's tasks as that configuration's. An includer that is itself a
    /// task file includes nothing, and a file only such includers name is no
    /// task file.
    pub fn task_file_map(
        &self,
        include: impl Fn(&str) -> bool,
    ) -> BTreeMap<String, BTreeSet<String>> {
        let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, includer) in &self.includers {
            if !include(path) || includer.broken {
                continue;
            }
            for task_file in &includer.files {
                if task_file != path {
                    found
                        .entry(task_file.clone())
                        .or_default()
                        .insert(path.clone());
                }
            }
        }
        let tasks: BTreeSet<_> = found.keys().cloned().collect();
        for configs in found.values_mut() {
            configs.retain(|config| !tasks.contains(config));
        }
        found.retain(|_, configs| !configs.is_empty());
        found
    }

    /// The configurations that include `path` in top-level `include` and
    /// leave its declaration of the tool `key` (a `lock_key`) live: those
    /// whose own entries and later includes do not shadow it.
    pub fn live_includers<'a>(&'a self, path: &str, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.memberships(path)
            .iter()
            .filter_map(move |member| match member {
                Membership::Fragment { config, shadowed } if !shadowed.contains(key) => {
                    Some(config.as_str())
                }
                _ => None,
            })
    }

    /// The included-file roles mise's extraction uses, among the
    /// configurations `include` admits. A file mise also loads by name stays
    /// configuration and has no fragment role here.
    pub fn fragment_roles(&self, include: impl Fn(&str) -> bool) -> BTreeMap<String, FragmentRole> {
        let mut fragments = BTreeMap::new();
        for (config, layout) in &self.configs {
            if paths::miserc(config) || !include(config) {
                continue;
            }
            let named: Vec<&String> = layout.includes.iter().flatten().collect();
            // The configuration's own entries win, then later includes'.
            let mut shadowed: BTreeSet<String> = self
                .declarations(config)
                .into_iter()
                .flatten()
                .map(|name| crate::lock_key(name))
                .collect();
            for fragment in named.into_iter().rev() {
                if !paths::loaded_by_name(fragment) && self.paths.contains(fragment) {
                    let declared: BTreeSet<String> = self
                        .declarations(fragment)
                        .into_iter()
                        .flatten()
                        .map(|name| crate::lock_key(name))
                        .collect();
                    // A declaration is dead only where every configuration
                    // that includes the file shadows it.
                    fragments
                        .entry(fragment.clone())
                        .and_modify(|role: &mut FragmentRole| {
                            role.shadowed.retain(|name| shadowed.contains(name));
                        })
                        .or_insert_with(|| FragmentRole {
                            config: config.clone(),
                            shadowed: shadowed.clone(),
                        });
                    shadowed.extend(declared);
                }
            }
        }
        fragments
    }

    /// Why `config`'s `include` fails every tool it governs: an entry the
    /// Count does not follow, or a file he cannot read or parse, or that
    /// mise refuses to include, in which case it refuses `config` too.
    pub fn refusals(&self, config: &str) -> Option<String> {
        if paths::miserc(config) {
            return None;
        }
        let includes = &self.configs.get(config)?.includes;
        if includes.is_empty() {
            return None;
        }
        includes.iter().find_map(|named| {
            let fragment = match named {
                Ok(fragment) => fragment,
                Err(why) => return Some(why.clone()),
            };
            let refuse = |why: &str| Some(format!("{config} includes {fragment}, {why}"));
            let Some(document) = self.documents.get(fragment) else {
                return refuse("which the Count cannot read");
            };
            document
                .fragment_refusal
                .as_ref()
                .and_then(|key| refuse(&format!("whose `{key}` mise refuses in an included file")))
        })
    }

    /// The monorepo root whose shared lockfile `config` writes, when the
    /// nearest root above it enables monorepo lockfiles. With
    /// `[monorepo] lockfile` unset, mise 2026.12 keeps colocated lockfiles.
    fn monorepo_root(&self, config: &str) -> Option<(&str, &str)> {
        let mut found: Option<(&str, &str, &ConfigLayout)> = None;
        for (path, layout) in &self.configs {
            let leaf = path.rsplit('/').next().unwrap_or(path);
            if paths::local_config(leaf)
                || paths::miserc(path)
                || layout.monorepo_root != Some(true)
            {
                continue;
            }
            let root = layout.root.trim_end_matches('/');
            let inside =
                root.is_empty() || config == root || config.starts_with(&format!("{root}/"));
            if inside && found.is_none_or(|(_, _, old)| layout.root.len() > old.root.len()) {
                found = Some((root, path.as_str(), layout));
            }
        }
        let (root, declaring, layout) = found?;
        match layout.monorepo_lockfile {
            Some(true) => Some((root, declaring)),
            Some(false) => None,
            // mise 2026.12's default is still the legacy colocated
            // lockfile; the default flips only in 2027.6.
            None => None,
        }
    }

    /// The directory holding the shared lockfile of monorepo `root`:
    /// `.config` when the root's own base configuration is `.config/mise.toml`,
    /// otherwise the root.
    fn monorepo_lock_dir(&self, root: &str, declaring: &str) -> String {
        let direct = if root.is_empty() {
            ".config/mise.toml".to_owned()
        } else {
            format!("{root}/.config/mise.toml")
        };
        if declaring == direct {
            if root.is_empty() {
                ".config".into()
            } else {
                format!("{root}/.config")
            }
        } else {
            root.trim_end_matches('/').to_owned()
        }
    }

    /// Every directory `patterns` names below `root`, when every one is a
    /// form mise 2026.12 accepts and the Count can reproduce: relative,
    /// without `..` or recursive globs, with `*` as the only wildcard, and
    /// no symlink or missing directory on the path. A glob match counts as a
    /// root only when it holds a mise configuration or one of mise's task
    /// directories, as mise's expansion requires.
    fn monorepo_roots(&self, root: &str, patterns: &[String]) -> Result<BTreeSet<String>, String> {
        let mut out = BTreeSet::new();
        let root = root.trim_end_matches('/');
        for pattern in patterns {
            if templated(pattern)
                || pattern.starts_with(['/', '~'])
                || pattern.contains('\\')
                || Path::new(pattern).components().any(|component| {
                    matches!(
                        component,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                return Err(format!(
                    "config_roots entry {} leaves the monorepo root",
                    shown(pattern)
                ));
            }
            if pattern.contains("**") || pattern.contains(['?', '[']) {
                return Err(format!(
                    "config_roots entry {} is a glob form the Count does not reproduce",
                    shown(pattern)
                ));
            }
            let mut candidates = BTreeSet::new();
            if pattern.contains('*') {
                let full = if root.is_empty() {
                    pattern.clone()
                } else {
                    format!("{root}/{pattern}")
                };
                let matcher = globset::GlobBuilder::new(&full)
                    .literal_separator(true)
                    .build()
                    .map_err(|_| {
                        format!(
                            "config_roots entry {} is no glob the Count reads",
                            shown(pattern)
                        )
                    })?
                    .compile_matcher();
                for path in &self.paths {
                    let mut parent = path
                        .rsplit_once('/')
                        .map_or("", |(parent, _)| parent)
                        .to_owned();
                    loop {
                        if matcher.is_match(&parent) {
                            candidates.insert(parent.clone());
                        }
                        if parent.is_empty() {
                            break;
                        }
                        parent = parent
                            .rsplit_once('/')
                            .map_or("", |(parent, _)| parent)
                            .to_owned();
                    }
                }
            } else {
                // `.` and `./x` name the root and `x`, as mise reads them.
                let trimmed = pattern.trim_end_matches('/');
                let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
                let trimmed = if trimmed == "." { "" } else { trimmed };
                candidates.insert(if root.is_empty() {
                    trimmed.to_owned()
                } else if trimmed.is_empty() {
                    root.to_owned()
                } else {
                    format!("{root}/{trimmed}")
                });
            }
            for candidate in candidates {
                // Rebuild the path component by component: every prefix must
                // be a real directory, never a symlink or file.
                let mut prefix = String::new();
                let mut bad = None;
                for part in candidate.split('/').filter(|part| !part.is_empty()) {
                    prefix = if prefix.is_empty() {
                        part.to_owned()
                    } else {
                        format!("{prefix}/{part}")
                    };
                    let exact = self.paths.iter().any(|path| path == &prefix);
                    let below = self
                        .paths
                        .iter()
                        .any(|path| path.starts_with(&format!("{prefix}/")));
                    if self.links.contains(&prefix) {
                        bad = Some(format!(
                            "config root {} passes through symlink {}, which the Count does not follow",
                            shown(&candidate),
                            shown(&prefix)
                        ));
                        break;
                    }
                    if exact {
                        bad = Some(format!(
                            "config root {} passes through file {}",
                            shown(&candidate),
                            shown(&prefix)
                        ));
                        break;
                    }
                    if !below {
                        bad = Some(format!("config root {} is missing", shown(&candidate)));
                        break;
                    }
                }
                if let Some(bad) = bad {
                    return Err(bad);
                }
                let has_config = self.configs.keys().any(|path| {
                    paths::config_root(path).map(|root| root.trim_end_matches('/'))
                        == Some(candidate.as_str())
                });
                let has_tasks = self.paths.iter().any(|path| {
                    [".mise/tasks", "mise-tasks"]
                        .iter()
                        .any(|tasks| path.starts_with(&format!("{candidate}/{tasks}/")))
                });
                if has_config || has_tasks {
                    out.insert(candidate);
                }
            }
        }
        if out.is_empty() {
            return Err("[monorepo].config_roots did not match any config roots".into());
        }
        Ok(out)
    }

    /// Why the monorepo layout around `config` cannot be reproduced for a
    /// lock lookup or maintenance run. mise routes every descendant to the
    /// root lock once `[monorepo] lockfile = true`, but which descendants'
    /// declarations that lock contains depends on the cwd-dependent union;
    /// the Count runs at the root, so only the root and its listed config
    /// roots may write it here.
    pub fn monorepo_refusal(&self, config: &str) -> Option<String> {
        self.monorepo_place(config).err().map(|(why, _)| why)
    }

    /// Why the shared lockfile the configuration at `config` would write
    /// cannot be regenerated from the monorepo root. A configuration no
    /// `config_roots` entry covers is none: mise run at the root does not
    /// read it, so the lock holds the root's and the listed projects' tools
    /// whatever it declares.
    pub fn monorepo_lock_refusal(&self, config: &str) -> Option<String> {
        match self.monorepo_place(config) {
            Err((why, false)) => Some(why),
            _ => None,
        }
    }

    /// `Err` with the reason the layout around `config` is not reproduced,
    /// and whether that is only that no `config_roots` entry covers it.
    fn monorepo_place(&self, config: &str) -> Result<(), (String, bool)> {
        let refuse = |why: String| Err((why, false));
        let mut applicable = Vec::new();
        for (path, layout) in &self.configs {
            let leaf = path.rsplit('/').next().unwrap_or(path);
            if paths::local_config(leaf)
                || paths::miserc(path)
                || layout.monorepo_root != Some(true)
            {
                continue;
            }
            let root = layout.root.trim_end_matches('/');
            if root.is_empty() || config == root || config.starts_with(&format!("{root}/")) {
                applicable.push((root, path.as_str(), layout));
            }
        }
        applicable.sort_by_key(|(root, _, _)| root.len());
        let [(root, declaring, layout)] = applicable.as_slice() else {
            return if applicable.len() > 1 {
                refuse(format!(
                    "{config} sits below nested monorepo roots, whose union the Count does not reproduce"
                ))
            } else {
                Ok(())
            };
        };
        if layout.monorepo_lockfile != Some(true) {
            return Ok(());
        }
        let leaf = declaring.rsplit('/').next().unwrap_or(declaring);
        if paths::lockfile_of(declaring)
            .and_then(|lock| {
                paths::LockName::parse(lock.rsplit('/').next().unwrap_or(&lock))
                    .map(|name| name.env().is_some())
            })
            .unwrap_or(false)
            || paths::local_config(leaf)
        {
            return refuse(format!(
                "{declaring} declares a monorepo root in a local or environment configuration, whose overlay the Count does not reproduce"
            ));
        }
        let monorepo_elsewhere = self.configs.iter().any(|(path, other)| {
            path.as_str() != *declaring
                && other.root.trim_end_matches('/') == *root
                && (other.monorepo_root.is_some()
                    || other.monorepo_lockfile.is_some()
                    || other.monorepo_config_roots.is_some())
        });
        if monorepo_elsewhere {
            return refuse(format!(
                "monorepo settings at {root} are layered across configurations, which the Count does not reproduce"
            ));
        }
        let Some(patterns) = &layout.monorepo_config_roots else {
            return refuse(format!(
                "{declaring} enables a monorepo lockfile without [monorepo].config_roots"
            ));
        };
        if patterns.is_empty() {
            return refuse(format!("{declaring} has an empty [monorepo].config_roots"));
        }
        let roots = match self.monorepo_roots(root, patterns) {
            Ok(roots) => roots,
            Err(why) => return refuse(format!("{declaring}: {why}")),
        };
        let owned = paths::config_root(config)
            .unwrap_or_default()
            .trim_end_matches('/');
        // mise run at the root reads a listed project's own configuration
        // and none in a folder below it.
        if owned != *root && !roots.iter().any(|listed| owned == listed) {
            return Err((
                format!(
                    "{config} is below monorepo root {root} but outside its config_roots; whether mise locks it there depends on the directory mise ran from"
                ),
                true,
            ));
        }
        Ok(())
    }

    /// Where the configuration at `path` locks its tools, through the
    /// monorepo root that applies or beside itself as mise places it.
    pub fn config_lockfile(&self, path: &str) -> Option<String> {
        let ordinary = paths::lockfile_of(path)?;
        let Some((root, declaring)) = self.monorepo_root(path) else {
            return Some(ordinary);
        };
        let leaf = ordinary.rsplit('/').next().unwrap_or(&ordinary);
        let dir = self.monorepo_lock_dir(root, declaring);
        Some(if dir.is_empty() {
            leaf.to_owned()
        } else {
            format!("{dir}/{leaf}")
        })
    }

    /// The configurations whose tools `lockfile` records.
    pub fn writers<'a>(&'a self, lockfile: &str) -> Vec<&'a str> {
        self.configs
            .keys()
            .filter(|path| self.config_lockfile(path).as_deref() == Some(lockfile))
            .map(String::as_str)
            .collect()
    }

    /// Where `mise lock` runs for `lockfile`: the monorepo root for a
    /// shared monorepo lockfile, so mise's own union loads the configured
    /// sibling projects, otherwise the deepest root of its writers.
    pub fn lockfile_run_directory(&self, lockfile: &str) -> Option<String> {
        let writers = self.writers(lockfile);
        if let Some((root, _)) = writers.iter().find_map(|config| self.monorepo_root(config)) {
            return Some(root.trim_end_matches('/').to_owned());
        }
        writers
            .iter()
            .filter_map(|path| paths::config_root(path))
            .map(|root| root.trim_end_matches('/'))
            .max_by_key(|root| root.len())
            .map(str::to_owned)
    }

    /// The lockfiles mise records `path`'s declaration of the tool `key` (a
    /// `lock_key`) in: those of the configurations that read `path` as a
    /// task file, of those that include it and leave that declaration live
    /// (`live_includers`), and `path`'s own when mise reads tools from it by
    /// name.
    pub fn lockfiles(&self, path: &str, key: &str) -> BTreeSet<String> {
        let tasks = self
            .memberships(path)
            .iter()
            .filter_map(|member| match member {
                Membership::TaskFile { config } => Some(config.as_str()),
                Membership::Fragment { .. } => None,
            });
        tasks
            .chain(self.live_includers(path, key))
            .chain([path])
            .filter(|config| paths::tools_file(config))
            .filter_map(|config| self.config_lockfile(config))
            .collect()
    }
}

/// Resolve `tree` into its mise layout.
pub fn resolve(tree: &impl Tree) -> Layout {
    let all = tree.paths();
    let paths: BTreeSet<String> = all.iter().map(|path| (*path).to_owned()).collect();
    let links: BTreeSet<String> = all
        .iter()
        .filter(|path| tree.kind(path) == EntryKind::Link)
        .map(|path| (*path).to_owned())
        .collect();
    let text_of = |path: &str| {
        (tree.kind(path) != EntryKind::Link)
            .then(|| tree.text(path))
            .flatten()
    };
    let mut documents = BTreeMap::new();
    let mut configs = BTreeMap::new();
    let mut includers = BTreeMap::new();

    // Configurations first: their includes decide which non-`.toml` paths
    // are TOML fragments worth parsing.
    for path in &all {
        if !paths::config_file(path) {
            continue;
        }
        let text = text_of(path);
        let parsed = text.and_then(|text| Document::parse(text).ok());
        let parse_error = text.and_then(|text| Document::parse(text).err().map(|e| e.to_string()));
        let includes = parsed
            .as_ref()
            .map(|doc| config_includes(tree, path, doc.as_table()))
            .unwrap_or_default();
        let include_entries = parsed
            .as_ref()
            .and_then(|doc| include_values(doc.as_table()).and_then(|entries| entries))
            .unwrap_or_default()
            .into_iter()
            .map(str::to_owned)
            .collect();
        configs.insert(
            (*path).to_owned(),
            ConfigLayout {
                root: paths::config_root(path).unwrap_or_default().to_owned(),
                owner_root: paths::owner_root(path).unwrap_or_default().to_owned(),
                include_entries,
                includes,
                task_includes: parsed
                    .as_ref()
                    .and_then(|doc| task_includes(doc.as_table())),
                parse_error,
                monorepo_root: parsed.as_ref().and_then(|doc| {
                    doc.get("monorepo_root")
                        .or_else(|| doc.get("experimental_monorepo_root"))?
                        .as_bool()
                }),
                monorepo_lockfile: parsed
                    .as_ref()
                    .and_then(|doc| doc.get("monorepo")?.get("lockfile")?.as_bool()),
                monorepo_config_roots: parsed.as_ref().and_then(|doc| {
                    doc.get("monorepo")?
                        .get("config_roots")?
                        .as_array()?
                        .iter()
                        .map(|value| value.as_str().map(str::to_owned))
                        .collect::<Option<Vec<_>>>()
                }),
            },
        );
    }
    let fragments: BTreeSet<&str> = configs
        .values()
        .flat_map(|config| config.includes.iter().flatten())
        .map(String::as_str)
        .filter(|path| paths.contains(*path))
        .collect();

    for path in &all {
        if !path.ends_with(".toml") && !fragments.contains(*path) {
            continue;
        }
        let text = text_of(path);
        let parsed = text.and_then(|text| Document::parse(text).ok());
        let parse_error = text.and_then(|text| Document::parse(text).err().map(|e| e.to_string()));
        if let Some(doc) = &parsed {
            let tools = doc
                .get("tools")
                .and_then(|tools| tools.as_table_like())
                .map(|tools| tools.iter().map(|(name, _)| name.to_owned()).collect())
                .unwrap_or_default();
            documents.insert(
                (*path).to_owned(),
                DocumentLayout {
                    tools,
                    fragment_refusal: keys::fragment_refusal(doc.as_table()).map(str::to_owned),
                },
            );
        }

        // Only a TOML file can be a configuration that includes task files.
        // Nor can a TOML file in a task directory that is no configuration's
        // name: mise reads it as a task file, if a configuration does.
        if path.ends_with(".toml") && (paths::config_file(path) || !paths::in_task_directory(path))
        {
            let broken = parsed.is_none();
            let includes = parsed
                .as_ref()
                .and_then(|doc| task_includes(doc.as_table()));
            // Without includes, only a configuration reads mise's default task
            // directories.
            let reads = includes.is_some() || paths::config_file(path);
            // A configuration in a folder (`.config/mise/mise.toml`) reads its
            // includes and task directories from the folder it configures.
            let directory = paths::config_root(path)
                .unwrap_or_else(|| path.rsplit_once('/').map_or("", |(directory, _)| directory))
                .to_owned();
            let (files, include_refusals) = if broken || !reads {
                (Vec::new(), Vec::new())
            } else {
                let include_refs: Vec<&str> = includes
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(String::as_str)
                    .collect();
                let include_slice = includes.as_ref().map(|_| include_refs.as_slice());
                task_files_of(tree, &directory, include_slice)
            };
            includers.insert(
                (*path).to_owned(),
                TaskIncluder {
                    directory,
                    includes,
                    files,
                    broken,
                    include_refusals,
                    parse_error: parse_error.clone(),
                },
            );
        }
    }

    let mut memberships: BTreeMap<String, Vec<Membership>> = BTreeMap::new();
    // Top-level include memberships, with the shadowing each configuration
    // applies in isolation. `fragment_roles` applies the cross-configuration
    // intersection extraction uses.
    for (config, layout) in &configs {
        let named: Vec<&String> = layout.includes.iter().flatten().collect();
        let mut shadowed: BTreeSet<String> = documents
            .get(config)
            .map(|doc| doc.tools.iter().map(|name| crate::lock_key(name)).collect())
            .unwrap_or_default();
        let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for fragment in named.into_iter().rev() {
            if !paths.contains(fragment) {
                continue;
            }
            let declared: BTreeSet<String> = documents
                .get(fragment)
                .map(|doc| doc.tools.iter().map(|name| crate::lock_key(name)).collect())
                .unwrap_or_default();
            seen.entry(fragment.clone())
                .and_modify(|dead| dead.retain(|name| shadowed.contains(name)))
                .or_insert_with(|| shadowed.clone());
            shadowed.extend(declared);
        }
        for (fragment, shadowed) in seen {
            memberships
                .entry(fragment)
                .or_default()
                .push(Membership::Fragment {
                    config: config.clone(),
                    shadowed,
                });
        }
    }
    let mut layout = Layout {
        paths,
        links,
        documents,
        configs,
        includers,
        memberships,
    };
    let task_files = layout.task_file_map(|_| true);
    for (task_file, configs) in task_files {
        layout.memberships.entry(task_file).or_default().extend(
            configs
                .into_iter()
                .map(|config| Membership::TaskFile { config }),
        );
    }
    layout
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An include reaches a file, a glob's matches or a directory's TOML files at
    /// any depth, from the including file's directory, and never leaves the
    /// repository.
    #[test]
    fn mise_includes_resolve_from_the_including_directory_inside_the_repository() {
        let paths = [
            "tasks.toml",
            "sub/tasks.toml",
            "sub/deep/more.toml",
            "sub/notes.md",
            "other/a.toml",
            "other/nested/b.toml",
        ];
        let found = |directory: &str, include: &str| {
            let tree: BTreeMap<_, _> = paths
                .iter()
                .map(|path| (path.to_string(), String::new()))
                .collect();
            included_files(&tree, directory, include).0
        };
        assert_eq!(found("", "tasks.toml"), ["tasks.toml"]);
        assert_eq!(found("", "./sub/../tasks.toml"), ["tasks.toml"]);
        assert_eq!(found("sub", "../tasks.toml"), ["tasks.toml"]);
        assert_eq!(found("", "sub"), ["sub/tasks.toml", "sub/deep/more.toml"]);
        assert_eq!(found("", "sub/*.toml"), ["sub/tasks.toml"]);
        assert_eq!(
            found("", "other/**/*.toml"),
            ["other/a.toml", "other/nested/b.toml"]
        );
        assert!(found("", "../tasks.toml").is_empty());
        assert!(found("sub", "../../tasks.toml").is_empty());
        assert!(found("", "/tasks.toml").is_empty());
    }

    /// `.` and `./` include the repository root like any directory, at any depth,
    /// except what mise reads as configuration: `mise.toml`, `mise.local.toml` and
    /// hidden files.
    #[test]
    fn mise_includes_of_the_repository_root_reach_every_task_file_below_it() {
        let paths = [
            "mise.toml",
            ".mise.toml",
            "mise.local.toml",
            "tasks.toml",
            "sub/mise.toml",
            "sub/deep/more.toml",
            "sub/.hidden.toml",
            ".hidden/tasks.toml",
            "sub/.private/deep.toml",
            "README.md",
        ];
        let found = |directory: &str, include: &str| {
            let tree: BTreeMap<_, _> = paths
                .iter()
                .map(|path| (path.to_string(), String::new()))
                .collect();
            included_files(&tree, directory, include).0
        };
        let everything = ["tasks.toml", "sub/deep/more.toml"];
        assert_eq!(found("", "."), everything);
        assert_eq!(found("", "./"), everything);
        assert_eq!(found("sub", ".."), everything);
        assert_eq!(found("sub", "./deep"), ["sub/deep/more.toml"]);
        // A hidden directory is skipped like a hidden file, unless it is the include.
        assert_eq!(found("", ".hidden"), [".hidden/tasks.toml"]);
        // Naming a file asks for that file, whatever it is called.
        assert_eq!(found("", "mise.local.toml"), ["mise.local.toml"]);
    }

    /// A task-file walk skips what mise's walk would read as
    /// configuration, and only that.
    #[test]
    fn task_walks_skip_only_what_mise_reads_as_configuration() {
        let paths = [
            "tasks/build.toml",
            "tasks/mise.toml",
            "tasks/sub/mise.local.toml",
            "tasks/mise.prod.toml",
            "tasks/mise/config.toml",
            "tasks/mise/conf.d/x.toml",
            "tasks/mise/conf.d/git/mise.toml",
            "tasks/mise/tools.toml",
            "tasks/sub/mise/config.toml",
            "tasks/.hidden/x.toml",
        ];
        assert_eq!(
            {
                let tree: BTreeMap<_, _> = paths
                    .iter()
                    .map(|path| (path.to_string(), String::new()))
                    .collect();
                included_files(&tree, "", "tasks").0
            },
            [
                "tasks/build.toml",
                "tasks/mise.prod.toml",
                "tasks/mise/tools.toml",
                "tasks/sub/mise/config.toml",
            ]
        );
    }

    struct KindTree {
        files: BTreeMap<String, String>,
        links: BTreeSet<String>,
    }
    impl Tree for KindTree {
        fn paths(&self) -> Vec<&str> {
            self.files
                .keys()
                .chain(self.links.iter())
                .map(String::as_str)
                .collect()
        }
        fn text(&self, path: &str) -> Option<&str> {
            self.files.get(path).map(String::as_str)
        }
        fn kind(&self, path: &str) -> EntryKind {
            if self.links.contains(path) {
                EntryKind::Link
            } else if self.files.contains_key(path) {
                EntryKind::File
            } else if path.is_empty()
                || self
                    .paths()
                    .iter()
                    .any(|candidate| candidate.starts_with(&format!("{path}/")))
            {
                EntryKind::Dir
            } else {
                EntryKind::Missing
            }
        }
    }

    /// Includes resolve like the filesystem: a file cannot be an
    /// intermediate directory, a trailing slash cannot make it one, and a
    /// symlink on the path refuses rather than resolving lexically.
    #[test]
    fn includes_follow_tree_entry_kinds_not_lexical_paths() {
        let tree = KindTree {
            files: ["file.toml", "x.toml", "dir/x.toml"]
                .into_iter()
                .map(|path| (path.to_owned(), String::new()))
                .collect(),
            links: ["link"].into_iter().map(str::to_owned).collect(),
        };
        let found = |include| included_files(&tree, "", include);
        assert_eq!(found("dir/x.toml").0, ["dir/x.toml"]);
        assert_eq!(found("dir/").0, ["dir/x.toml"]);
        assert_eq!(found("file.toml/../x.toml"), (Vec::new(), None));
        assert_eq!(found("file.toml/"), (Vec::new(), None));
        assert!(found("link/../x.toml").1.is_some());
        assert!(found("dir/../x.toml").1.is_none());
        assert_eq!(found("dir/../x.toml").0, ["x.toml"]);
        assert!(found("*/../x.toml").1.is_some());
    }

    /// A reproducible monorepo lock covers the root and its listed config
    /// roots; a package outside them fails closed because real mise's union
    /// depends on the directory it ran from.
    #[test]
    fn monorepo_locks_fail_closed_outside_reproducible_config_roots() {
        let root =
            "monorepo_root = true\n[monorepo]\nconfig_roots = [\"packages/*\"]\nlockfile = true\n";
        let tree: BTreeMap<_, _> = [
            ("mise.toml", root),
            ("packages/api/mise.toml", "[tools]\n"),
            ("packages/web/mise.toml", "[tools]\n"),
            ("other/mise.toml", "[tools]\n"),
        ]
        .into_iter()
        .map(|(path, text)| (path.to_owned(), text.to_owned()))
        .collect();
        let layout = resolve(&tree);
        assert_eq!(layout.monorepo_refusal("mise.toml"), None);
        assert_eq!(layout.monorepo_refusal("packages/api/mise.toml"), None);
        assert!(
            layout
                .monorepo_refusal("other/mise.toml")
                .is_some_and(|why| why.contains("outside its config_roots"))
        );
    }

    fn tree_of(files: &[(&str, &str)]) -> BTreeMap<String, String> {
        files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect()
    }

    /// A remote or credentialed include entry is refused without the
    /// login, password, query or fragment written into it, wherever the
    /// refusal is worded: task includes, top-level includes and
    /// `config_roots`.
    #[test]
    fn include_refusals_never_echo_credentials() {
        const SECRET: &str = "hunter2-not-a-real-secret";
        let entries = [
            format!("git::https://user:{SECRET}@example.com/o/r.git//tasks.toml?ref=v1"),
            format!("https://example.com/tasks.toml?token={SECRET}"),
            format!("https://user:{SECRET}@example.com/tasks/*.toml"),
            format!("tasks.toml?token={SECRET}"),
            format!("{{{{ env.X }}}}/{SECRET}@tasks.toml"),
            format!("tasks/{SECRET}@host/*.toml"),
        ];
        let clean = |why: &str| {
            assert!(!why.contains(SECRET), "{why}");
        };
        for entry in &entries {
            let tree = tree_of(&[
                (
                    "mise.toml",
                    &format!(
                        "include = [{entry:?}]\n[task_config]\nincludes = [{entry:?}]\n[monorepo]\nconfig_roots = [{entry:?}]\n"
                    ),
                ),
                (
                    ".config/mise.toml",
                    "monorepo_root = true\n[monorepo]\nlockfile = true\n",
                ),
                ("tasks/a.toml", ""),
            ]);
            if let (_, Some(why)) = included_files(&tree, "", entry) {
                clean(&why);
            }
            if let Err(why) = include_target(&tree, "mise.toml", entry) {
                clean(&why);
            }
            let layout = resolve(&tree);
            for (_, includer) in layout.task_includers() {
                includer.include_refusals.iter().for_each(|why| clean(why));
            }
            if let Some(why) = layout.refusals("mise.toml") {
                clean(&why);
            }
            if let Err(why) = layout.monorepo_roots("", std::slice::from_ref(entry)) {
                clean(&why);
            }
        }
        // The refusal still says what was refused.
        let (_, why) = included_files(&tree_of(&[]), "", &entries[0]);
        assert_eq!(
            why.as_deref(),
            Some(
                "git::https://example.com/o/r.git//tasks.toml (credentials removed): not a literal local path"
            )
        );
    }

    /// A TOML task file two configurations include is a task file of each:
    /// mise run beside either reads its tasks as that configuration's and
    /// locks their tools in its lockfile. A task file's own includes name
    /// nothing.
    #[test]
    fn a_task_file_two_configurations_include_belongs_to_both() {
        let include = "[task_config]\nincludes = [\"../tasks.toml\"]\n";
        let tree = tree_of(&[
            ("a/mise.toml", include),
            ("b/mise.toml", include),
            (
                "tasks.toml",
                "[task_config]\nincludes = [\"more.toml\"]\n[build]\ntools = { jq = \"1.7.1\" }\n",
            ),
            ("more.toml", "[lint]\ntools = { uv = \"0.13.1\" }\n"),
        ]);
        let layout = resolve(&tree);
        let owners: Vec<&Membership> = layout.memberships("tasks.toml").iter().collect();
        assert_eq!(
            owners,
            [
                &Membership::TaskFile {
                    config: "a/mise.toml".into()
                },
                &Membership::TaskFile {
                    config: "b/mise.toml".into()
                },
            ]
        );
        assert_eq!(
            layout.lockfiles("tasks.toml", "jq"),
            BTreeSet::from(["a/mise.lock".to_owned(), "b/mise.lock".to_owned()])
        );
        assert!(layout.memberships("more.toml").is_empty());
        assert_eq!(
            layout
                .task_file_map(|_| true)
                .into_iter()
                .collect::<Vec<_>>(),
            [(
                "tasks.toml".to_owned(),
                BTreeSet::from(["a/mise.toml".to_owned(), "b/mise.toml".to_owned()])
            )]
        );
    }

    /// A file two configurations include locks a tool only where its
    /// declaration is live: one that overrides it, under any spelling of
    /// the tool, records its own declaration instead.
    #[test]
    fn an_included_tool_locks_only_where_it_is_live() {
        let tree = tree_of(&[
            (
                "a/mise.toml",
                "include = [\"../shared.toml\"]\n[tools]\nnodejs = \"20.0.0\"\n",
            ),
            ("b/mise.toml", "include = [\"../shared.toml\"]\n"),
            (
                "shared.toml",
                "[tools]\nnode = \"22.0.0\"\njq = \"1.7.1\"\n",
            ),
        ]);
        let layout = resolve(&tree);
        assert_eq!(
            layout.lockfiles("shared.toml", "node"),
            BTreeSet::from(["b/mise.lock".to_owned()])
        );
        assert_eq!(
            layout.lockfiles("shared.toml", "jq"),
            BTreeSet::from(["a/mise.lock".to_owned(), "b/mise.lock".to_owned()])
        );
        assert_eq!(
            layout
                .live_includers("shared.toml", "node")
                .collect::<Vec<_>>(),
            ["b/mise.toml"]
        );
    }

    /// Missing, escaping and symlinked config roots are not guessed at.
    #[test]
    fn monorepo_config_roots_fail_closed_when_not_reproducible() {
        for roots in [
            "[]",
            "[\"packages/missing\"]",
            "[\"../packages\"]",
            "[\"packages/**\"]",
        ] {
            let text = format!(
                "monorepo_root = true\n[monorepo]\nconfig_roots = {roots}\nlockfile = true\n"
            );
            let tree: BTreeMap<_, _> = [
                ("mise.toml", text.as_str()),
                ("packages/api/mise.toml", "[tools]\n"),
            ]
            .into_iter()
            .map(|(path, text)| (path.to_owned(), text.to_owned()))
            .collect();
            assert!(
                resolve(&tree).monorepo_refusal("mise.toml").is_some(),
                "{roots}"
            );
        }
        let tree = KindTree {
            files: [
                (
                    "mise.toml",
                    "monorepo_root = true\n[monorepo]\nconfig_roots = [\"packages\"]\nlockfile = true\n",
                ),
                ("mise.lock", ""),
            ]
            .into_iter()
            .map(|(path, text)| (path.to_owned(), text.to_owned()))
            .collect(),
            links: ["packages"].into_iter().map(str::to_owned).collect(),
        };
        assert!(
            resolve(&tree)
                .monorepo_refusal("mise.toml")
                .is_some_and(|why| why.contains("symlink"))
        );
    }
}
