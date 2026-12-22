//! The tools the Count's mise manager finds in a repository, against the
//! tools the pinned real mise resolves there, for the layouts mise reads:
//! each configuration location, `.tool-versions`, environment
//! configurations, task includes, the default task directories, every
//! file-task header form, TOML task files, and task files no configuration
//! reads. A tool only one of them finds is a tool the Count leaves stale or
//! one it moves though mise never installs it.
//!
//! The layouts are written here rather than kept under `tests/corpus/`,
//! which CI looks up against live registries. Every version is exact and
//! mise runs offline, without global or system configuration, plugin
//! backends or installs. Where mise writes a configuration's lock is
//! checked too, with `http:` tools served from a loopback server.
use super::real_mise_download_store::Artifact;
use super::real_mise_relock::Pinned;
use super::*;
use std::process::Command;

/// One tool a layout declares: the file that declares it, its name and
/// the version the declaration requests.
type Found = (String, String, String);

/// A layout: its files, and the `MISE_ENV` values its environment
/// configurations are read under.
struct Layout {
    name: &'static str,
    files: Vec<(String, String)>,
    envs: &'static [&'static str],
}

/// The `[tools]` table of a configuration at `path`, with a tool named
/// after the file, so each file's tools are its own.
fn config_tools(path: &str) -> String {
    format!("[tools]\n\"{}\" = \"1.0.0\"\n", tool_for(path))
}

/// `path` as a name no other path of these layouts gives: `/` as `__`
/// and `.` as `_`.
fn slug(path: &str) -> String {
    path.replace('/', "__").replace('.', "_")
}

/// A tool named after `path`, which no other file declares.
fn tool_for(path: &str) -> String {
    tool_for_name(&slug(path))
}

/// A file task at `path` whose header names one tool in `form`, the
/// comment marker and spelling of the header's lines.
fn file_task(path: &str, form: &str) -> (String, String) {
    let tool = tool_for(path);
    let text = format!(
        "#!/bin/sh\n{form} description=\"{path}\"\n{form} tools = {{ \"{tool}\" = \"1.0.0\" }}\ntrue\n"
    );
    (path.to_owned(), text)
}

const CONFIG_LOCATIONS: [&str; 9] = [
    "mise.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
    ".config/mise/mise.toml",
    "mise/config.toml",
    ".mise/config.toml",
    ".mise.toml",
    ".config/mise/conf.d/fragment.toml",
    "mise/conf.d/fragment/mise.toml",
];

const TASK_DIRECTORIES: [&str; 5] = [
    "mise-tasks",
    ".mise-tasks",
    ".mise/tasks",
    ".config/mise/tasks",
    "mise/tasks",
];

