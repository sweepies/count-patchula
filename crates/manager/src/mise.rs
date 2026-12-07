use crate::roles::leaf;
use crate::*;
use std::{
    collections::BTreeSet,
    path::{Component, Path},
};
use toml_edit::{Document, Value};

mod follow;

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

/// Whether a directory walk for task files skips `below`, a path relative
/// to the walk's root, as configuration. mise's
/// `is_mise_config_file_in_task_include` (`src/config/mod.rs`) matches
/// `DEFAULT_CONFIG_FILENAMES` (see `config_root`) against the relative
/// path and the file name. The walk never enters a hidden folder, and
/// with no `MISE_ENV` that leaves `mise.toml` and `mise.local.toml` under
/// any folder, and `mise/config.toml`, `mise/config.local.toml`,
/// `mise/conf.d/*.toml` and `mise/conf.d/*/mise.toml` and
/// `mise.local.toml` at the root.
fn walk_config(below: &str) -> bool {
    matches!(leaf(below), "mise.toml" | "mise.local.toml")
        || matches!(
            below.split('/').collect::<Vec<_>>()[..],
            ["mise", "config.toml" | "config.local.toml"]
                | ["mise", "conf.d", _]
                | ["mise", "conf.d", _, "mise.toml" | "mise.local.toml"]
        ) && below.ends_with(".toml")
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
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for component in Path::new(include).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str().unwrap_or_default()),
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Vec::new();
                }
            }
            Component::RootDir | Component::Prefix(_) => return Vec::new(),
        }
    }
    let pattern = parts.join("/");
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
        below.split('/').any(|part| part.starts_with('.')) || walk_config(below)
    };
    paths
        .filter(|path| {
            path.ends_with(".toml")
                && (*path == pattern
                    || ((file.is_match(path) || directory.is_match(path)) && !configuration(path)))
        })
        .collect()
}

/// mise's default task directories, relative to a config's folder, which it
/// searches when the config sets no `task_config.includes`
/// (`DEFAULT_TASK_INCLUDES` in mise's `src/config/mod.rs`).
const TASK_DIRECTORIES: &[&str] = &[
    "mise-tasks",
    ".mise-tasks",
    ".mise/tasks",
    ".config/mise/tasks",
    "mise/tasks",
];

/// `path` relative to `directory`, when it lies below it, through no
/// hidden name and as nothing mise reads as configuration there: what a
/// task directory walk loads.
fn walked<'a>(directory: &str, path: &'a str) -> Option<&'a str> {
    let below = if directory.is_empty() {
        path
    } else {
        path.strip_prefix(directory)?.strip_prefix('/')?
    };
    (!below.is_empty()
        && !below.split('/').any(|part| part.starts_with('.'))
        && !walk_config(below))
    .then_some(below)
}

/// Whether `path` lies in one of mise's default task directories of some
/// folder: a file task, or a TOML task file, of a configuration there that
/// sets no includes.
pub fn in_task_directory(path: &str) -> bool {
    TASK_DIRECTORIES.iter().any(|dir| {
        path.match_indices(&format!("{dir}/")).any(|(at, marker)| {
            (at == 0 || path.as_bytes()[at - 1] == b'/')
                && walked(&path[..at + marker.len() - 1], path).is_some()
        })
    })
}

/// The task files a configuration rooted at `directory` reads from `paths`:
/// with `includes`, the TOML files `included_files` finds and every other
/// file below an included directory; without, every
/// file below mise's default task directories. A TOML file there is a TOML
/// task file, any other a file task, whose `#MISE` header (`task_header_entries`)
/// can name tools.
pub fn task_files_of<'a>(
    directory: &str,
    includes: Option<&[&str]>,
    paths: &[&'a str],
) -> Vec<&'a str> {
    let join = |include: &str| -> Option<String> {
        let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
        for component in Path::new(include).components() {
            match component {
                Component::Normal(part) => parts.push(part.to_str()?),
                Component::CurDir => {}
                Component::ParentDir => {
                    parts.pop()?;
                }
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        Some(parts.join("/"))
    };
    // Every file a walk of `root` loads; TOML ones only when `tomls`.
    let below = |root: &str, tomls: bool| -> Vec<&'a str> {
        paths
            .iter()
            .filter(|path| (tomls || !path.ends_with(".toml")) && walked(root, path).is_some())
            .copied()
            .collect()
    };
    let mut out = BTreeSet::new();
    match includes {
        Some(includes) => {
            for include in includes {
                // mise reads file tasks from an included directory only; an
                // include that names a script names nothing.
                if let Some(root) = join(include) {
                    out.extend(below(&root, false));
                }
                out.extend(included_files(directory, include, paths.iter().copied()));
            }
        }
        None => {
            for dir in TASK_DIRECTORIES {
                if let Some(root) = join(dir) {
                    out.extend(below(&root, true));
                }
            }
        }
    }
    out.into_iter().collect()
}

/// The `#MISE` header lines of a file task, each as its line number, the
/// byte offset of its text in `text` and that text: a comment marker (`#`, `//`, `--` or
/// `::`), optional whitespace, then `MISE` or `[MISE]` and a space, as
/// mise's `src/task/task_script_parser.rs` reads a header. A byte order
/// mark before the first line is skipped, as mise skips it.
fn header_lines(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut offset = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    for (number, line) in text[offset..].split_inclusive('\n').enumerate() {
        let body = line.trim_end_matches(['\n', '\r']);
        let rest = ["#", "//", "--", "::"]
            .iter()
            .find_map(|marker| body.strip_prefix(marker))
            .map(|rest| rest.trim_start_matches([' ', '\t']))
            .and_then(|rest| {
                rest.strip_prefix("[MISE]")
                    .or_else(|| rest.strip_prefix("MISE"))
            })
            .and_then(|rest| rest.strip_prefix(' '));
        if let Some(rest) = rest {
            let toml = rest.trim_start_matches(' ');
            out.push((number, offset + (body.len() - toml.len()), toml));
        }
        offset += line.len();
    }
    out
}

/// One entry of a file task's `#MISE` header: its TOML text, which may span
/// several header lines, and where each line's text starts in it and in
/// the file.
#[derive(Clone)]
pub struct HeaderEntry {
    pub toml: String,
    lines: Vec<(usize, usize)>,
}

impl HeaderEntry {
    /// Where byte `at` of `toml` lies in the file.
    pub fn offset(&self, at: usize) -> usize {
        let (start, file) = self
            .lines
            .iter()
            .rev()
            .find(|(start, _)| *start <= at)
            .copied()
            .unwrap_or_default();
        file + (at - start)
    }
}

