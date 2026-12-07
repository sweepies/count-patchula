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
use super::real_mise_download_store::{Artifact, ensure_mise};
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
    format!("github:acme/{}", slug(path))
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
    out
}

/// The pinned mise's executable, from the developer's store.
fn pinned_mise() -> PathBuf {
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let spec = ensure_mise();
        let output = Command::new("mise")
            .args([
                "--no-config",
                "exec",
                &spec,
                "--",
                "sh",
                "-c",
                "command -v mise",
            ])
            .env("MISE_DATA_DIR", mise_store())
            .env("MISE_EXEC_AUTO_INSTALL", "false")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
    })
    .clone()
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
    std::fs::create_dir_all(scratch).unwrap();
    let mut command = Command::new(pinned_mise());
    command
        .arg("--cd")
        .arg(dir)
        .args(args)
        .current_dir(dir)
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
        dir.display(),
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

/// `path` relative to `dir`, which mise reports absolute.
fn relative(dir: &Path, path: &str) -> String {
    Path::new(path)
        .strip_prefix(dir)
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
#[ignore = "the Count does not lock a node mise reads from .node-version when idiomatic_version_file_enable_tools names it"]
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
        patchula_manager::mise_local_config(file.rsplit('/').next().unwrap_or(file))
    });
}

/// mise 2026.12.0 ignores a file task's tool given as a list of versions,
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
/// in mise 2026.12.0): aliases normalized, and `unix` for every system but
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
}

/// An `http:` tool named after `path`, with its URL.
fn http_tool(path: &str) -> String {
    format!(
        "\"http:{}\" = {{ version = \"1.0.0\", url = \"{{url}}\" }}",
        slug(path)
    )
}

fn placements() -> Vec<Placement> {
    let config = |path: &str| (path.to_owned(), format!("[tools]\n{}\n", http_tool(path)));
    let mut out: Vec<Placement> = CONFIG_LOCATIONS
        .iter()
        .map(|path| Placement {
            name: path,
            files: vec![config(path)],
            env: None,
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
    });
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
    ensure_mise();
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
    real_mise(
        &dir,
        &temp.path().join("scratch"),
        &env,
        true,
        &["lock", "--platform", "linux-x64"],
    );
    // Each declaring file, by its slug, with the lockfile that records
    // its tool.
    let real: BTreeSet<(String, String)> = locks_below(&dir)
        .into_iter()
        .flat_map(|(lock, tools)| {
            tools
                .into_iter()
                .map(move |tool| (tool.trim_start_matches("http:").to_owned(), lock.clone()))
        })
        .collect();
    // The Count skips an `http:` tool it cannot list versions of, so it
    // reads the same files with a tool it looks up in its place.
    let tree: BTreeMap<String, String> = layout
        .files
        .iter()
        .map(|(path, text)| {
            let mut text = text.clone();
            for (other, _) in &layout.files {
                text = text.replace(
                    &http_tool(other),
                    &format!("\"{}\" = \"1.0.0\"", tool_for(other)),
                );
            }
            (path.clone(), text)
        })
        .collect();
    let count: BTreeSet<(String, String)> = count_dependencies(&tree, &config())
        .iter()
        .map(|dep| {
            (
                dep.name.trim_start_matches("github:acme/").to_owned(),
                patchula_lockfiles::mise_lock(dep).unwrap(),
            )
        })
        .collect();
    assert_eq!(count, real, "{name}");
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
    ensure_mise();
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
    let mut plan = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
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
    ensure_mise();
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
    let mut plan = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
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
    ensure_mise();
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
        &sandbox,
        &temp.path().join("sandbox/scratch"),
        &vars,
        true,
        &["lock", "--platform", "linux-x64"],
    );
    let expected = std::fs::read_to_string(sandbox.join(lock))
        .unwrap_or_else(|_| panic!("mise wrote no {lock}: {:?}", locks_below(&sandbox)));
    let header = format!("[tools.\"{tool}\".\"platforms.linux-x64\"]");
    let start = expected
        .find(&header)
        .unwrap_or_else(|| panic!("no {header} in\n{expected}"));
    let end = expected[start + header.len()..]
        .find("\n[")
        .map_or(expected.len(), |at| start + header.len() + at + 1);
    let stale = format!("{}{}", &expected[..start], &expected[end..]);
    let mut tree: BTreeMap<String, String> = files.into_iter().collect();
    tree.insert(lock.to_owned(), stale);
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(tree.clone(), false, false)),
    }));
    let mut snapshot = snapshot(&tree);
    let mut plan = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents().get(lock),
        Some(&expected),
        "{:?}",
        plan.action()
    );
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

/// A tool version written as a template behind TOML escapes, which mise
/// would decode and render, is refused before mise runs: maintenance leaves
/// the committed lock as it is.
#[tokio::test]
async fn real_mise_layouts_refuse_an_escaped_template() {
    ensure_mise();
    let server = Artifact::start();
    let url = format!("http://{}/demo.tar.gz", server.addr);
    let temp = tempfile::tempdir().unwrap();
    let files = vec![(
        "mise.toml".to_owned(),
        format!(
            "[tools]\n\"http:own\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n\"http:other\" = {{ version = \"1.0.0\", url = \"{url}\" }}\n"
        ),
    )];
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
    let committed = std::fs::read_to_string(sandbox.join("mise.lock")).unwrap();
    // The same declaration, its version now spelled as a template.
    let manifest = files[0].1.replacen(
        "version = \"1.0.0\"",
        "version = \"\\u007b\\u007b \\\"1.0.0\\\" \\u007d\\u007d\"",
        1,
    );
    let tree = BTreeMap::from([
        ("mise.toml".to_owned(), manifest),
        ("mise.lock".to_owned(), committed),
    ]);
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Pinned {
        git: Some(fixture(tree.clone(), false, false)),
    }));
    let mut snapshot = snapshot(&tree);
    let config = config();
    let mut plan = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Error,
        "{:?}",
        plan.action()
    );
    assert!(
        plan.action()
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("templated declaration")),
        "{:?}",
        plan.action()
    );
}

/// A committed lock's `tool-stubs` never reach mise: maintenance relocks the
/// tools as `mise lock` writes them, and keeps the list as committed.
#[tokio::test]
async fn real_mise_layouts_hand_mise_no_tool_stubs() {
    ensure_mise();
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
    let mut plan = maintenance(&repo(), &config, &first, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut plan, &mut first, &config).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(plan.contents().get("mise.lock"), Some(&expected));
}
