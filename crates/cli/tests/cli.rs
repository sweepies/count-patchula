#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Output};

/// A GitHub CLI config directory with no sign-in, so token resolution never
/// picks up the developer's own `gh` login.
const SIGNED_OUT_GH: &str = concat!(env!("CARGO_TARGET_TMPDIR"), "/gh-signed-out");

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_patchula"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn help_version_and_bundled_schema() {
    for args in [vec!["--help"], vec!["--version"], vec!["config", "--help"]] {
        let output = cli(&args);
        assert!(output.status.success(), "{output:?}");
        assert!(!output.stdout.is_empty());
    }
    // The commands print the bundled schemas whole.
    for (args, schema) in [
        (["config", "schema"], patchula_config::SCHEMA),
        (
            ["config", "settings-schema"],
            patchula_config::settings::SCHEMA,
        ),
    ] {
        let output = cli(&args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            schema,
            "{args:?}"
        );
    }
    let output = cli(&["cache", "schema"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}\n", patchula_cache::SCHEMA)
    );
}

/// Every command's plain `--help`, as a pipe at 80 columns gets it.
#[test]
fn help_pages_match_the_snapshot() {
    const SNAPSHOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/help.txt");
    let routes: [&[&str]; 23] = [
        &[],
        &["apply"],
        &["cache"],
        &["cache", "schema"],
        &["completion"],
        &["config"],
        &["config", "check"],
        &["config", "schema"],
        &["config", "settings-schema"],
        &["config", "check-settings"],
        &["lookup"],
        &["remote"],
        &["remote", "login"],
        &["remote", "logout"],
        &["remote", "lookup"],
        &["remote", "run"],
        &["remote", "tui"],
        &["run"],
        &["serve"],
        &["tools"],
        &["tools", "install"],
        &["tools", "prune"],
        &["tui"],
    ];
    let mut pages = String::new();
    for route in routes {
        let output = Command::new(env!("CARGO_BIN_EXE_patchula"))
            .args(route)
            .arg("--help")
            .env("COLUMNS", "80")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{route:?} {output:?}");
        pages.push_str(&format!("==> patchula {} --help\n", route.join(" ")));
        pages.push_str(&String::from_utf8(output.stdout).unwrap());
        pages.push('\n');
    }
    let pages = without_version(&pages);
    if std::env::var_os("PATCHULA_UPDATE_SNAPSHOT").is_some() {
        std::fs::write(SNAPSHOT, &pages).unwrap();
    }
    let expected = std::fs::read_to_string(SNAPSHOT).unwrap_or_default();
    assert!(
        expected == pages,
        "plain help changed; review it and run `mise run help:snapshot`"
    );
}

type Routes = BTreeMap<Vec<String>, BTreeSet<String>>;

/// The long flags of every visible command in the usage spec, by route.
fn spec_routes(spec: &str) -> Routes {
    #[derive(Default)]
    struct Owner {
        route: Option<Vec<String>>,
        flags: BTreeSet<String>,
        uses: Vec<String>,
    }
    enum Block {
        Owner(usize),
        Other,
    }
    fn longs(name: &str) -> impl Iterator<Item = String> + '_ {
        name.split_whitespace()
            .filter(|word| word.starts_with("--"))
            .map(str::to_owned)
    }
    // Owner 0 is the root command.
    let mut owners = vec![Owner {
        route: Some(Vec::new()),
        ..Owner::default()
    }];
    let mut sets = BTreeMap::new();
    let mut stack: Vec<Block> = Vec::new();
    let mut in_raw = false;
    for line in spec.lines() {
        if in_raw {
            in_raw = !line.contains("\"\"\"#");
            continue;
        }
        let line = line.trim();
        if line.contains("#\"\"\"") {
            in_raw = !line.contains("\"\"\"#");
            continue;
        }
        if line == "}" {
            stack.pop();
            continue;
        }
        let (keyword, rest) = line.split_once(' ').unwrap_or((line, ""));
        let name = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or_default(),
            None => rest.split_whitespace().next().unwrap_or_default(),
        };
        let hidden = rest.contains("hide=#true");
        let owner = stack
            .iter()
            .rev()
            .find_map(|block| match block {
                Block::Owner(index) => Some(*index),
                Block::Other => None,
            })
            .unwrap_or(0);
        let opened = match keyword {
            "cmd" => {
                let route = owners[owner]
                    .route
                    .as_ref()
                    .filter(|_| !hidden)
                    .map(|parent| [parent.as_slice(), &[name.to_owned()]].concat());
                owners.push(Owner {
                    route,
                    ..Owner::default()
                });
                Block::Owner(owners.len() - 1)
            }
            "flagset" => {
                owners.push(Owner::default());
                sets.insert(name.to_owned(), owners.len() - 1);
                Block::Owner(owners.len() - 1)
            }
            "flag" if !hidden => {
                owners[owner].flags.extend(longs(name));
                Block::Other
            }
            "use" => {
                owners[owner].uses.push(name.to_owned());
                Block::Other
            }
            _ => Block::Other,
        };
        if line.ends_with('{') {
            stack.push(opened);
        }
    }
    fn flags(owners: &[Owner], sets: &BTreeMap<String, usize>, index: usize) -> BTreeSet<String> {
        let mut all = owners[index].flags.clone();
        for set in &owners[index].uses {
            all.extend(flags(owners, sets, sets[set]));
        }
        all
    }
    owners
        .iter()
        .enumerate()
        .filter_map(|(index, owner)| Some((owner.route.clone()?, flags(&owners, &sets, index))))
        .collect()
}