/// The entries of a file task's `#MISE` header, as mise's
/// `scan_mise_header_entries` reads them: a line that starts `key =` starts
/// an entry, and the lines after it join it while it leaves a bracket open
/// (`#MISE depends=[` .. `#MISE ]`). An entry is kept whether or not it
/// parses, and one a line that is no header line cuts short is kept as it
/// stands, for the parse to refuse, as mise keeps it. A header line that
/// starts no entry names nothing.
pub fn task_header_entries(text: &str) -> Vec<HeaderEntry> {
    // A line starts an entry when the text before its first `=` outside a
    // string is a TOML key path, quoted segments included
    // (`tools."github:org/tool".version = ...`).
    let starts_entry = |line: &str| {
        let mut quote = None;
        let at = line.char_indices().find_map(|(at, c)| {
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '=') => return Some(at),
                _ => {}
            }
            None
        });
        at.is_some_and(|at| toml_edit::Key::parse(line[..at].trim()).is_ok())
    };
    // Whether `toml` leaves a bracket or a multi-line string open, as
    // mise's `TomlOpenState` tracks it: strings and comments aside.
    let open = |toml: &str| {
        let (mut depth, mut multiline): (i32, Option<&str>) = (0, None);
        for line in toml.lines() {
            let mut rest = line;
            let mut quote = None;
            while !rest.is_empty() {
                if let Some(delimiter) = multiline {
                    match rest.find(delimiter) {
                        Some(end) => {
                            rest = &rest[end + 3..];
                            multiline = None;
                        }
                        None => rest = "",
                    }
                    continue;
                }
                if quote.is_none()
                    && let Some(delimiter) = ["\"\"\"", "\'\'\'"]
                        .into_iter()
                        .find(|d| rest.starts_with(d))
                {
                    multiline = Some(delimiter);
                    rest = &rest[3..];
                    continue;
                }
                let c = rest.chars().next().unwrap_or_default();
                match (quote, c) {
                    (Some(q), c) if c == q => quote = None,
                    (Some(_), _) => {}
                    (None, '#') => break,
                    (None, '"' | '\'') => quote = Some(c),
                    (None, '[' | '{') => depth += 1,
                    (None, ']' | '}') => depth -= 1,
                    _ => {}
                }
                rest = &rest[c.len_utf8()..];
            }
        }
        depth > 0 || multiline.is_some()
    };
    let mut out = Vec::new();
    // The entry being folded, and the line it reached.
    let mut pending: Option<(HeaderEntry, usize)> = None;
    for (number, offset, line) in header_lines(text) {
        if let Some((mut entry, last)) = pending.take() {
            if number == last + 1 {
                entry.toml.push('\n');
                entry.lines.push((entry.toml.len(), offset));
                entry.toml.push_str(line);
                if open(&entry.toml) {
                    pending = Some((entry, number));
                } else {
                    out.push(entry);
                }
                continue;
            }
            // Any other line between header lines ends an open entry.
            out.push(entry);
        }
        if !starts_entry(line) {
            continue;
        }
        let entry = HeaderEntry {
            toml: line.to_owned(),
            lines: vec![(0, offset)],
        };
        if open(&entry.toml) {
            pending = Some((entry, number));
        } else {
            out.push(entry);
        }
    }
    out.extend(pending.map(|(entry, _)| entry));
    out
}

/// The TOML task files configs include, each with the config that includes it,
/// and the warning for a config the Count cannot read or parse. mise reads a
/// task file as tasks only: a top-level `[tools]` there is a task named
/// `tools`, not the tool section a config has.
///
/// A config the Count cannot read or parse may include any other selected
/// TOML file, in any folder, through `[task_config] includes`. Each such file
/// then reads as a config, losing its task tools, so the warning covers every
/// mise lookup rather than the broken file's folder.
pub(super) fn task_files<'a>(
    files: impl Iterator<Item = (&'a String, &'a crate::Text)>,
    all: &Files,
) -> (BTreeMap<String, String>, Option<Warning>) {
    let mut found = BTreeMap::new();
    let mut broken = Vec::new();
    let mut tomls = 0;
    // Only a TOML file can be a configuration that includes task files.
    // Nor can a TOML file in a task directory that is no configuration's
    // name: mise reads it as a task file, if a configuration does.
    for (path, text) in files.filter(|(path, _)| {
        path.ends_with(".toml") && (config_file(path) || !in_task_directory(path))
    }) {
        tomls += 1;
        let doc = match text.read() {
            Ok(text) => Document::parse(text).map_err(|e| format!("{path}: {e}")),
            Err(unread) => Err(unread.reason(path)),
        };
        let doc = match doc {
            Ok(doc) => doc,
            Err(why) => {
                broken.push((path, why));
                continue;
            }
        };
        let includes: Option<Vec<&str>> = doc
            .get("task_config")
            .and_then(|config| config.get("includes"))
            .and_then(|includes| includes.as_array())
            .map(|includes| includes.iter().filter_map(Value::as_str).collect());
        // Without includes, only a configuration reads mise's default task
        // directories.
        if includes.is_none() && !config_file(path) {
            continue;
        }
        // A configuration in a folder (`.config/mise/mise.toml`) reads its
        // includes and task directories from the folder it configures.
        let directory = config_root(path)
            .unwrap_or_else(|| path.rsplit_once('/').map_or("", |(directory, _)| directory));
        let paths: Vec<&str> = all.keys().map(String::as_str).collect();
        for task_file in task_files_of(directory, includes.as_deref(), &paths)
            .into_iter()
            .filter(|task_file| task_file != path)
        {
            found
                .entry(task_file.to_owned())
                .or_insert_with(|| path.clone());
        }
    }
    // A task file's own `[task_config]` is a task, not an include.
    let tasks: BTreeSet<_> = found.keys().cloned().collect();
    found.retain(|_, config| !tasks.contains(config));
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

/// Why mise refuses `tools`, a task's tool table, or `None` when it takes
/// it. mise 2026.12.0 reads each task tool as a version string, or a table
/// with exactly one of `version`, `path`, `prefix` and `ref`, as a string
/// (`TaskToolValue` and `ParsedToolMap` in
/// `crates/mise-config/src/task.rs`); a list of versions, which `[tools]`
/// takes, is neither. Where the refusal lands depends on the file: a file
/// task's header loses its whole `tools` (`header_decl` in
/// `src/task/mod.rs`), and a TOML task file or a configuration is refused
/// whole.
pub fn task_tools_refusal(tools: &toml_edit::Item) -> Option<String> {
    let Some(tools) = tools.as_table_like() else {
        return Some("its `tools` is not a table".into());
    };
    tools.iter().find_map(|(name, item)| {
        let refuse = |why: &str| Some(format!("its tool `{name}` {why}"));
        if item.as_str().is_some() {
            return None;
        }
        let Some(table) = item.as_table_like() else {
            return refuse("is neither a version nor a table");
        };
        let selectors: Vec<_> = ["version", "path", "prefix", "ref"]
            .into_iter()
            .filter_map(|key| table.get(key).map(|value| (key, value)))
            .collect();
        match selectors[..] {
            [(_, value)] if value.as_str().is_some() => None,
            [(key, _)] => refuse(&format!("has a `{key}` that is not a string")),
            [] => refuse("names none of `version`, `path`, `prefix` and `ref`"),
            _ => refuse("names more than one of `version`, `path`, `prefix` and `ref`"),
        }
    })
}

/// Why mise drops a file task's `tools`, from its header's entries: mise
/// merges every entry into one table before it reads them, tables key by
/// key and any other value over the one before (`merge_header_value` in
/// `src/task/mod.rs`), so two entries can make a tool mise refuses.
pub fn task_header_refusal<'a>(
    entries: impl IntoIterator<Item = &'a toml_edit::Table>,
) -> Option<String> {
    fn merge(into: &mut toml_edit::Table, from: &dyn toml_edit::TableLike) {
        for (key, item) in from.iter() {
            if let (Some(new), Some(old)) = (
                item.as_table_like(),
                into.get(key).and_then(toml_edit::Item::as_table_like),
            ) {
                let mut table = toml_edit::Table::new();
                merge(&mut table, old);
                merge(&mut table, new);
                into.insert(key, toml_edit::Item::Table(table));
            } else {
                into.insert(key, item.clone());
            }
        }
    }
    let mut header = toml_edit::Table::new();
    for entry in entries {
        merge(&mut header, entry);
    }
    task_tools_refusal(header.get("tools")?)
}

/// The refusal of the first task among `tasks` whose `tools` mise refuses.
fn tasks_refusal<'a>(
    tasks: impl Iterator<Item = (&'a str, &'a toml_edit::Item)>,
) -> Option<String> {
    tasks.into_iter().find_map(|(task, item)| {
        let why = task_tools_refusal(item.get("tools")?)?;
        Some(format!("task `{task}`: {why}"))
    })
}

struct Reader<'a, 'b> {
    path: &'a str,
    text: &'a Lines<'b>,
    /// The file task header entry being read, whose offsets place its
    /// TOML in `text`.
    header: Option<HeaderEntry>,
    included_by: Option<&'a str>,
    out: Vec<Dependency>,
    skipped: &'a mut Vec<Skipped>,
}

