use crate::*;
use patchula_mise::{keys, paths, request, resolve, tasks};
use std::collections::BTreeSet;
use toml_edit::{Document, Value};

/// A backend that lists versions only with one of `keys` among the tool's
/// options, so a lookup without any of them would always come back empty.
struct Unlisted {
    prefix: &'static str,
    keys: &'static [&'static str],
    /// Whether mise also reads the keys per platform: under
    /// `platforms.<os>-<arch>` or `platform.<os>-<arch>`, or flat as
    /// `platforms_<os>_<arch>_<key>` (s3's `platform_string`). http reads
    /// `version_list_url` at the top level only.
    per_platform: bool,
    reason: &'static str,
}
const UNLISTED: &[Unlisted] = &[
    Unlisted {
        prefix: "http:",
        keys: &["version_list_url"],
        per_platform: false,
        reason: "mise's http backend lists versions only with version_list_url, which its entry does not set",
    },
    Unlisted {
        prefix: "s3:",
        keys: &["version_list_url", "version_prefix"],
        per_platform: true,
        reason: "mise's s3 backend lists versions only with version_list_url or version_prefix, which its entry does not set",
    },
];

/// Why a native package (`[packages]`, or a task's `packages`) is listed but
/// not updated.
const NATIVE_PACKAGE: &str = "the Count does not update mise's native packages yet; run `mise packages upgrade` on each platform the lockfile covers";

/// Whether `options`, as mise reads them, set `key`: at the top level, or
/// per platform when the backend reads it so.
fn sets(options: &toml_edit::InlineTable, key: &str, per_platform: bool) -> bool {
    if options.contains_key(key) {
        return true;
    }
    per_platform
        && options.iter().any(|(name, value)| match value {
            Value::InlineTable(platforms) if matches!(name, "platforms" | "platform") => {
                platforms.iter().any(|(_, platform)| {
                    platform
                        .as_inline_table()
                        .is_some_and(|p| p.contains_key(key))
                })
            }
            _ => ["platforms_", "platform_"]
                .iter()
                .any(|prefix| name.starts_with(prefix) && name.ends_with(&format!("_{key}"))),
        })
}

/// Why a task's tool with options is not looked up: mise layers the
/// tool's `[tools]` options under a task's own when it runs the task, and
/// which ones it picks depends on versions the Count does not resolve.
const TASK_OPTIONS: &str = "mise layers the options of a task's tool over those of its [tools] entry \
     in a way the Count does not reproduce, so a task's tool is looked up only when neither has \
     options in a table";

/// The files extraction holds, as a tree the mise layout resolver reads:
/// symlinks extraction knows stay symlinks.
struct FilesTree<'a> {
    files: &'a Files,
    paths: resolve::Paths,
}

impl<'a> FilesTree<'a> {
    fn new(files: &'a Files) -> Self {
        Self {
            files,
            paths: resolve::Paths::new(files.iter().map(|(path, text)| {
                (
                    path.as_str(),
                    matches!(text, crate::Text::Unread(crate::Unread::Link)),
                )
            })),
        }
    }
}

impl resolve::Tree for FilesTree<'_> {
    fn paths(&self) -> &resolve::Paths {
        &self.paths
    }
    fn text(&self, path: &str) -> Option<&str> {
        self.files.get(path).and_then(|text| text.read().ok())
    }
}

/// The files extraction holds plus one candidate path a fetch round asks
/// about, a file: its folders are directories too.
struct ProbeTree<'a> {
    files: &'a FilesTree<'a>,
    extra: &'a str,
}

impl resolve::Tree for ProbeTree<'_> {
    fn paths(&self) -> &resolve::Paths {
        &self.files.paths
    }
    fn text(&self, path: &str) -> Option<&str> {
        self.files.text(path)
    }
    fn kind(&self, path: &str) -> resolve::EntryKind {
        use resolve::EntryKind;
        match self.files.kind(path) {
            kind @ (EntryKind::File | EntryKind::Link) => kind,
            _ if path == self.extra => EntryKind::File,
            EntryKind::Missing if self.extra.starts_with(&format!("{path}/")) => EntryKind::Dir,
            kind => kind,
        }
    }
}

/// The `mise.lock` in `file`'s folder.
fn beside(file: &str) -> String {
    let name = paths::LockName::BASE;
    file.rsplit_once('/')
        .map_or_else(|| name.to_owned(), |(dir, _)| format!("{dir}/{name}"))
}

/// The lockfile that records `dep`, when it is a mise tool a lockfile
/// records: the one mise writes its configuration's tools to
/// (`mise_lockfile_of`), such as `mise.lock` beside it or `mise.ci.lock` for
/// `mise.ci.toml`, a task file's being that of the configuration that
/// includes it. A tool list the repository gives the manager is recorded by
/// the `mise.lock` beside it. mise folds no `.tool-versions` into a
/// lockfile (`get_tools_to_lock` in mise's `src/cli/lock.rs`), so its tools
/// have none.
pub fn locks(dep: &Dependency) -> BTreeSet<String> {
    if dep.manager != Manager::Mise || crate::unlocked(dep) {
        return BTreeSet::new();
    }
    if !dep.lockfiles.is_empty() {
        return dep.lockfiles.iter().cloned().collect();
    }
    [patchula_mise::paths::lockfile_of(&dep.file).unwrap_or_else(|| beside(&dep.file))]
        .into_iter()
        .collect()
}

/// Whether `dep` leaves its release to mise, in a file whose tools a
/// lockfile can record.
fn requested(dep: &Dependency) -> bool {
    request::loose(&dep.current) && !crate::unlocked(dep)
}

/// Each tool a mise lockfile records, by its key, with its entries.
type Recorded = BTreeMap<String, Vec<LockedEntry>>;
struct LockedEntry {
    version: String,
    /// The requests it answers; `None` in a format that records none.
    requests: Option<Vec<String>>,
}

/// The tools the lockfile `text` records; none when it does not parse.
fn recorded(text: &str) -> Recorded {
    let Ok(doc) = Document::parse(text) else {
        return Recorded::new();
    };
    let entry = |table: &toml_edit::Table| {
        Some(LockedEntry {
            version: table.get("version")?.as_str()?.to_owned(),
            requests: table.get("specifiers").and_then(|v| v.as_array()).map(|v| {
                v.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }),
        })
    };
    doc.get("tools")
        .and_then(|tools| tools.as_table_like())
        .into_iter()
        .flat_map(|tools| tools.iter())
        .map(|(key, entries)| {
            let entries = entries
                .as_array_of_tables()
                .into_iter()
                .flatten()
                .filter_map(entry)
                .collect();
            (key.to_owned(), entries)
        })
        .collect()
}

/// `locks` as a dependency records them: empty when the dependency's own
/// file already implies the only one.
fn recorded_lockfiles(file: &str, locks: BTreeSet<String>) -> Vec<String> {
    let own = patchula_mise::paths::lockfile_of(file).unwrap_or_else(|| beside(file));
    if locks.len() == 1 && locks.contains(&own) {
        Vec::new()
    } else {
        locks.into_iter().collect()
    }
}

/// The mise layout of `files`.
fn layout(files: &Files) -> resolve::Layout {
    resolve::resolve(&FilesTree::new(files))
}

/// How mise reads a file the mise manager extracts.
#[derive(Clone, Copy)]
pub(super) enum Role<'a> {
    /// By its name, or because the repository's `files` give it.
    Named,
    /// As a TOML task file or file task of the configuration given.
    TaskFile,
    /// As part of the configuration given, which names it in `include`,
    /// with the tools that configuration or a later include declares: mise
    /// keeps those, so the file's own declarations of them are dead.
    Fragment(&'a BTreeSet<String>),
}