/// The long flags listed under every command heading of the CLI reference,
/// by route; the root's are the flag tables above the first command.
fn reference_routes(page: &str) -> Routes {
    let mut routes = Routes::from([(Vec::new(), BTreeSet::new())]);
    let mut route = Vec::new();
    let mut in_flags = false;
    for line in page.lines() {
        if let Some(command) = line
            .strip_prefix("## `patchula ")
            .and_then(|rest| rest.strip_suffix('`'))
        {
            route = command.split(' ').map(str::to_owned).collect();
            routes.insert(route.clone(), BTreeSet::new());
            in_flags = false;
        } else if line.starts_with('#') {
            in_flags = line.ends_with(" Flags");
        } else if in_flags && let Some(cell) = line.strip_prefix("| `") {
            let cell = cell.split('`').next().unwrap_or_default();
            routes.get_mut(&route).unwrap().extend(
                cell.split_whitespace()
                    .filter(|word| word.starts_with("--"))
                    .map(str::to_owned),
            );
        }
    }
    routes
}

/// The CLI reference page lists exactly the binary's visible commands, each
/// with exactly its visible long flags.
#[test]
fn cli_reference_doc_matches_usage_spec() {
    let output = cli(&["__usage_spec__"]);
    assert!(output.status.success(), "{output:?}");
    let spec = spec_routes(&String::from_utf8(output.stdout).unwrap());
    let page = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/src/content/docs/reference/cli.md"
    ))
    .unwrap();
    assert!(spec.len() > 10, "the usage spec parsed to {spec:?}");
    let page = reference_routes(&page);
    let mut drift = Vec::new();
    for route in spec.keys().chain(page.keys()).collect::<BTreeSet<_>>() {
        let command = std::iter::once("patchula")
            .chain(route.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        match (spec.get(route), page.get(route)) {
            (Some(_), None) => drift.push(format!("`{command}` is not on the page")),
            (None, Some(_)) => {
                drift.push(format!("`{command}` is on the page but not in the binary"))
            }
            (Some(binary), Some(listed)) => {
                for flag in binary.difference(listed) {
                    drift.push(format!("`{command}` does not list {flag}"));
                }
                for flag in listed.difference(binary) {
                    drift.push(format!("`{command}` lists {flag}, which the binary lacks"));
                }
            }
            (None, None) => unreachable!(),
        }
    }
    assert!(
        drift.is_empty(),
        "docs/src/content/docs/reference/cli.md is out of date; run `mise run docs:cli`:\n{}",
        drift.join("\n")
    );
}

/// The root page opens with "patchula <version>" and the bat in a fixed column.
/// The snapshot holds `{version}` there instead, padded to the same column, so
/// a release does not change it.
fn without_version(pages: &str) -> String {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    const PLACEHOLDER: &str = "{version}";
    let prefix = format!("patchula {VERSION}");
    pages
        .split_inclusive('\n')
        .map(|line| {
            let Some(rest) = line.strip_prefix(&prefix) else {
                return line.to_owned();
            };
            let logo = rest.trim_start_matches(' ');
            let width = VERSION.len() + rest.len() - logo.len();
            let pad = width.saturating_sub(PLACEHOLDER.len()).max(1);
            format!("patchula {PLACEHOLDER}{}{logo}", " ".repeat(pad))
        })
        .collect()
}