/// `included_by` is the config that includes this file as a task file.
pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    included_by: Option<&str>,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Dependency>, String> {
    let mut reader = Reader {
        path,
        text,
        header: None,
        included_by,
        out: Vec::new(),
        skipped,
    };
    if path.ends_with(".tool-versions") {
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
                            "",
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
    } else if included_by.is_none() && in_task_directory(path) && !loaded_by_name(path) {
        // A file in a task directory that no configuration reads as a task
        // file is nothing mise reads.
    } else if !path.ends_with(".toml") {
        // A file task names its tools in its `#MISE` header, whose entries
        // mise merges into one table before it reads `tools`. A tool it
        // refuses there costs the header every tool, and an entry that does
        // not parse makes mise refuse every task (`parse_mise_header_toml`
        // in `src/task/mod.rs`).
        let mut entries = Vec::new();
        for entry in task_header_entries(text) {
            let header = Document::parse(entry.toml.clone()).map_err(|e| {
                format!("mise refuses this file task: a header entry does not parse: {e}")
            })?;
            entries.push((header, entry));
        }
        let refusal = task_header_refusal(entries.iter().map(|(header, _)| header.as_table()));
        if let Some(why) = refusal {
            reader.skipped.push(Skipped {
                manager: Manager::Mise,
                file: path.into(),
                line: None,
                value: "tools".into(),
                reason: format!("mise ignores this file task's tools: {why}"),
            });
        } else {
            for (header, entry) in &entries {
                reader.header = Some(entry.clone());
                reader.task_tools(header.as_item(), "/task");
            }
            reader.header = None;
        }
    } else {
        let doc = Document::parse(text).map_err(|e| e.to_string())?;
        if included_by.is_some() {
            if let Some(why) = tasks_refusal(doc.iter()) {
                return Err(format!("mise refuses this task file: {why}"));
            }
            // A task file holds tasks as top-level tables, written without the
            // `tasks.` prefix.
            for (task, item) in doc.iter() {
                reader.task_tools(item, &format!("/{}", pointer_token(task)));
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
                reader.tools_in(tools, "");
            }
            if let Some(tasks) = doc.get("tasks").and_then(|v| v.as_table_like()) {
                for (task, item) in tasks.iter() {
                    reader.task_tools(item, &format!("/tasks/{}", pointer_token(task)));
                }
            }
        }
    }
    Ok(reader.out)
}
impl Reader<'_, '_> {
    fn task_tools(&mut self, task: &toml_edit::Item, prefix: &str) {
        if let Some(tools) = task.get("tools").and_then(|v| v.as_table_like()) {
            self.tools_in(tools, prefix);
        }
    }
    fn tools_in(&mut self, tools: &dyn toml_edit::TableLike, prefix: &str) {
        for (name, item) in tools.iter() {
            if let Some(value) = item.as_value() {
                self.collect(prefix, name, value, None);
            } else if let Some(table) = item.as_table_like()
                && let Some(value) = table.get("version").and_then(|v| v.as_value())
            {
                self.collect(prefix, name, value, Some(table));
            }
        }
    }
    /// `entry` is the table the version sits in, whose other keys are the
    /// tool's options.
    fn collect(
        &mut self,
        prefix: &str,
        name: &str,
        value: &Value,
        entry: Option<&dyn toml_edit::TableLike>,
    ) {
        match value {
            Value::String(v) => {
                let span = value.span().expect("immutable parser retains spans");
                self.add(prefix, name, v.value(), span, entry);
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
                                self.collect(prefix, name, version, listing);
                            }
                        }
                        Value::String(_) => self.collect(prefix, name, value, listing),
                        _ => {}
                    }
                }
            }
            Value::InlineTable(table) => {
                if let Some(value) = table.get("version") {
                    self.collect(prefix, name, value, Some(table));
                }
            }
            _ => {}
        }
    }
    fn add(
        &mut self,
        prefix: &str,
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
        let task = !prefix.is_empty();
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
        self.out.push(Dependency {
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
            included_by: self.included_by.map(str::to_owned),
            registry,
        });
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

/// npm `package_manager` values mise 2026.12.0 knows. None of them reads
/// the project's `.npmrc`, `.yarnrc.yml` or `bunfig.toml` when mise installs
/// a tool: the embedded aube and `aube_cli` install into the tool's own
/// folder as their project, Bun runs there, and npm and pnpm install
/// globally, which skips project settings. Choosing one moves no tool by
/// itself; what moves npm tools is `[env]`, for the installers that see it
/// (`npm_env`).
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
    // mise 2026.12.0 runs uv, pipx and `cargo install` in the tool's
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

/// Top-level tables of a mise configuration that cannot change where a tool
/// installs from, apart from `env` and `settings`, which are read below.
const PLAIN_TABLES: [&str; 10] = [
    "tools",
    "tasks",
    "task_config",
    "vars",
    "env",
    "settings",
    "min_version",
    "redactions",
    "wrappers",
    // Files mise links or edits in the home folder: no tool install.
    "dotfiles",
];

/// Core tools, whose `[settings]` tables move only themselves.
const CORE_TOOLS: [&str; 12] = [
    "node", "python", "ruby", "java", "go", "rust", "erlang", "elixir", "bun", "deno", "zig",
    "swift",
];

/// The core tools whose version lists or installs read the configuration's
/// `[env]`, and the variables among it that move where they come from.
///
/// mise 2026.12.0 lists Python and Ruby versions with `python-build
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

/// The name mise knows a core tool by: `core:` is optional, and `nodejs`
/// and `golang` name node and go.
fn core_name(tool: &str) -> &str {
    match tool.strip_prefix("core:").unwrap_or(tool) {
        "nodejs" => "node",
        "golang" => "go",
        name => name,
    }
}

/// `[settings]` keys that cannot change where a tool installs from.
const PLAIN_SETTINGS: [&str; 21] = [
    "experimental",
    "lockfile",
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
    "verbose",
    "color",
    "status",
    "task_output",
    "task_timings",
    // The `[dotfiles]` feature's own settings.
    "dotfiles",
    // Which versions mise picks, by age; the Count applies its own release
    // age, and the versions still come from the same place.
    "minimum_release_age",
    "minimum_release_age_excludes",
];

/// The folders mise reads configuration from inside a directory, beside
/// that directory's own `mise.toml`.
const CONFIG_FOLDERS: [&str; 3] = [".config/mise/", ".mise/", "mise/"];

/// Whether `name` is `<stem>.toml` or `<stem>.<x>.toml` with `x` not
/// empty: the plain file and its `.local`, environment and environment
/// `.local` variants.
fn variant(name: &str, stem: &str) -> bool {
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_suffix(".toml"))
        .is_some_and(|rest| rest.is_empty() || rest.len() > 1 && rest.starts_with('.'))
}