/// The TOML task files configs include, each with the configs that include
/// it, and the warning for a config the Count cannot read or parse. mise reads a
/// task file as tasks only: a top-level `[tools]` there is a task named
/// `tools`, not the tool section a config has.
///
/// A config the Count cannot read or parse may include any other selected
/// TOML file, in any folder, through `[task_config] includes`. Each such file
/// then reads as a config, losing its task tools, so the warning covers every
/// mise lookup rather than the broken file's folder.
pub(super) fn task_files<'a>(
    files: impl Iterator<Item = (&'a String, &'a crate::Text)>,
    layout: &resolve::Layout,
) -> (BTreeMap<String, BTreeSet<String>>, Option<Warning>) {
    let selected: BTreeMap<&str, &crate::Text> =
        files.map(|(path, text)| (path.as_str(), text)).collect();
    let found = layout.task_file_map(|path| selected.contains_key(path));
    let mut broken = Vec::new();
    let mut tomls = 0;
    for (path, text) in selected {
        let Some(includer) = layout.task_includer(path) else {
            continue;
        };
        tomls += 1;
        if !includer.broken {
            continue;
        }
        let why = match text.read() {
            Err(unread) => unread.reason(path),
            Ok(_) => format!(
                "{path}: {}",
                layout.parse_error(path).unwrap_or("unreadable TOML")
            ),
        };
        broken.push((path, why));
    }
    // A broken file a readable config includes is a task file, which
    // includes nothing; one alone among the selected TOML files has nothing
    // to include.
    let warning = (tomls > 1)
        .then(|| {
            broken
                .into_iter()
                .find(|(path, _)| !found.contains_key(*path))
        })
        .flatten()
        .map(|(_, why)| {
            Warning::new(
                Scope::Source {
                    source: Source::Mise,
                },
                format!("{why}; the task files it may include are not known"),
            )
        });
    (found, warning)
}

/// The refusal of the first task among `tasks` whose `tools` mise refuses.
fn tasks_refusal<'a>(
    tasks: impl Iterator<Item = (&'a str, &'a toml_edit::Item)>,
) -> Option<String> {
    tasks.into_iter().find_map(|(task, item)| {
        let why = tasks::task_tools_refusal(item.get("tools")?)?;
        Some(format!("task `{task}`: {why}"))
    })
}

/// Where a tool was declared. Only the edit location uses pointer escaping.
#[derive(Clone, Copy)]
enum Declaration<'a> {
    Tool,
    Task(&'a str),
    Template(&'a str),
}

struct Reader<'a, 'b, 'f> {
    around: &'a Around<'f>,
    path: &'a str,
    text: &'a Lines<'b>,
    /// The file task header entry being read, whose offsets place its
    /// TOML in `text`.
    header: Option<tasks::HeaderEntry>,
    out: Vec<Dependency>,
    skipped: &'a mut Vec<Skipped>,
}