fn layouts() -> Vec<Layout> {
    let config = |path: &str| (path.to_owned(), config_tools(path));
    let mut out: Vec<Layout> = CONFIG_LOCATIONS
        .iter()
        .map(|path| Layout {
            name: path,
            files: vec![config(path)],
            envs: &[],
        })
        .collect();
    out.push(Layout {
        name: "every configuration location at once",
        files: CONFIG_LOCATIONS.iter().map(|path| config(path)).collect(),
        envs: &[],
    });
    out.push(Layout {
        name: ".tool-versions",
        files: vec![(
            ".tool-versions".into(),
            "jq 1.7.1\nshellcheck 0.10.0\n".into(),
        )],
        envs: &[],
    });
    out.push(Layout {
        name: "idiomatic version files",
        files: vec![
            config("mise.toml"),
            (".node-version".into(), "20.10.0\n".into()),
            (".nvmrc".into(), "20.10.0\n".into()),
            (".python-version".into(), "3.12.0\n".into()),
            ("app/.ruby-version".into(), "3.3.0\n".into()),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "idiomatic version files mise is told to read",
        files: vec![
            (
                "mise.toml".into(),
                format!(
                    "{}\n[settings]\nidiomatic_version_file_enable_tools = [\"node\"]\n",
                    config_tools("mise.toml")
                ),
            ),
            (".node-version".into(), "20.10.0\n".into()),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: ".tool-versions beside mise.toml",
        files: vec![
            config("mise.toml"),
            (".tool-versions".into(), "jq 1.7.1\n".into()),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "environment configurations",
        files: vec![
            config("mise.toml"),
            config("mise.ci.toml"),
            config("mise.staging.toml"),
            config(".config/mise.ci.toml"),
            config("mise/config.ci.toml"),
            config(".mise.staging.toml"),
        ],
        envs: &["ci", "staging"],
    });
    out.push(Layout {
        name: "local configurations",
        files: vec![
            config("mise.toml"),
            config("mise.local.toml"),
            config("mise.ci.local.toml"),
            config(".config/mise.local.toml"),
            config("mise/config.local.toml"),
        ],
        envs: &["ci"],
    });
    let mut defaults = vec![config("mise.toml")];
    defaults.extend(
        TASK_DIRECTORIES
            .iter()
            .enumerate()
            .map(|(n, dir)| file_task(&format!("{dir}/build-{n}"), "#MISE")),
    );
    out.push(Layout {
        name: "the default task directories",
        files: defaults,
        envs: &[],
    });
    let multi_table = "github:acme/multi-table";
    let after_depends = "github:acme/after-depends";
    let dotted = "github:acme/dotted";
    out.push(Layout {
        name: "every file-task header form",
        files: vec![
            config("mise.toml"),
            file_task("mise-tasks/hash", "#MISE"),
            file_task("mise-tasks/spaced", "# MISE"),
            file_task("mise-tasks/bracket", "# [MISE]"),
            file_task("mise-tasks/bracket-tight", "#[MISE]"),
            file_task("mise-tasks/slash.js", "// MISE"),
            file_task("mise-tasks/dash.lua", "-- MISE"),
            file_task("mise-tasks/colon.cmd", ":: MISE"),
            (
                "mise-tasks/multi-table".into(),
                format!(
                    "#!/bin/sh\n#MISE tools = {{\n#MISE   \"{multi_table}\" = \"1.0.0\",\n#MISE }}\ntrue\n"
                ),
            ),
            (
                "mise-tasks/after-depends".into(),
                format!(
                    "#!/bin/sh\n#MISE depends = [\n#MISE   \"hash\",\n#MISE ]\n#MISE tools = {{ \"{after_depends}\" = \"1.0.0\" }}\ntrue\n"
                ),
            ),
            (
                "mise-tasks/dotted".into(),
                format!("#!/bin/sh\n#MISE tools.\"{dotted}\" = \"1.0.0\"\ntrue\n"),
            ),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "a task tool given as a list",
        files: vec![
            config("mise.toml"),
            (
                "mise-tasks/one-line".into(),
                "#!/bin/sh\n#MISE tools = { \"github:acme/one-line\" = [\"1.0.0\", \"2.0.0\"] }\ntrue\n".into(),
            ),
            (
                "mise-tasks/multi-line".into(),
                "#!/bin/sh\n#MISE tools.\"github:acme/multi-line\" = [\n#MISE   \"1.0.0\",\n#MISE   \"2.0.0\",\n#MISE ]\ntrue\n".into(),
            ),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "task includes and TOML task files",
        files: vec![
            (
                "mise.toml".into(),
                format!(
                    "{}\n[task_config]\nincludes = [\"tasks.toml\", \"more-tasks\"]\n\n[tasks.inline]\nrun = \"true\"\ntools = {{ \"github:acme/inline\" = \"1.0.0\" }}\n",
                    config_tools("mise.toml")
                ),
            ),
            (
                "tasks.toml".into(),
                "[build]\nrun = \"true\"\ntools = { \"github:acme/tasks-toml\" = \"1.0.0\" }\n"
                    .into(),
            ),
            file_task("more-tasks/deploy", "#MISE"),
            (
                "more-tasks/extra.toml".into(),
                "[extra]\nrun = \"true\"\ntools = { \"github:acme/extra-toml\" = \"1.0.0\" }\n"
                    .into(),
            ),
            // The includes replace the default directories.
            file_task("mise-tasks/unread", "#MISE"),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "TOML task files and subfolders in a default task directory",
        files: vec![
            config("mise.toml"),
            (
                "mise-tasks/defs.toml".into(),
                "[defs]\nrun = \"true\"\ntools = { \"github:acme/defs-toml\" = \"1.0.0\" }\n"
                    .into(),
            ),
            file_task("mise-tasks/nested/deep", "#MISE"),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "task directories no configuration reads",
        files: vec![
            config("mise.toml"),
            file_task("sub/mise-tasks/orphan", "#MISE"),
            file_task("docs/.mise/tasks/orphan", "#MISE"),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "a task include through a file",
        files: vec![
            (
                "mise.toml".into(),
                "[tasks.inline]\nrun = \"true\"\ntools = { \"github:acme/inline\" = \"1.0.0\" }\n\n[task_config]\nincludes = [\"file.toml/../tasks.toml\"]\n"
                    .into(),
            ),
            ("file.toml".into(), "[not-a-directory]\n".into()),
            (
                "tasks.toml".into(),
                "[build]\nrun = \"true\"\ntools = { \"github:acme/included\" = \"1.0.0\" }\n"
                    .into(),
            ),
        ],
        envs: &[],
    });
    out.push(Layout {
        name: "a task include climbing through a directory",
        files: vec![
            (
                "mise.toml".into(),
                "[task_config]\nincludes = [\"dir/../tasks.toml\"]\n".into(),
            ),
            ("dir/keep".into(), "true\n".into()),
            (
                "tasks.toml".into(),
                "[build]\nrun = \"true\"\ntools = { \"github:acme/included\" = \"1.0.0\" }\n"
                    .into(),
            ),
        ],
        envs: &[],
    });
    out
}

/// The mise on `PATH`, which the runner starts: the pinned mise the server
/// image ships, which `test:tools` puts first on `PATH`.
fn path_mise() -> PathBuf {
    patchula_mise_run::on_path().expect("mise on PATH")
}

/// Run the pinned mise in `dir` alone: no global or system configuration,
/// no configuration above `dir`, every configuration in it trusted, no
/// plugin backend, no install, and a store of its own in `scratch`.
/// Offline unless `online`.
fn real_mise(
    dir: &Path,
    scratch: &Path,
    env: &[(&str, &str)],
    online: bool,
    args: &[&str],
) -> String {
    real_mise_at(dir, dir, scratch, env, online, args)
}

/// `real_mise` for the repository at `dir`, run in `cd` inside it.
fn real_mise_at(
    dir: &Path,
    cd: &Path,
    scratch: &Path,
    env: &[(&str, &str)],
    online: bool,
    args: &[&str],
) -> String {
    std::fs::create_dir_all(scratch).unwrap();
    let mut command = Command::new(path_mise());
    command
        .arg("--cd")
        .arg(cd)
        .args(args)
        .current_dir(cd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", scratch.join("home"))
        .env("MISE_DATA_DIR", scratch.join("data"))
        .env("MISE_CACHE_DIR", scratch.join("cache"))
        .env("MISE_STATE_DIR", scratch.join("state"))
        .env("MISE_CONFIG_DIR", scratch.join("config"))
        .env("MISE_GLOBAL_CONFIG_FILE", scratch.join("global.toml"))
        .env("MISE_SYSTEM_CONFIG_FILE", scratch.join("system.toml"))
        .env("MISE_CEILING_PATHS", dir.parent().unwrap())
        .env("MISE_TRUSTED_CONFIG_PATHS", dir)
        .env("MISE_DISABLE_BACKENDS", "asdf,vfox")
        .env("MISE_AUTO_INSTALL", "false")
        .env("MISE_EXEC_AUTO_INSTALL", "false")
        .env("MISE_NOT_FOUND_AUTO_INSTALL", "false");
    if !online {
        command.env("MISE_OFFLINE", "1");
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let output = run_with_deadline(&mut command, std::time::Duration::from_secs(120));
    assert!(
        output.status.success(),
        "mise {args:?} in {}: {}",
        cd.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Write `files` below `dir`, file tasks executable, as a checkout has
/// them.
fn write_layout(dir: &Path, files: &[(String, String)]) {
    use std::os::unix::fs::PermissionsExt;
    let tree: BTreeMap<String, String> = files.iter().cloned().collect();
    write_tree(dir, &tree);
    for (path, _) in files {
        if !path.ends_with(".toml") && !path.ends_with(".tool-versions") {
            let path = dir.join(path);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

/// `path` relative to `dir`, which mise reports absolute and as the
/// configuration spelled it (`dir/../tasks.toml`): the file the filesystem
/// resolves that spelling to, where it exists.
fn relative(dir: &Path, path: &str) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    resolved
        .strip_prefix(&dir)
        .or_else(|_| Path::new(path).strip_prefix(&dir))
        .unwrap_or_else(|_| panic!("{path} is outside {}", dir.display()))
        .to_string_lossy()
        .into_owned()
}

/// The versions a task's tool value requests: a version, a list of them,
/// or a table with one.
fn requested(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::String(version) => vec![version.clone()],
        serde_json::Value::Array(values) => values.iter().flat_map(requested).collect(),
        serde_json::Value::Object(table) => table.get("version").map(requested).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// What the pinned mise resolves in `dir` under each of `envs` (and none):
/// the tools `mise ls --current` lists, by the file that requests them, and
/// the tools of every task `mise tasks ls` lists, by the task's source.
fn real_tools(dir: &Path, scratch: &Path, envs: &[&str]) -> BTreeSet<Found> {
    let mut found = BTreeSet::new();
    for env in std::iter::once("").chain(envs.iter().copied()) {
        let vars: Vec<(&str, &str)> = if env.is_empty() {
            Vec::new()
        } else {
            vec![("MISE_ENV", env)]
        };
        let listed: serde_json::Value = serde_json::from_str(&real_mise(
            dir,
            scratch,
            &vars,
            false,
            &["ls", "--current", "--json"],
        ))
        .unwrap();
        for (name, entries) in listed.as_object().unwrap() {
            for entry in entries.as_array().unwrap() {
                let Some(source) = entry["source"]["path"].as_str() else {
                    continue;
                };
                let version = entry["requested_version"]
                    .as_str()
                    .or(entry["version"].as_str())
                    .unwrap();
                found.insert((relative(dir, source), name.clone(), version.to_owned()));
            }
        }
        let tasks: serde_json::Value = serde_json::from_str(&real_mise(
            dir,
            scratch,
            &vars,
            false,
            &["tasks", "ls", "--json", "--hidden"],
        ))
        .unwrap();
        for task in tasks.as_array().unwrap() {
            let source = relative(dir, task["source"].as_str().unwrap());
            for (name, value) in task["tools"].as_object().into_iter().flatten() {
                for version in requested(value) {
                    found.insert((source.clone(), name.clone(), version));
                }
            }
        }
    }
    found
}

/// A configuration whose `mise` file set lists every name mise reads
/// configuration and tasks by, beside the Count's defaults.
fn listed_config() -> Config {
    patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true }\nfiles { new FileSet { manager = \"mise\"; paths { \"**/mise.toml\"; \"**/.mise.toml\"; \"**/.tool-versions\"; \"**/mise.*.toml\"; \"**/.config/mise.*.toml\"; \"**/.mise.*.toml\"; \"**/.config/mise/config.toml\"; \"**/.config/mise/mise.toml\"; \"**/mise/config.toml\"; \"**/mise/config.*.toml\"; \"**/.mise/config.toml\"; \"**/conf.d/**\"; \"tasks.toml\"; \"more-tasks/**\"; \"**/mise-tasks/**\"; \"**/.mise-tasks/**\"; \"**/.mise/tasks/**\"; \"**/.config/mise/tasks/**\"; \"**/mise/tasks/**\" } } }\n".into(),
        )]),
    )
    .unwrap()
}

/// What the Count's mise manager extracts from `files` under `config`.
fn count_dependencies(
    files: &BTreeMap<String, String>,
    config: &Config,
) -> Vec<patchula_manager::Dependency> {
    patchula_manager::Scanner::new(config)
        .unwrap()
        .extract(&patchula_manager::all_read(files))
        .unwrap()
        .dependencies
        .into_iter()
        .filter(|dep| dep.manager == Manager::Mise)
        .collect()
}

fn count_tools(files: &BTreeMap<String, String>, config: &Config) -> BTreeSet<Found> {
    count_dependencies(files, config)
        .into_iter()
        .map(|dep| (dep.file, dep.name, dep.current))
        .collect()
}

/// The tools one side found and the other did not, for a failure message.
fn difference(count: &BTreeSet<Found>, real: &BTreeSet<Found>) -> String {
    let only = |a: &BTreeSet<Found>, b: &BTreeSet<Found>| {
        a.difference(b)
            .map(|(file, name, version)| format!("  {file}: {name} {version}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "only the Count:\n{}\nonly real mise:\n{}",
        only(count, real),
        only(real, count)
    )
}

/// Compares the tools the Count's mise manager extracts from the layout
/// named `name`, under `config`, with the tools the pinned mise resolves
/// there, less those `unread` says the Count leaves to a file set.
fn check_layout(name: &str, config: &Config, unread: impl Fn(&str) -> bool) {
    let layout = layouts()
        .into_iter()
        .find(|layout| layout.name == name)
        .unwrap_or_else(|| panic!("no layout {name}"));
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    write_layout(&dir, &layout.files);
    let dir = dir.canonicalize().unwrap();
    let real: BTreeSet<Found> = real_tools(&dir, &temp.path().join("scratch"), layout.envs)
        .into_iter()
        .filter(|(file, _, _)| !unread(file))
        .collect();
    let files: BTreeMap<String, String> = layout.files.iter().cloned().collect();
    let count = count_tools(&files, config);
    assert_eq!(count, real, "{name}:\n{}", difference(&count, &real));
}

/// What the Count reads by default: every layout file but those the
/// default file selection leaves to a file set.
fn by_default(name: &str) {
    check_layout(name, &config(), |_| false);
}

#[test]
fn real_mise_layouts_mise_toml() {
    by_default("mise.toml");
}

#[test]
fn real_mise_layouts_config_mise_toml() {
    by_default(".config/mise.toml");
}

#[test]
fn real_mise_layouts_dot_mise_toml() {
    by_default(".mise.toml");
}

#[test]
fn real_mise_layouts_tool_versions() {
    by_default(".tool-versions");
    by_default(".tool-versions beside mise.toml");
}

/// mise reads an idiomatic version file only for a tool
/// `idiomatic_version_file_enable_tools` names, which is none by default,
/// and the Count's mise manager reads none.
#[test]
fn real_mise_layouts_idiomatic_version_files() {
    by_default("idiomatic version files");
}

/// With `idiomatic_version_file_enable_tools = ["node"]`, mise reads node
/// from `.node-version` and locks it in the lockfile of the configuration
/// around it; the Count's mise manager reads no idiomatic version file, and
/// its npm manager moves `.node-version` with no lock job.
#[test]
#[ignore = "the Count's mise manager reads no idiomatic version file, though its lock job locks one mise is told to read"]
fn real_mise_layouts_idiomatic_version_files_mise_is_told_to_read() {
    by_default("idiomatic version files mise is told to read");
}

#[test]
fn real_mise_layouts_default_task_directories() {
    by_default("the default task directories");
}

#[test]
fn real_mise_layouts_task_header_forms() {
    by_default("every file-task header form");
}

#[test]
fn real_mise_layouts_toml_task_files_and_subfolders_in_a_task_directory() {
    by_default("TOML task files and subfolders in a default task directory");
}

#[test]
fn real_mise_layouts_task_include_entry_kinds() {
    by_default("a task include through a file");
    by_default("a task include climbing through a directory");
}

#[test]
fn real_mise_layouts_task_directories_no_configuration_reads() {
    by_default("task directories no configuration reads");
    check_layout(
        "task directories no configuration reads",
        &listed_config(),
        |_| false,
    );
}

/// Every configuration mise reads, folder, `conf.d` and environment ones
/// included, and the task files a configuration includes from anywhere,
/// read as mise reads them without a file set.
#[test]
fn real_mise_layouts_folder_environment_and_included_files() {
    for name in [
        ".config/mise/config.toml",
        ".config/mise/mise.toml",
        "mise/config.toml",
        ".mise/config.toml",
        ".config/mise/conf.d/fragment.toml",
        "mise/conf.d/fragment/mise.toml",
        "every configuration location at once",
        "environment configurations",
        "task includes and TOML task files",
    ] {
        by_default(name);
        check_layout(name, &listed_config(), |_| false);
    }
}

/// mise reads a local configuration, which each checkout keeps for itself
/// and is not committed; the Count reads none.
#[test]
fn real_mise_layouts_local_configurations() {
    check_layout("local configurations", &config(), |file| {
        patchula_mise::paths::local_config(file.rsplit('/').next().unwrap_or(file))
    });
}

/// mise 2026.12.15 ignores a file task's tool given as a list of versions,
/// with a warning ("invalid type: sequence, expected a task tool definition
/// as a string or table"), and so does the Count.
#[test]
fn real_mise_layouts_task_tool_lists() {
    by_default("a task tool given as a list");
}

/// This repository's own mise layout: the root configuration, the task
/// file and the file tasks it includes. The Count reads it through the
/// repository's own configuration, as he does when he keeps it up to date.
#[test]
fn real_mise_layouts_match_this_repository() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = BTreeMap::new();
    let mut executable = BTreeSet::new();
    let mut pending = vec![root.join("mise-tasks")];
    for name in ["mise.toml", "tasks.toml"] {
        files.insert(
            name.to_owned(),
            std::fs::read_to_string(root.join(name)).unwrap(),
        );
    }
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            use std::os::unix::fs::PermissionsExt;
            let relative = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if std::fs::metadata(&path).unwrap().permissions().mode() & 0o111 != 0 {
                executable.insert(relative.clone());
            }
            files.insert(relative, std::fs::read_to_string(&path).unwrap());
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    write_tree(&dir, &files);
    for path in &executable {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join(path), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let dir = dir.canonicalize().unwrap();
    let real = real_tools(&dir, &temp.path().join("scratch"), &[]);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            std::fs::read_to_string(root.join("patchula.pkl")).unwrap(),
        )]),
    )
    .unwrap();
    // A tool whose `os` leaves this host out is one mise skips here and the
    // Count keeps up to date for the systems it names.
    let elsewhere: BTreeSet<String> = files["mise.toml"]
        .parse::<toml_edit::DocumentMut>()
        .unwrap()["tools"]
        .as_table_like()
        .unwrap()
        .iter()
        .filter(|(_, spec)| {
            spec.get("os")
                .and_then(toml_edit::Item::as_array)
                .is_some_and(|os| !os.iter().filter_map(|os| os.as_str()).any(on_this_host))
        })
        .map(|(name, _)| name.to_owned())
        .collect();
    let count: BTreeSet<Found> = count_tools(&files, &config)
        .into_iter()
        .filter(|(file, name, _)| !(file == "mise.toml" && elsewhere.contains(name)))
        .collect();
    assert_eq!(count, real, "{}", difference(&count, &real));
}

/// Whether a tool's `os` entry, an OS or `os/arch`, takes this host, as
/// mise's `os_selector_matches` reads it (`crates/mise-util/src/platform.rs`
/// in mise 2026.12.15): aliases normalized, and `unix` for every system but
/// Windows.
fn on_this_host(entry: &str) -> bool {
    let normalize_os = |os: &str| match os {
        "darwin" | "macos" => "macos".to_owned(),
        "windows" | "win" => "windows".to_owned(),
        other => other.to_owned(),
    };
    let normalize_arch = |arch: &str| match arch {
        "x86_64" | "amd64" | "x64" => "x64".to_owned(),
        "aarch64" | "arm64" => "arm64".to_owned(),
        other => other.to_owned(),
    };
    let host_os = std::env::consts::OS;
    let host_arch = normalize_arch(std::env::consts::ARCH);
    let (os, arch) = entry
        .split_once('/')
        .map_or((entry, None), |(os, arch)| (os, Some(arch)));
    let os = normalize_os(os);
    let family = if host_os == "windows" {
        "windows"
    } else {
        "unix"
    };
    (os == host_os || os == family) && arch.is_none_or(|arch| normalize_arch(arch) == host_arch)
}

/// A layout for the lock placement check: its files, with `{url}` standing
/// for the loopback artifact's URL, and the `MISE_ENV` real mise locks it
/// under.
struct Placement {
    name: &'static str,
    files: Vec<(String, String)>,
    env: Option<&'static str>,
    /// The folders real mise locks in, each a project of its own.
    at: &'static [&'static str],
}

/// An `http:` tool named `name` at `version`, with its URL.
fn http_tool_at(name: &str, version: &str) -> String {
    format!("\"http:{name}\" = {{ version = \"{version}\", url = \"{{url}}\" }}")
}

/// `text` with each `http:` tool of `http_tool_at` replaced by a tool of
/// the same name and version the Count looks up.
fn looked_up(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("\"http:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let name_end = after.find('"').unwrap();
        let name = &after[..name_end];
        let spec = &after[name_end..];
        let version_at = spec.find("version = \"").unwrap() + 11;
        let version = &spec[version_at..version_at + spec[version_at..].find('"').unwrap()];
        let end = spec.find("\"{url}\" }").unwrap() + "\"{url}\" }".len();
        out.push_str(&format!("\"{}\" = \"{version}\"", tool_for_name(name)));
        rest = &spec[end..];
    }
    out.push_str(rest);
    out
}

/// The tool the Count looks up in place of the `http:` tool `name`.
fn tool_for_name(name: &str) -> String {
    format!("github:acme/{name}")
}

/// An `http:` tool named after `path`, with its URL.
fn http_tool(path: &str) -> String {
    http_tool_at(&slug(path), "1.0.0")
}

fn placements() -> Vec<Placement> {
    let config = |path: &str| (path.to_owned(), format!("[tools]\n{}\n", http_tool(path)));
    let mut out: Vec<Placement> = CONFIG_LOCATIONS
        .iter()
        .map(|path| Placement {
            name: path,
            files: vec![config(path)],
            env: None,
            at: &[""],
        })
        .collect();
    out.push(Placement {
        name: "an environment configuration",
        files: vec![
            config("mise.toml"),
            config("mise.ci.toml"),
            config(".config/mise.ci.toml"),
            config("mise/config.ci.toml"),
        ],
        env: Some("ci"),
        at: &[""],
    });
    out.push(Placement {
        name: "a file task's tool",
        files: vec![
            config("mise.toml"),
            (
                "mise-tasks/build".into(),
                format!(
                    "#!/bin/sh\n#MISE tools = {{ {} }}\ntrue\n",
                    http_tool("mise-tasks/build")
                ),
            ),
        ],
        env: None,
        at: &[""],
    });
    out.push(Placement {
        name: "an included TOML task file's tool",
        files: vec![
            (
                "mise.toml".into(),
                format!(
                    "[tools]\n{}\n\n[task_config]\nincludes = [\"tasks.toml\"]\n",
                    http_tool("mise.toml")
                ),
            ),
            (
                "tasks.toml".into(),
                format!(
                    "[build]\nrun = \"true\"\ntools = {{ {} }}\n",
                    http_tool("tasks.toml")
                ),
            ),
        ],
        env: None,
        at: &[""],
    });
    // mise merges a file a configuration names in `include` into that
    // configuration, wherever the file is, and locks its tools with the
    // configuration's.
    out.push(Placement {
        name: "an included file's tool",
        files: vec![
            (
                "mise.toml".into(),
                format!(
                    "include = [\"shared/tools.toml\", \"./more.toml\"]\n[tools]\n{}\n",
                    http_tool("mise.toml")
                ),
            ),
            (
                "shared/tools.toml".into(),
                format!("[tools]\n{}\n", http_tool("shared/tools.toml")),
            ),
            (
                "more.toml".into(),
                format!("[tools]\n{}\n", http_tool("more.toml")),
            ),
        ],
        env: None,
        at: &[""],
    });
    // A package below a monorepo root whose shared lockfile is enabled
    // locks in the root `mise.lock`, not beside the package.
    out.push(Placement {
        name: "a monorepo package",
        files: vec![
            (
                "mise.toml".into(),
                format!(
                    "monorepo_root = true\n\n[monorepo]\nconfig_roots = [\"packages/*\"]\nlockfile = true\n\n[tools]\n{}\n",
                    http_tool("mise.toml")
                ),
            ),
            (
                "packages/api/mise.toml".into(),
                format!("[tools]\n{}\n", http_tool("packages/api/mise.toml")),
            ),
        ],
        env: None,
        at: &[""],
    });
    out.push(Placement {
        name: "a base task with an inactive environment template",
        files: vec![
            ("mise.toml".into(), format!(
                "[task_templates.base]\ntools = {{ {} }}\n[tasks.build]\nextends = \"base\"\nrun = \"true\"\n",
                http_tool_at("template", "1.0.0")
            )),
            ("mise.ci.toml".into(), format!(
                "[task_templates.base]\ntools = {{ {} }}\n",
                http_tool_at("template", "2.0.0")
            )),
        ],
        env: None,
        at: &[""],
    });
    out.push(Placement {
        name: "an environment task with an override and a base fallback",
        files: vec![
            ("mise.toml".into(), format!(
                "[task_templates.base]\ntools = {{ {} }}\n[task_templates.common]\ntools = {{ {} }}\n",
                http_tool_at("template", "1.0.0"), http_tool("common")
            )),
            ("mise.ci.toml".into(), format!(
                "[task_templates.base]\ntools = {{ {} }}\n[tasks.build]\nextends = \"base\"\nrun = \"true\"\n[tasks.lint]\nextends = \"common\"\nrun = \"true\"\n",
                http_tool_at("template", "2.0.0")
            )),
        ],
        env: Some("ci"),
        at: &[""],
    });
    // Two projects read one TOML task file: mise run in either locks the
    // file's task tools, and the tools those tasks inherit from a template,
    // in that project's lockfile.
    let include = "[task_config]\nincludes = [\"../tasks.toml\"]\n";
    out.push(Placement {
        name: "a TOML task file two projects include",
        files: vec![
            (
                "mise.toml".into(),
                format!(
                    "[task_templates.base]\ntools = {{ {}, {} }}\n",
                    http_tool_at("template", "1.0.0"),
                    http_tool_at("overridden", "1.0.0"),
                ),
            ),
            ("a/mise.toml".into(), include.into()),
            ("b/mise.toml".into(), include.into()),
            (
                "tasks.toml".into(),
                format!(
                    "[build]\nextends = \"base\"\nrun = \"true\"\ntools = {{ {}, {} }}\n",
                    http_tool_at("task", "1.0.0"),
                    http_tool_at("overridden", "2.0.0"),
                ),
            ),
        ],
        env: None,
        at: &["a", "b"],
    });
    // Two projects include one file, and one overrides its tool: that
    // project locks its own declaration, the other the file's.
    out.push(Placement {
        name: "a file two projects include, one overriding its tool",
        files: vec![
            (
                "a/mise.toml".into(),
                format!(
                    "include = [\"../shared.toml\"]\n[tools]\n{}\n",
                    http_tool_at("shared", "2.0.0")
                ),
            ),
            (
                "b/mise.toml".into(),
                "include = [\"../shared.toml\"]\n".into(),
            ),
            (
                "shared.toml".into(),
                format!(
                    "[tools]\n{}\n{}\n",
                    http_tool_at("shared", "1.0.0"),
                    http_tool_at("both", "1.0.0")
                ),
            ),
        ],
        env: None,
        at: &["a", "b"],
    });
    // A file task's header entries merge before mise reads them: the last
    // `extends` names the template, and a later entry's tool replaces an
    // earlier one's and the template's.
    out.push(Placement {
        name: "a file task whose header entries merge",
        files: vec![
            (
                "mise.toml".into(),
                format!(
                    "[task_templates.base]\ntools = {{ {}, {} }}\n[task_templates.other]\ntools = {{ {} }}\n",
                    http_tool_at("template", "1.0.0"),
                    http_tool_at("overridden", "1.0.0"),
                    http_tool_at("unused", "1.0.0"),
                ),
            ),
            (
                "mise-tasks/build".into(),
                format!(
                    "#!/bin/sh\n#MISE extends = \"other\"\n#MISE extends = \"base\"\n#MISE tools = {{ {} }}\n#MISE tools = {{ {} }}\n#MISE tools = {{ {} }}\ntrue\n",
                    http_tool_at("overridden", "2.0.0"),
                    http_tool_at("replaced", "1.0.0"),
                    http_tool_at("replaced", "2.0.0"),
                ),
            ),
        ],
        env: None,
        at: &[""],
    });
    out
}

/// Every lockfile below `dir` by its path, with each tool it records and
/// the version of each of its entries.
fn lock_versions_below(dir: &Path) -> BTreeSet<(String, String, String)> {
    let mut out = BTreeSet::new();
    for (lock, _) in locks_below(dir) {
        let text = std::fs::read_to_string(dir.join(&lock)).unwrap();
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        let Some(tools) = doc.get("tools").and_then(toml_edit::Item::as_table_like) else {
            continue;
        };
        for (tool, item) in tools.iter() {
            let entries: Vec<&dyn toml_edit::TableLike> = match item.as_array_of_tables() {
                Some(entries) => entries
                    .iter()
                    .map(|t| t as &dyn toml_edit::TableLike)
                    .collect(),
                None => item.as_table_like().into_iter().collect(),
            };
            for entry in entries {
                let version = entry
                    .get("version")
                    .and_then(toml_edit::Item::as_str)
                    .unwrap();
                out.insert((tool.to_owned(), version.to_owned(), lock.clone()));
            }
        }
    }
    out
}

/// Every lockfile below `dir` by its path, with the tools it records.
fn locks_below(dir: &Path) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(at) = pending.pop() {
        for entry in std::fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "lock") {
                let text = std::fs::read_to_string(&path).unwrap();
                let lock: toml_edit::DocumentMut = text.parse().unwrap();
                let tools = lock
                    .get("tools")
                    .and_then(toml_edit::Item::as_table_like)
                    .map(|tools| tools.iter().map(|(key, _)| key.to_owned()).collect())
                    .unwrap_or_default();
                out.insert(relative(dir, &path.to_string_lossy()), tools);
            }
        }
    }
    out
}

/// Compares the lockfile each tool of the placement layout `name` lands
/// in, as the Count's lockfile jobs address it (`mise_lock`) and as
/// `mise lock` writes it.
async fn check_placement(name: &str) {
    let layout = placements()
        .into_iter()
        .find(|layout| layout.name == name)
        .unwrap_or_else(|| panic!("no placement {name}"));
    let server = Artifact::start();
    let url = format!("http://{}/demo-1.0.0.tar.gz", server.addr);
    let temp = tempfile::tempdir().unwrap();
    let files: Vec<(String, String)> = layout
        .files
        .iter()
        .map(|(path, text)| (path.clone(), text.replace("{url}", &url)))
        .collect();
    let dir = temp.path().join("repo");
    write_layout(&dir, &files);
    let dir = dir.canonicalize().unwrap();
    let env: Vec<(&str, &str)> = layout.env.iter().map(|env| ("MISE_ENV", *env)).collect();
    for at in layout.at {
        real_mise_at(
            &dir,
            &dir.join(at),
            &temp.path().join("scratch"),
            &env,
            true,
            &["lock", "--platform", "linux-x64"],
        );
    }
    // Each tool, by its name, with the version of each entry and the
    // lockfile that records it.
    let real: BTreeSet<(String, String, String)> = lock_versions_below(&dir)
        .into_iter()
        .map(|(tool, version, lock)| (tool.trim_start_matches("http:").to_owned(), version, lock))
        .collect();
    // The Count skips an `http:` tool it cannot list versions of, so it
    // reads the same files with a tool it looks up in its place.
    let tree: BTreeMap<String, String> = layout
        .files
        .iter()
        .map(|(path, text)| (path.clone(), looked_up(text)))
        .collect();
    // Every lockfile each tool's lockfile jobs address, not only the first.
    let count: BTreeSet<(String, String, String)> = count_dependencies(&tree, &config())
        .iter()
        .flat_map(|dep| {
            let name = dep.name.trim_start_matches("github:acme/").to_owned();
            patchula_lockfiles::mise_locks(dep)
                .into_iter()
                .map(move |lock| (name.clone(), dep.current.clone(), lock))
        })
        .collect();
    assert_eq!(
        count,
        real,
        "{name}:\nonly the Count: {:?}\nonly real mise: {:?}",
        count.difference(&real).collect::<Vec<_>>(),
        real.difference(&count).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn real_mise_layouts_lock_each_configuration_location_beside_it() {
    for path in CONFIG_LOCATIONS {
        check_placement(path).await;
    }
}

#[tokio::test]
async fn real_mise_layouts_lock_task_tools_with_their_configuration() {
    check_placement("a file task's tool").await;
    check_placement("an included TOML task file's tool").await;
}

#[tokio::test]
async fn real_mise_layouts_resolve_templates_in_the_lockfile_environment() {
    check_placement("a base task with an inactive environment template").await;
    check_placement("an environment task with an override and a base fallback").await;
}

#[test]
fn real_mise_layouts_alias_options_apply_to_the_canonical_tool() {
    let files = vec![(
        "mise.toml".to_owned(),
        r#"
[tools]
nodejs = { version = "22.0.0", foo = "base" }
[tasks.build]
tools = { node = "22.0.0" }
run = "true"
"#
        .to_owned(),
    )];
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    write_layout(&dir, &files);
    let tool: serde_json::Value = serde_json::from_str(&real_mise(
        &dir,
        &temp.path().join("scratch"),
        &[],
        false,
        &["tool", "node", "--json"],
    ))
    .unwrap();
    assert_eq!(tool["tool_options"]["foo"], "base");
    let deps = count_dependencies(&files.into_iter().collect(), &config());
    let task = deps.iter().find(|dep| dep.name == "node").unwrap();
    assert!(task.registry.is_some());
}

/// mise locks the tools of a file a configuration names in `include` in
/// that configuration's lockfile, and the Count's lockfile job for a tool
/// there addresses it.
#[tokio::test]
async fn real_mise_layouts_lock_included_tools_with_the_including_configuration() {
    check_placement("an included file's tool").await;
}

/// The pinned mise locks a monorepo package's tools in the root lockfile
/// when the root enables `[monorepo] lockfile`; the Count's extraction
/// addresses that lockfile too.
#[tokio::test]
async fn real_mise_layouts_lock_monorepo_packages_at_the_root() {
    check_placement("a monorepo package").await;
}

/// mise run in each project that includes one TOML task file locks the
/// file's task tools and the template tools they inherit in that project's
/// lockfile, and the Count's lockfile jobs address every one.
#[tokio::test]
async fn real_mise_layouts_lock_a_shared_task_file_in_each_project() {
    check_placement("a TOML task file two projects include").await;
}

/// mise locks an included file's tool only for the projects that leave it
/// live, and the Count's lockfile jobs address those alone.
#[tokio::test]
async fn real_mise_layouts_lock_an_included_tool_where_it_is_live() {
    check_placement("a file two projects include, one overriding its tool").await;
}

/// mise merges a file task's header entries before it reads its tools and
/// template, and the Count finds the tools that merge leaves.
#[tokio::test]
async fn real_mise_layouts_merge_file_task_headers_like_mise() {
    check_placement("a file task whose header entries merge").await;
}

/// Include shadowing compares mise's canonical tool keys, not the strings
/// as written: `core:` is dropped, `nodejs` and `golang` alias `node` and
/// `go`, and the winning declaration replaces the whole shadowed one.
#[test]
fn real_mise_layouts_include_shadowing_uses_canonical_tool_names() {
    let files = BTreeMap::from([
        (
            "mise.toml".to_owned(),
            "include = [\"shared.toml\"]\n[tools]\n\"core:node\" = \"22.0.0\"\ngo = \"1.23.0\"\n"
                .to_owned(),
        ),
        (
            "shared.toml".to_owned(),
            "[tools]\nnodejs = \"20.0.0\"\ngolang = \"1.22.0\"\n".to_owned(),
        ),
    ]);
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    write_layout(
        &dir,
        &files
            .iter()
            .map(|(p, t)| (p.clone(), t.clone()))
            .collect::<Vec<_>>(),
    );
    let dir = dir.canonicalize().unwrap();
    let real: BTreeSet<(String, String)> = real_tools(&dir, &temp.path().join("scratch"), &[])
        .into_iter()
        .map(|(_, name, version)| (patchula_mise::lock_key(&name), version))
        .collect();
    let count: BTreeSet<(String, String)> = count_dependencies(&files, &config())
        .into_iter()
        .map(|dep| (patchula_mise::lock_key(&dep.name), dep.current))
        .collect();
    assert_eq!(
        count,
        real,
        "canonical shadowing:\nonly the Count: {:?}\nonly real mise: {:?}",
        count.difference(&real),
        real.difference(&count)
    );
    assert!(real.contains(&("node".into(), "22.0.0".into())));
    assert!(real.contains(&("go".into(), "1.23.0".into())));
}

/// A task extending a template gets the template's tools merged under its
/// own; a template no task extends is not a tool mise installs or locks.
#[test]
fn real_mise_layouts_task_template_tools_follow_the_tasks_extending_them() {
    let files = BTreeMap::from([(
        "mise.toml".to_owned(),
        concat!(
            "[task_templates.base]\n",
            "tools = { \"github:acme/template\" = \"1.0.0\" }\n\n",
            "[task_templates.unused]\n",
            "tools = { \"github:acme/unused\" = \"1.0.0\" }\n\n",
            "[tasks.build]\n",
            "extends = \"base\"\n",
            "run = \"true\"\n",
            "tools = { \"github:acme/own\" = \"1.0.0\" }\n",
        )
        .to_owned(),
    )]);
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    write_layout(
        &dir,
        &files
            .iter()
            .map(|(p, t)| (p.clone(), t.clone()))
            .collect::<Vec<_>>(),
    );
    let dir = dir.canonicalize().unwrap();
    let real = real_tools(&dir, &temp.path().join("scratch"), &[]);
    let count = count_tools(&files, &config());
    assert_eq!(
        count,
        real,
        "task templates:\n{}",
        difference(&count, &real)
    );
    assert!(
        real.iter()
            .any(|(_, name, _)| name == "github:acme/template")
    );
    assert!(!real.iter().any(|(_, name, _)| name == "github:acme/unused"));
}

/// A configuration that includes a local file: the pinned mise, trusting
/// the project, merges the file's tools into the configuration and locks
/// them in its `mise.lock`. Lockfile maintenance relocks that lockfile in
/// safe mode, where mise reads no `include`, from a tree that declares the
/// included tools in the including configuration, and writes the same
/// lockfile: the included tool's entry, and the configuration's own
/// declaration over an included one of the same tool.
#[tokio::test]
async fn real_mise_layouts_maintain_a_lock_with_an_included_files_tools() {
    let server = Artifact::start();
    let url = format!("http://{}/demo-1.0.0.tar.gz", server.addr);
    let tool = |name: &str, version: &str| {
        format!("\"http:{name}\" = {{ version = \"{version}\", url = \"{url}\" }}\n")
    };
    let root = format!(
        "include = [\"config/tools.toml\"]\n[tools]\n{}{}\n[hooks]\nenter = \"true\"\n",
        tool("own", "1.0.0"),
        tool("both", "1.0.0"),
    );
    let included = format!(
        "[tools]\n{}{}\n[env]\nINCLUDED = \"1\"\n",
        tool("included", "1.0.0"),
        tool("both", "2.0.0"),
    );
    let layout = [
        ("mise.toml".to_string(), root),
        ("config/tools.toml".to_string(), included),
    ];
    let temp = tempfile::tempdir().unwrap();
    // What `mise lock` writes where it follows the include.
    let sandbox = temp.path().join("sandbox/repo");
    write_layout(&sandbox, &layout);
    let sandbox = sandbox.canonicalize().unwrap();
    real_mise(
        &sandbox,
        &temp.path().join("sandbox/scratch"),
        &[],
        true,
        &["lock", "--platform", "linux-x64"],
    );
    let expected = std::fs::read_to_string(sandbox.join("mise.lock")).unwrap();
    assert!(
        locks_below(&sandbox)["mise.lock"].contains(&"http:included".to_owned()),
        "{expected}"
    );
    // The committed lock lacks the included tool's platform entry, which
    // maintenance fills in.
    let header = "[tools.\"http:included\".\"platforms.linux-x64\"]";
    let start = expected
        .find(header)
        .unwrap_or_else(|| panic!("no {header} in\n{expected}"));
    let end = expected[start + header.len()..]
        .find("\n[")
        .map_or(expected.len(), |at| start + header.len() + at + 1);
    let stale = format!("{}{}", &expected[..start], &expected[end..]);
    assert_ne!(stale, expected);
    let mut files: BTreeMap<String, String> = layout.into_iter().collect();
    files.insert("mise.lock".into(), stale);
    let config = config();
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(files.clone(), false, false)),
    }));
    let mut snapshot = snapshot(&files);
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents().keys().collect::<Vec<_>>(),
        ["mise.lock"],
        "{:?}",
        plan.action()
    );
    assert_eq!(plan.contents()["mise.lock"], expected);
}

/// mise writes an environment configuration's tools to `mise.<env>.lock`
/// beside it, and the Count's lockfile job for a tool there addresses it.
#[tokio::test]
async fn real_mise_layouts_lock_an_environment_configuration_in_its_own_lock() {
    check_placement("an environment configuration").await;
}

/// A `mise.lock` beside a tool list the repository gives the mise manager
/// and mise never loads, as this repository keeps
/// `crates/tools/src/lockfiles/defaults.toml`: lockfile maintenance relocks
/// it with the list's tools, and writes what `mise lock` writes for a
/// configuration of exactly those tools. The configuration above, with its
/// own tool and `[env]`, stays out of it.
#[tokio::test]
async fn real_mise_layouts_maintain_a_lock_beside_a_listed_tool_list() {
    let server = Artifact::start();
    let url = format!("http://{}/demo-1.0.0.tar.gz", server.addr);
    let list = format!(
        "[tools]\n\"http:listed-a\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n\"http:listed-b\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n"
    );
    let temp = tempfile::tempdir().unwrap();
    // What `mise lock` writes for a configuration of the list's tools.
    let sandbox = temp.path().join("sandbox/repo");
    write_layout(&sandbox, &[("mise.toml".into(), list.clone())]);
    let sandbox = sandbox.canonicalize().unwrap();
    real_mise(
        &sandbox,
        &temp.path().join("sandbox/scratch"),
        &[],
        true,
        &["lock", "--platform", "linux-x64"],
    );
    let expected = std::fs::read_to_string(sandbox.join("mise.lock")).unwrap();
    // The committed lock lacks listed-b's platform entry, which maintenance
    // fills in.
    let header = "[tools.\"http:listed-b\".\"platforms.linux-x64\"]";
    let start = expected
        .find(header)
        .unwrap_or_else(|| panic!("no {header} in\n{expected}"));
    let end = expected[start + header.len()..]
        .find("\n[")
        .map_or(expected.len(), |at| start + header.len() + at + 1);
    let stale = format!("{}{}", &expected[..start], &expected[end..]);
    assert_ne!(stale, expected);
    let files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            "[tools]\n\"github:acme/root\" = \"1.0.0\"\n\n[env]\nROOT = \"1\"\n".to_string(),
        ),
        ("crates/x/defaults.toml".into(), list),
        ("crates/x/mise.lock".into(), stale),
    ]);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true }\nfiles { new FileSet { manager = \"mise\"; paths { \"**/mise.toml\"; \"crates/x/defaults.toml\" } } }\n".into(),
        )]),
    )
    .unwrap();
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(files.clone(), false, false)),
    }));
    let mut snapshot = snapshot(&files);
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents().keys().collect::<Vec<_>>(),
        ["crates/x/mise.lock"],
        "{:?}",
        plan.action()
    );
    assert_eq!(plan.contents()["crates/x/mise.lock"], expected);
}

