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

/// The TOML files in `paths` that `include` names for a config in `directory`.
/// mise accepts a file, a glob such as `tasks/*.toml`, or a directory, whose
/// TOML files at any depth are task files, and `.` is the repository root. A
/// directory walk skips hidden files and what mise reads as configuration
/// (`walk_config`). A path that leaves the repository names nothing.
pub fn included_files<'a>(
    directory: &str,
    include: &str,
    paths: impl Iterator<Item = &'a str>,
) -> Vec<&'a str> {
    let Some(pattern) = join_lexical(directory, include) else {
        return Vec::new();
    };
    let below = if pattern.is_empty() {
        "**".to_owned()
    } else {
        format!("{pattern}/**")
    };
    let matcher = |glob: &str| {
        globset::GlobBuilder::new(glob)
            .literal_separator(true)
            .build()
            .ok()
            .map(|glob| glob.compile_matcher())
    };
    let (Some(file), Some(directory)) = (matcher(&pattern), matcher(&below)) else {
        return Vec::new();
    };
    // mise's walk prunes hidden directories as well as hidden files.
    let configuration = |path: &str| {
        let below = path
            .strip_prefix(pattern.as_str())
            .map_or(path, |below| below.trim_start_matches('/'));
        below.split('/').any(|part| part.starts_with('.')) || paths::walk_config(below)
    };
    paths
        .filter(|path| {
            path.ends_with(".toml")
                && (*path == pattern
                    || ((file.is_match(path) || directory.is_match(path)) && !configuration(path)))
        })
        .collect()
}

