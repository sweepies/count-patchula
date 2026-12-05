use crate::roles::leaf;
use crate::*;
use std::{
    collections::BTreeSet,
    path::{Component, Path},
};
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
    for (path, text) in files.filter(|(path, _)| !path.ends_with(".tool-versions")) {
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
        let includes = doc
            .get("task_config")
            .and_then(|config| config.get("includes"))
            .and_then(|includes| includes.as_array());
        for include in includes.into_iter().flatten().filter_map(Value::as_str) {
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            for task_file in included_files(directory, include, all.keys().map(String::as_str))
                .into_iter()
                .filter(|task_file| task_file != path)
            {
                found
                    .entry(task_file.to_owned())
                    .or_insert_with(|| path.clone());
            }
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

struct Reader<'a, 'b> {
    path: &'a str,
    text: &'a Lines<'b>,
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
    } else {
        let doc = Document::parse(text).map_err(|e| e.to_string())?;
        if included_by.is_some() {
            // A task file holds tasks as top-level tables, written without the
            // `tasks.` prefix.
            for (task, item) in doc.iter() {
                reader.task_tools(item, &format!("/{}", pointer_token(task)));
            }
        } else {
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
        let (start, end) = (span.start, span.end);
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

/// npm `package_manager` values whose registry settings the Count checks:
/// npm, pnpm and aube (embedded, `auto`'s default, or its own binary) read
/// `.npmrc`, Bun `.npmrc` and `bunfig.toml`.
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
        project: Some(Project {
            settings: |path| {
                crate::roles::named(crate::roles::NODE_SETTINGS, path)
                    || leaf(path) == "bunfig.toml"
            },
            check: npm_project,
        }),
    },
    Backend {
        names: &["pypi", "pipx"],
        env: Env::Named(PYPI_SOURCES),
        project: Some(Project {
            settings: |path| {
                matches!(
                    leaf(path),
                    "pyproject.toml" | "uv.toml" | "pip.conf" | "pip.ini"
                )
            },
            check: python_project,
        }),
    },
    Backend {
        names: &["cargo"],
        env: Env::Named(CARGO_SOURCES),
        project: Some(Project {
            settings: crate::cargo::config_file,
            check: cargo_project,
        }),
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

/// The core tools whose installs read the configuration's `[env]`, and the
/// variables among it that move where they come from: python-build's and
/// ruby-build's mirrors and definitions, and rustup's mirrors
/// (`RUSTUP_DIST_SERVER`, `RUSTUP_UPDATE_ROOT`) and homes for Rust. mise
/// installs every other core tool itself, out of `[env]`'s reach. The check
/// is about where a tool comes from, not what runs in the project's own
/// install, which the project controls anyway.
const CORE_ENV: [(&str, Env); 3] = [
    ("python", Env::Named(&["PYTHON_BUILD_*"])),
    ("ruby", Env::Named(&["RUBY_BUILD_*"])),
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
fn config_root(path: &str) -> Option<&str> {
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

/// The variables that choose where npm installers fetch from: their own
/// registry settings (`npm_config_registry`, scoped registries,
/// `BUN_CONFIG_REGISTRY`, Yarn's `npmRegistryServer`), and the homes their
/// user `.npmrc` is read from. The check is about where a tool comes from:
/// a variable that runs code in the project's own install (`LD_PRELOAD`,
/// `NODE_OPTIONS`) changes nothing the Count looks up, and the project
/// controls its own installs anyway.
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
/// RubyGems and Bundler: their sources and mirrors, and `~/.gemrc`.
const GEM_SOURCES: &[&str] = &["GEM_*", "BUNDLE_*", "GEMRC", "HOME", "USERPROFILE"];
/// NuGet and the .NET CLI: their feeds and config locations.
const DOTNET_SOURCES: &[&str] = &["NUGET_*", "DOTNET_*", "HOME", "USERPROFILE", "APPDATA"];
/// The go command: `GOPROXY`, `GOFLAGS`, `GOENV` and the rest, and the homes
/// its env file is read from.
const GO_SOURCES: &[&str] = &["GO*", "HOME", "USERPROFILE", "APPDATA", "XDG_CONFIG_HOME"];
/// SwiftPM fetches with git: `GIT_CONFIG_*` and the homes `.gitconfig` is read
/// from can rewrite a dependency's URL.
const SPM_SOURCES: &[&str] = &["GIT_*", "HOME", "USERPROFILE", "XDG_CONFIG_HOME"];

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
/// aube, which runs inside mise and never sees `[env]`: mise's default
/// (`auto`) and `aube` both use it. Another `npm.package_manager` picks an
/// installer that does; `npm.shell_out` and any other npm setting already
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
        for (key, _) in env.iter() {
            let key = key.to_ascii_uppercase();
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

/// Whether `path` is in or below `dir`, or governs it: the folder a
/// file's settings apply to. A `.cargo` configuration applies to its
/// parent's folder, Cargo reading it from wherever it runs up to the
/// repository root.
fn related(dir: &str, path: &str) -> bool {
    let folder = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    let folder = folder.strip_suffix(".cargo/").unwrap_or(folder);
    dir.starts_with(folder) || folder.starts_with(dir)
}

/// What the redirect checks read around a mise tool, parsed once for every
/// tool: each mise configuration, and the Cargo manifests and
/// configurations a cargo backend's check reads.
pub(crate) struct Around<'f> {
    files: &'f Files,
    feeds: &'f crate::nuget::Feeds,
    configs: BTreeMap<&'f str, std::cell::OnceCell<Option<Document<&'f str>>>>,
    cargo: std::cell::OnceCell<crate::cargo::Parsed<'f>>,
}

impl<'f> Around<'f> {
    pub(crate) fn new(files: &'f Files, feeds: &'f crate::nuget::Feeds) -> Self {
        Self {
            files,
            feeds,
            configs: BTreeMap::new(),
            cargo: std::cell::OnceCell::new(),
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
    /// Every Cargo manifest, lockfile and configuration, parsed.
    fn cargo(&self) -> &crate::cargo::Parsed<'f> {
        self.cargo
            .get_or_init(|| crate::cargo::parsed(self.files, |_| true))
    }
}

/// The first file `related` to `dir` that `test` accepts, as the reason
/// a lookup there fails. A test sees `Err` for a file the Count did not
/// read, which may say anything.
fn found(
    dir: &str,
    files: &Files,
    test: &dyn Fn(&str, Result<&str, crate::Unread>) -> bool,
    what: &str,
) -> Option<String> {
    files
        .iter()
        .find(|(path, text)| related(dir, path) && test(path, text.read()))
        .map(|(path, _)| format!("the {what} {path} may name"))
}

/// The project's own npm registry settings in or below `dir`, or above
/// it, that mise's npm backend reads when it runs there.
fn npm_project(dir: &str, _tool: &str, around: &Around<'_>) -> Option<String> {
    let files = around.files;
    found(
        dir,
        files,
        // npm's own config parser accepts forms the Count's reader does
        // not (quoted keys, lone `\r` line breaks), so any mention of a
        // registry counts.
        &|path, text| match leaf(path) {
            ".npmrc" | ".yarnrc.yml" => {
                text.map_or(true, |text| text.to_ascii_lowercase().contains("registry"))
            }
            // Bun's `[install] registry` and `[install.scopes]`.
            "bunfig.toml" => text.map_or(true, |text| {
                let text = text.to_ascii_lowercase();
                text.contains("registry") || text.contains("scopes")
            }),
            _ => false,
        },
        "npm registry",
    )
}

/// The project's own Python index settings in or below `dir`, or above
/// it, that mise's pypi and pipx backends read when they run there.
fn python_project(dir: &str, _tool: &str, around: &Around<'_>) -> Option<String> {
    let files = around.files;
    found(
        dir,
        files,
        &|path, text| match leaf(path) {
            "uv.toml" => text.map_or(true, crate::pypi::settings::uv_private_index),
            // pip's config parser accepts more than the Count could
            // check safely (`--` key prefixes, lone `\r`, Unicode case
            // folding, options that pull in requirement files), so any
            // pip configuration counts.
            "pip.conf" | "pip.ini" => true,
            "pyproject.toml" => text.map_or(true, crate::pypi::settings::private_index),
            _ => false,
        },
        "Python index",
    )
}

/// The project's own Cargo source replacement or registries in or below
/// `dir`, or above it, that mise's cargo backend reads when it runs
/// there.
fn cargo_project(dir: &str, _tool: &str, around: &Around<'_>) -> Option<String> {
    let files = around.files;
    crate::cargo::replaced(files, around.cargo(), &format!("{dir}x")).or_else(|| {
        found(
            dir,
            files,
            &|path, text| {
                crate::cargo::config_file(path)
                    && text.map_or(true, crate::cargo::nonpublic_registry)
            },
            "Cargo registry",
        )
    })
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
/// runs it in `dir`: `.npmrc` and `.yarnrc.yml` naming a registry for
/// npm, Python index settings for pypi and pipx, Cargo source
/// replacement or registries for cargo, and NuGet feeds for dotnet. One
/// the Count cannot read counts; a backend whose row states `project:
/// None` has no such check.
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
pub(crate) fn redirected(
    dep: &Dependency,
    configs: &[&str],
    around: &Around<'_>,
) -> Option<String> {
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
    let mut dirs = vec![&dep.file[..dep.file.rfind('/').map_or(0, |i| i + 1)]];
    if let Some(including) = &dep.included_by {
        dirs.push(config_root(including).unwrap_or_default());
    }
    let tool = patchula_mise::split(&dep.package).0;
    let mut kinds = backends(tool);
    kinds.push(format!("tool:{}", core_name(tool)));
    let governs = |config: &str| {
        let folder = config_root(config).unwrap_or_default();
        dirs.iter()
            .any(|dir| dir.starts_with(folder) || folder.starts_with(*dir))
    };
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
            .any(|config| miserc(config) && governs(config))
    {
        return None;
    }
    let embedded = embedded_aube(
        &configs
            .iter()
            .filter(|config| governs(config))
            .map(|config| around.config(config))
            .collect::<Vec<_>>(),
    );
    let mut related = Vec::new();
    for config in configs {
        let folder = config_root(config).unwrap_or_default();
        if !dirs
            .iter()
            .any(|dir| dir.starts_with(folder) || folder.starts_with(*dir))
        {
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
    fn selected(&self, _config: &Config, path: &str) -> bool {
        crate::roles::named(crate::roles::MISE_SELECTED, path)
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
        Ok(Prepared {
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
                    if let Some(reason) = redirected(dep, &configs, &around) {
                        dep.registry = origins::Named::Unusable(reason).registry();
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