#[test]
fn help_is_plain_when_piped_or_refused_colour_and_styled_when_forced() {
    let help = |args: &[&str], env: &[(&str, &str)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_patchula"));
        command
            .args(args)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .env("COLUMNS", "80");
        command.envs(env.iter().copied());
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let plain = help(&["lookup", "--help"], &[]);
    assert!(!plain.contains('\x1b'), "{plain}");
    assert!(plain.contains("\nExamples:\n"), "{plain}");
    assert!(
        !plain.contains("Run 'patchula <command> --help'"),
        "subcommand help should not print the root subcommand hint: {plain}"
    );
    let root = help(&["--help"], &[]);
    assert!(
        root.ends_with("Run 'patchula <command> --help' for details on a command.\n"),
        "{root}"
    );
    let refused = [("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")];
    assert_eq!(help(&["lookup", "--help"], &refused), plain);
    let styled = help(
        &["lookup", "--help"],
        &[("CLICOLOR_FORCE", "1"), ("COLORTERM", "truecolor")],
    );
    assert!(
        styled.contains("\x1b[1;38;2;232;90;79mUsage:\x1b[0m"),
        "{styled}"
    );
    let indexed = help(
        &["lookup", "--help"],
        &[
            ("CLICOLOR_FORCE", "1"),
            ("COLORTERM", ""),
            ("TERM", "xterm-256color"),
        ],
    );
    assert!(
        indexed.contains("\x1b[1;38;5;203mUsage:\x1b[0m"),
        "{indexed}"
    );
}

#[test]
fn operator_settings_are_checked_offline_and_secret_diagnostics_are_sanitized() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.pkl");
    std::fs::write(&path, "amends \"PatchulaSettings.pkl\"\nconcurrency = 2\n").unwrap();
    let output = cli(&["config", "check-settings", path.to_str().unwrap(), "--json"]);
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["valid"],
        true
    );
    std::fs::write(
        &path,
        "amends \"PatchulaSettings.pkl\"\nprivateKey = \"do-not-echo-test-secret\"\n",
    )
    .unwrap();
    let output = cli(&["config", "check-settings", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("do-not-echo-test-secret"));
}

#[test]
fn local_commands_read_settings_from_the_flag_the_environment_and_the_config_directory() {
    let dir = tempfile::tempdir().unwrap();
    let invalid = "amends \"PatchulaSettings.pkl\"\nhttp { defaultHostConcurrency = 0 }\n";
    let flagged = dir.path().join("flagged.pkl");
    std::fs::write(&flagged, invalid).unwrap();
    let user = dir.path().join("config/patchula/settings.pkl");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, invalid).unwrap();
    // Each source is read before a token is needed, so an invalid file stops
    // the lookup offline with its own diagnostic.
    let lookup = |args: &[&str], env: Option<(&str, &std::path::Path)>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_patchula"));
        command
            .arg("lookup")
            .args(args)
            .arg("acme/app")
            .env("XDG_CONFIG_HOME", dir.path().join("empty"))
            .env("GH_CONFIG_DIR", SIGNED_OUT_GH)
            .env_remove("PATCHULA_SETTINGS")
            .env_remove("PATCHULA_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN");
        if let Some((name, value)) = env {
            command.env(name, value);
        }
        command.output().unwrap()
    };
    for output in [
        lookup(&["--settings", flagged.to_str().unwrap()], None),
        lookup(&[], Some(("PATCHULA_SETTINGS", &flagged))),
        lookup(&[], Some(("XDG_CONFIG_HOME", &dir.path().join("config")))),
    ] {
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("defaultHostConcurrency"),
            "{output:?}"
        );
    }
    // Without any settings file the defaults apply and the lookup goes on to
    // need a token.
    let output = lookup(&[], None);
    assert_ne!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn settings_diagnostics_reach_check_and_server_startup() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("server.pkl");
    std::fs::write(
        &settings,
        "amends \"PatchulaSettings.pkl\"\nconcurrency = 0\n",
    )
    .unwrap();
    let checked = cli(&["config", "check-settings", settings.to_str().unwrap()]);
    assert_eq!(checked.status.code(), Some(2));
    let diagnostic = String::from_utf8(checked.stderr).unwrap();
    assert!(diagnostic.contains("server.pkl") && diagnostic.contains("concurrency"));
    assert!(diagnostic.contains('│'), "{diagnostic}");
    let output = Command::new(env!("CARGO_BIN_EXE_patchula"))
        .args(["serve", "--app-id", "1", "--settings"])
        .arg(&settings)
        .env(
            "PATCHULA_APP_PRIVATE_KEY",
            "test-private-key-must-not-appear",
        )
        .env(
            "PATCHULA_WEBHOOK_SECRET",
            "test-webhook-secret-must-not-appear",
        )
        .env_remove("PATCHULA_APP_PRIVATE_KEY_FILE")
        .env_remove("PATCHULA_WEBHOOK_SECRET_FILE")
        .env_remove("PATCHULA_RECHECK")
        .env_remove("PATCHULA_LOG")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("must-not-appear"));
    let log: serde_json::Value = serde_json::from_str(stderr.trim()).unwrap();
    let diagnostic = log["fields"]["error"].as_str().unwrap();
    assert!(diagnostic.contains("server.pkl") && diagnostic.contains("concurrency"));
    assert!(diagnostic.contains('│'), "{diagnostic}");
}