/// The task files a configuration rooted at `directory` reads from `paths`:
/// with `includes`, the TOML files `included_files` finds and every other
/// file below an included directory; without, every
/// file below mise's default task directories. A TOML file there is a TOML
/// task file, any other a file task, whose `#MISE` header
/// (`task_header_entries`) can name tools.
pub fn task_files_of<'a>(
    directory: &str,
    includes: Option<&[&str]>,
    paths: &[&'a str],
) -> Vec<&'a str> {
    // Every file a walk of `root` loads; TOML ones only when `tomls`.
    let below = |root: &str, tomls: bool| -> Vec<&'a str> {
        paths
            .iter()
            .filter(|path| {
                (tomls || !path.ends_with(".toml")) && paths::walked(root, path).is_some()
            })
            .copied()
            .collect()
    };
    let mut out = BTreeSet::new();
    match includes {
        Some(includes) => {
            for include in includes {
                // mise reads file tasks from an included directory only; an
                // include that names a script names nothing.
                if let Some(root) = join_lexical(directory, include) {
                    out.extend(below(&root, false));
                }
                out.extend(included_files(directory, include, paths.iter().copied()));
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
    out.into_iter().collect()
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
pub fn include_target(path: &str, include: &str) -> Result<String, String> {
    // A remote source may hold a login, which never reaches a report.
    let (scheme, rest) = ["git::", "oci::", "zip::"]
        .iter()
        .find_map(|prefix| Some((*prefix, include.strip_prefix(prefix)?)))
        .unwrap_or(("", include));
    let refuse = |why: &str| {
        Err(format!(
            "{path} includes {scheme}{}, {why}",
            crate::redacted(rest)
        ))
    };
    if !scheme.is_empty() || include.contains("://") {
        return refuse("a remote source, which the Count does not fetch");
    }
    if templated(include) {
        return refuse("a templated path, which the Count does not render");
    }
    if include.starts_with(['/', '~']) || include.contains('\\') {
        return refuse("a path outside the repository");
    }
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    match join_lexical(folder, include) {
        Some(target) => Ok(target),
        None => refuse("a path that leaves the repository"),
    }
}

/// What the `include` of the configuration at `path` names, entry by entry
/// in the order written: the repository path of a file the Count follows,
/// or why he does not (`include_target`). mise takes one string or a list
/// of strings (`deserialize_arr`); anything else it refuses.
pub fn config_includes(path: &str, doc: &toml_edit::Table) -> Vec<Result<String, String>> {
    let Some(include) = doc.get("include") else {
        return Vec::new();
    };
    let entries: Option<Vec<&str>> = match include.as_value() {
        Some(Value::String(one)) => Some(vec![one.value().as_str()]),
        Some(Value::Array(many)) => many.iter().map(Value::as_str).collect(),
        _ => None,
    };
    match entries {
        Some(entries) => entries
            .into_iter()
            .map(|entry| include_target(path, entry))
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

/// The include path resolution a caller asks for. Extraction resolves task
/// includes from the folder a configuration configures; checkout also takes
/// a `conf.d` folder's own root, so every file either reading may need is
/// present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    Config,
    ConfigAndOwner,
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
pub fn wanted(tree: &impl Tree, base: Base) -> Wanted {
    let layout = resolve(tree);
    let paths = tree.paths();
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
        let mut roots = vec![config.root.as_str()];
        if base == Base::ConfigAndOwner {
            roots.push(config.owner_root.as_str());
        }
        roots.sort_unstable();
        roots.dedup();
        for root in roots {
            out.task_files.extend(
                task_files_of(root, Some(&includes), &paths)
                    .into_iter()
                    .map(str::to_owned),
            );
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
    /// Its top-level includes, in the order written.
    pub includes: Vec<Result<String, String>>,
    /// Its `[task_config] includes`, when the key is an array.
    pub task_includes: Option<Vec<String>>,
    /// The TOML parse error, when the file has text but does not parse.
    pub parse_error: Option<String>,
    monorepo_root: Option<bool>,
    monorepo_lockfile: Option<bool>,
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

/// How a file sits in the mise layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A configuration mise loads by name.
    NamedConfig,
    /// A file a configuration names in top-level `include`.
    Fragment,
    /// A TOML task file a configuration includes.
    TomlTaskFile,
    /// A file task a configuration includes.
    FileTask,
    /// A TOML tool list no configuration reads as a task file, or a
    /// `.tool-versions` list.
    ToolList,
    /// Not part of the mise layout.
    Other,
}

/// The resolved layout of a tree.
pub struct Layout {
    paths: BTreeSet<String>,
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

    /// How `path` sits in the layout.
    pub fn classify(&self, path: &str) -> Class {
        if paths::config_file(path) {
            return Class::NamedConfig;
        }
        let memberships = self.memberships(path);
        if memberships
            .iter()
            .any(|member| matches!(member, Membership::Fragment { .. }))
        {
            return Class::Fragment;
        }
        if memberships
            .iter()
            .any(|member| matches!(member, Membership::TaskFile { .. }))
        {
            return if path.ends_with(".toml") {
                Class::TomlTaskFile
            } else {
                Class::FileTask
            };
        }
        if path.ends_with(".toml") || path.rsplit('/').next() == Some(".tool-versions") {
            return Class::ToolList;
        }
        Class::Other
    }

    /// The task file mapping mise's extraction uses, among the includers
    /// `include` admits. The first includer in path order wins, and an
    /// includer that is itself a task file includes nothing.
    pub fn task_file_map(&self, include: impl Fn(&str) -> bool) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        for (path, includer) in &self.includers {
            if !include(path) || includer.broken {
                continue;
            }
            for task_file in &includer.files {
                if task_file != path {
                    found
                        .entry(task_file.clone())
                        .or_insert_with(|| path.clone());
                }
            }
        }
        let tasks: BTreeSet<_> = found.keys().cloned().collect();
        found.retain(|_, config| !tasks.contains(config));
        found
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

    /// The lockfiles of the configurations that include `path`, plus
    /// `path`'s own when mise reads tools from it by name.
    pub fn lockfiles(&self, path: &str) -> BTreeSet<String> {
        let configs = self.memberships(path).iter().map(|member| match member {
            Membership::Fragment { config, .. } | Membership::TaskFile { config } => {
                config.as_str()
            }
        });
        configs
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
    let mut documents = BTreeMap::new();
    let mut configs = BTreeMap::new();
    let mut includers = BTreeMap::new();

    // Configurations first: their includes decide which non-`.toml` paths
    // are TOML fragments worth parsing.
    for path in &all {
        if !paths::config_file(path) {
            continue;
        }
        let text = tree.text(path);
        let parsed = text.and_then(|text| Document::parse(text).ok());
        let parse_error = text.and_then(|text| Document::parse(text).err().map(|e| e.to_string()));
        let includes = parsed
            .as_ref()
            .map(|doc| config_includes(path, doc.as_table()))
            .unwrap_or_default();
        configs.insert(
            (*path).to_owned(),
            ConfigLayout {
                root: paths::config_root(path).unwrap_or_default().to_owned(),
                owner_root: paths::owner_root(path).unwrap_or_default().to_owned(),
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
        let text = tree.text(path);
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
            let files = if broken || !reads {
                Vec::new()
            } else {
                let include_refs: Vec<&str> = includes
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(String::as_str)
                    .collect();
                let include_slice = includes.as_ref().map(|_| include_refs.as_slice());
                task_files_of(&directory, include_slice, &all)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            };
            includers.insert(
                (*path).to_owned(),
                TaskIncluder {
                    directory,
                    includes,
                    files,
                    broken,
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
        documents,
        configs,
        includers,
        memberships,
    };
    let task_files = layout.task_file_map(|_| true);
    for (task_file, config) in task_files {
        layout
            .memberships
            .entry(task_file)
            .or_default()
            .push(Membership::TaskFile { config });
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
            included_files(directory, include, paths.iter().copied())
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
            included_files(directory, include, paths.iter().copied())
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
            included_files("", "tasks", paths.into_iter()),
            [
                "tasks/build.toml",
                "tasks/mise.prod.toml",
                "tasks/mise/tools.toml",
                "tasks/sub/mise/config.toml",
            ]
        );
    }
}