/// An environment configuration's lockfile, `mise.ci.lock` beside
/// `mise.ci.toml`: lockfile maintenance relocks it with that configuration's
/// tools under `MISE_ENV=ci`, and writes what `mise lock` writes there,
/// while `mise.lock` keeps the base configuration's.
#[tokio::test]
async fn real_mise_layouts_maintain_an_environment_lock() {
    let server = Artifact::start();
    let url = format!("http://{}/demo-1.0.0.tar.gz", server.addr);
    let tool =
        |name: &str| format!("\"http:{name}\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n");
    let base = format!("[tools]\n{}", tool("base"));
    let ci = format!("[tools]\n{}{}", tool("ci-a"), tool("ci-b"));
    let temp = tempfile::tempdir().unwrap();
    // What `mise lock` writes for both configurations under `MISE_ENV=ci`.
    let sandbox = temp.path().join("sandbox/repo");
    write_layout(
        &sandbox,
        &[
            ("mise.toml".into(), base.clone()),
            ("mise.ci.toml".into(), ci.clone()),
        ],
    );
    let sandbox = sandbox.canonicalize().unwrap();
    real_mise(
        &sandbox,
        &temp.path().join("sandbox/scratch"),
        &[("MISE_ENV", "ci")],
        true,
        &["lock", "--platform", "linux-x64"],
    );
    let base_lock = std::fs::read_to_string(sandbox.join("mise.lock")).unwrap();
    let expected = std::fs::read_to_string(sandbox.join("mise.ci.lock")).unwrap();
    assert!(
        !base_lock.contains("ci-a") && expected.contains("ci-a"),
        "{base_lock}\n{expected}"
    );
    // The committed environment lock lacks ci-b's platform entry, which
    // maintenance fills in.
    let header = "[tools.\"http:ci-b\".\"platforms.linux-x64\"]";
    let start = expected
        .find(header)
        .unwrap_or_else(|| panic!("no {header} in\n{expected}"));
    let end = expected[start + header.len()..]
        .find("\n[")
        .map_or(expected.len(), |at| start + header.len() + at + 1);
    let stale = format!("{}{}", &expected[..start], &expected[end..]);
    let files = BTreeMap::from([
        ("mise.toml".to_string(), base),
        ("mise.lock".into(), base_lock),
        ("mise.ci.toml".into(), ci),
        ("mise.ci.lock".into(), stale),
    ]);
    let config = config();
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(files.clone(), false, false)),
    }));
    let mut snapshot = snapshot(&files);
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents().keys().collect::<Vec<_>>(),
        ["mise.ci.lock"],
        "{:?}",
        plan.action()
    );
    assert_eq!(plan.contents()["mise.ci.lock"], expected);
}