#[test]
fn server_startup_errors_are_json_and_never_echo_secret_values() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("server.pkl");
    std::fs::write(&settings, "amends \"PatchulaSettings.pkl\"\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_patchula"))
        .args([
            "serve",
            "--app-id",
            "1",
            "--listen",
            "127.0.0.1:0",
            "--shutdown-timeout-secs",
            "1",
            "--settings",
        ])
        .arg(settings)
        .arg("--cache")
        .arg(dir.path().join("cache"))
        .env(
            "PATCHULA_APP_PRIVATE_KEY",
            "test-private-key-must-not-appear",
        )
        .env(
            "PATCHULA_WEBHOOK_SECRET",
            "test-webhook-secret-must-not-appear",
        )
        .env_remove("PATCHULA_APP_PRIVATE_KEY_FILE")
        .env_remove("PATCHULA_WEBHOOK_SECRET_FILE")
        .env_remove("PATCHULA_RECHECK")
        .env_remove("PATCHULA_LOG")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("must-not-appear"));
    let logs: Vec<serde_json::Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [opened, log] = logs.as_slice() else {
        panic!("expected the cache summary and the error: {stderr}");
    };
    assert_eq!(opened["level"], "INFO");
    assert_eq!(
        opened["fields"]["message"],
        "cache cold: there is no cache yet"
    );
    assert_eq!(log["level"], "ERROR");
    assert_eq!(
        log["fields"]["error"],
        "invalid GitHub App credentials: invalid GitHub client options or token"
    );
}