/// `role` is how mise reads the file (`Role`).
fn extract(
    around: &Around<'_>,
    path: &str,
    text: &Lines<'_>,
    role: Role<'_>,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Dependency>, String> {
    let mut reader = Reader {
        around,
        path,
        text,
        header: None,
        out: Vec::new(),
        skipped,
    };
    if let Role::Fragment(shadowed) = role {
        // mise merges an included file's `[tools]` into the configuration
        // that includes it, below its own and later includes' entries; the
        // file holds no tasks.
        let doc = Document::parse(text).map_err(|e| e.to_string())?;
        if let Some(tools) = doc.get("tools").and_then(|v| v.as_table_like()) {
            reader.tools_where(tools, Declaration::Tool, |name| {
                !shadowed.contains(&patchula_mise::lock_key(name))
            });
        }
    } else if path.ends_with(".tool-versions") {
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            let code = line.split('#').next().unwrap_or("");
            let mut words = code.split_whitespace();
            if let Some(name) = words.next() {
                let mut search = name.len();
                for version in words {
                    if let Some(start) = line[search..].find(version) {
                        let start = start + search;
                        reader.add(
                            Declaration::Tool,
                            name,
                            version,
                            offset + start..offset + start + version.len(),
                            None,
                        );
                        search = start + version.len();
                    }
                }
            }
            offset += line.len();
        }
    } else if matches!(role, Role::Named)
        && paths::in_task_directory(path)
        && !paths::loaded_by_name(path)
    {
        // A file in a task directory that no configuration reads as a task
        // file is nothing mise reads.
    } else if !path.ends_with(".toml") {
        // A file task names its tools in its `#MISE` header, whose entries
        // mise merges into one table before it reads `tools`. A tool it
        // refuses there costs the header every tool, and an entry that does
        // not parse makes mise refuse every task (`parse_mise_header_toml`
        // in `src/task/mod.rs`).
        let mut entries = Vec::new();
        for entry in tasks::task_header_entries(text) {
            let header = Document::parse(entry.toml.clone()).map_err(|e| {
                format!("mise refuses this file task: a header entry does not parse: {e}")
            })?;
            entries.push((header, entry));
        }
        let tables: Vec<&toml_edit::Table> = entries
            .iter()
            .map(|(header, _)| header.as_table())
            .collect();
        let merged = tasks::merged_header(tables.iter().copied());
        if let Some(why) = tasks::header_refusal(&merged) {
            reader.skipped.push(Skipped {
                manager: Manager::Mise,
                file: path.into(),
                line: None,
                value: "tools".into(),
                reason: format!("mise ignores this file task's tools: {why}"),
            });
        } else {
            // A tool a later entry replaces is not the one mise reads; one
            // whose table later entries extend takes their options too.
            let merged_tools = merged.get("tools").and_then(|tools| tools.as_table_like());
            for (index, (header, entry)) in entries.iter().enumerate() {
                let Some(tools) = header.get("tools").and_then(|tools| tools.as_table_like())
                else {
                    continue;
                };
                reader.header = Some(entry.clone());
                for (name, item) in tools.iter() {
                    if tasks::header_tool_replaced(&tables[index + 1..], item, name) {
                        continue;
                    }
                    let options = merged_tools
                        .and_then(|merged| merged.get(name))
                        .and_then(|merged| merged.as_table_like());
                    match (item.as_value(), item.as_table_like()) {
                        (Some(value @ Value::String(_)), _) => {
                            reader.collect(Declaration::Task("/task"), name, value, None);
                        }
                        (_, Some(table)) => {
                            if let Some(value) = table.get("version").and_then(|v| v.as_value()) {
                                reader.collect(
                                    Declaration::Task("/task"),
                                    name,
                                    value,
                                    options.or(Some(table)),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for (header, entry) in &entries {
            reader.header = Some(entry.clone());
            reader.native_packages(header.get("packages"));
        }
        reader.header = None;
    } else {
        let doc = Document::parse(text).map_err(|e| e.to_string())?;
        if matches!(role, Role::TaskFile) {
            if let Some(why) = tasks_refusal(doc.iter()) {
                return Err(format!("mise refuses this task file: {why}"));
            }
            if doc.get("task_templates").is_some() {
                return Err(
                    "mise task templates in a task file are a form the Count does not reproduce"
                        .into(),
                );
            }
            // A task file holds tasks as top-level tables, written without the
            // `tasks.` prefix.
            for (task, item) in doc.iter() {
                reader.task_tools(
                    item,
                    Declaration::Task(&format!("/{}", pointer_token(task))),
                );
            }
        } else {
            if let Some(why) = doc
                .get("tasks")
                .and_then(|v| v.as_table_like())
                .and_then(|tasks| tasks_refusal(tasks.iter()))
            {
                return Err(format!("mise refuses this configuration: {why}"));
            }
            if let Some(tools) = doc.get("tools").and_then(|v| v.as_table_like()) {
                reader.tools_in(tools, Declaration::Tool);
            }
            reader.native_packages(doc.get("packages"));
            if let Some(tasks) = doc.get("tasks").and_then(|v| v.as_table_like()) {
                for (task, item) in tasks.iter() {
                    reader.task_tools(
                        item,
                        Declaration::Task(&format!("/tasks/{}", pointer_token(task))),
                    );
                }
            }
            if let Some(templates) = doc.get("task_templates").and_then(|v| v.as_table_like()) {
                for (template, item) in templates.iter() {
                    reader.task_tools(item, Declaration::Template(template));
                }
            }
        }
    }
    Ok(reader.out)
}
impl Reader<'_, '_, '_> {
    fn task_tools(&mut self, task: &toml_edit::Item, declaration: Declaration<'_>) {
        if let Some(tools) = task.get("tools").and_then(|v| v.as_table_like()) {
            self.tools_in(tools, declaration);
        }
        self.native_packages(task.get("packages"));
    }
    /// Lists each package of `packages`, a `[packages]` table or a task's, as
    /// a declaration the Count does not update.
    fn native_packages(&mut self, packages: Option<&toml_edit::Item>) {
        for (name, item) in packages
            .and_then(|packages| packages.as_table_like())
            .into_iter()
            .flat_map(|packages| packages.iter())
        {
            let line = item.span().map(|span| {
                let start = match &self.header {
                    Some(header) => header.offset(span.start),
                    None => span.start,
                };
                self.text.line_column(start).0
            });
            self.skipped.push(Skipped {
                manager: Manager::Mise,
                file: self.path.into(),
                line,
                value: name.into(),
                reason: NATIVE_PACKAGE.into(),
            });
        }
    }
    fn tools_in(&mut self, tools: &dyn toml_edit::TableLike, declaration: Declaration<'_>) {
        self.tools_where(tools, declaration, |_| true);
    }
    /// The entries of `tools` whose names `wanted` accepts.
    fn tools_where(
        &mut self,
        tools: &dyn toml_edit::TableLike,
        declaration: Declaration<'_>,
        wanted: impl Fn(&str) -> bool,
    ) {
        for (name, item) in tools.iter().filter(|(name, _)| wanted(name)) {
            if let Some(value) = item.as_value() {
                self.collect(declaration, name, value, None);
            } else if let Some(table) = item.as_table_like()
                && let Some(value) = table.get("version").and_then(|v| v.as_value())
            {
                self.collect(declaration, name, value, Some(table));
            }
        }
    }
    /// `entry` is the table the version sits in, whose other keys are the
    /// tool's options.
    fn collect(
        &mut self,
        declaration: Declaration<'_>,
        name: &str,
        value: &Value,
        entry: Option<&dyn toml_edit::TableLike>,
    ) {
        match value {
            Value::String(v) => {
                let span = value.span().expect("immutable parser retains spans");
                self.add(declaration, name, v.value(), span, entry);
            }
            Value::Array(values) => {
                // mise lists a tool with the options of its first request, so
                // every version in the array is looked up with those.
                let first = values.iter().next().and_then(Value::as_inline_table);
                let listing = entry.or(first.map(|t| t as &dyn toml_edit::TableLike));
                for value in values.iter() {
                    match value {
                        Value::InlineTable(table) => {
                            if let Some(version @ Value::String(_)) = table.get("version") {
                                self.collect(declaration, name, version, listing);
                            }
                        }
                        Value::String(_) => self.collect(declaration, name, value, listing),
                        _ => {}
                    }
                }
            }
            Value::InlineTable(table) => {
                if let Some(value) = table.get("version") {
                    self.collect(declaration, name, value, Some(table));
                }
            }
            _ => {}
        }
    }
    fn add(
        &mut self,
        declaration: Declaration<'_>,
        name: &str,
        version: &str,
        span: std::ops::Range<usize>,
        entry: Option<&dyn toml_edit::TableLike>,
    ) {
        let (path, text) = (self.path, self.text);
        let (start, end) = match &self.header {
            Some(header) => (header.offset(span.start), header.offset(span.end)),
            None => (span.start, span.end),
        };
        if ["path:", "ref:", "prefix:", "system"]
            .iter()
            .any(|p| version.starts_with(p))
        {
            return;
        }
        // mise applies the options on the entry when it lists versions as
        // when it installs, so the Count passes them along in brackets. A
        // task's tool is a runtime request to mise, whose table options it
        // layers with the [tools] entry's (see `TASK_OPTIONS`).
        let task = !matches!(declaration, Declaration::Tool);
        let key = patchula_mise::lock_key(name);
        let around = self.around;
        let mut contexts = Vec::new();
        let mut refusal = None;
        let mut locks = None;
        let prefix = match declaration {
            Declaration::Tool => String::new(),
            Declaration::Task(prefix) => {
                contexts.extend(around.layout.task_configs(path));
                if contexts.is_empty() {
                    contexts.push(path);
                }
                if around.templates.missing.contains(path) {
                    refusal = Some("a task extends a template that is not defined, which the Count does not reproduce".to_owned());
                }
                prefix.to_owned()
            }
            Declaration::Template(template) => {
                let id = (path.to_owned(), template.to_owned(), key.clone());
                if let Some(used) = around.templates.uses.get(&id) {
                    locks = Some(used.lockfiles.clone());
                    contexts.extend(used.tasks.iter().map(String::as_str));
                    refusal.clone_from(&used.refusal);
                } else if around.templates.chained.contains(template) {
                    refusal = Some("another task template extends this one, a chain the Count does not reproduce".to_owned());
                } else {
                    return;
                }
                format!("/task_templates/{}", pointer_token(template))
            }
        };
        let optioned = entry.is_some_and(|entry| entry.iter().any(|(key, _)| key != "version"));
        let (package, registry) = match entry.map(|entry| patchula_mise::bracketed(name, entry)) {
            _ if task && optioned => (
                name.to_owned(),
                origins::Named::Unusable(TASK_OPTIONS.into()).registry(),
            ),
            None => (name.to_owned(), None),
            Some(Ok(package)) => (package, None),
            Some(Err(why)) => (
                name.to_owned(),
                origins::Named::Unusable(why.to_string()).registry(),
            ),
        };
        let options = patchula_mise::options(&package).unwrap_or_default();
        // A refusal is the lookup's failure, not a skip.
        if let Some(Unlisted { reason, .. }) = UNLISTED.iter().find(|unlisted| {
            registry.is_none()
                && name.starts_with(unlisted.prefix)
                && !unlisted
                    .keys
                    .iter()
                    .any(|key| sets(&options, key, unlisted.per_platform))
        }) {
            self.skipped.push(Skipped {
                manager: Manager::Mise,
                file: path.into(),
                line: Some(Location::new(text, start, end, String::new()).line),
                value: name.into(),
                reason: (*reason).into(),
            });
            return;
        }
        let version = version.strip_prefix("tag:").unwrap_or(version);
        // Mise versions are values, unlike npm ranges. A numeric extracted value
        // is already known even before querying a source; floating selectors are not.
        let resolved = (version
            .trim_start_matches('v')
            .split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            || version
                .trim_start_matches('v')
                .split_once('-')
                .is_some_and(|(v, _)| {
                    v.split('.')
                        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                }))
        .then(|| version.to_owned());
        let mut dep = Dependency {
            cooldown: None,
            manager: Manager::Mise,
            file: path.into(),
            location: Location::new(
                text,
                start,
                end,
                format!("{prefix}/tools/{}", pointer_token(name)),
            ),
            form: if self.path.ends_with(".tool-versions") {
                EditForm::Scalar(Syntax::Bare)
            } else {
                EditForm::Scalar(Syntax::Toml)
            },
            name: name.into(),
            package,
            kind: DependencyKind::Tool,
            current: version.into(),
            resolved,
            digest: None,
            source: Source::Mise,
            scheme: Scheme::Loose,
            extract: None,
            lockfiles: recorded_lockfiles(
                path,
                locks.unwrap_or_else(|| around.layout.lockfiles(path, &key)),
            ),
            subpath: None,
            registry,
        };
        if let Some(reason) = redirected(&dep, &key, &contexts, around).or(refusal) {
            dep.registry = origins::Named::Unusable(reason).registry();
        }
        if requested(&dep) {
            dep.resolved = around.locked_version(&dep, &key);
        }
        self.out.push(dep);
    }
}

/// A backend mise installs tools with, and how the Count checks whether
/// a project can send its installs elsewhere.
struct Backend {
    /// The names `backends()` reports and `[settings]` tables spell it
    /// by. `pypi` and `pipx` share a row: pipx tools read the same index
    /// settings, so either name's settings or pip variables redirect
    /// both.
    names: &'static [&'static str],
    /// Which of the configuration's `[env]` variables its installs can be
    /// redirected by.
    env: Env,
    /// The project files that can redirect it. `None` states that none
    /// does — `gem` and `go` included, whose installs read no per-project
    /// registry settings.
    project: Option<Project>,
}

/// The `[env]` variables that can redirect a backend's installs.
enum Env {
    /// mise installs its tools itself, out of `[env]`'s reach.
    None,
    /// mise runs a program whose documented configuration is these
    /// variables: an entry ending in `*` is a prefix, any other a name.
    Named(&'static [&'static str]),
}

impl Env {
    fn redirected_by(&self, key: &str) -> bool {
        match self {
            Env::None => false,
            Env::Named(names) => names.iter().any(|name| match name.strip_suffix('*') {
                Some(prefix) => key.starts_with(prefix),
                None => key == *name,
            }),
        }
    }
}

/// npm `package_manager` values mise 2026.12.15 knows. None of them reads
/// the project's `.npmrc`, `.yarnrc.yml` or `bunfig.toml` when mise installs
/// a tool: the embedded aube and `aube_cli` install into the tool's own
/// folder as their project, Bun runs there, and npm and pnpm install
/// globally, which skips project settings. Choosing one moves no tool by
/// itself; what moves npm tools is `[env]`, for the installers that see it.
const NPM_CLIENTS: [&str; 6] = ["auto", "npm", "pnpm", "aube", "aube_cli", "bun"];

/// The project files a backend's registry settings live in.
struct Project {
    /// Whether a path is one of them, which the Count reads whatever
    /// `files` and `exclude` select: mise's `registry_file` role.
    settings: fn(&str) -> bool,
    /// Why a lookup for a tool in a folder fails, given those files.
    check: fn(&str, &str, &Around<'_>) -> Option<String>,
}

/// Whether `path` holds registry settings a package backend mise runs
/// reads.
pub(crate) fn backend_settings(path: &str) -> bool {
    BACKENDS
        .iter()
        .filter_map(|backend| backend.project.as_ref())
        .any(|project| (project.settings)(path))
}

const BACKENDS: &[Backend] = &[
    Backend {
        names: &["npm"],
        env: Env::Named(NPM_SOURCES),
        // mise's npm installers read no project file (`NPM_CLIENTS`).
        project: None,
    },
    // mise 2026.12.15 runs uv, pipx and `cargo install` in the tool's
    // install folder, outside the project, so no project file reaches them:
    // uv's tool commands read only user and system configuration, pip has no
    // project configuration, and Cargo reads `.cargo/config.toml` from the
    // folder it runs in and above. What moves them is `[env]`.
    Backend {
        names: &["pypi", "pipx"],
        env: Env::Named(PYPI_SOURCES),
        project: None,
    },
    Backend {
        names: &["cargo"],
        env: Env::Named(CARGO_SOURCES),
        project: None,
    },
    Backend {
        names: &["gem"],
        env: Env::Named(GEM_SOURCES),
        project: None,
    },
    Backend {
        names: &["dotnet"],
        env: Env::Named(DOTNET_SOURCES),
        project: Some(Project {
            settings: crate::nuget::config_file,
            check: dotnet_project,
        }),
    },
    Backend {
        names: &["go"],
        env: Env::Named(GO_SOURCES),
        project: None,
    },
    // Backend kinds that install tools but read no registry settings the
    // Count checks: no project file redirects them, though a
    // `[settings.<name>]` table still moves their tools, and `[env]` those
    // that read it.
    Backend {
        names: &["aqua"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["ubi"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["github"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["gitlab"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["forgejo"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["packslip"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["http"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["conda"],
        env: Env::None,
        project: None,
    },
    Backend {
        names: &["spm"],
        env: Env::Named(SPM_SOURCES),
        project: None,
    },
    // The AWS SDK runs inside mise and reads only mise's own environment.
    Backend {
        names: &["s3"],
        env: Env::None,
        project: None,
    },
];

/// Core tools, whose `[settings]` tables move only themselves.
const CORE_TOOLS: [&str; 12] = [
    "node", "python", "ruby", "java", "go", "rust", "erlang", "elixir", "bun", "deno", "zig",
    "swift",
];

/// The core tools whose version lists or installs read the configuration's
/// `[env]`, and the variables among it that move where they come from.
///
/// mise 2026.12.15 lists Python and Ruby versions with `python-build
/// --definitions` and `ruby-build --definitions` (or the versions host's copy
/// of that list), run with mise's own environment, which holds `[env]` where
/// mise is activated in the shell. Both scripts list every definition in
/// `PYTHON_BUILD_DEFINITIONS` / `RUBY_BUILD_DEFINITIONS` and in
/// `$PYTHON_BUILD_ROOT/share/python-build` / `$RUBY_BUILD_ROOT/share/ruby-build`,
/// so those four can add versions to the list or replace what a version
/// builds. The other `PYTHON_BUILD_*` and `RUBY_BUILD_*` variables (mirrors,
/// cache and build paths, curl and configure options) change only where a
/// listed version's source archive downloads from, and only for a compiled
/// install, so they move nothing the Count looks up.
///
/// rustup's mirrors (`RUSTUP_DIST_SERVER`, `RUSTUP_UPDATE_ROOT`) and homes
/// move Rust. mise installs every other core tool itself, out of `[env]`'s
/// reach. The check is about where a tool comes from, not what runs in the
/// project's own install, which the project controls anyway.
const CORE_ENV: [(&str, Env); 3] = [
    (
        "python",
        Env::Named(&["PYTHON_BUILD_DEFINITIONS", "PYTHON_BUILD_ROOT"]),
    ),
    (
        "ruby",
        Env::Named(&["RUBY_BUILD_DEFINITIONS", "RUBY_BUILD_ROOT"]),
    ),
    ("rust", Env::Named(&["RUSTUP_*", "CARGO_HOME"])),
];

/// `[settings]` keys that cannot change where a tool installs from.
const PLAIN_SETTINGS: [&str; 43] = [
    "experimental",
    "lockfile",
    "lockfile_mode",
    "lockfile_auto_prune",
    "locked",
    "locked_scopes",
    "locked_verify_provenance",
    "pin",
    "prune",
    "idiomatic_version_file",
    "idiomatic_version_file_enable_tools",
    "idiomatic_version_file_disable_tools",
    "legacy_version_file",
    "not_found_auto_install",
    "auto_install",
    "exec_auto_install",
    "task_run_auto_install",
    "jobs",
    "yes",
    "quiet",
    "silent",
    "verbose",
    "color",
    "color_theme",
    "disable_hints",
    "disable_update_warning",
    "terminal_progress",
    "truncate",
    "status",
    "task",
    "task_output",
    "task_timings",
    // How long and how often mise waits on a download.
    "http_timeout",
    "http_retries",
    "fetch_remote_versions_timeout",
    // Checks on what mise downloads; they refuse, never redirect.
    "github_attestations",
    "slsa",
    "provenance_api_failures_fatal",
    // The `[dotfiles]` feature's own settings.
    "dotfiles",
    // Whether and where mise fetches and links agent skills.
    "skills",
    // Which versions mise picks, by age or prerelease; the Count applies its
    // own policy, and the versions still come from the same place.
    "minimum_release_age",
    "minimum_release_age_excludes",
    "prereleases",
];

/// The backends `tool` can install with: its `backend:` prefix (`core` for
/// `core:`), those mise's registry lists for a short name, `core` for a core
/// tool it does not list, and every backend for any other name.
fn backends(tool: &str, key: &str) -> Vec<String> {
    if let Some((backend, _)) = tool.split_once(':') {
        return vec![backend.to_owned()];
    }
    let listed: Vec<String> = patchula_mise::backends(key)
        .iter()
        .filter_map(|backend| backend.split_once(':').map(|(kind, _)| kind.to_owned()))
        .collect();
    if !listed.is_empty() {
        listed
    } else if CORE_TOOLS.contains(&key) {
        vec!["core".to_owned()]
    } else {
        // A name this registry snapshot lacks: mise may install it with any
        // backend, so every backend's settings and any variable move it.
        [UNKNOWN.to_owned()]
            .into_iter()
            .chain(
                BACKENDS
                    .iter()
                    .flat_map(|backend| backend.names.iter().map(|name| (*name).to_owned())),
            )
            .collect()
    }
}

/// The kind of a tool whose backend the Count cannot name.
const UNKNOWN: &str = "unknown";

/// Whether `kind` is a backend whose reading of `[env]` the Count does not
/// know, so that any variable may move its tools.
fn env_unknown(kind: &str) -> bool {
    kind == UNKNOWN
        || (kind != "core"
            && !kind.starts_with("tool:")
            && !BACKENDS.iter().any(|backend| backend.names.contains(&kind)))
}

/// The tools the `[env]` variable `key` can redirect: the backends and core
/// tools whose installs read it.
fn env_readers(key: &str) -> impl Iterator<Item = String> + '_ {
    BACKENDS
        .iter()
        .filter(move |backend| backend.env.redirected_by(key))
        .flat_map(|backend| {
            backend.names.iter().map(|name| match *name {
                // Embedded aube never sees `[env]`; `redirected` decides.
                "npm" => NPM_ENV.to_owned(),
                name => name.to_owned(),
            })
        })
        .chain(
            CORE_ENV
                .iter()
                .filter(move |(_, env)| env.redirected_by(key))
                .map(|(tool, _)| format!("tool:{tool}")),
        )
        // A backend the Count does not know may read any of them.
        .chain([ENV.to_owned()])
}

/// Marks a configuration that sets any `[env]` variable, for the backends
/// the Count does not know.
const ENV: &str = "env";

/// Marks a configuration whose `[env]` can move where npm tools come from
/// when the project picks an installer that runs as its own process (npm,
/// pnpm, Bun, aube's own binary), which gets every variable.
const NPM_ENV: &str = "env:npm";

/// Marks a configuration whose `[env]` names an npm registry in npm's
/// spelling (`npm_registry_key`), which npm, pnpm 10, Bun and aube read, the
/// embedded aube included.
const NPM_REGISTRY: &str = "env:npm-registry";

/// Whether an `[env]` key names an npm registry in npm's spelling:
/// `NPM_CONFIG_` or `npm_config_` exactly, then `registry` in any case or
/// `@scope:registry`. aube reads only these two prefixes; the other
/// spellings (`PNPM_CONFIG_REGISTRY`, Bun's and Yarn's) reach only the
/// installers that run as their own process, which `NPM_SOURCES` covers.
fn npm_registry_key(key: &str) -> bool {
    key.strip_prefix("NPM_CONFIG_")
        .or_else(|| key.strip_prefix("npm_config_"))
        .is_some_and(|rest| {
            rest.rsplit(':')
                .next()
                .is_some_and(|tail| tail.eq_ignore_ascii_case("registry"))
        })
}

/// pip, uv and pipx: their index settings and config files, and the homes
/// `pip.conf` and `uv.toml` are read from.
const PYPI_SOURCES: &[&str] = &[
    "PIP_*",
    "UV_*",
    "PIPX_*",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "XDG_CONFIG_HOME",
];
/// Cargo: its registries and source replacement (`CARGO_REGISTRIES_*`,
/// `CARGO_SOURCE_*`), and `CARGO_HOME` or `HOME`, where its configuration is.
const CARGO_SOURCES: &[&str] = &["CARGO_*", "HOME", "USERPROFILE"];
/// RubyGems: its variables, and the `gemrc` its sources come from
/// (`GEMRC`, the homes and `XDG_CONFIG_HOME/gem/gemrc`). mise 2026.12.15
/// lists a gem tool from its `source` option, else from the first of `gem
/// sources`, and installs it with `gem install`, never Bundler, so
/// `BUNDLE_*` moves nothing.
const GEM_SOURCES: &[&str] = &["GEM_*", "GEMRC", "HOME", "USERPROFILE", "XDG_CONFIG_HOME"];
/// NuGet and the .NET CLI: their feeds and config locations.
const DOTNET_SOURCES: &[&str] = &["NUGET_*", "DOTNET_*", "HOME", "USERPROFILE", "APPDATA"];
/// The go command: `GOPROXY`, `GOFLAGS`, `GOENV` and the rest, and the homes
/// its env file is read from.
const GO_SOURCES: &[&str] = &["GO*", "HOME", "USERPROFILE", "APPDATA", "XDG_CONFIG_HOME"];
/// SwiftPM fetches with git: `GIT_CONFIG_*` and the homes `.gitconfig` is read
/// from can rewrite a dependency's URL.
const SPM_SOURCES: &[&str] = &["GIT_*", "HOME", "USERPROFILE", "XDG_CONFIG_HOME"];

/// The variables that choose where npm installers fetch from: their own
/// registry settings (`npm_config_registry`, scoped registries,
/// `BUN_CONFIG_REGISTRY`, Yarn's `npmRegistryServer`), and the homes their
/// user `.npmrc` is read from. The check is about where a tool comes from:
/// a variable that runs code in the project's own install (`LD_PRELOAD`,
/// `NODE_OPTIONS`) changes nothing the Count looks up, and the project
/// controls its own installs anyway.
const NPM_SOURCES: &[&str] = &[
    "NPM_CONFIG_*",
    "PNPM_CONFIG_*",
    "AUBE_*",
    "YARN_*",
    "COREPACK_*",
    "BUN_*",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "XDG_CONFIG_HOME",
];

/// Whether the configurations `related` leave npm tools to mise's embedded
/// aube, which runs inside mise: mise's default (`auto`) and `aube` both use
/// it. It reads `[env]` only where mise has exported it (`mise exec`, tasks,
/// an activated shell), never in a plain `mise install`, so only the registry
/// keys it reads there (`npm_registry_key`) fail its tools. Another
/// `npm.package_manager` picks an installer that runs as its own process and
/// always sees `[env]`; `npm.shell_out` and any other npm setting already
/// count as moving npm tools.
fn embedded_aube(related: &[Option<&Document<&str>>]) -> bool {
    related.iter().all(|doc| {
        (*doc)
            .and_then(|doc| doc.get("settings"))
            .and_then(|settings| settings.get("npm"))
            .and_then(|npm| npm.get("package_manager"))
            .is_none_or(|choice| matches!(choice.as_str(), Some("auto" | "aube")))
    })
}

/// The backends a mise configuration could send elsewhere, `*` standing
/// for every tool; none when the Count cannot read it. Anything but the
/// plain tables and settings above counts against every tool.
fn redirected_backends(path: &str, doc: Option<&Document<&str>>) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    if paths::miserc(path) {
        out.insert("*".to_owned());
        return Some(out);
    }
    let doc = doc?;
    for (key, _) in doc.iter() {
        let plain = match keys::class(key) {
            keys::Key::Tools
            | keys::Key::Include
            | keys::Key::Tasks
            | keys::Key::TaskConfig
            | keys::Key::Monorepo
            | keys::Key::TaskTemplates
            | keys::Key::Env
            | keys::Key::Settings
            | keys::Key::Inert => keys::plain(key),
            keys::Key::Unknown => false,
        };
        if !plain {
            out.insert("*".to_owned());
        }
    }
    if let Some(env) = doc.get("env") {
        let env = env.as_table_like()?;
        for (name, _) in env.iter() {
            let key = name.to_ascii_uppercase();
            // `_.file` and `_.source` load variables the Count cannot see,
            // `MISE_*` among them; `_.path` and `_.python` set `PATH` and a
            // virtual environment, which only the tools that read `[env]` see.
            let loads = key == "_"
                && env
                    .get("_")
                    .and_then(|d| d.as_table_like())
                    .is_none_or(|d| d.iter().any(|(name, _)| !matches!(name, "path" | "python")));
            if loads || key.starts_with("MISE_") {
                out.insert("*".to_owned());
            } else {
                out.extend(env_readers(&key));
                if npm_registry_key(name) {
                    out.insert(NPM_REGISTRY.to_owned());
                }
            }
        }
    }
    if let Some(settings) = doc.get("settings") {
        let settings = settings.as_table_like()?;
        for (key, _) in settings.iter() {
            // A backend's own settings move its tools only; a core tool's,
            // such as `[settings.python]`, that tool only.
            // `go` names both: `[settings.go]` moves the go backend's tools
            // and the core Go toolchain.
            let backend = BACKENDS.iter().find(|backend| backend.names.contains(&key));
            // Choosing the client that installs npm tools moves none of
            // them when the Count checks that client's registry settings.
            let npm_client = key == "npm"
                && settings
                    .get(key)
                    .and_then(|v| v.as_table_like())
                    .is_some_and(|npm| {
                        npm.iter().all(|(name, value)| {
                            name == "package_manager"
                                && value
                                    .as_str()
                                    .is_some_and(|client| NPM_CLIENTS.contains(&client))
                        })
                    });
            if PLAIN_SETTINGS.contains(&key) || npm_client {
            } else if backend.is_some() || CORE_TOOLS.contains(&key) {
                if let Some(backend) = backend {
                    out.extend(backend.names.iter().map(|name| (*name).to_owned()));
                }
                if CORE_TOOLS.contains(&key) {
                    out.insert(format!("tool:{key}"));
                }
            } else {
                out.insert("*".to_owned());
            }
        }
    }
    Some(out)
}

/// What the redirect checks read around a mise tool, parsed once for every
/// tool: each mise configuration, and the NuGet feeds a dotnet backend's
/// check reads.
pub(crate) struct Around<'f> {
    files: &'f Files,
    feeds: &'f crate::nuget::Feeds,
    /// Each mise configuration and each file one includes, parsed when
    /// first asked for.
    configs: BTreeMap<&'f str, std::cell::OnceCell<Option<Document<&'f str>>>>,
    /// Each mise lockfile, parsed when first asked for.
    locks: BTreeMap<&'f str, std::cell::OnceCell<Recorded>>,
    layout: resolve::Layout,
    config_paths: Vec<&'f str>,
    templates: resolve::Templates,
}

impl<'f> Around<'f> {
    /// `Around` over the mise configurations among `files` and the files
    /// they include, using the layout extraction resolved once.
    fn of_configs(
        files: &'f Files,
        feeds: &'f crate::nuget::Feeds,
        layout: resolve::Layout,
    ) -> Self {
        let mut around = Self {
            files,
            feeds,
            configs: BTreeMap::new(),
            locks: files
                .keys()
                .filter(|path| paths::lockfile(path))
                .map(|path| (path.as_str(), std::cell::OnceCell::new()))
                .collect(),
            config_paths: files
                .keys()
                .map(String::as_str)
                .filter(|path| paths::config_file(path))
                .collect(),
            templates: layout.templates(),
            layout,
        };
        let fragments: Vec<&str> = files
            .keys()
            .map(String::as_str)
            .filter(|path| around.included_anywhere(path))
            .collect();
        around.configs = around
            .config_paths
            .iter()
            .copied()
            .chain(fragments)
            .map(|path| (path, std::cell::OnceCell::new()))
            .collect();
        around
    }
    /// The version the committed lockfiles record for `dep`'s loose request,
    /// the lowest when they disagree, so an update moves each of them.
    /// `None` when none records one the Count can order.
    fn locked_version(&self, dep: &Dependency, key: &str) -> Option<String> {
        let scheme = patchula_versioning::Ecosystem::Loose;
        let mut versions = BTreeSet::new();
        for path in locks(dep) {
            let Some(cell) = self.locks.get(path.as_str()) else {
                continue;
            };
            let recorded = cell.get_or_init(|| {
                self.files
                    .get(&path)
                    .and_then(|text| text.read().ok())
                    .map(self::recorded)
                    .unwrap_or_default()
            });
            let entries = recorded.get(key).map(Vec::as_slice).unwrap_or_default();
            versions.extend(
                entries
                    .iter()
                    .filter(|entry| {
                        request::allows(&dep.current, &entry.version)
                            && entry
                                .requests
                                .as_ref()
                                .is_none_or(|requests| requests.contains(&dep.current))
                    })
                    .map(|entry| entry.version.clone()),
            );
        }
        versions
            .into_iter()
            .filter_map(|version| Some((scheme.parse(&version).ok()?, version)))
            .min_by(|(a, _), (b, _)| scheme.order(a, b))
            .map(|(_, version)| version)
    }
    /// The files `config` includes that the Count follows, in the order
    /// written. A `.miserc.toml` includes nothing.
    fn included<'a>(&'a self, config: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        (!paths::miserc(config))
            .then(|| self.layout.included(config))
            .into_iter()
            .flatten()
    }
    /// Whether a configuration includes `path`.
    fn included_anywhere(&self, path: &str) -> bool {
        self.layout
            .includers(path)
            .any(|config| !paths::miserc(config))
    }
    /// The configurations that include `path` and leave its declaration
    /// of the tool `key` live, which are the ones mise installs it for.
    fn including<'a>(&'a self, path: &str, key: &'a str) -> Vec<&'a str> {
        self.layout
            .live_includers(path, key)
            .filter(|config| !paths::miserc(config))
            .collect()
    }
    /// The mise configuration at `path` as a document, when the Count read
    /// and parsed it.
    fn config(&self, path: &str) -> Option<&Document<&'f str>> {
        let (path, text) = self.files.get_key_value(path)?;
        let cell = self.configs.get(path.as_str())?;
        cell.get_or_init(|| Document::parse(text.read().ok()?).ok())
            .as_ref()
    }
}

/// The NuGet feeds around `dir` that are not nuget.org's, which mise's
/// dotnet backend reads when it runs there.
fn dotnet_project(dir: &str, tool: &str, around: &Around<'_>) -> Option<String> {
    let feeds = around.feeds;
    let package = tool.split_once(':').map_or(tool, |(_, name)| name);
    match feeds.origin(&format!("{dir}x"), package) {
        crate::origins::Origin::Index(crate::origins::Named::Public) => None,
        _ => Some(format!("NuGet feeds around {dir} that are not nuget.org's")),
    }
}

/// The project's own registry settings a package backend reads when mise
/// runs it in `dir`: NuGet feeds for dotnet. One the Count cannot read
/// counts; a backend whose row states `project: None` has no such check.
fn project_redirect(kind: &str, dir: &str, tool: &str, around: &Around<'_>) -> Option<String> {
    BACKENDS
        .iter()
        .find(|backend| backend.names.contains(&kind))
        .and_then(|backend| backend.project.as_ref())
        .and_then(|project| (project.check)(dir, tool, around))
}

/// Why the lookup of the mise tool `dep` cannot be taken to list what mise
/// installs: the Count lists versions in a sandbox without the project's
/// configuration, while mise installs a tool with it. A mise configuration
/// governing the tool's folder, one above it or one below it that holds
/// anything but plain tables and settings, or `[env]` that could redirect
/// one of the tool's backends; one the Count cannot read; or the project's
/// own registry settings for a package backend fail the lookup. Options on
/// the tool's own entry do not: they travel with the tool to mise.
///
/// `contexts` are the configurations whose tasks request this tool, directly
/// or through a template.
fn redirected(
    dep: &Dependency,
    key: &str,
    contexts: &[&str],
    around: &Around<'_>,
) -> Option<String> {
    let files = around.files;
    let configs = &around.config_paths;
    // An unread config may include any file through `task_config`, from any
    // folder, so it may govern this one however far away it is.
    if let Some(config) = configs
        .iter()
        .find(|config| files.get(**config).is_some_and(|text| text.read().is_err()))
    {
        return Some(format!(
            "{config}, which the Count cannot read and which may include this configuration"
        ));
    }
    // A tool in an included file is a tool of each configuration that
    // includes it, and every lockfile mise writes those configurations to
    // is regenerated.
    let fragment = around.included_anywhere(dep.file.as_str());
    let including = around.including(dep.file.as_str(), key);
    let task_file = around
        .layout
        .task_configs(dep.file.as_str())
        .next()
        .is_some();
    // A monorepo form whose union the Count does not reproduce fails every
    // tool whose lockfile ownership it decides.
    let owners = std::iter::once(dep.file.as_str())
        .chain(including.iter().copied())
        .chain(contexts.iter().copied());
    for config in owners {
        if let Some(why) = around.layout.monorepo_refusal(config) {
            return Some(why);
        }
    }
    // A task include the Count does not follow may hold tasks that change
    // what each context runs with.
    for config in std::iter::once(dep.file.as_str())
        .filter(|_| !contexts.is_empty())
        .chain(contexts.iter().copied())
    {
        if let Some(why) = around
            .layout
            .task_includer(config)
            .and_then(|includer| includer.include_refusals.first())
        {
            return Some(why.clone());
        }
    }
    let dirs = tool_dirs(dep, &including, contexts);
    let tool = patchula_mise::split(&dep.package).0;
    let mut kinds = backends(tool, key);
    kinds.push(format!("tool:{key}"));
    // A file mise never loads as configuration is in the mise manager's
    // hands only because a FileSet gives it there: no `mise install` reads
    // its tools with the repository's configuration, so no config's
    // settings or variables, and no project registry, move them. One a
    // configuration names in `include` is part of that configuration. A
    // `.miserc.toml` that may govern its folder can rename the configuration
    // files mise reads, so the file keeps every check there.
    if !paths::loaded_by_name(&dep.file)
        && !task_file
        && !fragment
        && !configs
            .iter()
            .any(|config| paths::miserc(config) && governs(&dirs, config))
    {
        return None;
    }
    let embedded = embedded_aube(
        &configs
            .iter()
            .filter(|config| governs(&dirs, config))
            .map(|config| around.config(config))
            .collect::<Vec<_>>(),
    );
    let mut related = Vec::new();
    for config in configs {
        if !governs(&dirs, config) {
            continue;
        }
        related.push(*config);
        let text = files.get(*config)?;
        if let Some(why) = around.layout.refusals(config) {
            return Some(why);
        }
        // An included file is part of the configuration: its tables and
        // `[env]` count exactly as the configuration's own.
        let parts = std::iter::once((*config, (*config).to_owned())).chain(
            around
                .included(config)
                .map(|fragment| (fragment, format!("{fragment}, which {config} includes"))),
        );
        for (part, label) in parts {
            let Some(redirected) = text
                .read()
                .ok()
                .and_then(|_| redirected_backends(part, around.config(part)))
            else {
                return Some(Unread::Failed.reason(part));
            };
            if redirected.contains("*")
            || kinds.iter().any(|kind| redirected.contains(kind))
            // mise installs with the first backend its registry lists; the
            // rest are fallbacks. Where an entry routes some versions to a
            // later backend (`min_version`), that later backend is still in
            // `kinds` and its own marks apply; an entry that routed versions
            // to an unknown backend this way would slip past the `env`
            // marker, and none does today.
            || (redirected.contains(ENV) && kinds.first().is_some_and(|kind| env_unknown(kind)))
            || (!embedded
                && redirected.contains(NPM_ENV)
                && kinds.iter().any(|kind| kind == "npm"))
            || (redirected.contains(NPM_REGISTRY) && kinds.iter().any(|kind| kind == "npm"))
            {
                return Some(format!(
                    "settings in {label} may move where mise installs it from"
                ));
            }
        }
    }
    // mise layers onto a task's tool the [tools] entries of the hierarchy
    // of the configuration that owns the task (`collect_tools_from_dir` in
    // `src/task/task_tool_installer.rs`): its root and those above it, with
    // the files they include.
    if contexts.iter().any(|context| {
        let task_dir = paths::config_root(context).unwrap_or_default();
        related.iter().any(|config| {
            task_dir.starts_with(paths::config_root(config).unwrap_or_default())
                && std::iter::once(*config)
                    .chain(around.included(config))
                    .any(|part| tools_options(around.config(part), key))
        })
    }) {
        return Some(TASK_OPTIONS.into());
    }
    dirs.iter().find_map(|dir| {
        kinds
            .iter()
            .find_map(|kind| project_redirect(kind, dir, tool, around))
    })
}

/// The folders a mise tool is installed from: its file's, and the root of
/// each configuration whose tasks request it (`contexts`). A tool in a file
/// configurations name in `include` is installed from the folders of those
/// that leave it live (`including`), and from the file's own only when mise
/// also reads it there by its name.
fn tool_dirs<'a>(dep: &'a Dependency, including: &[&'a str], contexts: &[&'a str]) -> Vec<&'a str> {
    let own = &dep.file[..dep.file.rfind('/').map_or(0, |i| i + 1)];
    let mut dirs: Vec<&str> = if including.is_empty() {
        vec![own]
    } else {
        paths::loaded_by_name(&dep.file)
            .then_some(own)
            .into_iter()
            .collect()
    };
    for config in including.iter().chain(contexts) {
        dirs.push(paths::config_root(config).unwrap_or_default());
    }
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

/// Whether `config` governs a tool installed from `dirs`: it configures one
/// of them or a folder above, where mise reads it there, or a folder below,
/// where mise run there installs the tool too.
fn governs(dirs: &[&str], config: &str) -> bool {
    let folder = paths::config_root(config).unwrap_or_default();
    dirs.iter()
        .any(|dir| dir.starts_with(folder) || folder.starts_with(*dir))
}

/// Whether `config`'s `[tools]` gives the canonical tool `key`
/// options: in brackets on the name, or beside the version in a table.
fn tools_options(config: Option<&Document<&str>>, key: &str) -> bool {
    let Some(doc) = config else {
        return false;
    };
    let optioned = |table: &dyn toml_edit::TableLike| table.iter().any(|(key, _)| key != "version");
    doc.get("tools")
        .and_then(|tools| tools.as_table_like())
        .into_iter()
        .flat_map(|tools| tools.iter())
        .filter(|(name, _)| patchula_mise::lock_key(name) == key)
        .any(|(name, item)| {
            name.contains('[')
                || item.as_table_like().is_some_and(optioned)
                || item.as_array().is_some_and(|values| {
                    values
                        .iter()
                        .any(|v| v.as_inline_table().is_some_and(|t| optioned(t)))
                })
        })
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        let requested = requested(dep);
        Proposing {
            selector_resolved: true,
            written: if requested {
                Written::Request
            } else {
                Written::Range
            },
            lock: Lock {
                keeps_ranges: requested,
                movable: requested,
                ..Proposing::BASE.lock
            },
            ..Proposing::BASE
        }
    }
    /// Every file mise reads tools from by its name (`tools_file`), the
    /// lockfiles beside them, and the files in its default task directories.
    fn selected(&self, _config: &Config, path: &str) -> bool {
        paths::tools_file(path) || paths::lockfile(path) || paths::in_task_directory(path)
    }
    /// The task files the configurations read so far include from outside
    /// the default task directories, which the default selection does not
    /// name, and the files they name in `include`. A task file `exclude`
    /// leaves out is not read: no manager extracts it.
    fn more<'a>(&self, config: &Config, files: &'a Files) -> Option<PathPredicate<'a>> {
        let tree = FilesTree::new(files);
        let layout = resolve::resolve(&tree);
        let includes: Vec<_> = layout
            .configs()
            .filter(|(path, _)| paths::tools_file(path))
            .flat_map(|(_, config)| {
                config
                    .task_includes
                    .iter()
                    .flatten()
                    .filter_map(|entry| resolve::TaskInclude::new(&config.root, entry).ok())
            })
            .collect();
        // The files configurations name in `include` are part of them, so
        // they are read whatever `exclude` leaves out, as the
        // configurations are: their `[env]` can move a tool.
        let fragments: Vec<(String, Vec<String>)> = layout
            .configs()
            .filter(|(path, layout)| !paths::miserc(path) && !layout.include_entries.is_empty())
            .map(|(path, layout)| (path.to_owned(), layout.include_entries.clone()))
            .collect();
        let exclude = config.exclude.clone();
        (!includes.is_empty() || !fragments.is_empty()).then(move || {
            Box::new(move |path: &str| {
                // The tree indexed once, with the candidate added.
                let probe = ProbeTree {
                    files: &tree,
                    extra: path,
                };
                fragments.iter().any(|(config, entries)| {
                    entries.iter().any(|entry| {
                        resolve::include_target(&probe, config, entry)
                            .is_ok_and(|target| target == path)
                    })
                }) || (exclude.is_empty() || !exclude.matches(path))
                    && includes.iter().any(|entry| entry.matches(&probe, path))
            }) as PathPredicate<'a>
        })
    }
    /// A task directory holds whatever a project keeps there; a file that is
    /// not text, or is too large, is no task this reads.
    fn shared_name(&self, path: &str) -> bool {
        paths::in_task_directory(path) && !path.ends_with(".toml")
    }
    fn declared_form(
        &self,
        dep: &Dependency,
        current: &str,
        value: &str,
    ) -> Result<Option<String>, String> {
        if !current.starts_with("tag:") {
            return Ok(None);
        }
        if current.strip_prefix("tag:") != Some(&dep.current) {
            return Err("mise tag location mismatch".into());
        }
        Ok(Some(format!("tag:{value}")))
    }
    fn prepare<'a>(
        &self,
        scanner: &'a Scanner,
        files: &'a Files,
        shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        let resolved = layout(files);
        let (task_files, mut unknown_includes) = task_files(
            files
                .iter()
                .filter(|(path, _)| scanner.selected(Manager::Mise, path)),
            &resolved,
        );
        let feeds = shared.feeds.as_ref().expect("NuGet feeds prepared");
        // The tools of a file a selected configuration names in `include`
        // are the configurations'. A file mise also reads by its own name
        // stays a configuration.
        let fragments = resolved.fragments(|config| {
            paths::tools_file(config) && scanner.selected(Manager::Mise, config)
        });
        // The task files and included files of the selected configurations
        // are read wherever they are.
        let included: BTreeSet<String> =
            task_files.keys().chain(fragments.keys()).cloned().collect();
        let around = Around::of_configs(files, feeds, resolved);
        Ok(Prepared {
            also: Some(Box::new(move |path: &str| included.contains(path))),
            extract: Some(Box::new(move |path, text, out| {
                // Read for the versions it records (`locked_version`).
                if paths::lockfile(path) {
                    return Ok(());
                }
                let role = match (fragments.get(path), task_files.get(path)) {
                    (Some(shadowed), _) => Role::Fragment(shadowed),
                    (None, Some(_)) => Role::TaskFile,
                    (None, None) => Role::Named,
                };
                let result = extract(&around, path, text, role, &mut out.skipped);
                file_result(out, path, result);
                Ok(())
            })),
            finish: Some(Box::new(move |out| {
                out.warnings.extend(unknown_includes.take());
                Ok(())
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mise dependency sidecar is mise's alone: no manager selects it,
    /// and only mise may write it, whatever its file name means elsewhere.
    #[test]
    fn mise_sidecars_belong_to_mise() {
        let config = patchula_config::defaults().unwrap();
        let scanner = crate::Scanner::new(&config).unwrap();
        for path in [
            ".mise/locks/npm-skills/1.9.1/package.json",
            ".mise/locks/npm-skills/1.9.1/aube-lock.yaml",
            "app/.mise/locks/pipx-black/24.1.0/pyproject.toml",
            ".mise/locks/pipx-black/24.1.0/uv.lock",
            ".config/mise/locks/npm-skills/1.9.1/package.json",
            ".mise/locks/mise.local/npm-skills/1.9.1/package.json",
        ] {
            assert!(paths::sidecar(path), "{path}");
            assert!(!scanner.needs(path), "{path}");
            assert!(crate::roles::roles(path).writable, "{path}");
            for manager in Manager::ALL {
                assert_eq!(
                    crate::roles::eco_roles(*manager, path).writable,
                    *manager == Manager::Mise,
                    "{path}: {manager:?}"
                );
            }
        }
        // A file mise does not write in a sidecar has no role at all.
        for path in [
            ".mise/locks/npm-skills/1.9.1/blob.bin",
            ".mise/locks/npm-skills/1.9.1/.npmrc",
        ] {
            assert!(paths::sidecar(path), "{path}");
            assert!(!scanner.needs(path), "{path}");
            assert!(!crate::roles::roles(path).writable, "{path}");
            assert!(!crate::roles::roles(path).read, "{path}");
        }
        for path in [
            "package.json",
            ".mise/locks",
            "mise/locks/npm-skills/1.9.1/package.json",
            ".config/locks/npm-skills/1.9.1/package.json",
            "locks/.mise/package.json",
        ] {
            assert!(!paths::sidecar(path), "{path}");
        }
    }
}