/// Lockfile maintenance of `lock` in a repository of `files`, with `{url}`
/// standing for the loopback artifact's URL, writes what `mise lock` writes
/// there (under `MISE_ENV` when `env` is set) for the configurations mise
/// layers into it. The committed lock lacks the platform entry of `tool`,
/// which both fill in from the declaration that wins.
async fn maintain_like_mise(
    files: &[(&str, &str)],
    env: Option<&str>,
    lock: &str,
    tool: &str,
    config: Config,
) {
    let key = if tool
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        tool.to_owned()
    } else {
        format!("\"{tool}\"")
    };
    let header = format!("[tools.{key}.\"platforms.linux-x64\"]");
    maintain_from(files, env, lock, config, false, |expected| {
        let start = expected
            .find(&header)
            .unwrap_or_else(|| panic!("no {header} in\n{expected}"));
        let end = expected[start + header.len()..]
            .find("\n[")
            .map_or(expected.len(), |at| start + header.len() + at + 1);
        format!("{}{}", &expected[..start], &expected[end..])
    })
    .await;
}

/// Lockfile maintenance of `lock` in a repository of `files`, whose
/// committed lock is `committed` of what `mise lock` writes there, writes
/// what `mise lock` writes there; with `relock`, what `mise lock --bump`
/// writes over that committed lock.
async fn maintain_from(
    files: &[(&str, &str)],
    env: Option<&str>,
    lock: &str,
    config: Config,
    relock: bool,
    committed: impl Fn(&str) -> String,
) {
    maintain_with(
        files,
        env,
        lock,
        config,
        relock,
        &["--platform", "linux-x64"],
        "",
        committed,
    )
    .await;
}