/// The directory a mise configuration at `path` configures, with its
/// trailing slash, or none when mise reads no configuration by that name.
///
/// The names, from mise 2026.12.0 (the version `defaults.toml` pins):
/// `src/config/mod.rs` builds `DEFAULT_CONFIG_FILENAMES` from
/// `SHARED_CONFIG_FILENAMES`, `LOCAL_OVERRIDE_CONFIG_FILENAMES` and
/// `env_config_patterns`, each relative to a directory mise walks up
/// through. With `<dir>` each of `.config/mise`, `.mise` and `mise`:
///
/// - `mise.toml`, `.mise.toml`, `.config/mise.toml`, and the
///   `.local`, `<env>` and `<env>.local` variants of each
///   (`mise.local.toml`, `.mise.prod.toml`, `.config/mise.prod.local.toml`);
/// - `<dir>/config.toml` and its variants (`mise/config.local.toml`);
/// - `.config/mise/mise.toml` and `.config/mise/mise.local.toml`, with
///   no environment variants;
/// - `<dir>/conf.d/*.toml`, any name, environment suffixed or not, but
///   not a hidden one (`config_glob`);
/// - `<dir>/conf.d/<folder>/mise.toml` and its variants, the folder not
///   hidden (`is_conf_d_folder_file`).
///
/// `MISE_DEFAULT_CONFIG_FILENAME` and `MISE_OVERRIDE_CONFIG_FILENAMES`
/// replace these only from the environment or a `.miserc.toml`, which
/// counts below. `src/config/miserc.rs` (`find_miserc_files`) reads
/// `.miserc.toml`, `.miserc.local.toml` and `.config/miserc.toml` in each
/// directory; they can choose the environment and those overrides.
/// `.tool-versions`, also in the list, holds versions only.
///
/// Every file named `mise.toml` or a variant configures its own
/// directory, where mise reads it when run there. One mise reads from an
/// ancestor, such as `.config/mise.toml` or `mise/conf.d/x.toml`,
/// configures that ancestor: from there mise reads it in every folder
/// below.
pub fn config_root(path: &str) -> Option<&str> {
    // Every name below is a `.toml` file.
    if !path.ends_with(".toml") {
        return None;
    }
    let leaf = leaf(path);
    let dir = &path[..path.len() - leaf.len()];
    // A folder form names the directory above the folder.
    for folder in CONFIG_FOLDERS {
        for (at, _) in path.match_indices(folder) {
            if at != 0 && path.as_bytes()[at - 1] != b'/' {
                continue;
            }
            let rest = &path[at + folder.len()..];
            let read = match rest.split('/').collect::<Vec<_>>()[..] {
                [name] => {
                    variant(name, "config")
                        || folder == ".config/mise/"
                            && matches!(name, "mise.toml" | "mise.local.toml")
                }
                ["conf.d", name] => name.ends_with(".toml") && !name.starts_with('.'),
                ["conf.d", fragment, name] => !fragment.starts_with('.') && variant(name, "mise"),
                _ => false,
            };
            if read {
                return Some(&path[..at]);
            }
        }
    }
    // `.config/mise.toml` and `.config/miserc.toml` name the directory
    // above `.config`.
    if let Some(above) = dir
        .strip_suffix(".config/")
        .filter(|above| above.is_empty() || above.ends_with('/'))
        && (variant(leaf, "mise") || leaf == "miserc.toml")
    {
        return Some(above);
    }
    (variant(leaf, "mise")
        || variant(leaf, ".mise")
        || matches!(leaf, ".miserc.toml" | ".miserc.local.toml"))
    .then_some(dir)
}

/// The environment of a configuration named `leaf`, as mise's
/// `extract_env_from_config_path` (`src/lockfile.rs`) reads it with
/// `^(?:\.?mise|config)\.([^.]+)(?:\.local)?\.toml$`: `ci` for
/// `mise.ci.toml`, `.mise.ci.toml`, `config.ci.toml` or `mise.ci.local.toml`,
/// none for a base or plain local one.
fn config_env(leaf: &str) -> Option<&str> {
    let stem = leaf.strip_suffix(".toml")?;
    let stem = stem.strip_suffix(".local").unwrap_or(stem);
    let env = [".mise.", "mise.", "config."]
        .iter()
        .find_map(|prefix| stem.strip_prefix(prefix))?;
    (!env.is_empty() && !env.contains('.') && env != "local").then_some(env)
}

/// Whether mise counts a configuration named `leaf` as local, a file each
/// checkout keeps for itself: one with `.local.` in its name
/// (`is_local_config` in `src/lockfile.rs`).
pub fn local_config(leaf: &str) -> bool {
    leaf.contains(".local.")
}

/// Whether `path` is a file mise reads tools from by its name, as the Count
/// does: a configuration (`config_root`) other than a `.miserc.toml`, which
/// holds settings only, and a local one, which each checkout keeps for
/// itself (`local_config`); or a `.tool-versions`.
pub fn tools_file(path: &str) -> bool {
    let leaf = leaf(path);
    leaf == ".tool-versions" || (config_file(path) && !miserc(path) && !local_config(leaf))
}

/// The lockfile mise writes the tools of the configuration at `path` to
/// (`lockfile_path_for_config` in mise 2026.12.0's `src/lockfile.rs`):
/// `mise.lock` beside it, `mise.<env>.lock` for an environment
/// configuration, and `.local` in either name for a local one. A `conf.d`
/// file, and a `conf.d` folder's `mise.toml`, share the lockfile of the
/// folder that holds `conf.d`. `None` for a path mise reads no
/// configuration from.
pub fn lockfile_of(path: &str) -> Option<String> {
    config_root(path)?;
    let leaf = leaf(path);
    let local = if local_config(leaf) { ".local" } else { "" };
    let name = match config_env(leaf) {
        Some(env) => format!("mise.{env}{local}.lock"),
        None => format!("mise{local}.lock"),
    };
    let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let parent_name = parent.rsplit('/').next().unwrap_or(parent);
    let above =
        |dir: &'_ str| -> String { dir.rsplit_once('/').map_or("", |(up, _)| up).to_owned() };
    // `is_conf_d_folder_file` in `src/config/mod.rs`: a `mise.*.toml` in a
    // folder of a `conf.d` that `mise` or `.mise` holds.
    let owner = above(&above(parent));
    let folder_fragment = leaf.starts_with("mise.")
        && !parent_name.starts_with('.')
        && above(parent).rsplit('/').next() == Some("conf.d")
        && matches!(owner.rsplit('/').next(), Some("mise" | ".mise"));
    let dir = if parent_name == "conf.d" {
        above(parent)
    } else if folder_fragment {
        above(&above(parent))
    } else {
        parent.to_owned()
    };
    Some(if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    })
}

/// The files mise reads tools from in a directory, lowest precedence
/// first, as `DEFAULT_CONFIG_FILENAMES` in mise 2026.12.0's
/// `src/config/mod.rs` lays them out (`MISE_CONFIG_FILENAMES`, then
/// `env_config_patterns` for an environment); `*` is any one name, and
/// `{env}` an environment.
const LAYERS: &[&str] = &[
    ".tool-versions",
    ".config/mise/conf.d/*",
    ".config/mise/conf.d/*/mise.toml",
    ".config/mise/config.toml",
    ".config/mise/mise.toml",
    ".config/mise.toml",
    ".mise/conf.d/*",
    ".mise/conf.d/*/mise.toml",
    ".mise/config.toml",
    "mise/conf.d/*",
    "mise/conf.d/*/mise.toml",
    "mise/config.toml",
    "mise.toml",
    ".mise.toml",
    ".config/mise/conf.d/*/mise.{env}.toml",
    ".config/mise/config.{env}.toml",
    ".config/mise.{env}.toml",
    "mise/conf.d/*/mise.{env}.toml",
    "mise/config.{env}.toml",
    "mise.{env}.toml",
    ".mise/conf.d/*/mise.{env}.toml",
    ".mise/config.{env}.toml",
    ".mise.{env}.toml",
];

/// Where mise layers the tools file at `path` among the others, as a key
/// that sorts lowest precedence first: a directory nearer the root before
/// one below it, then the order of `LAYERS` in a directory, then the
/// path, as mise takes a glob's matches in order. mise reads the files
/// from the directory it runs in up to the root and lets each override
/// the ones before it (`load_config_paths`). `None` for a file mise reads
/// no tools from.
pub fn layer(path: &str) -> Option<(usize, usize, &str)> {
    let leaf = leaf(path);
    let root = if leaf == ".tool-versions" {
        &path[..path.len() - leaf.len()]
    } else {
        config_root(path)?
    };
    let depth = root.split('/').filter(|part| !part.is_empty()).count();
    // The path below its directory, with an environment written `{env}`.
    let below = &path[root.len()..];
    let shape = match config_env(leaf) {
        Some(env) if !local_config(leaf) => {
            let at = below.len() - leaf.len();
            format!(
                "{}{}",
                &below[..at],
                leaf.replacen(&format!(".{env}."), ".{env}.", 1)
            )
        }
        _ => below.to_owned(),
    };
    let parts: Vec<&str> = shape.split('/').collect();
    let index = LAYERS.iter().position(|layer| {
        let pattern: Vec<&str> = layer.split('/').collect();
        pattern.len() == parts.len()
            && pattern
                .iter()
                .zip(&parts)
                .all(|(want, part)| *want == "*" || want == part)
    })?;
    Some((depth, index, path))
}