#[test]
fn run_requires_only_the_standard_token_and_accepts_write_options() {
    for dry_run in [false, true] {
        let mut args = vec!["run", "--json", "--allow-lockfile-pending", "owner/repo"];
        if dry_run {
            args.push("--dry-run");
        }
        let output = Command::new(env!("CARGO_BIN_EXE_patchula"))
            .args(args)
            .env_remove("PATCHULA_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("GH_CONFIG_DIR", SIGNED_OUT_GH)
            .output()
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(json["exitCode"], 1);
        assert_eq!(json["schemaVersion"], 1);
        let error = json["error"].as_str().unwrap();
        assert!(
            error.contains("PATCHULA_TOKEN") && error.contains("gh auth login"),
            "{error}"
        );
    }
}

#[test]
fn lookup_requires_token_without_network_and_validates_concurrency() {
    let output = Command::new(env!("CARGO_BIN_EXE_patchula"))
        .args([
            "lookup",
            "--config",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../examples/renovate-migration.pkl"
            ),
            "--json",
            "acme/runner",
        ])
        .env_remove("GITHUB_TOKEN")
        .env_remove("PATCHULA_TOKEN")
        .env_remove("GH_TOKEN")
        .env("GH_CONFIG_DIR", SIGNED_OUT_GH)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value["error"].as_str().unwrap().contains("PATCHULA_TOKEN"));
    let output = cli(&["lookup", "--concurrency", "0", "--json", "owner/repo"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn invalid_arguments_exit_two_with_inline_help_and_no_extra_help_step() {
    let bare = cli(&[]);
    assert_eq!(bare.status.code(), Some(2), "{bare:?}");
    let stderr = String::from_utf8(bare.stderr).unwrap();
    assert!(
        stderr.contains("Usage: patchula") && stderr.contains("Commands:"),
        "{stderr}"
    );
    assert!(!stderr.contains("choose a subcommand"), "{stderr}");

    for (args, expected_help) in [
        (
            vec!["config", "check"],
            "Usage: patchula config check <PATH>",
        ),
        (
            vec!["--color", "purple", "lookup"],
            "Usage: patchula lookup",
        ),
        (vec!["--unknown"], "Commands:"),
    ] {
        let output = cli(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?} {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("error:"), "{args:?}: {stderr}");
        assert!(stderr.contains(expected_help), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("For more information, try"),
            "{args:?}: {stderr}"
        );
    }

    // Parse errors with --json emit JSON on stdout instead of human help on stderr.
    for (args, expected) in [
        (vec!["--json", "--unknown"], "--unknown"),
        (vec!["apply", "--json", "--manager", "npn"], "npn"),
        (vec!["--json"], "subcommand"),
    ] {
        let json_err = cli(&args);
        assert_eq!(json_err.status.code(), Some(2), "{args:?} {json_err:?}");
        assert!(json_err.stderr.is_empty(), "{args:?} {json_err:?}");
        let value: serde_json::Value = serde_json::from_slice(&json_err.stdout).unwrap();
        assert_eq!(value["exitCode"], 2, "{args:?} {value}");
        assert!(
            value["error"].as_str().unwrap().contains(expected),
            "{args:?} {value}"
        );
    }

    // --color=always forces ANSI styling on parse errors even when piped.
    let coloured = Command::new(env!("CARGO_BIN_EXE_patchula"))
        .args(["--color=always", "apply", "--manager", "npn"])
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    assert_eq!(coloured.status.code(), Some(2), "{coloured:?}");
    let coloured_err = String::from_utf8(coloured.stderr).unwrap();
    assert!(coloured_err.contains("\x1b["), "{coloured_err}");

    // Plain post-parse errors use `error:` / `hint:` matching flag errors, not miette's `×`.
    let plain_err = cli(&["tools", "prune", "--days", "0"]);
    assert_eq!(plain_err.status.code(), Some(2), "{plain_err:?}");
    let stderr = String::from_utf8(plain_err.stderr).unwrap();
    assert_eq!(stderr.trim(), "error: --days must be at least 1");

    // Plain errors with a help line render `error:` and `hint:`, and wrapped errors join causes with `: `.
    let empty = tempfile::tempdir().unwrap();
    let missing = Command::new(env!("CARGO_BIN_EXE_patchula"))
        .arg("lookup")
        .current_dir(empty.path())
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    let stderr = String::from_utf8(missing.stderr).unwrap();
    assert!(
        stderr.starts_with("error: ")
            && stderr.contains("has no patchula.pkl\nhint: pass --default-config"),
        "{stderr}"
    );
    assert!(!stderr.contains("×"), "{stderr}");

    let missing_file = cli(&["lookup", "--config", "does-not-exist.pkl", "owner/repo"]);
    assert_eq!(missing_file.status.code(), Some(2), "{missing_file:?}");
    let stderr = String::from_utf8(missing_file.stderr).unwrap();
    assert!(
        stderr.starts_with("error: ") && stderr.contains("does-not-exist.pkl"),
        "{stderr}"
    );
    assert!(!stderr.contains("×"), "{stderr}");
}

#[test]
fn config_validation_and_json_results_use_documented_exit_codes() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/renovate-migration.pkl"
    );
    let output = cli(&["config", "check", path, "--json"]);
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schemaVersion"], 1);
    assert_eq!(json["valid"].as_bool(), Some(true));
    assert!(output.stderr.is_empty());

    let directory = tempfile::tempdir().unwrap();
    let invalid = directory.path().join("patchula.pkl");
    std::fs::write(
        &invalid,
        "amends \"PatchulaConfig.pkl\"\nunknownPolicy = true\n",
    )
    .unwrap();
    let invalid = invalid.to_str().unwrap();
    let output = cli(&["config", "check", invalid, "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["exitCode"], 2);
    assert!(json["error"].as_str().unwrap().contains("unknownPolicy"));
    assert!(output.stderr.is_empty());

    let output = cli(&["config", "check", invalid, "--color", "never"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("unknownPolicy")
            && stderr.contains("patchula.pkl")
            && stderr.contains("╭─["),
        "{stderr}"
    );
    assert!(!stderr.contains("\x1b["));

    let output = cli(&["config", "schema", "--json"]);
    assert!(output.status.success());
    assert_eq!(output.stdout, patchula_config::SCHEMA.as_bytes());
}

#[test]
fn lookup_config_and_config_dir_are_mutually_exclusive() {
    let output = cli(&[
        "lookup",
        "--config",
        "missing.pkl",
        "--config-dir",
        "missing",
        "owner/repo",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("--config") && diagnostic.contains("--config-dir"),
        "{diagnostic}"
    );
}

#[test]
fn config_check_directory_uses_bundled_nested_defaults() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("patchula.pkl"),
        "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\ndefaults { waitHours = 0 }\n",
    )
    .unwrap();
    let output = cli(&["config", "check", dir.path().to_str().unwrap(), "--json"]);
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["valid"].as_bool(), Some(true));
}

#[test]
fn lookup_config_dir_validates_all_matches_before_repository_reads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("first.pkl"),
        "amends \"PatchulaConfig.pkl\"\n",
    )
    .unwrap();
    let bad = dir.path().join("second.pkl");
    std::fs::write(
        &bad,
        "amends \"PatchulaConfig.pkl\"\nunknownPolicy = true\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_patchula"))
        .args([
            "lookup",
            "--config-dir",
            dir.path().to_str().unwrap(),
            "--cache",
            dir.path().join("cache").to_str().unwrap(),
            "--json",
            "demo/first",
            "demo/second",
        ])
        .env("PATCHULA_TOKEN", "offline")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = json["error"].as_str().unwrap();
    assert!(
        error.contains("demo/second")
            && error.contains(bad.to_str().unwrap())
            && error.contains("unknownPolicy"),
        "{error}"
    );
}

