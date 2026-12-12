//! Resolution of a repository's mise layout: includes, task files,
//! memberships, merge order, task templates and lockfile ownership, with
//! no I/O.

use crate::{keys, paths, tasks};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Component, Path},
};
use toml_edit::{Document, Value};

/// Every path of a repository tree, indexed once for the lookups resolution
/// makes: each file and symlink, and the directories they lie in.
/// Directories are the prefixes of those paths rather than entries of
/// their own.
#[derive(Clone, Debug, Default)]
pub struct Paths {
    /// Each file and symlink, and whether it is a symlink.
    entries: BTreeMap<String, bool>,
    /// Each directory below the root an entry lies in.
    dirs: BTreeSet<String>,
}

impl Paths {
    /// The index of `entries`, each a path and whether it is a symlink.
    pub fn new<S: Into<String>>(entries: impl IntoIterator<Item = (S, bool)>) -> Self {
        let entries: BTreeMap<String, bool> = entries
            .into_iter()
            .map(|(path, link)| (path.into(), link))
            .collect();
        let mut dirs = BTreeSet::new();
        for path in entries.keys() {
            let mut at = path.as_str();
            // A directory already indexed has its own parents indexed too.
            while let Some((parent, _)) = at.rsplit_once('/')
                && dirs.insert(parent.to_owned())
            {
                at = parent;
            }
        }
        Self { entries, dirs }
    }

    /// What `path` is.
    pub fn kind(&self, path: &str) -> EntryKind {
        match self.entries.get(path) {
            Some(true) => EntryKind::Link,
            Some(false) => EntryKind::File,
            None if path.is_empty() || self.dirs.contains(path) => EntryKind::Dir,
            None => EntryKind::Missing,
        }
    }

    /// Whether `path` is a file or symlink of the tree.
    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }

    /// The files and symlinks whose paths start with `prefix`, in path
    /// order.
    fn starting(&self, prefix: String) -> impl Iterator<Item = &str> + '_ {
        self.entries
            .range(prefix.clone()..)
            .map(|(path, _)| path.as_str())
            .take_while(move |path| path.starts_with(&prefix))
    }

    /// The files and symlinks below the directory `dir`, in path order:
    /// every one for the root, `""`.
    pub fn below<'a>(&'a self, dir: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.starting(if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        })
    }

    /// Every directory of the tree, the root (`""`) first.
    fn dirs(&self) -> impl Iterator<Item = &str> {
        std::iter::once("").chain(self.dirs.iter().map(String::as_str))
    }
}