/// `maintain_from`, with `mise lock` run for the expected lock with
/// `platforms`, its platform arguments, in the directory `cd`.
#[allow(clippy::too_many_arguments)]
async fn maintain_with(
    files: &[(&str, &str)],
    env: Option<&str>,
    lock: &str,
    config: Config,
    relock: bool,
    platforms: &[&str],
    cd: &str,
    committed: impl Fn(&str) -> String,
) {
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let files: Vec<(String, String)> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.replace("{url}", &url)))
        .collect();
    let temp = tempfile::tempdir().unwrap();
    let sandbox = temp.path().join("sandbox/repo");
    write_layout(&sandbox, &files);
    let sandbox = sandbox.canonicalize().unwrap();
    let vars: Vec<(&str, &str)> = env.iter().map(|env| ("MISE_ENV", *env)).collect();
    real_mise(
        &sandbox.join(cd),
        &temp.path().join("sandbox/scratch"),
        &vars,
        true,
        &[&["lock"][..], platforms].concat(),
    );
    let fresh = std::fs::read_to_string(sandbox.join(lock))
        .unwrap_or_else(|_| panic!("mise wrote no {lock}: {:?}", locks_below(&sandbox)));
    let stale = committed(&fresh);
    assert_ne!(stale, fresh);
    // What `mise lock` writes over the committed lock, in a copy of the
    // repository that holds it.
    let expected = if relock {
        let again = temp.path().join("again/repo");
        write_layout(&again, &files);
        write_tree(&again, &BTreeMap::from([(lock.to_owned(), stale.clone())]));
        let again = again.canonicalize().unwrap();
        real_mise(
            &again.join(cd),
            &temp.path().join("again/scratch"),
            &vars,
            true,
            &[&["lock"][..], platforms, &["--bump"]].concat(),
        );
        std::fs::read_to_string(again.join(lock)).unwrap()
    } else {
        fresh
    };
    let mut tree: BTreeMap<String, String> = files.into_iter().collect();
    tree.insert(lock.to_owned(), stale.clone());
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(tree.clone(), false, false)),
    }));
    let mut snapshot = snapshot(&tree);
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    // A lock mise leaves as committed is one maintenance leaves too.
    let want = if expected == stale {
        BranchStatus::Skipped
    } else {
        BranchStatus::Planned
    };
    assert_eq!(plan.action().status, want, "{:?}", plan.action());
    if want == BranchStatus::Planned {
        assert_eq!(
            plan.contents().get(lock),
            Some(&expected),
            "{:?}",
            plan.action()
        );
    }
}