#[test]
fn recheck_flag_overrides_environment_and_invalid_environment_is_a_usage_error() {
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_patchula"));
        command
            .args(["run", "--json", "--dry-run", "owner/repo"])
            .env_remove("PATCHULA_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("GH_CONFIG_DIR", SIGNED_OUT_GH)
            .env("PATCHULA_RECHECK", "invalid");
        command
    };
    let output = command().output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("PATCHULA_RECHECK")
    );
    for mode in ["now", "next-run"] {
        let output = command().args(["--recheck", mode]).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("PATCHULA_TOKEN")
        );
    }
}

#[test]
fn lookup_reads_the_working_tree_and_run_targets_github_unless_given_dir() {
    let git = |dir: &std::path::Path, args: &[&str]| {
        let status = Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    let patchula = |dir: &std::path::Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_patchula"))
            .args(args)
            .arg("--json")
            .current_dir(dir)
            .env_remove("GITHUB_TOKEN")
            .env_remove("PATCHULA_TOKEN")
            .env_remove("GH_TOKEN")
            .env("GH_CONFIG_DIR", SIGNED_OUT_GH)
            .env_remove("PATCHULA_SERVER")
            .env("XDG_CONFIG_HOME", dir.join(".config"))
            .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
            .output()
            .unwrap()
    };
    let error = |output: &std::process::Output| {
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["error"].as_str().unwrap().to_owned()
    };
    let refused = |dir: &std::path::Path, args: &[&str], message: &str| {
        let output = patchula(dir, args);
        assert_eq!(output.status.code(), Some(2), "{args:?} {output:?}");
        assert!(error(&output).contains(message), "{args:?} {output:?}");
    };
    let needs_token = |dir: &std::path::Path, args: &[&str]| {
        let output = patchula(dir, args);
        assert_eq!(output.status.code(), Some(1), "{args:?} {output:?}");
        assert!(
            error(&output).contains("PATCHULA_TOKEN"),
            "{args:?} {output:?}"
        );
    };

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    // Without a terminal, a working tree with no config is refused, not asked
    // about, and --default-config reads it with the Count's defaults.
    refused(dir, &["lookup"], "has no patchula.pkl");
    refused(dir, &["tui", "--once"], "has no patchula.pkl");
    needs_token(dir, &["lookup", "--default-config"]);
    assert!(!dir.join("patchula.pkl").exists());
    refused(
        dir,
        &["lookup", "--default-config", "demo/app"],
        "--default-config only applies to the local working tree",
    );
    refused(
        dir,
        &["lookup", "--default-config", "--config", "policy.pkl"],
        "cannot be combined with --config",
    );
    refused(
        dir,
        &["lookup", "--config-dir", "policy"],
        "--config-dir picks config",
    );

    // `run --dir` requires `--dry-run`, rejects named repos/--config-dir, and reads the directory.
    refused(dir, &["run", "--dir", "."], "--dir requires --dry-run");
    refused(
        dir,
        &["run", "--dry-run", "--dir", ".", "demo/app"],
        "--dir cannot be combined",
    );
    refused(
        dir,
        &["run", "--dry-run", "--dir", ".", "--config-dir", "policy"],
        "--config-dir picks config",
    );
    refused(
        dir,
        &["run", "--dry-run", "--dir", "missing"],
        "is not a directory",
    );
    refused(
        dir,
        &["run", "--dry-run", "--dir", "."],
        "has no patchula.pkl",
    );

    // `run` (with or without `--dry-run`) and `remote` infer this checkout's GitHub repository.
    refused(dir, &["run"], "not a Git checkout");
    refused(dir, &["run", "--dry-run"], "not a Git checkout");
    refused(dir, &["remote", "run"], "not a Git checkout");
    git(dir, &["init", "--quiet", "--initial-branch=main"]);
    refused(dir, &["run"], "no Git remote");
    git(
        dir,
        &["remote", "add", "origin", "https://gitlab.com/demo/app.git"],
    );
    refused(
        dir,
        &["run"],
        "origin remote is not a github.com repository",
    );
    git(
        dir,
        &["remote", "set-url", "origin", "git@github.com:demo/app.git"],
    );

    // Uncommitted changes do not block `run` or `run --dry-run`, because `run` reads GitHub.
    std::fs::write(dir.join("patchula.pkl"), "amends \"patchula:Config\"\n").unwrap();
    needs_token(dir, &["lookup"]);
    needs_token(dir, &["run"]);
    needs_token(dir, &["run", "--dry-run"]);
    needs_token(dir, &["run", "--dry-run", "--dir", "."]);

    refused(
        dir,
        &["lookup", "--all-repos", "demo/app"],
        "--all-repos cannot be combined",
    );
    let elsewhere = tempfile::tempdir().unwrap();
    needs_token(elsewhere.path(), &["lookup", "--all-repos"]);
    needs_token(elsewhere.path(), &["run", "demo/app"]);
}