/// A repository tree as the resolver sees it: its paths, and the text of
/// the paths already read. A path without text is unknown to the layout,
/// never implicitly empty. Resolution reads the paths only through `kind`
/// and `below`, which a tree may answer for paths its index lacks.
pub trait Tree {
    /// The index of the tree's paths.
    fn paths(&self) -> &Paths;
    /// The text already read at `path`, if any.
    fn text(&self, path: &str) -> Option<&str>;
    /// What `path` is in the tree.
    fn kind(&self, path: &str) -> EntryKind {
        self.paths().kind(path)
    }
    /// The files and symlinks below the directory `dir`, in path order:
    /// every one for the root, `""`.
    fn below(&self, dir: &str) -> Vec<&str> {
        self.paths().below(dir).collect()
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

/// What one include entry must end at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Final {
    File,
    FileOrDir,
}

/// Why a path an include entry names cannot be followed through the tree.
/// Each path it holds is the one reached so far, which comes from the entry
/// and may hold a secret: it shows as `shown` gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PathError {
    /// An absolute or home path, or one with a backslash.
    Outside,
    /// A `..` above the repository.
    Leaves,
    /// A symlink on the path.
    Symlink(String),
    /// A file where a directory must be.
    NotDirectory(String),
    /// Nothing at the path.
    Missing(String),
    /// A directory where a file must be.
    Directory(String),
    /// A trailing slash on a path that must name a file.
    NoFile(String),
    /// Anything else the path is.
    Other(String, EntryKind),
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Outside => write!(f, "a path outside the repository"),
            Self::Leaves => write!(f, "a path that leaves the repository"),
            Self::Symlink(at) => write!(f, "a symlink at {}", shown(at)),
            Self::NotDirectory(at) => write!(f, "{}, which is a file, not a directory", shown(at)),
            Self::Missing(at) => write!(f, "{}, which is missing", shown(at)),
            Self::Directory(at) => write!(f, "{}, which is a directory", shown(at)),
            Self::NoFile(at) => write!(f, "{}, which is no file", shown(at)),
            Self::Other(at, kind) => write!(f, "{}, which is {kind:?}", shown(at)),
        }
    }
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
) -> Result<String, PathError> {
    if include.starts_with(['/', '~']) || include.contains('\\') {
        return Err(PathError::Outside);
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
                        EntryKind::Link => return Err(PathError::Symlink(current)),
                        EntryKind::File => return Err(PathError::NotDirectory(current)),
                        EntryKind::Missing => return Err(PathError::Missing(current)),
                    }
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if current.is_empty() {
                    return Err(PathError::Leaves);
                }
                current = current
                    .rsplit_once('/')
                    .map_or("", |(parent, _)| parent)
                    .to_owned();
            }
            Component::RootDir | Component::Prefix(_) => return Err(PathError::Outside),
        }
    }
    match (tree.kind(&current), final_kind, trailing) {
        (EntryKind::Link, _, _) => Err(PathError::Symlink(current)),
        (EntryKind::File, _, false) | (EntryKind::Dir, Final::FileOrDir, _) => Ok(current),
        (EntryKind::Dir, Final::File, false) => Err(PathError::Directory(current)),
        (_, Final::File, true) => Err(PathError::NoFile(current)),
        (EntryKind::Missing, _, _) => Err(PathError::Missing(current)),
        (kind, _, _) => Err(PathError::Other(current, kind)),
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

/// A task include compiled once for a fetch round. The candidate itself
/// supplies its parent directories while the tree is still incomplete.
pub struct TaskInclude {
    directory: String,
    entry: String,
    glob: Option<TaskGlob>,
}

struct TaskGlob {
    prefix: String,
    matcher: globset::GlobMatcher,
    below: globset::GlobMatcher,
}

impl TaskGlob {
    fn new(directory: &str, entry: &str) -> Result<Self, String> {
        // Only leading parents can be resolved before expanding a glob.
        if Path::new(entry)
            .components()
            .skip_while(|part| matches!(part, Component::ParentDir | Component::CurDir))
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err("a glob with `..` after a named folder".into());
        }
        let pattern =
            join_lexical(directory, entry).ok_or_else(|| PathError::Leaves.to_string())?;
        let literal = pattern.split(['*', '?', '[']).next().unwrap_or("");
        let prefix = literal.rsplit_once('/').map_or("", |(prefix, _)| prefix);
        let compile = |pattern: &str| {
            globset::GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map(|glob| glob.compile_matcher())
                .map_err(|_| "a glob the Count does not read".to_owned())
        };
        Ok(Self {
            prefix: prefix.to_owned(),
            matcher: compile(&pattern)?,
            // A directory matched by the glob is walked too.
            below: compile(&format!("{pattern}/**"))?,
        })
    }

    fn matches(&self, path: &str) -> bool {
        path.ends_with(".toml")
            && (self.matcher.is_match(path) || self.below.is_match(path))
            && !path.split('/').any(|part| part.starts_with('.'))
            && !paths::walk_config(path)
    }
}

impl TaskInclude {
    pub fn new(directory: &str, entry: &str) -> Result<Self, String> {
        if templated(entry) || entry.contains("://") || entry.contains("::") {
            return Err("not a literal local path".into());
        }
        let glob = globbed(entry)
            .then(|| TaskGlob::new(directory, entry))
            .transpose()?;
        Ok(Self {
            directory: directory.into(),
            entry: entry.into(),
            glob,
        })
    }

    /// Whether this single file is wanted, without enumerating its siblings.
    pub fn matches(&self, tree: &impl Tree, path: &str) -> bool {
        if let Some(glob) = &self.glob {
            // A candidate below the literal prefix proves it is a directory.
            return glob.matches(path);
        }
        let Ok(root) = join_tree(tree, &self.directory, &self.entry, Final::FileOrDir) else {
            return false;
        };
        if root == path {
            return path.ends_with(".toml");
        }
        walked_task(&root, path)
    }
}

/// A directory walk skips configuration files and hidden components below
/// the named directory. File tasks need no TOML classification.
fn walked_task(root: &str, path: &str) -> bool {
    paths::walked(root, path).is_some() && (!path.ends_with(".toml") || !paths::walk_config(path))
}

/// The TOML files in `tree` that `include` names and why an entry cannot
/// be followed faithfully.
pub fn included_files(
    tree: &impl Tree,
    directory: &str,
    include: &str,
) -> (Vec<String>, Option<String>) {
    let refuse = |why: String| (Vec::new(), Some(format!("{}: {why}", shown(include))));
    let entry = match TaskInclude::new(directory, include) {
        Ok(entry) => entry,
        Err(why) => return refuse(why),
    };
    if let Some(glob) = entry.glob {
        // Only the complete folders before the first glob must exist.
        let mut check = String::new();
        for part in glob.prefix.split('/').filter(|part| !part.is_empty()) {
            if !check.is_empty() {
                check.push('/');
            }
            check.push_str(part);
            match tree.kind(&check) {
                EntryKind::Dir => {}
                EntryKind::Link => return refuse(PathError::Symlink(check).to_string()),
                _ => return refuse(format!("{}, which is no directory", shown(&check))),
            }
        }
        let files = tree
            .below(&glob.prefix)
            .into_iter()
            .filter(|path| glob.matches(path) && tree.kind(path) == EntryKind::File)
            .map(str::to_owned)
            .collect();
        return (files, None);
    }
    match join_tree(tree, directory, include, Final::FileOrDir) {
        Ok(root) => {
            let mut out = Vec::new();
            if tree.kind(&root) == EntryKind::File {
                if root.ends_with(".toml") {
                    out.push(root);
                }
            } else {
                out.extend(
                    tree.below(&root)
                        .into_iter()
                        .filter(|path| path.ends_with(".toml") && walked_task(&root, path))
                        .map(str::to_owned),
                );
                out.sort_by_key(|path| (path.matches('/').count(), path.clone()));
            }
            (out, None)
        }
        Err(why @ (PathError::Symlink(_) | PathError::Leaves)) => refuse(why.to_string()),
        // Missing components or a file in place of a directory match nothing.
        Err(_) => (Vec::new(), None),
    }
}