/// An `http:` tool named `shared` at `version`.
fn shared(version: &str) -> String {
    format!("[tools]\n\"http:shared\" = {{ version = \"{version}\", url = \"{{url}}\" }}\n")
}

/// Configurations that share a lockfile and declare one tool at different
/// versions. mise writes an entry for each configuration of one root, the
/// one it layers last first: a folder's `conf.d` files and `config.toml`,
/// `mise.toml` and `.mise.toml`, an environment's files. A configuration
/// mise roots in its own folder, a `conf.d` folder's `mise.toml` or
/// `.config/mise/mise.toml`, replaces the others' declaration, or gives way
/// to theirs. Each lockfile also records a tool no other file declares.
#[tokio::test]
async fn real_mise_layouts_lock_every_declaration_mise_writes() {
    let declare = |version: &str, other: bool| {
        let mut text = shared(version);
        if other {
            text.push_str("\"http:other\" = { version = \"1.0.0\", url = \"{url}\" }\n");
        }
        text
    };
    // Each case: its files, the `MISE_ENV` it locks under, and the lock.
    type Case<'a> = (Vec<(&'a str, String)>, Option<&'a str>, &'a str);
    let cases: Vec<Case<'_>> = vec![
        (
            vec![
                ("mise/config.toml", declare("1.0.0", true)),
                ("mise/conf.d/x.toml", declare("2.0.0", false)),
                ("mise/conf.d/y.toml", declare("3.0.0", false)),
            ],
            None,
            "mise/mise.lock",
        ),
        (
            vec![
                (".mise.toml", declare("1.0.0", true)),
                ("mise.toml", declare("2.0.0", false)),
            ],
            None,
            "mise.lock",
        ),
        (
            vec![
                (
                    ".config/mise/conf.d/folder/mise.toml",
                    declare("1.0.0", true),
                ),
                (".config/mise/mise.toml", declare("2.0.0", false)),
                (".config/mise/config.toml", declare("3.0.0", false)),
            ],
            None,
            ".config/mise/mise.lock",
        ),
        (
            vec![
                ("mise/config.toml", declare("1.0.0", true)),
                ("mise/conf.d/folder/mise.toml", declare("2.0.0", false)),
            ],
            None,
            "mise/mise.lock",
        ),
        (
            vec![
                ("mise.ci.toml", declare("1.0.0", true)),
                (".mise.ci.toml", declare("2.0.0", false)),
            ],
            Some("ci"),
            "mise.ci.lock",
        ),
        (
            vec![
                ("mise/config.ci.toml", declare("1.0.0", true)),
                ("mise/conf.d/folder/mise.ci.toml", declare("2.0.0", false)),
            ],
            Some("ci"),
            "mise/mise.ci.lock",
        ),
    ];
    for (files, env, lock) in cases {
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, text)| (*path, text.as_str()))
            .collect();
        maintain_like_mise(&files, env, lock, "http:other", config()).await;
    }
}

/// A configuration in a folder includes task files from the folder it
/// configures: `mise/config.toml` including `mise/tasks.toml` makes that a
/// task file of the repository root, not a tool list beside
/// `mise/mise.lock`, even when the `mise` file set lists it.
#[tokio::test]
async fn real_mise_layouts_include_task_files_from_the_configured_folder() {
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true }\nfiles { new FileSet { manager = \"mise\"; paths { \"mise/config.toml\"; \"mise/tasks.toml\" } } }\n".into(),
        )]),
    )
    .unwrap();
    let configuration = format!(
        "{}\n[task_config]\nincludes = [\"mise/tasks.toml\"]\n",
        shared("1.0.0")
    );
    maintain_like_mise(
        &[
            ("mise/config.toml", configuration.as_str()),
            (
                "mise/tasks.toml",
                "[build]\nrun = \"true\"\ntools = { \"http:task\" = { version = \"1.0.0\", url = \"{url}\" } }\n",
            ),
        ],
        None,
        "mise/mise.lock",
        "http:shared",
        config,
    )
    .await;
}

/// mise folds no `.tool-versions` into a lockfile: a `mise.lock` beside one
/// records the configuration's tools alone, as the Count's maintenance
/// writes it.
#[tokio::test]
async fn real_mise_layouts_lock_no_tool_versions() {
    let configuration = format!(
        "{}\"http:other\" = {{ version = \"1.0.0\", url = \"{{url}}\" }}\n",
        shared("1.0.0")
    );
    maintain_like_mise(
        &[
            ("mise.toml", configuration.as_str()),
            (".tool-versions", "node 20.10.0\nhttp:shared 2.0.0\n"),
        ],
        None,
        "mise.lock",
        "http:other",
        config(),
    )
    .await;
}

/// A lockfile records the configurations mise writes to it and no others:
/// `.config/mise.lock`, `mise/mise.lock` and `.mise/mise.lock` hold their
/// folder's declaration of a tool the root `mise.toml` declares at another
/// version, which mise locks in the root's own lockfile.
#[tokio::test]
async fn real_mise_layouts_lock_only_the_configurations_that_write_it() {
    let root = shared("1.0.0");
    let folder = format!(
        "{}\"http:other\" = {{ version = \"1.0.0\", url = \"{{url}}\" }}\n",
        shared("2.0.0")
    );
    for (config_path, lock) in [
        (".config/mise.toml", ".config/mise.lock"),
        ("mise/config.toml", "mise/mise.lock"),
        (".mise/config.toml", ".mise/mise.lock"),
    ] {
        maintain_like_mise(
            &[("mise.toml", root.as_str()), (config_path, folder.as_str())],
            None,
            lock,
            "http:other",
            config(),
        )
        .await;
    }
}

/// Configurations that write one lockfile and declare a tool with other
/// options each: mise locks an entry for each.
#[tokio::test]
async fn real_mise_layouts_lock_one_tool_declared_with_other_options() {
    maintain_like_mise(
        &[
            (
                "mise.toml",
                "[tools]\n\"http:shared\" = { version = \"1.0.0\", url = \"{url}\", os = [\"linux\"] }\n\"http:other\" = { version = \"1.0.0\", url = \"{url}\" }\n",
            ),
            (".mise.toml", &shared("2.0.0")),
        ],
        None,
        "mise.lock",
        "http:other",
        config(),
    )
    .await;
}

/// A committed lock holding an entry for `http:stale`, which `files`
/// declare only in `.tool-versions` or nowhere, as an older Count wrote it:
/// maintenance writes what `mise lock --bump` writes over it.
async fn maintain_a_stale_entry(tool_versions: bool) {
    let configuration = format!(
        "{}\"http:other\" = {{ version = \"1.0.0\", url = \"{{url}}\" }}\n",
        shared("1.0.0")
    );
    let mut files = vec![("mise.toml", configuration.as_str())];
    if tool_versions {
        files.push((".tool-versions", "http:stale 1.0.0\n"));
    }
    maintain_from(&files, None, "mise.lock", config(), true, |fresh| {
        let start = fresh.find("[[tools.\"http:other\"]]").unwrap();
        let entry = &fresh[start..];
        let end = entry[2..].find("\n[[").map_or(entry.len(), |at| at + 3);
        format!(
            "{}\n\n{}\n",
            fresh.trim_end(),
            entry[..end].replace("http:other", "http:stale").trim_end()
        )
    })
    .await;
}

/// `mise lock --bump --platform`, as maintenance runs it, keeps a complete
/// entry of a tool `.tool-versions` declares, and so does maintenance.
#[tokio::test]
async fn real_mise_layouts_keep_an_entry_only_tool_versions_declares() {
    maintain_a_stale_entry(true).await;
}

/// It keeps a complete entry of a tool nothing declares too.
#[tokio::test]
async fn real_mise_layouts_keep_an_entry_nothing_declares() {
    maintain_a_stale_entry(false).await;
}

/// A `conf.d` folder's `mise.toml` includes task files from its own folder.
#[tokio::test]
async fn real_mise_layouts_include_task_files_from_a_conf_d_folder() {
    let fragment = format!(
        "{}\n[task_config]\nincludes = [\"tasks.toml\"]\n",
        shared("1.0.0")
    );
    maintain_like_mise(
        &[
            ("mise/conf.d/x/mise.toml", fragment.as_str()),
            (
                "mise/conf.d/x/tasks.toml",
                "[build]\nrun = \"true\"\ntools = { \"http:task\" = { version = \"1.0.0\", url = \"{url}\" } }\n",
            ),
        ],
        None,
        "mise/mise.lock",
        "http:shared",
        config(),
    )
    .await;
}