/// The directory mise roots the configuration at `path` in
/// (`spelled_config_root` in mise 2026.12.0's
/// `src/config/config_file/config_root.rs`): the project for most names,
/// but its own folder for a `conf.d` folder's `mise.toml` and for
/// `.config/mise/mise.toml`. mise keeps one tool's requests from the
/// configurations of one root together, and lets a configuration of
/// another root replace them. `None` for a path mise reads no configuration
/// from.
pub fn owner_root(path: &str) -> Option<&str> {
    let root = config_root(path)?;
    let leaf = leaf(path);
    let parent = &path[..path.len() - leaf.len()];
    let folder = parent.trim_end_matches('/');
    let parent_name = folder.rsplit('/').next().unwrap_or(folder);
    let above = folder.rsplit_once('/').map_or("", |(up, _)| up);
    let owner = above.rsplit_once('/').map_or("", |(up, _)| up);
    let fragment = leaf.starts_with("mise.")
        && !parent_name.starts_with('.')
        && above.rsplit('/').next() == Some("conf.d")
        && matches!(owner.rsplit('/').next(), Some("mise" | ".mise"));
    let config_mise = matches!(leaf, "mise.toml" | "mise.local.toml")
        && (folder == ".config/mise" || folder.ends_with("/.config/mise"));
    Some(if fragment || config_mise {
        parent
    } else {
        root
    })
}

/// Whether `path` is a lockfile mise writes for configurations the Count
/// reads: `mise.lock`, or an environment's `mise.<env>.lock`. A local
/// configuration's lockfile is the checkout's own, as the configuration is.
pub fn lockfile(path: &str) -> bool {
    let leaf = leaf(path);
    leaf == "mise.lock"
        || leaf
            .strip_prefix("mise.")
            .and_then(|rest| rest.strip_suffix(".lock"))
            .is_some_and(|env| !env.is_empty() && !env.contains('.') && env != "local")
}

/// Whether `path` is a mise configuration file: one `config_root` names a
/// directory for.
pub(crate) fn config_file(path: &str) -> bool {
    config_root(path).is_some()
}

/// Whether mise reads `path` by its name: a configuration file, or a
/// `.tool-versions`. mise reads any other file only as a task file a
/// configuration includes, which only that configuration tells.
pub fn loaded_by_name(path: &str) -> bool {
    config_file(path) || leaf(path) == ".tool-versions"
}

/// Whether `path` lies below a directory where mise keeps a lockfile's
/// dependency sidecars, the `package.json` and `aube-lock.yaml` of an npm
/// tool or the `pyproject.toml` and `uv.lock` of a pipx one
/// (`sidecar_root_in` in mise's `src/lockfile/graph.rs`): `.mise/locks/`
/// beside a lockfile, or below a lockfile in `.mise`, and
/// `.config/mise/locks/` for a lockfile in `.config` or `.config/mise`.
/// No other manager reads or writes anything there; mise writes and removes
/// its own files (`SIDECAR_FILES`).
pub fn sidecar(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    let below = |root: &[&str]| {
        segments
            .windows(root.len())
            .enumerate()
            .any(|(i, window)| window == root && i + root.len() < segments.len())
    };
    below(&[".mise", "locks"]) || below(&[".config", "mise", "locks"])
}

/// The files mise writes in a sidecar directory: each graph's project and
/// lock (`files` of `AubeLock` and `UvLock` in mise's
/// `src/lockfile/graph.rs`).
pub(crate) const SIDECAR_FILES: &[&str] = &[
    "package.json",
    "aube-lock.yaml",
    "pyproject.toml",
    "uv.lock",
];

/// Whether `path` is a `.miserc.toml`, which can rename every other
/// configuration file and choose the environment.
fn miserc(path: &str) -> bool {
    matches!(leaf(path), ".miserc.toml" | ".miserc.local.toml")
        || path == ".config/miserc.toml"
        || path.ends_with("/.config/miserc.toml")
}