/// The task files a configuration rooted at `directory` reads from `tree`,
/// and why one of its explicit includes cannot be followed faithfully.
pub fn task_files_of(
    tree: &impl Tree,
    directory: &str,
    includes: Option<&[String]>,
) -> (BTreeSet<String>, Vec<String>) {
    let mut out = BTreeSet::new();
    let below = |root: &str, tomls: bool, out: &mut BTreeSet<String>| {
        out.extend(
            tree.below(root)
                .into_iter()
                .filter(|path| {
                    (tomls || !path.ends_with(".toml"))
                        && tree.kind(path) == EntryKind::File
                        && paths::walked(root, path).is_some()
                })
                .map(str::to_owned),
        );
    };
    let mut refusals = Vec::new();
    match includes {
        Some(includes) => {
            for include in includes {
                if !globbed(include)
                    && let Ok(root) = join_tree(tree, directory, include, Final::FileOrDir)
                    && tree.kind(&root) == EntryKind::Dir
                {
                    below(&root, false, &mut out);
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
                    below(&root, true, &mut out);
                }
            }
        }
    }
    (out, refusals)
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
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    join_tree(tree, folder, include, Final::File).or_else(|why| refuse(&why.to_string()))
}

/// The `include` entries of a configuration document in the order written:
/// mise takes one string or a list of strings (`deserialize_arr`), and
/// anything else it refuses (`None`). No entries without the key.
fn include_values(doc: &toml_edit::Table) -> Option<Vec<&str>> {
    let Some(include) = doc.get("include") else {
        return Some(Vec::new());
    };
    match include.as_value() {
        Some(Value::String(one)) => Some(vec![one.value().as_str()]),
        Some(Value::Array(many)) => many.iter().map(Value::as_str).collect(),
        _ => None,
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

/// How mise merges the `[tools]` of a configuration and the files it names
/// in `include`: `layers` holds each layer's tool names, the configuration's
/// own first, then the included files from the last written to the first.
/// The first layer that declares a tool's lock key is the one mise keeps,
/// whatever the Count makes of that declaration; two spellings in one layer
/// both stay, as mise reads them together. Gives, for each layer, the lock
/// keys the layers before it declare, which its own declarations of those
/// tools do not override.
pub fn shadowed<'a, L>(layers: impl IntoIterator<Item = L>) -> Vec<BTreeSet<String>>
where
    L: IntoIterator<Item = &'a str>,
{
    let mut declared = BTreeSet::new();
    layers
        .into_iter()
        .map(|names| {
            let above = declared.clone();
            declared.extend(names.into_iter().map(crate::lock_key));
            above
        })
        .collect()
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
        let mut roots = vec![config.root.as_str(), config.owner_root.as_str()];
        roots.sort_unstable();
        roots.dedup();
        for root in roots {
            out.task_files
                .extend(task_files_of(tree, root, Some(includes)).0);
        }
    }
    out
}

/// What one parsed TOML document contributes to the layout.
struct DocumentLayout {
    /// The names its `[tools]` table declares.
    tools: Vec<String>,
    /// The key mise refuses when the document is an included file.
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
    monorepo_root: Option<bool>,
    monorepo_lockfile: Option<bool>,
    monorepo_config_roots: Option<Vec<String>>,
}

/// A TOML file that may include task files.
pub struct TaskIncluder {
    /// The task files it names in the tree.
    pub files: BTreeSet<String>,
    /// Whether the file is unreadable or does not parse.
    pub broken: bool,
    /// Why its explicit task includes cannot be followed faithfully.
    pub include_refusals: Vec<String>,
}

/// How a file belongs to a configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Membership {
    /// The configuration names the file in top-level `include`. `shadowed`
    /// is the set of the file's tool declarations overridden by the
    /// configuration or a later include (`shadowed`).
    Fragment {
        config: String,
        shadowed: BTreeSet<String>,
    },
    /// The configuration reads the file as a TOML task file or file task.
    TaskFile { config: String },
}

/// A task that names a template in `extends`.
struct Extends {
    /// The template, as written.
    template: String,
    /// The lock keys of the tools the task declares itself.
    direct: BTreeSet<String>,
}