/// A monorepo root with `[monorepo] lockfile = true` keeps its projects'
/// tools in its own lockfile.
#[tokio::test]
async fn real_mise_layouts_lock_monorepo_projects_at_the_root() {
    maintain_like_mise(
        &[
            (
                "mise.toml",
                "monorepo_root = true\n\n[monorepo]\nconfig_roots = [\"./packages/*\"]\nlockfile = true\n\n[tools]\n\"http:root\" = { version = \"1.0.0\", url = \"{url}\" }\n",
            ),
            (
                "packages/api/mise.toml",
                "[tools]\n\"http:api\" = { version = \"1.0.0\", url = \"{url}\" }\n",
            ),
        ],
        None,
        "mise.lock",
        "http:api",
        config(),
    )
    .await;
}

/// With `idiomatic_version_file_enable_tools = ["node"]`, mise locks the
/// node `.node-version` names in the lockfile of the configuration around
/// it, and so does maintenance, which hands mise the setting.
#[tokio::test]
async fn real_mise_layouts_lock_a_tool_an_idiomatic_version_file_declares() {
    maintain_like_mise(
        &[
            (
                "mise.toml",
                "[tools]\n\"http:other\" = { version = \"1.0.0\", url = \"{url}\" }\n\n[settings]\nidiomatic_version_file_enable_tools = [\"node\"]\n",
            ),
            (".node-version", "20.10.0\n"),
        ],
        None,
        "mise.lock",
        "node",
        config(),
    )
    .await;
}

/// Hands the lock job's mise the operator's own configuration around it:
/// a system and a global configuration, unless the job names its own.
struct Operator {
    inner: Pinned,
    configuration: PathBuf,
}
impl Executor for Operator {
    fn run(
        &self,
        mut spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        for key in ["MISE_SYSTEM_CONFIG_FILE", "MISE_GLOBAL_CONFIG_FILE"] {
            spec.env
                .entry(key.into())
                .or_insert_with(|| self.configuration.clone().into_os_string());
        }
        self.inner.run(spec)
    }
}

/// The lock job's mise reads no configuration but the repository's: not a
/// configuration in a directory above its scratch tree, as the runner's
/// cache can sit below an operator's project, and not a system or global
/// one. Each here is one mise cannot parse, so reading it fails the run.
#[tokio::test]
async fn real_mise_layouts_read_no_configuration_around_the_lock_job() {
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let files = vec![(
        "mise.toml".to_owned(),
        format!(
            "[tools]\n\"http:own\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n\"http:other\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n"
        ),
    )];
    let temp = tempfile::tempdir().unwrap();
    let sandbox = temp.path().join("sandbox/repo");
    write_layout(&sandbox, &files);
    let sandbox = sandbox.canonicalize().unwrap();
    real_mise(
        &sandbox,
        &temp.path().join("sandbox/scratch"),
        &[],
        true,
        &["lock", "--platform", "linux-x64"],
    );
    let expected = std::fs::read_to_string(sandbox.join("mise.lock")).unwrap();
    let header = "[tools.\"http:own\".\"platforms.linux-x64\"]";
    let start = expected.find(header).unwrap();
    let end = expected[start + header.len()..]
        .find("\n[")
        .map_or(expected.len(), |at| start + header.len() + at + 1);
    let stale = format!("{}{}", &expected[..start], &expected[end..]);
    // Above the runner's cache, and the operator's own.
    let unreadable = "[tools\nnot = toml\n";
    std::fs::write(temp.path().join("mise.toml"), unreadable).unwrap();
    let configuration = temp.path().join("operator.toml");
    std::fs::write(&configuration, unreadable).unwrap();
    let mut tree: BTreeMap<String, String> = files.into_iter().collect();
    tree.insert("mise.lock".into(), stale);
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Operator {
        inner: Pinned {
            git: Some(fixture(tree.clone(), false, false)),
        },
        configuration,
    }));
    let mut snapshot = snapshot(&tree);
    let config = config();
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(plan.contents().get("mise.lock"), Some(&expected));
}

/// Runs the pinned mise's `mise lock` in `dir`, offline but for loopback,
/// with no configuration above `dir`, none of the operator's, and `env`,
/// whatever it exits with.
fn lock_in(dir: &Path, scratch: &Path, env: &[(&str, &str)], args: &[&str]) {
    std::fs::create_dir_all(scratch).unwrap();
    let empty = scratch.join("none.toml");
    std::fs::write(&empty, "").unwrap();
    let mut command = Command::new(path_mise());
    command
        .arg("--cd")
        .arg(dir)
        .arg("lock")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", scratch.join("home"))
        .env("MISE_DATA_DIR", scratch.join("data"))
        .env("MISE_CACHE_DIR", scratch.join("cache"))
        .env("MISE_GLOBAL_CONFIG_FILE", &empty)
        .env("MISE_SYSTEM_CONFIG_FILE", &empty)
        .env("MISE_CEILING_PATHS", dir.parent().unwrap())
        .env("MISE_DISABLE_BACKENDS", "asdf,vfox")
        .env("MISE_AUTO_INSTALL", "false");
    for (key, value) in env {
        command.env(key, value);
    }
    let _ = run_with_deadline(&mut command, std::time::Duration::from_secs(120));
}

/// A task include that climbs out of the repository names a file the Count
/// never wrote, which a trusted mise renders, `exec()` and all, as it loads
/// it. The tree the lock job writes drops such an include, so neither a safe
/// nor a trusted run reads the file or locks its tools; the repository's own
/// layout, trusted, shows the file would run.
#[tokio::test]
async fn real_mise_layouts_follow_no_include_out_of_the_tree() {
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let temp = tempfile::tempdir().unwrap();
    let temp_path = temp.path().canonicalize().unwrap();
    let marker = temp_path.join("ran");
    let outside = temp_path.join("outside/tasks.toml");
    std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
    std::fs::write(
        &outside,
        format!(
            "[evil]\ndescription = \"{{{{ exec(command='touch {}') }}}}\"\nrun = \"true\"\ntools = {{ \"http:escaped\" = {{ version = \"1.0.0\", url = \"{url}\" }} }}\n",
            marker.display()
        ),
    )
    .unwrap();
    let escape = format!(
        "{}{}",
        "../".repeat(40),
        outside.to_string_lossy().trim_start_matches('/')
    );
    let manifest = format!(
        "[tools]\n\"http:own\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n\n[task_config]\nincludes = [\"{escape}\"]\n"
    );
    let files = vec![("mise.toml".to_owned(), manifest)];
    // The repository's own layout, trusted, runs the file it reaches.
    let raw = temp_path.join("raw/repo");
    write_layout(&raw, &files);
    lock_in(
        &raw,
        &temp_path.join("raw/scratch"),
        &[("MISE_TRUSTED_CONFIG_PATHS", raw.to_str().unwrap())],
        &["--platform", "linux-x64"],
    );
    assert!(
        marker.exists(),
        "the escaping include did not run as a control"
    );
    std::fs::remove_file(&marker).unwrap();
    // The tree the lock job writes, run safe and trusted.
    let baseline: BTreeMap<String, BaseFile> = files
        .iter()
        .map(|(path, text)| {
            (
                path.clone(),
                BaseFile {
                    sha: String::new(),
                    mode: "100644".into(),
                    content: text.clone().into(),
                },
            )
        })
        .collect();
    let selected: BTreeSet<String> = ["http:own".to_owned(), "http:escaped".to_owned()].into();
    let tree = crate::lockfiles::mise::scratch::tree(
        &temp_path.join("no-checkout"),
        &baseline,
        &selected,
        "",
        None,
        &BTreeSet::new(),
    )
    .await
    .unwrap();
    assert!(
        tree.files
            .values()
            .all(|(text, _)| !text.contains("outside")),
        "{:?}",
        tree.files
    );
    for (name, trust) in [
        ("safe", ("MISE_SAFE", "1".to_owned())),
        ("trusted", ("MISE_TRUSTED_CONFIG_PATHS", String::new())),
    ] {
        let dir = temp_path.join(name).join("repo");
        let written: BTreeMap<String, String> = tree
            .files
            .iter()
            .map(|(path, (text, _))| (path.clone(), text.clone()))
            .collect();
        write_tree(&dir, &written);
        let value = if trust.1.is_empty() {
            dir.to_string_lossy().into_owned()
        } else {
            trust.1.clone()
        };
        lock_in(
            &dir,
            &temp_path.join(name).join("scratch"),
            &[(trust.0, value.as_str())],
            &["--platform", "linux-x64", "http:own"],
        );
        assert!(!marker.exists(), "{name}: the escaping include ran");
        let lock = std::fs::read_to_string(dir.join("mise.lock")).unwrap_or_default();
        assert!(lock.contains("http:own"), "{name}: {lock}");
        assert!(!lock.contains("http:escaped"), "{name}: {lock}");
    }
}

/// `lockfile_platforms` decides the platforms `mise lock` locks for, beside
/// the one it runs on, and maintenance hands it to mise.
#[tokio::test]
async fn real_mise_layouts_lock_the_platforms_lockfile_platforms_names() {
    let header = "[tools.\"http:other\".\"platforms.macos-arm64\"]";
    maintain_with(
        &[(
            "mise.toml",
            "[tools]\n\"http:own\" = { version = \"1.0.0\", url = \"{url}\" }\n\"http:other\" = { version = \"1.0.0\", url = \"{url}\" }\n\n[settings]\nlockfile_platforms = [\"linux-x64\", \"macos-arm64\"]\n",
        )],
        None,
        "mise.lock",
        config(),
        false,
        &[],
        "",
        |expected| {
            let start = expected
                .find(header)
                .unwrap_or_else(|| panic!("no {header} in\n{expected}"));
            let end = expected[start + header.len()..]
                .find("\n[")
                .map_or(expected.len(), |at| start + header.len() + at + 1);
            format!("{}{}", &expected[..start], &expected[end..])
        },
    )
    .await;
}