#[test]
fn completion_prints_installs_and_answers_dynamic_callbacks() {
    let printed = cli(&["completion", "fish"]);
    assert!(printed.status.success(), "{printed:?}");
    let script = String::from_utf8(printed.stdout).unwrap();
    assert!(script.contains("__complete_word__"), "{script}");
    assert!(printed.stderr.is_empty());

    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("config");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_patchula"))
            .args(args)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", &xdg)
            .output()
            .unwrap()
    };

    let installed = run(&["completion", "fish", "--install"]);
    assert!(installed.status.success(), "{installed:?}");
    assert!(installed.stdout.is_empty());
    assert!(!installed.stderr.is_empty());
    let target = xdg.join("fish/completions/patchula.fish");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), script);

    std::fs::write(&target, "# written by hand\n").unwrap();
    let refused = run(&["completion", "fish", "--install"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(refused.stdout.is_empty());
    assert!(!refused.stderr.is_empty());
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "# written by hand\n"
    );

    let replaced = run(&["completion", "fish", "--install", "--force"]);
    assert!(replaced.status.success(), "{replaced:?}");
    assert!(replaced.stdout.is_empty());
    assert!(!replaced.stderr.is_empty());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), script);

    for bad in [
        vec!["completion", "fish", "--force"],
        vec!["completion", "tcsh"],
    ] {
        let output = cli(&bad);
        assert_eq!(output.status.code(), Some(2), "{bad:?} {output:?}");
    }

    let candidates = cli(&[
        "__complete_word__",
        "--shell",
        "fish",
        "--line",
        "patchula ",
    ]);
    assert!(candidates.status.success(), "{candidates:?}");
    let words = String::from_utf8(candidates.stdout).unwrap();
    assert!(words.contains("completion"), "{words}");

    let flags = cli(&[
        "__complete_word__",
        "--shell",
        "fish",
        "--line",
        "patchula -",
    ]);
    assert!(flags.status.success(), "{flags:?}");
    let flag_words = String::from_utf8(flags.stdout).unwrap();
    assert!(flag_words.contains("--help"), "{flag_words}");
    assert!(flag_words.contains("--version"), "{flag_words}");
}