/// A task template a configuration defines.
struct Template {
    /// The lock keys of its tools.
    tools: BTreeSet<String>,
    /// Whether it extends another template.
    chains: bool,
}

/// One template tool tasks use: the configuration that defines the
/// template, the template's name as written, and the tool's lock key.
pub type TemplateKey = (String, String, String);

/// Where the tasks that use one template tool run.
#[derive(Default)]
pub struct TemplateUse {
    /// The lockfiles of every task that uses it.
    pub lockfiles: BTreeSet<String>,
    /// The configurations whose tasks use it, which mise installs it for.
    pub tasks: BTreeSet<String>,
    /// Why the Count does not follow it.
    pub refusal: Option<String>,
}

/// The template tools tasks use, the files whose tasks name a template
/// nothing defines, and the names of the templates another template
/// extends.
pub struct Templates {
    pub uses: BTreeMap<TemplateKey, TemplateUse>,
    pub missing: BTreeSet<String>,
    pub chained: BTreeSet<String>,
}

/// The resolved layout of a tree.
pub struct Layout {
    documents: BTreeMap<String, DocumentLayout>,
    /// Why a file with text does not parse as TOML.
    parse_errors: BTreeMap<String, String>,
    /// Every configuration-shaped file, including local and `.miserc.toml`
    /// files. Which of them a consumer follows is its own decision.
    configs: BTreeMap<String, ConfigLayout>,
    includers: BTreeMap<String, TaskIncluder>,
    memberships: BTreeMap<String, Vec<Membership>>,
    /// The directories each monorepo root's `config_roots` names, by the
    /// configuration that declares it, or why the Count does not reproduce
    /// them.
    monorepo_roots: BTreeMap<String, Result<BTreeSet<String>, String>>,
    /// The tasks that extend a template, by the file that declares them: a
    /// configuration's inline tasks, or a task file's.
    config_extends: BTreeMap<String, Vec<Extends>>,
    file_extends: BTreeMap<String, Vec<Extends>>,
    /// The templates each configuration defines, by name.
    templates: BTreeMap<String, BTreeMap<String, Template>>,
    /// The names of the templates a template extends.
    chain_targets: BTreeSet<String>,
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

    /// Why `path`, which has text, does not parse as TOML.
    pub fn parse_error(&self, path: &str) -> Option<&str> {
        self.parse_errors.get(path).map(String::as_str)
    }

    /// The task includer at `path`: a TOML file that may include task files.
    pub fn task_includer(&self, path: &str) -> Option<&TaskIncluder> {
        self.includers.get(path)
    }

    /// The memberships of `path`: the configurations that include it, as a
    /// fragment, a TOML task file or a file task.
    pub fn memberships(&self, path: &str) -> &[Membership] {
        self.memberships.get(path).map_or(&[], Vec::as_slice)
    }