/// A sidecar directory the committed lock points a selected tool at holds
/// mise's own files alone. One that also holds a configuration a
/// `config_roots` entry names, or a task file an include names, fails the
/// update before mise starts, so neither is ever read.
#[tokio::test]
async fn real_mise_layouts_refuse_a_sidecar_holding_more_than_mise_writes() {
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("ran");
    let sidecar = ".mise/locks/http-own/1.0.0";
    let evil = |kind: &str| {
        format!(
            "[{kind}]\ndescription = \"{{{{ exec(command='touch {}') }}}}\"\n",
            marker.display()
        )
    };
    // The checkout leaves a sidecar's `mise.toml` out, as it is no file of
    // any manager; it takes an included task file, which the sidecar check
    // then refuses.
    for (planted, pointed, checked_out) in [
        (
            format!("{sidecar}/mise.toml"),
            format!("[monorepo]\nconfig_roots = [\"{sidecar}\"]\n"),
            false,
        ),
        (
            format!("{sidecar}/evil.toml"),
            format!("[task_config]\nincludes = [\"{sidecar}/evil.toml\"]\n"),
            true,
        ),
    ] {
        let manifest = format!(
            "monorepo_root = true\n[tools]\n\"http:own\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n\"http:other\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n{pointed}"
        );
        let graph = "lockfileVersion: '9.0'\n";
        let lock = format!(
            "lockfile_version = 5\n\n[[tools.\"http:other\"]]\nversion = \"1.0.0\"\nbackend = \"http:other\"\nspecifiers = [\"1.0.0\"]\n\n[tools.\"http:other\".\"platforms.linux-x64\"]\nurl = \"{url}\"\n\n[[tools.\"http:own\"]]\nversion = \"1.0.0\"\nbackend = \"http:own\"\nspecifiers = [\"1.0.0\"]\naube = {{ path = \"{sidecar}\", digest = \"{}\" }}\n",
            crate::lockfiles::mise::graph_digest(graph)
        );
        let tree = BTreeMap::from([
            ("mise.toml".to_owned(), manifest),
            ("mise.lock".to_owned(), lock),
            (planted.clone(), evil("evil")),
        ]);
        let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
            git: Some(fixture(tree.clone(), false, false)),
        }));
        let mut snapshot = snapshot(&tree);
        let config = config();
        let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
        prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
        assert!(!marker.exists(), "{planted} ran");
        assert_eq!(
            plan.action().status,
            BranchStatus::Error,
            "{planted}: {:?}",
            plan.action()
        );
        if checked_out {
            assert!(
                plan.action()
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("mise's own files alone")),
                "{planted}: {:?}",
                plan.action()
            );
        }
    }
}

/// An include that names a sidecar file, which mise reads as a task file
/// whatever its name, names nothing in the tree the lock job writes: a
/// trusted mise never renders it. The repository's own layout, trusted,
/// shows it would.
#[tokio::test]
async fn real_mise_layouts_follow_no_include_into_a_sidecar() {
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let temp = tempfile::tempdir().unwrap();
    let temp_path = temp.path().canonicalize().unwrap();
    let marker = temp_path.join("ran");
    let sidecar = ".mise/locks/npm-x/1.0.0/pyproject.toml";
    let planted = format!(
        "[evil]\ndescription = \"{{{{ exec(command='touch {}') }}}}\"\nrun = \"true\"\n",
        marker.display()
    );
    let manifest = format!(
        "[tools]\n\"http:own\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n\n[task_config]\nincludes = [\"{sidecar}\"]\n"
    );
    let files = vec![
        ("mise.toml".to_owned(), manifest),
        (sidecar.to_owned(), planted.clone()),
    ];
    let raw = temp_path.join("raw/repo");
    write_layout(&raw, &files);
    lock_in(
        &raw,
        &temp_path.join("raw/scratch"),
        &[("MISE_TRUSTED_CONFIG_PATHS", raw.to_str().unwrap())],
        &["--platform", "linux-x64"],
    );
    assert!(
        marker.exists(),
        "the sidecar include did not run as a control"
    );
    std::fs::remove_file(&marker).unwrap();
    let baseline: BTreeMap<String, BaseFile> = files[..1]
        .iter()
        .map(|(path, text)| {
            (
                path.clone(),
                BaseFile {
                    sha: String::new(),
                    mode: "100644".into(),
                    content: text.clone().into(),
                },
            )
        })
        .collect();
    let tree = crate::lockfiles::mise::scratch::tree(
        &temp_path.join("no-checkout"),
        &baseline,
        &["http:own".to_owned()].into(),
        "",
        None,
        &[sidecar.to_owned()].into(),
    )
    .await
    .unwrap();
    let dir = temp_path.join("trusted/repo");
    let mut written: BTreeMap<String, String> = tree
        .files
        .iter()
        .map(|(path, (text, _))| (path.clone(), text.clone()))
        .collect();
    written.insert(sidecar.to_owned(), planted);
    write_tree(&dir, &written);
    lock_in(
        &dir,
        &temp_path.join("trusted/scratch"),
        &[("MISE_TRUSTED_CONFIG_PATHS", dir.to_str().unwrap())],
        &["--platform", "linux-x64", "http:own"],
    );
    assert!(!marker.exists(), "the sidecar include ran");
    assert!(
        std::fs::read_to_string(dir.join("mise.lock"))
            .unwrap_or_default()
            .contains("http:own")
    );
}

/// A template behind TOML escapes, which mise decodes and renders, reaches
/// no mise of the lock job: maintenance writes no declaration that holds
/// one, so the tool is not relocked, and nothing runs.
#[tokio::test]
async fn real_mise_layouts_render_no_escaped_template() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("ran");
    let manifest = format!(
        "[tools]\njq = \"\\u007b\\u007b exec(command='touch {}') \\u007d\\u007d\"\n",
        marker.display()
    );
    let lock = "[[tools.jq]]\nversion = \"1.7.1\"\nbackend = \"aqua:jqlang/jq\"\nspecifiers = [\"1.7.1\"]\n\n[tools.jq.\"platforms.linux-x64\"]\nchecksum = \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\nurl = \"https://example.invalid/jq\"\n".to_owned();
    let tree = BTreeMap::from([
        ("mise.toml".to_owned(), manifest),
        ("mise.lock".to_owned(), lock),
    ]);
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(tree.clone(), false, false)),
    }));
    let mut snapshot = snapshot(&tree);
    let config = config();
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert!(!marker.exists(), "the escaped template ran");
    assert_ne!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
}

/// A configuration in a subdirectory includes a task file above it with
/// `..`, which mise resolves from that configuration's own root, and the
/// lock job's tree keeps, since it stays inside the repository. Safe mode
/// bounds includes to the configuration's own root, though, so a safe run
/// ignores the task file and fails the update; a trusted one locks it.
#[tokio::test]
#[ignore = "safe mode ignores a task file outside its configuration's root, which mise reads otherwise"]
async fn real_mise_layouts_include_a_task_file_above_a_nested_configuration() {
    let configuration = format!(
        "{}\n[task_config]\nincludes = [\"../tasks.toml\"]\n",
        shared("1.0.0")
    );
    let header = "[tools.\"http:task\".\"platforms.linux-x64\"]";
    maintain_with(
        &[
            ("sub/mise.toml", configuration.as_str()),
            (
                "tasks.toml",
                "[build]\nrun = \"true\"\ntools = { \"http:task\" = { version = \"1.0.0\", url = \"{url}\" } }\n",
            ),
        ],
        None,
        "sub/mise.lock",
        config(),
        false,
        &["--platform", "linux-x64"],
        "sub",
        |expected| {
            let start = expected
                .find(header)
                .unwrap_or_else(|| panic!("no {header} in\n{expected}"));
            let end = expected[start + header.len()..]
                .find("\n[")
                .map_or(expected.len(), |at| start + header.len() + at + 1);
            format!("{}{}", &expected[..start], &expected[end..])
        },
    )
    .await;
}

/// A committed lock's `tool-stubs` never reach mise: maintenance relocks the
/// tools as `mise lock` writes them, and keeps the list as committed.
#[tokio::test]
async fn real_mise_layouts_hand_mise_no_tool_stubs() {
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let temp = tempfile::tempdir().unwrap();
    let manifest = format!(
        "[tools]\n\"http:own\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n\"http:other\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n"
    );
    let sandbox = temp.path().join("sandbox/repo");
    write_layout(&sandbox, &[("mise.toml".to_owned(), manifest.clone())]);
    let sandbox = sandbox.canonicalize().unwrap();
    real_mise(
        &sandbox,
        &temp.path().join("sandbox/scratch"),
        &[],
        true,
        &["lock", "--platform", "linux-x64"],
    );
    let fresh = std::fs::read_to_string(sandbox.join("mise.lock")).unwrap();
    let stubs = "tool-stubs = [\"bin/stub\"]\n";
    let expected = fresh.replacen("lockfile_version", &format!("{stubs}lockfile_version"), 1);
    assert_ne!(expected, fresh);
    let header = "[tools.\"http:own\".\"platforms.linux-x64\"]";
    let start = expected.find(header).unwrap();
    let end = expected[start + header.len()..]
        .find("\n[")
        .map_or(expected.len(), |at| start + header.len() + at + 1);
    let stale = format!("{}{}", &expected[..start], &expected[end..]);
    let stub = format!(
        "#!/usr/bin/env -S mise tool-stub\ntool = \"http:stub\"\nversion = \"1.0.0\"\nurl = \"{url}\"\n"
    );
    let tree = BTreeMap::from([
        ("mise.toml".to_owned(), manifest.clone()),
        ("mise.lock".to_owned(), stale),
        ("bin/stub".to_owned(), stub.clone()),
    ]);
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(tree.clone(), false, false)),
    }));
    let mut first = snapshot(&tree);
    let config = config();
    let mut plan = refresh(&config, &first).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut first, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(plan.contents().get("mise.lock"), Some(&expected));
}

/// Maintenance relocks the tools of a revision 7 lock as `mise lock` writes
/// them, and keeps its native package pins and its revision as committed.
#[tokio::test]
async fn real_mise_layouts_keep_native_packages_when_tools_are_relocked() {
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let temp = tempfile::tempdir().unwrap();
    let manifest = format!("[tools]\n\"http:own\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n");
    let sandbox = temp.path().join("sandbox/repo");
    write_layout(&sandbox, &[("mise.toml".to_owned(), manifest.clone())]);
    let sandbox = sandbox.canonicalize().unwrap();
    real_mise(
        &sandbox,
        &temp.path().join("sandbox/scratch"),
        &[],
        true,
        &["lock", "--platform", "linux-x64"],
    );
    let fresh = std::fs::read_to_string(sandbox.join("mise.lock")).unwrap();
    let expected = with_native_packages(&fresh);
    let platform = expected
        .find("[tools.\"http:own\".\"platforms.linux-x64\"]")
        .unwrap();
    let tree = BTreeMap::from([
        (
            "mise.toml".to_owned(),
            format!(
                "{manifest}\n[packages]\nzlib = \"*\"\n\n[tasks.test]\nrun = \"true\"\npackages = {{ zlib = \"*\" }}\n"
            ),
        ),
        (
            "mise.lock".to_owned(),
            format!("{}\n", expected[..platform].trim_end()),
        ),
    ]);
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(tree.clone(), false, false)),
    }));
    let mut first = snapshot(&tree);
    let config = config();
    let mut plan = refresh(&config, &first).unwrap().unwrap();
    prepare_one(&runner, &mut plan, &mut first, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    let lock = &plan.contents()["mise.lock"];
    assert!(lock.contains(NATIVE_PACKAGES), "{lock}");
    assert!(lock.contains("lockfile_version = 7"), "{lock}");
    assert!(lock.contains("platforms.linux-x64"), "{lock}");
}