/// The backends `tool` can install with: its `backend:` prefix (`core` for
/// `core:`), those mise's registry lists for a short name, `core` for a core
/// tool it does not list, and every backend for any other name.
fn backends(tool: &str) -> Vec<String> {
    if let Some((backend, _)) = tool.split_once(':') {
        return vec![backend.to_owned()];
    }
    let listed: Vec<String> = patchula_mise::backends(tool)
        .iter()
        .filter_map(|backend| backend.split_once(':').map(|(kind, _)| kind.to_owned()))
        .collect();
    if !listed.is_empty() {
        listed
    } else if CORE_TOOLS.contains(&core_name(tool)) {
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

/// Marks a configuration whose `[env]` names an npm registry in a form the
/// Count follows (`registry_key`), for the same installers.
const NPM_REGISTRY: &str = "env:npm-registry";

/// An `[env]` key that names an npm registry in a spelling the Count follows.
#[derive(Clone, PartialEq, Eq)]
struct RegistryKey {
    /// pnpm 11's spelling, `PNPM_CONFIG_REGISTRY` or `pnpm_config_registry`
    /// exactly, rather than npm's.
    pnpm: bool,
    /// The scope it is the registry of, lowercased; `None` for every package.
    scope: Option<String>,
}

/// The registry an `[env]` key sets, in a spelling some installer reads:
/// npm's, `NPM_CONFIG_` or `npm_config_` exactly, then `registry` in any
/// case or `@scope:registry`; or pnpm 11's, which has no scoped form. npm
/// and aube lowercase the scope; one with `_`, which npm reads as `-`, is no
/// registry key here. Neither is any other spelling (aube reads only npm's
/// two prefixes): it moves npm tools as any other source variable does.
fn registry_key(key: &str) -> Option<RegistryKey> {
    if matches!(key, "PNPM_CONFIG_REGISTRY" | "pnpm_config_registry") {
        return Some(RegistryKey {
            pnpm: true,
            scope: None,
        });
    }
    let rest = key
        .strip_prefix("NPM_CONFIG_")
        .or_else(|| key.strip_prefix("npm_config_"))?;
    if rest.eq_ignore_ascii_case("registry") {
        return Some(RegistryKey {
            pnpm: false,
            scope: None,
        });
    }
    let (scope, tail) = rest.rsplit_once(':')?;
    let scope = scope.strip_prefix('@')?.to_ascii_lowercase();
    (tail.eq_ignore_ascii_case("registry")
        && !scope.is_empty()
        && scope
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.~".contains(&b)))
    .then(|| RegistryKey {
        pnpm: false,
        scope: Some(format!("@{scope}")),
    })
}

/// How an npm installer mise may run reads registry keys from the
/// environment, checked against each installer with `config get`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Dialect {
    /// npm, aube (embedded or its own binary) and pnpm 10 and older: npm's
    /// spelling, scoped keys included.
    Npm,
    /// Bun: npm's spelling for every package. How it reads a scoped key
    /// from the environment the Count does not know.
    Bun,
    /// pnpm 11 and later: only its own unscoped spelling, no npm one.
    Pnpm,
}

impl Dialect {
    fn reads(self, key: &RegistryKey) -> bool {
        match self {
            Dialect::Npm | Dialect::Bun => !key.pnpm,
            Dialect::Pnpm => key.pnpm,
        }
    }
}

/// The dialects the pnpm mise runs may speak: the majors the governing
/// configurations and `.tool-versions` files pin pnpm to, `latest` being
/// pnpm 11 or later. A pin the Count cannot read, a `.tool-versions` it
/// could not read, or no pin at all (pnpm from elsewhere) may be either.
fn pnpm_dialects(
    related: &[(&str, &Document<&str>)],
    tool_versions: &[Option<&str>],
) -> BTreeSet<Dialect> {
    let is_pnpm = |name: &str| {
        let tool = patchula_mise::split(name).0;
        let tool = tool.rsplit_once(':').map_or(tool, |(_, rest)| rest);
        tool.rsplit_once('/').map_or(tool, |(_, rest)| rest) == "pnpm"
    };
    // Every pnpm version pinned where mise may run, `None` where the Count
    // cannot read one.
    let mut versions: Vec<Option<&str>> = Vec::new();
    for (_, doc) in related {
        let Some(tools) = doc.get("tools").and_then(|tools| tools.as_table_like()) else {
            continue;
        };
        for (_, item) in tools.iter().filter(|(name, _)| is_pnpm(name)) {
            match item {
                toml_edit::Item::Value(Value::Array(values)) => {
                    versions.extend(values.iter().map(|v| {
                        v.as_str().or_else(|| {
                            v.as_inline_table()
                                .and_then(|t| t.get("version"))
                                .and_then(|v| v.as_str())
                        })
                    }));
                }
                item => versions.push(item.as_str().or_else(|| {
                    item.as_table_like()
                        .and_then(|t| t.get("version"))
                        .and_then(|v| v.as_str())
                })),
            }
        }
    }
    for text in tool_versions {
        let Some(text) = text else {
            versions.push(None);
            continue;
        };
        for line in text.lines() {
            let mut words = line.split('#').next().unwrap_or("").split_whitespace();
            if words.next().is_some_and(is_pnpm) {
                let before = versions.len();
                versions.extend(words.map(Some));
                if versions.len() == before {
                    versions.push(None);
                }
            }
        }
    }
    let major = |version: &str| -> Option<u64> {
        let version = version.strip_prefix("prefix:").unwrap_or(version);
        if version == "latest" {
            return Some(u64::MAX);
        }
        let digits = version.split(['.', '-']).next().filter(|d| !d.is_empty())?;
        digits.parse().ok()
    };
    let mut out = BTreeSet::new();
    for version in &versions {
        match version.and_then(major) {
            Some(major) if major <= 10 => out.insert(Dialect::Npm),
            Some(_) => out.insert(Dialect::Pnpm),
            None => {
                out.extend([Dialect::Npm, Dialect::Pnpm]);
                true
            }
        };
    }
    if out.is_empty() {
        out.extend([Dialect::Npm, Dialect::Pnpm]);
    }
    out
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
/// (`GEMRC`, the homes and `XDG_CONFIG_HOME/gem/gemrc`). mise 2026.12.0
/// lists a gem tool from its `source` option, else from the first of `gem
/// sources`, and installs it with `gem install`, never Bundler, so
/// `BUNDLE_*` moves nothing. RubyGems has no variable that names a source:
/// there is nothing in `[env]` to follow.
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
/// controls its own installs anyway. The registry keys `registry_key`
/// reads are followed instead (`npm_env`).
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
/// keys it reads there are followed (`npm_env`) and no other variable fails
/// its tools. Another `npm.package_manager` picks an installer that runs as
/// its own process and always sees `[env]`; `npm.shell_out` and any other npm
/// setting already count as moving npm tools.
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
    if miserc(path) {
        out.insert("*".to_owned());
        return Some(out);
    }
    let doc = doc?;
    for (key, _) in doc.iter() {
        if !PLAIN_TABLES.contains(&key) {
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
                // A registry key npm tools follow rather than fail for.
                let registry = registry_key(name).is_some();
                // A source key pip, uv, Cargo or Go tools follow, or one mise
                // overrides for them.
                let followed = follow::followed_key(name);
                out.extend(env_readers(&key).filter_map(|reader| {
                    if registry && reader == NPM_ENV {
                        return Some(NPM_REGISTRY.to_owned());
                    }
                    match followed {
                        Some((backends, mark)) if backends.contains(&reader.as_str()) => {
                            mark.map(str::to_owned)
                        }
                        _ => Some(reader),
                    }
                }));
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
            // A backend table that sets only sources the Count follows.
            let followed = follow::followed_settings(key).filter(|(keys, _)| {
                settings
                    .get(key)
                    .and_then(|v| v.as_table_like())
                    .is_some_and(|table| table.iter().all(|(name, _)| keys.contains(&name)))
            });
            if PLAIN_SETTINGS.contains(&key) || npm_client {
            } else if let Some((_, mark)) = followed {
                out.insert(mark.to_owned());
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
    configs: BTreeMap<&'f str, std::cell::OnceCell<Option<Document<&'f str>>>>,
}

impl<'f> Around<'f> {
    pub(crate) fn new(files: &'f Files, feeds: &'f crate::nuget::Feeds) -> Self {
        Self {
            files,
            feeds,
            configs: BTreeMap::new(),
        }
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
fn redirected(dep: &Dependency, configs: &[&str], around: &Around<'_>) -> Option<String> {
    let files = around.files;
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
    let dirs = tool_dirs(dep);
    let tool = patchula_mise::split(&dep.package).0;
    let mut kinds = backends(tool);
    kinds.push(format!("tool:{}", core_name(tool)));
    // A file mise never loads as configuration is in the mise manager's
    // hands only because a FileSet gives it there: no `mise install` reads
    // its tools with the repository's configuration, so no config's
    // settings or variables, and no project registry, move them. A
    // `.miserc.toml` that may govern its folder can rename the configuration
    // files mise reads, so the file keeps every check there.
    if !loaded_by_name(&dep.file)
        && dep.included_by.is_none()
        && !configs
            .iter()
            .any(|config| miserc(config) && governs(&dirs, config))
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
        let Some(redirected) = text
            .read()
            .ok()
            .and_then(|_| redirected_backends(config, around.config(config)))
        else {
            return Some(Unread::Failed.reason(config));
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
            // A registry is followed only for a registry package mise
            // installs with npm first (`npm_env`); one where npm is a
            // fallback, or a git or tarball spec, still fails.
            || (!embedded
                && redirected.contains(NPM_REGISTRY)
                && kinds.iter().any(|kind| kind == "npm")
                && patchula_mise::npm_package(&dep.package).is_none())
            // A source pip, uv, Cargo or Go reads is followed only for the
            // registry package mise installs with that backend first
            // (`follow::source`); it moves any other tool of the backend.
            || [
                (follow::FOLLOW_PYPI, &["pypi", "pipx"][..]),
                (follow::FOLLOW_CARGO, &["cargo"][..]),
                (follow::FOLLOW_GO, &["go"][..]),
            ]
            .iter()
            .any(|(mark, backends)| {
                redirected.contains(*mark)
                    && kinds.iter().any(|kind| backends.contains(&kind.as_str()))
                    && !follow::reads(mark, patchula_mise::followed(&dep.package))
            })
        {
            return Some(format!(
                "settings in {config} may move where mise installs it from"
            ));
        }
    }
    // mise layers onto a task's tool the [tools] entries of the task's own
    // configuration hierarchy: its folder and those above it.
    let task = dep.included_by.is_some() || dep.location.pointer.starts_with("/tasks/");
    let task_dir = *dirs.last().expect("the file's own folder");
    if task
        && related.iter().any(|config| {
            task_dir.starts_with(config_root(config).unwrap_or_default())
                && tools_options(around.config(config), tool)
        })
    {
        return Some(TASK_OPTIONS.into());
    }
    dirs.iter().find_map(|dir| {
        kinds
            .iter()
            .find_map(|kind| project_redirect(kind, dir, tool, around))
    })
}

/// The folders a mise tool is installed from: its file's, and for a task
/// file's tool the folder of the configuration that includes it.
fn tool_dirs(dep: &Dependency) -> Vec<&str> {
    let mut dirs = vec![&dep.file[..dep.file.rfind('/').map_or(0, |i| i + 1)]];
    if let Some(including) = &dep.included_by {
        dirs.push(config_root(including).unwrap_or_default());
    }
    dirs
}

/// Whether `config` governs a tool installed from `dirs`: it configures one
/// of them or a folder above, where mise reads it there, or a folder below,
/// where mise run there installs the tool too.
fn governs(dirs: &[&str], config: &str) -> bool {
    let folder = config_root(config).unwrap_or_default();
    dirs.iter()
        .any(|dir| dir.starts_with(folder) || folder.starts_with(*dir))
}

/// The npm registry the project's `[env]` sends the npm tool `dep` to: a
/// plain `https` URL in a registry key (`registry_key`) that an installer
/// mise may run it with reads (`Dialect`), the package's scope before the
/// default. Every installer may see `[env]`: npm, pnpm, Bun and aube's own
/// binary run as their own process, and the embedded aube reads what mise
/// exports into `mise exec`, tasks and an activated shell. The installers
/// and the configurations that govern the tool must agree wherever mise
/// runs: an installer that reads no registry where the tool's own folder
/// sees none makes the public registry a candidate too, and more than one
/// candidate fails the lookup. So do a template, a value that is not a
/// plain string, a URL with a `$` variable or anything else `Named::parse`
/// cannot request, and a scoped registry under Bun, whose reading of scoped
/// registries from the environment the Count does not know. `None` when no
/// key an installer reads reaches the tool.
fn npm_env(dep: &Dependency, configs: &[&str], around: &Around<'_>) -> Option<origins::Named> {
    use origins::Named;
    let package = patchula_mise::npm_package(&dep.package)?;
    let scope = package
        .split_once('/')
        .map(|(scope, _)| scope)
        .filter(|scope| scope.starts_with('@'));
    let dirs = tool_dirs(dep);
    let above = |config: &str| {
        let folder = config_root(config).unwrap_or_default();
        dirs.iter().any(|dir| dir.starts_with(folder))
    };
    let related: Vec<(&str, &Document<&str>)> = configs
        .iter()
        .filter(|config| governs(&dirs, config))
        .filter_map(|config| Some((*config, around.config(config)?)))
        .collect();
    // How the installers mise may run the tool with, wherever it runs, read
    // the environment.
    // `.tool-versions` beside the tool's folders, above them or below, which
    // mise reads where it runs as it reads a configuration there.
    let tool_versions: Vec<Option<&str>> = around
        .files
        .iter()
        .filter(|(path, _)| leaf(path) == ".tool-versions")
        .filter(|(path, _)| {
            // The folder with its `/`, as `config_root` gives a
            // configuration's, so `app/` never matches `app2/`.
            let folder = &path[..path.rfind('/').map_or(0, |i| i + 1)];
            dirs.iter()
                .any(|dir| dir.starts_with(folder) || folder.starts_with(*dir))
        })
        .map(|(_, text)| text.read().ok())
        .collect();
    let pnpm = pnpm_dialects(&related, &tool_versions);
    let mut dialects: BTreeSet<Dialect> = BTreeSet::new();
    let mut chosen_above = false;
    for (config, doc) in &related {
        let Some(choice) = doc
            .get("settings")
            .and_then(|settings| settings.get("npm"))
            .and_then(|npm| npm.get("package_manager"))
        else {
            continue;
        };
        chosen_above |= above(config);
        match choice.as_str() {
            Some("pnpm") => dialects.extend(pnpm.iter().copied()),
            Some("bun") => {
                dialects.insert(Dialect::Bun);
            }
            _ => {
                dialects.insert(Dialect::Npm);
            }
        }
    }
    // Where nothing above the tool picks one: mise's default, the embedded
    // aube.
    if !chosen_above {
        dialects.insert(Dialect::Npm);
    }
    let mut candidates: Vec<Named> = Vec::new();
    let add = |candidates: &mut Vec<Named>, named: Named| {
        if !candidates.contains(&named) {
            candidates.push(named);
        }
    };
    let mut named_by: Vec<&str> = Vec::new();
    for dialect in dialects {
        let mut set_above = false;
        let mut scoped_used = false;
        for (config, doc) in &related {
            let Some(env) = doc.get("env").and_then(|env| env.as_table_like()) else {
                continue;
            };
            // This configuration's registry for the package: its scope's,
            // else the default, each read from every spelling it sets.
            let (mut scoped, mut default) = (Vec::new(), Vec::new());
            for (key, item) in env.iter() {
                let Some(found) = registry_key(key).filter(|found| dialect.reads(found)) else {
                    continue;
                };
                let value = match item.as_str() {
                    Some(value) if value.contains("{{") => Named::Unusable(format!(
                        "{key} in {config}, a template the Count does not render"
                    )),
                    Some(value) => match Named::parse(value, &crate::npm::NPM) {
                        Named::Unusable(value) => Named::Unusable(format!(
                            "{key} in {config} names {value}, where the Count cannot look a tool up"
                        )),
                        named => named,
                    },
                    None => {
                        Named::Unusable(format!("{key} in {config}, which is not a plain string"))
                    }
                };
                match found.scope {
                    None => add(&mut default, value),
                    Some(found) if Some(found.as_str()) == scope => add(&mut scoped, value),
                    Some(_) => {}
                }
            }
            let values = if scoped.is_empty() {
                default
            } else {
                scoped_used = true;
                scoped
            };
            if values.is_empty() {
                continue;
            }
            set_above |= above(config);
            if !named_by.contains(config) {
                named_by.push(config);
            }
            for value in values {
                add(&mut candidates, value);
            }
        }
        if scoped_used && dialect == Dialect::Bun {
            return Some(Named::Unusable(format!(
                "a scoped npm registry in {}, which the Count does not know whether Bun reads from the environment",
                named_by.join(", ")
            )));
        }
        // Where this installer's reading names no registry the tool's own
        // folder sees, it comes from the public one.
        if !set_above {
            add(&mut candidates, Named::Public);
        }
    }
    if named_by.is_empty() {
        return None;
    }
    match candidates.len() {
        1 => candidates.pop(),
        _ => Some(Named::Unusable(format!(
            "[env] in {} names different npm registries for it, or none, depending on where mise runs and which installer it runs",
            named_by.join(", ")
        ))),
    }
}

/// Whether `config`'s `[tools]` gives `tool` (its name without options)
/// options: in brackets on the name, or beside the version in a table.
fn tools_options(config: Option<&Document<&str>>, tool: &str) -> bool {
    let Some(doc) = config else {
        return false;
    };
    let optioned = |table: &dyn toml_edit::TableLike| table.iter().any(|(key, _)| key != "version");
    doc.get("tools")
        .and_then(|tools| tools.as_table_like())
        .into_iter()
        .flat_map(|tools| tools.iter())
        .filter(|(name, _)| patchula_mise::split(name).0 == tool)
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
    fn proposing(&self, _dep: &Dependency) -> Proposing {
        Proposing {
            selector_resolved: true,
            ..Proposing::BASE
        }
    }
    /// Every file mise reads tools from by its name (`tools_file`), and
    /// the files in its default task directories.
    fn selected(&self, _config: &Config, path: &str) -> bool {
        tools_file(path) || in_task_directory(path)
    }
    /// The task files the configurations read so far include from outside
    /// the default task directories, which the default selection does not
    /// name; a `mise` file set lists its task files itself.
    fn more<'a>(&self, config: &Config, files: &'a Files) -> Option<PathPredicate<'a>> {
        if config.files.iter().any(|set| set.manager == Manager::Mise) {
            return None;
        }
        let includes: Vec<(&'a str, Vec<String>)> = files
            .iter()
            .filter(|(path, _)| path.ends_with(".toml") && tools_file(path))
            .filter_map(|(path, text)| {
                let doc = Document::parse(text.read().ok()?).ok()?;
                let named = doc
                    .get("task_config")?
                    .get("includes")?
                    .as_array()?
                    .iter()
                    .filter_map(|include| include.as_str().map(str::to_owned))
                    .collect();
                Some((config_root(path)?, named))
            })
            .collect();
        (!includes.is_empty()).then(move || {
            Box::new(move |path: &str| {
                includes.iter().any(|(root, named)| {
                    let named: Vec<&str> = named.iter().map(String::as_str).collect();
                    !task_files_of(root, Some(&named), &[path]).is_empty()
                })
            }) as PathPredicate<'a>
        })
    }
    /// A task directory holds whatever a project keeps there; a file that is
    /// not text, or is too large, is no task this reads.
    fn shared_name(&self, path: &str) -> bool {
        in_task_directory(path) && !path.ends_with(".toml")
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
        let (task_files, mut unknown_includes) = task_files(
            files
                .iter()
                .filter(|(path, _)| scanner.selected(Manager::Mise, path)),
            files,
        );
        let feeds = shared.feeds.as_ref().expect("NuGet feeds prepared");
        // Without a `mise` file set, the task files the selected
        // configurations include are read wherever they are.
        let included: BTreeSet<String> = if scanner
            .config
            .files
            .iter()
            .any(|set| set.manager == Manager::Mise)
        {
            BTreeSet::new()
        } else {
            task_files.keys().cloned().collect()
        };
        Ok(Prepared {
            also: Some(Box::new(move |path: &str| included.contains(path))),
            extract: Some(Box::new(move |path, text, out| {
                let result = extract(
                    path,
                    text,
                    task_files.get(path).map(String::as_str),
                    &mut out.skipped,
                );
                file_result(out, path, result);
                Ok(())
            })),
            finish: Some(Box::new(move |out| {
                out.warnings.extend(unknown_includes.take());
                let configs: Vec<&str> = files
                    .keys()
                    .filter(|path| config_file(path))
                    .map(String::as_str)
                    .collect();
                let mut around = Around::new(files, feeds);
                around.configs = configs
                    .iter()
                    .map(|config| (*config, std::cell::OnceCell::new()))
                    .collect();
                for dep in out
                    .dependencies
                    .iter_mut()
                    .filter(|d| d.manager == Manager::Mise && d.source == Source::Mise)
                {
                    // A redirect fails the lookup over whatever the entry
                    // said; a followed registry never replaces a failure
                    // the entry already records.
                    if let Some(reason) = redirected(dep, &configs, &around) {
                        dep.registry = origins::Named::Unusable(reason).registry();
                    } else if dep.registry.is_none() {
                        dep.registry = npm_env(dep, &configs, &around)
                            .or_else(|| follow::source(dep, &configs, &around))
                            .and_then(|n| n.registry());
                    }
                }
                Ok(())
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tools files sort in the order mise layers them, lowest precedence
    /// first: a directory nearer the root first, then `.tool-versions`,
    /// each folder's `conf.d`, `config.toml` and `mise.toml`,
    /// `.config/mise.toml`, `mise.toml`, `.mise.toml`, then the
    /// environment files in mise's order, a glob's matches by name.
    #[test]
    fn tools_files_sort_as_mise_layers_them() {
        let mut paths = vec![
            "app/mise.toml",
            ".mise.ci.toml",
            "mise.ci.toml",
            "mise/config.ci.toml",
            ".config/mise.ci.toml",
            ".config/mise/config.ci.toml",
            ".mise.toml",
            "mise.toml",
            "mise/config.toml",
            "mise/conf.d/b.toml",
            "mise/conf.d/a.toml",
            ".mise/config.toml",
            ".mise/conf.d/folder/mise.toml",
            ".config/mise.toml",
            ".config/mise/mise.toml",
            ".config/mise/config.toml",
            ".config/mise/conf.d/folder/mise.toml",
            ".config/mise/conf.d/x.toml",
            ".tool-versions",
            "app/.tool-versions",
        ];
        paths.sort_by_key(|path| layer(path).unwrap());
        assert_eq!(
            paths,
            [
                ".tool-versions",
                ".config/mise/conf.d/x.toml",
                ".config/mise/conf.d/folder/mise.toml",
                ".config/mise/config.toml",
                ".config/mise/mise.toml",
                ".config/mise.toml",
                ".mise/conf.d/folder/mise.toml",
                ".mise/config.toml",
                "mise/conf.d/a.toml",
                "mise/conf.d/b.toml",
                "mise/config.toml",
                "mise.toml",
                ".mise.toml",
                ".config/mise/config.ci.toml",
                ".config/mise.ci.toml",
                "mise/config.ci.toml",
                "mise.ci.toml",
                ".mise.ci.toml",
                "app/.tool-versions",
                "app/mise.toml",
            ]
        );
        assert_eq!(layer("Cargo.toml"), None);
    }

    /// mise merges a file task's header entries before it reads `tools`,
    /// so a tool table split over two entries is one table: two selectors
    /// there are refused, one is not.
    #[test]
    fn header_entries_merge_before_their_tools_are_read() {
        let entries = |lines: &[&str]| -> Option<String> {
            let docs: Vec<toml_edit::DocumentMut> =
                lines.iter().map(|line| line.parse().unwrap()).collect();
            task_header_refusal(docs.iter().map(|doc| doc.as_table()))
        };
        assert!(entries(&["tools.gh.version = \"2.0.0\"", "tools.gh.path = \"/x\""]).is_some());
        assert!(entries(&["tools.gh.version = \"2.0.0\"", "tools.uv = \"0.13.1\""]).is_none());
        assert!(entries(&["tools = { gh = \"2.0.0\" }", "tools.uv = [\"0.13.1\"]"]).is_some());
        assert!(entries(&["description = \"x\""]).is_none());
    }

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
            assert!(sidecar(path), "{path}");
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
            assert!(sidecar(path), "{path}");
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
            assert!(!sidecar(path), "{path}");
        }
    }

    /// Every name mise 2026.12.0 reads configuration by, root and nested,
    /// with the directory it configures.
    #[test]
    fn mise_config_names_are_the_ones_mise_reads() {
        for (name, root) in [
            ("mise.toml", ""),
            ("mise.local.toml", ""),
            ("mise.prod.toml", ""),
            ("mise.prod.local.toml", ""),
            ("mise.ci.linux.toml", ""),
            (".mise.toml", ""),
            (".mise.local.toml", ""),
            (".mise.prod.toml", ""),
            (".mise.prod.local.toml", ""),
            (".config/mise.toml", ""),
            (".config/mise.local.toml", ""),
            (".config/mise.prod.toml", ""),
            (".config/mise.prod.local.toml", ""),
            (".config/mise/config.toml", ""),
            (".config/mise/config.local.toml", ""),
            (".config/mise/config.prod.toml", ""),
            (".config/mise/config.prod.local.toml", ""),
            (".config/mise/mise.toml", ""),
            (".config/mise/mise.local.toml", ""),
            (".config/mise/conf.d/node.toml", ""),
            (".config/mise/conf.d/node.prod.toml", ""),
            (".config/mise/conf.d/git/mise.toml", ""),
            (".config/mise/conf.d/git/mise.local.toml", ""),
            (".config/mise/conf.d/git/mise.prod.toml", ""),
            (".mise/config.toml", ""),
            (".mise/config.local.toml", ""),
            (".mise/config.prod.toml", ""),
            (".mise/conf.d/node.toml", ""),
            (".mise/conf.d/git/mise.toml", ""),
            (".mise/conf.d/git/mise.prod.local.toml", ""),
            ("mise/config.toml", ""),
            ("mise/config.local.toml", ""),
            ("mise/config.prod.toml", ""),
            ("mise/conf.d/node.toml", ""),
            ("mise/conf.d/git/mise.toml", ""),
            (".miserc.toml", ""),
            (".miserc.local.toml", ""),
            (".config/miserc.toml", ""),
            // A `mise.toml` configures its own folder, wherever it is.
            ("mise/mise.toml", "mise/"),
            (".mise/mise.local.toml", ".mise/"),
            (".config/mise/mise.prod.toml", ".config/mise/"),
            ("tools/mise/mise.toml", "tools/mise/"),
            (".config/.mise.toml", ".config/"),
        ] {
            assert_eq!(config_root(name), Some(root), "{name}");
            let nested = format!("app/{name}");
            assert_eq!(
                config_root(&nested),
                Some(format!("app/{root}").as_str()),
                "{nested}"
            );
        }
    }

    /// Other TOML files in and around mise's folders are not configuration:
    /// a crate named `mise`, task files, hidden `conf.d` files, names mise
    /// does not read.
    #[test]
    fn other_toml_files_in_mise_folders_are_not_configuration() {
        for name in [
            "crates/mise/Cargo.toml",
            "mise/Cargo.toml",
            "mise/tools.toml",
            "mise/tasks.toml",
            "mise/tasks/build.toml",
            ".mise/tools.toml",
            ".mise/tasks/build.toml",
            ".config/mise/tools.toml",
            ".config/mise/settings.toml",
            "mise/conf.d/.node.toml",
            "mise/conf.d/node.json",
            "mise/conf.d/git/tools.toml",
            "nginx/conf.d/site.toml",
            "mise/config/x.toml",
            "mise/configs.toml",
            "mise.toml.bak",
            "mise..toml",
            "mymise.toml",
            "notmise/config.toml",
            ".config/mise/config..toml",
            ".miserc",
            ".miserc.yaml",
            "miserc.toml",
            "x.config/miserc.toml",
            ".tool-versions",
        ] {
            assert!(!config_file(name), "{name}");
            assert!(!config_file(&format!("app/{name}")), "app/{name}");
        }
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