    /// The configurations that name `path` in top-level `include`.
    pub fn includers<'a>(&'a self, path: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.memberships(path)
            .iter()
            .filter_map(|member| match member {
                Membership::Fragment { config, .. } => Some(config.as_str()),
                Membership::TaskFile { .. } => None,
            })
    }

    /// The configurations that read `path` as a task file.
    pub fn task_configs<'a>(&'a self, path: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.memberships(path)
            .iter()
            .filter_map(|member| match member {
                Membership::TaskFile { config } => Some(config.as_str()),
                Membership::Fragment { .. } => None,
            })
    }

    /// The files the configuration at `config` names in `include` that the
    /// Count follows, in the order written.
    pub fn included<'a>(&'a self, config: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.configs
            .get(config)
            .into_iter()
            .flat_map(|layout| layout.includes.iter().flatten())
            .map(String::as_str)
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

    /// The files extraction reads as part of a configuration that names
    /// them in `include`, among the configurations `include` admits, each
    /// with the lock keys of its declarations every such configuration
    /// shadows. A `.miserc.toml` includes nothing, and a file mise also
    /// loads by name stays configuration.
    pub fn fragments(&self, include: impl Fn(&str) -> bool) -> BTreeMap<String, BTreeSet<String>> {
        let mut out = BTreeMap::new();
        for (path, members) in &self.memberships {
            if paths::loaded_by_name(path) {
                continue;
            }
            let mut dead: Option<BTreeSet<String>> = None;
            for member in members {
                let Membership::Fragment { config, shadowed } = member else {
                    continue;
                };
                if paths::miserc(config) || !include(config) {
                    continue;
                }
                // A declaration is dead only where every configuration
                // that includes the file shadows it.
                match &mut dead {
                    Some(dead) => dead.retain(|key| shadowed.contains(key)),
                    None => dead = Some(shadowed.clone()),
                }
            }
            if let Some(dead) = dead {
                out.insert(path.clone(), dead);
            }
        }
        out
    }

    /// Why `config`'s `include` fails every tool it governs: an entry the
    /// Count does not follow, or a file he cannot read or parse, or that
    /// mise refuses to include, in which case it refuses `config` too.
    pub fn refusals(&self, config: &str) -> Option<String> {
        if paths::miserc(config) {
            return None;
        }
        self.configs.get(config)?.includes.iter().find_map(|named| {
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

    /// The monorepo roots `config` lies in, each with the configuration
    /// that declares it, shallowest first.
    fn monorepo_roots_of(&self, config: &str) -> Vec<(&str, &str, &ConfigLayout)> {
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
        applicable
    }

    /// The monorepo root whose shared lockfile `config` writes, when the
    /// nearest root above it enables monorepo lockfiles. With
    /// `[monorepo] lockfile` unset, mise 2026.12 keeps colocated lockfiles;
    /// the default flips only in 2027.6.
    fn monorepo_root(&self, config: &str) -> Option<(&str, &str)> {
        let (root, declaring, layout) = self.monorepo_roots_of(config).pop()?;
        (layout.monorepo_lockfile == Some(true)).then_some((root, declaring))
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
    fn listed_roots(
        index: &Paths,
        configs: &BTreeMap<String, ConfigLayout>,
        root: &str,
        patterns: &[String],
    ) -> Result<BTreeSet<String>, String> {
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
            // Resolve dot components and separators before matching either
            // kind of entry against the repository's directory names.
            let full = join_lexical(root, pattern).expect("relative path without parents");
            let mut candidates = BTreeSet::new();
            if pattern.contains('*') {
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
                candidates.extend(
                    index
                        .dirs()
                        .filter(|dir| matcher.is_match(dir))
                        .map(str::to_owned),
                );
            } else {
                candidates.insert(full);
            }
            for candidate in candidates {
                // Rebuild the path component by component: every prefix must
                // be a real directory, never a symlink or file.
                let mut prefix = String::new();
                for part in candidate.split('/').filter(|part| !part.is_empty()) {
                    prefix = if prefix.is_empty() {
                        part.to_owned()
                    } else {
                        format!("{prefix}/{part}")
                    };
                    match index.kind(&prefix) {
                        EntryKind::Dir => {}
                        EntryKind::Link => {
                            return Err(format!(
                                "config root {} passes through symlink {}, which the Count does not follow",
                                shown(&candidate),
                                shown(&prefix)
                            ));
                        }
                        EntryKind::File => {
                            return Err(format!(
                                "config root {} passes through file {}",
                                shown(&candidate),
                                shown(&prefix)
                            ));
                        }
                        EntryKind::Missing => {
                            return Err(format!("config root {} is missing", shown(&candidate)));
                        }
                    }
                }
                let has_config = configs.keys().any(|path| {
                    paths::config_root(path).map(|root| root.trim_end_matches('/'))
                        == Some(candidate.as_str())
                });
                let has_tasks = [".mise/tasks", "mise-tasks"].iter().any(|tasks| {
                    index
                        .starting(format!("{candidate}/{tasks}/"))
                        .next()
                        .is_some()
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
        let applicable = self.monorepo_roots_of(config);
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
        if paths::config_env(declaring).is_some() || paths::local_config(leaf) {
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
        let roots = match self.monorepo_roots.get(*declaring) {
            Some(Ok(roots)) => roots,
            Some(Err(why)) => return refuse(format!("{declaring}: {why}")),
            None => unreachable!("resolve lists the config roots of every monorepo lockfile"),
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
        self.task_configs(path)
            .chain(self.live_includers(path, key))
            .chain([path])
            .filter(|config| paths::tools_file(config))
            .filter_map(|config| self.config_lockfile(config))
            .collect()
    }

    /// The template tools the tasks extending a template use: each task,
    /// inline or in a task file, as each configuration that reads it reads
    /// it, takes the tools of the template its configuration's root or the
    /// nearest folder above it defines, and locks them where it locks its
    /// own.
    pub fn templates(&self) -> Templates {
        let mut out = Templates {
            uses: BTreeMap::new(),
            missing: BTreeSet::new(),
            chained: self.chain_targets.clone(),
        };
        // Inline tasks first, then each task file as each configuration
        // that reads it reads it.
        let inline = self
            .config_extends
            .iter()
            .map(|(config, extends)| (config.as_str(), config.as_str(), extends));
        let files = self.file_extends.iter().flat_map(|(file, extends)| {
            self.task_configs(file)
                .map(move |config| (config, file.as_str(), extends))
        });
        for (task_config, task_file, extends) in inline.chain(files) {
            let task_root = self
                .configs
                .get(task_config)
                .map_or("", |config| config.root.trim_end_matches('/'));
            // Relocking a base lockfile runs without MISE_ENV. An environment
            // lockfile sees that environment's overrides and the base layer.
            let env = paths::config_env(task_config);
            let mut candidates: Vec<_> = self
                .templates
                .iter()
                .filter_map(|(path, templates)| {
                    let own = paths::config_env(path);
                    let root = &self.configs[path].root;
                    (paths::tools_file(path)
                        && own.is_none_or(|own| Some(own) == env)
                        && Path::new(task_root).starts_with(root))
                    .then_some(((root.len(), own.is_some()), path, templates))
                })
                .collect();
            // The closest directory wins, then the environment within it.
            candidates.sort_by_key(|(priority, ..)| std::cmp::Reverse(*priority));
            for Extends { template, direct } in extends {
                let Some((file, defined)) = candidates.iter().find_map(|(_, path, templates)| {
                    templates.get(template).map(|defined| (*path, defined))
                }) else {
                    out.missing.insert(task_file.to_owned());
                    continue;
                };
                for tool in defined.tools.difference(direct) {
                    let used = out
                        .uses
                        .entry((file.clone(), template.clone(), tool.clone()))
                        .or_default();
                    if defined.chains {
                        used.refusal = Some(
                            "the task template extends another template, a chain the Count does not reproduce"
                                .to_owned(),
                        );
                    } else if let Some(why) = self.monorepo_refusal(task_config) {
                        // The template's tools lock where the extending
                        // task's do, which is nowhere the Count can name.
                        used.refusal = Some(why);
                    }
                    used.lockfiles.extend(self.config_lockfile(task_config));
                    used.tasks.insert(task_config.to_owned());
                }
            }
        }
        out
    }
}

/// The lock keys of the tools a task or template declares itself.
fn direct_keys(task: &dyn toml_edit::TableLike) -> BTreeSet<String> {
    task.get("tools")
        .and_then(|tools| tools.as_table_like())
        .into_iter()
        .flat_map(|tools| tools.iter().map(|(name, _)| crate::lock_key(name)))
        .collect()
}

/// The tasks among `tasks` that extend a template they name literally.
fn extends<'a>(tasks: impl IntoIterator<Item = (&'a str, &'a toml_edit::Item)>) -> Vec<Extends> {
    tasks
        .into_iter()
        .filter_map(|(_, item)| {
            let task = item.as_table_like()?;
            let template = task.get("extends")?.as_str()?;
            (!templated(template)).then(|| Extends {
                template: template.to_owned(),
                direct: direct_keys(task),
            })
        })
        .collect()
}

/// The task a file task's `#MISE` header makes, its entries merged as mise
/// merges them, or none when an entry does not parse, which makes mise
/// refuse every task. A `tools` mise refuses is dropped whole; `extends`
/// stays.
fn file_task_header(text: &str) -> Option<toml_edit::Table> {
    let entries = tasks::task_header_entries(text)
        .iter()
        .map(|entry| entry.toml.parse::<toml_edit::DocumentMut>())
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let mut header = tasks::merged_header(entries.iter().map(|doc| doc.as_table()));
    if tasks::header_refusal(&header).is_some() {
        header.remove("tools");
    }
    Some(header)
}

/// Resolve `tree` into its mise layout, reading and parsing each file once.
pub fn resolve(tree: &impl Tree) -> Layout {
    let all = tree.below("");
    let text_of = |path: &str| {
        (tree.kind(path) != EntryKind::Link)
            .then(|| tree.text(path))
            .flatten()
    };
    let mut docs: BTreeMap<&str, Document<&str>> = BTreeMap::new();
    let mut parse_errors = BTreeMap::new();
    // Each file is parsed once, the first time a pass asks for it.
    let mut parse = |docs: &mut BTreeMap<_, _>, path| {
        if docs.contains_key(path) || parse_errors.contains_key(path) {
            return;
        }
        let Some(text) = text_of(path) else { return };
        match Document::parse(text) {
            Ok(doc) => {
                docs.insert(path, doc);
            }
            Err(e) => {
                parse_errors.insert(path.to_owned(), e.to_string());
            }
        }
    };
    let mut configs = BTreeMap::new();
    let mut templates = BTreeMap::new();
    let mut chain_targets = BTreeSet::new();
    let mut config_extends = BTreeMap::new();

    // Configurations first: their includes decide which non-`.toml` paths
    // are TOML fragments worth parsing.
    for path in all.iter().copied().filter(|path| paths::config_file(path)) {
        parse(&mut docs, path);
        let doc = docs.get(path).map(|doc| doc.as_table());
        let entries = doc.map(include_values);
        let includes = match &entries {
            None => Vec::new(),
            Some(Some(entries)) => entries
                .iter()
                .map(|entry| include_target(tree, path, entry))
                .collect(),
            Some(None) => vec![Err(format!(
                "{path} sets `include` to something other than a list of paths"
            ))],
        };
        if let Some(tasks) = doc
            .and_then(|doc| doc.get("tasks"))
            .and_then(|item| item.as_table_like())
        {
            let found = extends(tasks.iter());
            if !found.is_empty() {
                config_extends.insert(path.to_owned(), found);
            }
        }
        if let Some(defined) = doc
            .and_then(|doc| doc.get("task_templates"))
            .and_then(|item| item.as_table_like())
        {
            let mut mine = BTreeMap::new();
            for (name, item) in defined.iter().filter(|(name, _)| !templated(name)) {
                let target = item.get("extends");
                chain_targets.extend(target.and_then(toml_edit::Item::as_str).map(str::to_owned));
                mine.insert(
                    name.to_owned(),
                    Template {
                        tools: item.as_table_like().map(direct_keys).unwrap_or_default(),
                        chains: target.is_some(),
                    },
                );
            }
            templates.insert(path.to_owned(), mine);
        }
        configs.insert(
            path.to_owned(),
            ConfigLayout {
                root: paths::config_root(path).unwrap_or_default().to_owned(),
                owner_root: paths::owner_root(path).unwrap_or_default().to_owned(),
                include_entries: entries
                    .flatten()
                    .unwrap_or_default()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                includes,
                task_includes: doc.and_then(task_includes),
                monorepo_root: doc.and_then(|doc| {
                    doc.get("monorepo_root")
                        .or_else(|| doc.get("experimental_monorepo_root"))?
                        .as_bool()
                }),
                monorepo_lockfile: doc
                    .and_then(|doc| doc.get("monorepo")?.get("lockfile")?.as_bool()),
                monorepo_config_roots: doc.and_then(|doc| {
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
    let index = tree.paths();
    let fragments: BTreeSet<&str> = configs
        .values()
        .flat_map(|config| config.includes.iter().flatten())
        .map(String::as_str)
        .filter(|path| index.contains(path))
        .collect();

    let mut documents = BTreeMap::new();
    let mut includers = BTreeMap::new();
    for path in all.iter().copied() {
        if !path.ends_with(".toml") && !fragments.contains(path) {
            continue;
        }
        parse(&mut docs, path);
        let doc = docs.get(path);
        if let Some(doc) = doc {
            documents.insert(
                path.to_owned(),
                DocumentLayout {
                    tools: doc
                        .get("tools")
                        .and_then(|tools| tools.as_table_like())
                        .map(|tools| tools.iter().map(|(name, _)| name.to_owned()).collect())
                        .unwrap_or_default(),
                    fragment_refusal: keys::fragment_refusal(doc.as_table()).map(str::to_owned),
                },
            );
        }

        // Only a TOML file can be a configuration that includes task files.
        // Nor can a TOML file in a task directory that is no configuration's
        // name: mise reads it as a task file, if a configuration does.
        if path.ends_with(".toml") && (paths::config_file(path) || !paths::in_task_directory(path))
        {
            let includes = doc.and_then(|doc| task_includes(doc.as_table()));
            // Without includes, only a configuration reads mise's default task
            // directories.
            let reads = includes.is_some() || paths::config_file(path);
            // A configuration in a folder (`.config/mise/mise.toml`) reads its
            // includes and task directories from the folder it configures.
            let directory = paths::config_root(path)
                .unwrap_or_else(|| path.rsplit_once('/').map_or("", |(directory, _)| directory));
            let (files, include_refusals) = if doc.is_none() || !reads {
                (BTreeSet::new(), Vec::new())
            } else {
                task_files_of(tree, directory, includes.as_deref())
            };
            includers.insert(
                path.to_owned(),
                TaskIncluder {
                    files,
                    broken: doc.is_none(),
                    include_refusals,
                },
            );
        }
    }

    // Top-level include memberships, with the shadowing each configuration
    // applies in isolation: a file included twice takes the place of its
    // last mention, which shadows least. `fragments` applies the
    // cross-configuration intersection extraction uses.
    let declared = |path: &str| {
        documents
            .get(path)
            .into_iter()
            .flat_map(|doc: &DocumentLayout| doc.tools.iter().map(String::as_str))
    };
    let mut memberships: BTreeMap<String, Vec<Membership>> = BTreeMap::new();
    for (config, layout) in &configs {
        let named: Vec<&str> = layout
            .includes
            .iter()
            .flatten()
            .rev()
            .map(String::as_str)
            .filter(|fragment| index.contains(fragment))
            .collect();
        let layers = shadowed(
            std::iter::once(declared(config))
                .chain(named.iter().map(|fragment| declared(fragment))),
        );
        let mut seen: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (fragment, shadowed) in named.into_iter().zip(layers.into_iter().skip(1)) {
            seen.entry(fragment).or_insert(shadowed);
        }
        for (fragment, shadowed) in seen {
            memberships
                .entry(fragment.to_owned())
                .or_default()
                .push(Membership::Fragment {
                    config: config.clone(),
                    shadowed,
                });
        }
    }
    let monorepo_roots = configs
        .iter()
        .filter_map(|(path, config)| {
            let patterns = config.monorepo_config_roots.as_ref()?;
            (config.monorepo_root == Some(true)
                && config.monorepo_lockfile == Some(true)
                && !patterns.is_empty())
            .then(|| {
                (
                    path.clone(),
                    Layout::listed_roots(index, &configs, &config.root, patterns),
                )
            })
        })
        .collect();
    let mut layout = Layout {
        documents,
        parse_errors,
        configs,
        includers,
        memberships,
        monorepo_roots,
        config_extends,
        file_extends: BTreeMap::new(),
        templates,
        chain_targets,
    };
    for (task_file, configs) in layout.task_file_map(|_| true) {
        // The tasks the file declares: a TOML task file's top-level tables,
        // or a file task's header entries merged as mise merges them.
        let found = if task_file.ends_with(".toml") {
            docs.get(task_file.as_str())
                .map(|doc| extends(doc.iter()))
                .unwrap_or_default()
        } else {
            text_of(&task_file)
                .and_then(file_task_header)
                .map(|header| extends([("", &toml_edit::Item::Table(header))]))
                .unwrap_or_default()
        };
        if !found.is_empty() {
            layout.file_extends.insert(task_file.clone(), found);
        }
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

    /// A tree whose files are all read, and whose `links` are symlinks.
    struct Files {
        paths: Paths,
        texts: BTreeMap<String, String>,
    }
    impl Files {
        fn new<'a>(texts: impl IntoIterator<Item = (&'a str, &'a str)>, links: &[&str]) -> Self {
            let texts: BTreeMap<String, String> = texts
                .into_iter()
                .map(|(path, text)| (path.to_owned(), text.to_owned()))
                .collect();
            Self {
                paths: Paths::new(
                    texts
                        .keys()
                        .map(|path| (path.clone(), false))
                        .chain(links.iter().map(|link| ((*link).to_owned(), true))),
                ),
                texts,
            }
        }
    }
    impl Tree for Files {
        fn paths(&self) -> &Paths {
            &self.paths
        }
        fn text(&self, path: &str) -> Option<&str> {
            self.texts.get(path).map(String::as_str)
        }
    }

    fn tree_of(files: &[(&str, &str)]) -> Files {
        Files::new(files.iter().copied(), &[])
    }

    fn empty(paths: &[&str]) -> Files {
        Files::new(paths.iter().map(|path| (*path, "")), &[])
    }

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
        let tree = empty(&paths);
        let found = |directory: &str, include: &str| included_files(&tree, directory, include).0;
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
        let tree = empty(&paths);
        let found = |directory: &str, include: &str| included_files(&tree, directory, include).0;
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
            included_files(&empty(&paths), "", "tasks").0,
            [
                "tasks/build.toml",
                "tasks/mise.prod.toml",
                "tasks/mise/tools.toml",
                "tasks/sub/mise/config.toml",
            ]
        );
    }

    /// Includes resolve like the filesystem: a file cannot be an
    /// intermediate directory, a trailing slash cannot make it one, and a
    /// symlink on the path refuses rather than resolving lexically.
    #[test]
    fn includes_follow_tree_entry_kinds_not_lexical_paths() {
        let tree = Files::new(
            ["file.toml", "x.toml", "dir/x.toml"].map(|path| (path, "")),
            &["link"],
        );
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
        let tree = tree_of(&[
            ("mise.toml", root),
            ("packages/api/mise.toml", "[tools]\n"),
            ("packages/web/mise.toml", "[tools]\n"),
            ("other/mise.toml", "[tools]\n"),
        ]);
        let layout = resolve(&tree);
        assert_eq!(layout.monorepo_refusal("mise.toml"), None);
        assert_eq!(layout.monorepo_refusal("packages/api/mise.toml"), None);
        assert!(
            layout
                .monorepo_refusal("other/mise.toml")
                .is_some_and(|why| why.contains("outside its config_roots"))
        );
    }

    #[test]
    fn dot_relative_globs_resolve_from_the_monorepo_root() {
        let tree = tree_of(&[
            (
                "app/mise.toml",
                "monorepo_root = true\n[monorepo]\nconfig_roots = [\"./packages/*\"]\nlockfile = true\n",
            ),
            ("app/packages/api/mise.toml", "[tools]\n"),
        ]);
        let layout = resolve(&tree);
        let project = "app/packages/api/mise.toml";
        assert_eq!(layout.monorepo_refusal(project), None);
        assert_eq!(
            layout.config_lockfile(project).as_deref(),
            Some("app/mise.lock")
        );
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
            for includer in layout.includers.values() {
                includer.include_refusals.iter().for_each(|why| clean(why));
            }
            if let Some(why) = layout.refusals("mise.toml") {
                clean(&why);
            }
            if let Err(why) = Layout::listed_roots(
                &tree.paths,
                &layout.configs,
                "",
                std::slice::from_ref(entry),
            ) {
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
            let tree = tree_of(&[
                ("mise.toml", text.as_str()),
                ("packages/api/mise.toml", "[tools]\n"),
            ]);
            assert!(
                resolve(&tree).monorepo_refusal("mise.toml").is_some(),
                "{roots}"
            );
        }
        let tree = Files::new(
            [
                (
                    "mise.toml",
                    "monorepo_root = true\n[monorepo]\nconfig_roots = [\"packages\"]\nlockfile = true\n",
                ),
                ("mise.lock", ""),
            ],
            &["packages"],
        );
        assert!(
            resolve(&tree)
                .monorepo_refusal("mise.toml")
                .is_some_and(|why| why.contains("symlink"))
        );
    }
}
