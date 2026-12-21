#![forbid(unsafe_code)]

use patchula_config::{SCHEMA, discover, load};
use patchula_words::{DependencyKind, Manager, Update, VersionPolicy};
use std::path::Path;

fn workspace() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

#[test]
fn versions_host_is_enabled_by_default_and_can_be_disabled() {
    for (body, expected) in [("", true), ("useVersionsHost = false", false)] {
        let (_directory, path) = fixture(body);
        assert_eq!(load(&path).unwrap().use_versions_host, expected);
    }
}

fn fixture(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("patchula.pkl");
    std::fs::write(&path, format!("amends \"PatchulaConfig.pkl\"\n{body}\n")).unwrap();
    (directory, path)
}

#[test]
fn every_repository_example_validates() {
    let mut examples: Vec<_> = std::fs::read_dir(workspace().join("examples"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "pkl"))
        .collect();
    examples.sort();
    assert_eq!(examples.len(), 14);
    for example in examples {
        load(&example).unwrap_or_else(|error| panic!("{}: {error:?}", example.display()));
    }
}

#[test]
fn the_npm_lockfile_engine_is_aube_by_default_and_can_stay_native() {
    use patchula_config::NpmEngine;
    let (_directory, path) = fixture("");
    assert_eq!(load(&path).unwrap().lockfiles.npm_engine, NpmEngine::Aube);
    let (_directory, path) = fixture("lockfiles { npmEngine = \"npm\" }");
    assert_eq!(load(&path).unwrap().lockfiles.npm_engine, NpmEngine::Npm);
    let (_directory, path) = fixture("lockfiles { npmEngine = \"pnpm\" }");
    let error = load(&path).unwrap_err().to_string();
    assert!(error.contains("npmEngine"), "{error}");
}

#[test]
fn the_starter_config_is_the_schema_defaults_on_disk_or_off() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("patchula.pkl");
    std::fs::write(&path, patchula_config::STARTER).unwrap();
    let on_disk = serde_json::to_value(load(&path).unwrap()).unwrap();
    let (_directory, path) = fixture("");
    let schema = serde_json::to_value(load(&path).unwrap()).unwrap();
    let built_in = serde_json::to_value(patchula_config::defaults().unwrap()).unwrap();
    assert_eq!(on_disk, schema);
    assert_eq!(built_in, schema);
}

#[test]
fn defaults_are_explicit_and_safe() {
    let (_directory, path) = fixture("");
    let config = load(&path).unwrap();
    assert!(config.defaults.action_digests && config.defaults.image_digests);
    assert!(!config.defaults.merge);
    assert_eq!(config.defaults.versions, VersionPolicy::Exact);
    assert_eq!(
        config.defaults.channel,
        patchula_words::ReleaseChannel::Stable
    );
    assert_eq!(config.defaults.wait_hours, 24);
    // Ten open PRs at once keeps a first run from opening everything; no hourly
    // cap. `null` lifts a limit.
    assert_eq!(config.prs.concurrent, Some(10));
    assert_eq!(config.prs.per_hour, None);
    assert!(config.prs.dashboard);
    assert!(config.managers.contains(&Manager::GithubActions));
}

#[test]
fn nested_amendments_keep_class_defaults_locally_and_through_the_api() {
    use std::collections::BTreeMap;
    let dir = tempfile::tempdir().unwrap();
    let source =
        "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\ndefaults { waitHours = 0 }\n";
    std::fs::write(dir.path().join("patchula.pkl"), source).unwrap();
    let files = BTreeMap::from([("/repo/patchula.pkl".into(), source.into())]);
    let local = load(dir.path()).unwrap();
    let api = patchula_config::load_files("/repo/patchula.pkl", files).unwrap();
    assert_eq!(
        serde_json::to_value(&local).unwrap(),
        serde_json::to_value(api).unwrap()
    );
    assert_eq!(local.prs.branch, "patchula/");
    assert!(local.defaults.active);
    assert!(local.prs.dashboard);
    assert_eq!(local.defaults.wait_hours, 0);
}

#[test]
fn a_vendored_schema_overrides_the_built_in_one() {
    let (dir, path) = fixture("prs { dashboard = true }");
    std::fs::write(
        dir.path().join("PatchulaConfig.pkl"),
        SCHEMA.replace("patchula/", "custom/"),
    )
    .unwrap();
    assert_eq!(load(&path).unwrap().prs.branch, "custom/");
}

#[test]
fn a_branch_prefix_longer_than_the_cap_is_refused_at_load() {
    let longest = format!(
        "{}/",
        "a".repeat(patchula_config::MAX_BRANCH_PREFIX_LEN - 1)
    );
    let (_dir, path) = fixture(&format!("prs {{ branch = \"{longest}\" }}"));
    assert_eq!(load(&path).unwrap().prs.branch, longest);
    let (_dir, path) = fixture(&format!("prs {{ branch = \"a{longest}\" }}"));
    let error = format!("{:?}", load(&path).unwrap_err());
    assert!(
        error.contains("prs.branch") && error.contains("at most"),
        "{error}"
    );
}

#[test]
fn node_lts_channel_is_typed_and_rule_selectable() {
    let (_dir, path) = fixture(
        "rules = new Listing { new Rule { select { packages = new Listing { \"node\"; \"actions/node-versions\" } } apply { channel = \"lts\" } } }",
    );
    assert_eq!(
        load(&path).unwrap().rules[0].apply.channel,
        Some(patchula_words::ReleaseChannel::Lts)
    );
    let (_dir, path) = fixture("defaults { channel = \"guess\" }");
    assert!(load(&path).is_err());
}

#[test]
fn unknown_field_path_contains_leaf_once() {
    for (body, field) in [
        ("surprise = true", "surprise"),
        ("prs { dashbord = true }", "prs.dashbord"),
        (
            "rules = new Listing { new Rule { apply { typo = true } } }",
            "rules[0].apply.typo",
        ),
    ] {
        let (_directory, path) = fixture(body);
        let message = load(&path).unwrap_err().to_string();
        assert!(
            message.contains(&format!("{field}: unknown field")),
            "{message}"
        );
        let leaf = field.rsplit('.').next().unwrap();
        assert!(!message.contains(&format!("{field}.{leaf}")), "{message}");
    }
}

#[test]
fn dependency_kinds_are_closed_and_typed() {
    let (_directory, path) = fixture(
        "rules = new Listing { new Rule { select { kinds = new Listing { \"development\"; \"reusable-workflow\"; \"go-directive\" } } } }",
    );
    assert_eq!(
        load(&path).unwrap().rules[0].select.kinds,
        [
            DependencyKind::Development,
            DependencyKind::ReusableWorkflow,
            DependencyKind::GoDirective
        ]
    );
    for kind in ["developmnt", "regex:.*", "*"] {
        let (_directory, path) = fixture(&format!(
            "rules = new Listing {{ new Rule {{ select {{ kinds = new Listing {{ \"{kind}\" }} }} }} }}"
        ));
        assert!(load(&path).is_err(), "accepted {kind}");
    }
    assert!(serde_json::from_str::<DependencyKind>("\"developmnt\"").is_err());
}

#[test]
fn migration_preserves_critical_intent() {
    let config = load(&workspace().join("examples/renovate-migration.pkl")).unwrap();
    assert_eq!(
        config.managers,
        [
            Manager::Npm,
            Manager::GithubActions,
            Manager::Mise,
            Manager::Regex
        ]
    );
    assert_eq!(
        config.rules[0].apply.group.as_deref(),
        Some("alchemy, effect and sveltekit")
    );
    assert_eq!(
        config.rules[1]
            .select
            .dependencies
            .iter()
            .map(|pattern| pattern.as_str())
            .collect::<Vec<_>>(),
        ["acme/shared-workflows"]
    );
    assert_eq!(config.rules[1].apply.digest, Some(false));
    assert_eq!(
        config.rules[1].select.kinds,
        [DependencyKind::ReusableWorkflow]
    );
    assert_eq!(config.extractors.len(), 2);
    let config = load(&workspace().join("examples/kubernetes-infra.pkl")).unwrap();
    assert_eq!(config.rules[3].select.updates, [Update::Major]);
    assert_eq!(config.rules[3].apply.active, Some(false));
    assert_eq!(config.files.len(), 1);
    let config = load(&workspace().join("examples/preserve-ranges.pkl")).unwrap();
    assert_eq!(config.defaults.versions, VersionPolicy::Preserve);
    let (_directory, path) = fixture("");
    let mut defaults = serde_json::to_value(load(&path).unwrap()).unwrap();
    defaults["defaults"]["versions"] = serde_json::json!("preserve");
    assert_eq!(serde_json::to_value(config).unwrap(), defaults);
}

#[test]
fn invalid_values_have_actionable_diagnostics() {
    for (body, expected) in [
        ("surprise = true", "surprise"),
        ("prs { dashboard = \"yes\" }", "dashboard"),
        (
            "rules = new Listing { new Rule { select { packages = new Listing { \"regex:[\" } } } }",
            "invalid regex",
        ),
        (
            "rules = new Listing { new Rule { select { updates = new Listing { \"enormous\" } } } }",
            "enormous",
        ),
        (
            "managers = new Listing { \"unknown-manager\" }",
            "unknown-manager",
        ),
        ("prs { concurrent = 0 }", "unlimited"),
        ("defaults { waitHours = -1 }", "waitHours"),
        (
            "rules = new Listing { new Rule { apply { typo = true } } }",
            "typo",
        ),
        (
            "rules = new Listing { new Rule { apply { permitted = \"semver:\" } } }",
            "semver",
        ),
        (
            "files = new Listing { new FileSet { manager = \"flux\"; paths = new Listing {} } }",
            "at least one",
        ),
        (
            "extractors = new Listing { new Extractor { paths = new Listing { \"*.txt\" }; patterns = new Listing { \"(?<value>.+)\" } } }",
            "current",
        ),
        (
            "extractors = new Listing { new Extractor { paths = new Listing { \"*.txt\" }; patterns = new Listing { \"(?<current>.+)\" }; source = \"github-releases\"; dependency = \"{missing}\" } }",
            "missing capture",
        ),
        (
            "extractors = new Listing { new Extractor { paths = new Listing { \"*.txt\" }; patterns = new Listing { \"(?<current>.+)\" }; source = \"go\"; dependency = \"x\"; package = \"x\"; registry = \"https://pypi.acme.dev\" } }",
            "take a registry",
        ),
        (
            "extractors = new Listing { new Extractor { paths = new Listing { \"*.txt\" }; patterns = new Listing { \"(?<current>\\\\S+)@(?<digest>\\\\S+)\" }; source = \"npm\"; dependency = \"x\"; package = \"x\" } }",
            "no digest to capture",
        ),
        (
            "security { imagePlatforms = new Listing {} }",
            "at least one platform",
        ),
        (
            "defaults { windows = new Listing { new Window { cron = new Listing { \"nonsense\" } } } }",
            "five-field cron",
        ),
        (
            "defaults { windows = new Listing { new Window { cron = new Listing { \"* * * * *\" }; zone = \"Mars/Olympus\" } } }",
            "timezone",
        ),
    ] {
        let (_directory, path) = fixture(body);
        let error = load(&path).unwrap_err();
        let message = format!("{error:?}");
        assert!(
            message.contains(expected),
            "expected {expected:?} in {message}"
        );
        assert!(message.contains("patchula.pkl"), "{message}");
    }
}

#[test]
fn syntax_errors_include_file_and_location() {
    let (_directory, path) = fixture("defaults { versions = ");
    let error = format!("{:?}", load(&path).unwrap_err());
    assert!(error.contains("patchula.pkl"), "{error}");
    assert!(error.contains('│') || error.contains("line"), "{error}");
}

#[test]
fn local_organisation_amends_and_imports_work() {
    let (directory, path) = fixture("");
    std::fs::write(
        directory.path().join("org.pkl"),
        "amends \"PatchulaConfig.pkl\"\nprs { concurrent = 8 }\ndefaults { releaseNotes = false }\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("labels.pkl"),
        "value = \"team-infra\"\n",
    )
    .unwrap();
    std::fs::write(&path, "amends \"org.pkl\"\nimport \"labels.pkl\" as Labels\ndefaults { labels = new Listing { Labels.value } }\n").unwrap();
    let config = load(&path).unwrap();
    assert_eq!(config.prs.concurrent, Some(8));
    assert!(!config.defaults.release_notes);
    assert_eq!(config.defaults.labels, ["team-infra"]);
}

#[test]
fn discovery_reads_only_the_root_and_reports_absence() {
    let (directory, root) = fixture("");
    assert_eq!(discover(directory.path()).unwrap(), Some(root));
    let github_only = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(github_only.path().join(".github")).unwrap();
    std::fs::write(
        github_only.path().join(".github/patchula.pkl"),
        "amends \"PatchulaConfig.pkl\"\nprs { concurrent = 3 }\n",
    )
    .unwrap();
    assert_eq!(discover(github_only.path()).unwrap(), None);
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(discover(empty.path()).unwrap(), None);
    assert!(
        load(empty.path())
            .unwrap_err()
            .to_string()
            .contains("no patchula.pkl")
    );
}

#[test]
fn remote_imports_and_environment_reads_are_rejected_without_network() {
    for body in [
        "amends \"https://invalid.example/config.pkl\"",
        "amends \"PatchulaConfig.pkl\"\ndefaults { commitPrefix = read(\"env:PATH\") }",
    ] {
        let (directory, path) = fixture("");
        std::fs::write(&path, body).unwrap();
        let error = format!("{:?}", load(&path).unwrap_err());
        assert!(
            error.contains("offline")
                || error.contains("denied")
                || error.contains("not allowed")
                || error.contains("disabled")
                || error.contains("allowlist"),
            "{error}"
        );
        drop(directory);
    }
}

#[test]
fn extractor_templates_support_named_version_schemes() {
    let (_directory, path) = fixture(
        r##"
extractors = new Listing {
  new Extractor {
    paths = new Listing { "versions.txt" }
    patterns = new Listing { #"(?<source>npm) (?<dependency>[^ ]+) (?<scheme>semver) (?<current>.+)"# }
    scheme = "{scheme}"
  }
}
"##,
    );
    let config = load(&path).unwrap();
    assert_eq!(config.extractors[0].scheme, "{scheme}");
}

#[test]
fn cron_weekdays_use_standard_numbering() {
    use chrono::Datelike;
    // 2026-10-17 is a Saturday. Days are numbered Monday 1 to Sunday 7.
    let start = chrono::DateTime::parse_from_rfc3339("2026-10-17T00:00:00Z")
        .unwrap()
        .to_utc();
    let days = |expr: &str, seconds: bool| -> Vec<u32> {
        patchula_config::schedule(expr, seconds)
            .unwrap()
            .after(&start)
            .take(7)
            .map(|t| t.weekday().number_from_monday())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    assert_eq!(days("0 12 * * 1", false), [1]);
    assert_eq!(days("0 12 * * 0", false), [7]);
    assert_eq!(days("0 12 * * 7", false), [7]);
    assert_eq!(days("0 12 * * 1-5", false), [1, 2, 3, 4, 5]);
    assert_eq!(days("0 12 * * 5-7", false), [5, 6, 7]);
    assert_eq!(days("0 12 * * MON,WED", false), [1, 3]);
    assert_eq!(days("0 0 12 * * 1", true), [1]);
    // Steps apply across the whole range, and 7 alone is Sunday.
    assert_eq!(days("0 12 * * 5-7/2", false), [5, 7]);
    assert_eq!(days("0 12 * * 7-7", false), [7]);
    assert_eq!(days("0 12 * * */2", false), [2, 4, 6, 7]);
    assert_eq!(days("0 12 * * 1/2", false), [1, 3, 5, 7]);
    assert_eq!(days("0 12 * * 7/2", false), [7]);
}

#[test]
fn gitlab_host_is_gitlab_com_by_default_and_must_name_a_gitlab_instance() {
    let (_directory, path) = fixture("");
    assert_eq!(load(&path).unwrap().gitlab.host, "gitlab.com");
    let (_directory, path) = fixture("gitlab { host = \"gitlab.example.com\" }");
    assert_eq!(load(&path).unwrap().gitlab.host, "gitlab.example.com");
    for host in [
        "git.example.com",
        "https://gitlab.example.com",
        "GitLab.example.com",
        "",
    ] {
        let (_directory, path) = fixture(&format!("gitlab {{ host = \"{host}\" }}"));
        let error = format!("{:?}", load(&path).unwrap_err());
        assert!(error.contains("gitlab.host"), "{host}: {error}");
    }
}

#[test]
fn tooling_warnings_are_silenced_by_rule_and_only_with_a_reason() {
    let (_directory, path) = fixture(
        "warnings { quiet { [\"security-merge-without-delivery\"] = \"Argo CD in ops/ syncs main\" } }",
    );
    assert_eq!(
        load(&path).unwrap().warnings.quiet["security-merge-without-delivery"],
        "Argo CD in ops/ syncs main"
    );
    for (body, expected) in [
        (
            "warnings { quiet { [\"merge-without-ci\"] = \" \" } }",
            "give the reason this warning is silenced",
        ),
        (
            "warnings { quiet { [\"merge-without-tests\"] = \"typo\" } }",
            "merge-without-tests",
        ),
    ] {
        let (_directory, path) = fixture(body);
        let error = format!("{:?}", load(&path).unwrap_err());
        let flat = |text: &str| text.replace(|c: char| c.is_whitespace() || c == '│', "");
        assert!(flat(&error).contains(&flat(expected)), "{body}: {error}");
    }
}

#[test]
fn the_concurrent_pr_limit_can_be_lifted_with_null() {
    let (_directory, path) = fixture("prs { concurrent = null }");
    assert_eq!(load(&path).unwrap().prs.concurrent, None);
    let (_directory, path) = fixture("prs { concurrent = 3 }");
    assert_eq!(load(&path).unwrap().prs.concurrent, Some(3));
}

/// The Count keeps his own repository on the schema's policy: the dashboard, 10
/// open PRs and preserved Cargo ranges all come from the schema. His config only
/// adds a daily window, auto-merge for patch updates, the lockfile jobs' default
/// tools to the mise manager's files with a rule for them, an extractor for
/// the mise release its workflows install, and one for the mise image the
/// server image copies, with a rule that moves it by hand.
#[test]
fn the_repositorys_own_config_keeps_the_schema_policy() {
    let (_directory, path) = fixture("");
    let mut own = serde_json::to_value(load(&workspace().join("patchula.pkl")).unwrap()).unwrap();
    let mut defaults = serde_json::to_value(load(&path).unwrap()).unwrap();
    let files = own["files"].take();
    assert_eq!(files[0]["manager"], "mise", "{files}");
    assert_eq!(
        files[0]["paths"],
        serde_json::json!(["crates/tools/src/lockfiles/defaults.toml"]),
        "{files}"
    );
    defaults["files"].take();
    // One extractor moves the mise release jdx/mise-action installs, one the
    // mise image the server image copies.
    let extractors = own["extractors"].take();
    assert_eq!(extractors.as_array().map(Vec::len), Some(2), "{extractors}");
    assert_eq!(extractors[0]["dependency"], "jdx/mise", "{extractors}");
    assert_eq!(
        extractors[1]["paths"],
        serde_json::json!(["image/mise.melange.yaml"]),
        "{extractors}"
    );
    defaults["extractors"].take();
    let rules = own["rules"].take();
    let built_in = defaults["rules"].take();
    let built_in = built_in.as_array().unwrap();
    let rules = rules.as_array().unwrap();
    assert_eq!(&rules[..built_in.len()], built_in.as_slice());
    // Tools installed outside mise's registry are never looked up there.
    // hk's mise tool and Pkl package share the built-in `jdx/hk` group, so
    // no rule groups them.
    let [patches, unlisted, image] = &rules[built_in.len()..] else {
        panic!("three rules after the built-in ones: {rules:?}");
    };
    // Patch updates merge on their own.
    assert_eq!(patches["select"]["updates"], serde_json::json!(["patch"]));
    assert_eq!(patches["apply"]["merge"].as_bool(), Some(true));
    // Updates are proposed once a day.
    let windows = own["defaults"]["windows"].take();
    assert_eq!(
        windows[0]["cron"],
        serde_json::json!(["0 3 * * *"]),
        "{windows}"
    );
    defaults["defaults"]["windows"].take();
    assert_eq!(
        unlisted["select"]["packages"],
        serde_json::json!(["mise", "php", "composer"])
    );
    assert_eq!(
        unlisted["select"]["files"],
        serde_json::json!(["crates/tools/src/lockfiles/defaults.toml"])
    );
    assert_eq!(unlisted["apply"]["active"].as_bool(), Some(false));
    // The mise image moves by hand with defaults.toml's mise.
    assert_eq!(
        image["select"]["files"],
        serde_json::json!(["image/mise.melange.yaml"])
    );
    assert_eq!(image["apply"]["active"].as_bool(), Some(false));
    assert_eq!(own, defaults);
}

#[test]
fn a_settings_problem_points_into_the_file_only_when_it_reads() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.pkl");
    std::fs::write(&path, "concurrency = 4\n").unwrap();
    // No file at all: the bare message, with no invented location.
    let error = patchula_config::settings_problem(None, "concurrency", "bad value");
    assert!(error.to_string().contains("bad value"), "{error}");
    // A file that cannot be read gets the same bare message.
    let missing = directory.path().join("missing.pkl");
    let error = patchula_config::settings_problem(Some(&missing), "concurrency", "bad value");
    assert!(error.to_string().contains("bad value"), "{error}");
    // A readable file gets the labelled problem naming it.
    let error = patchula_config::settings_problem(Some(&path), "concurrency", "bad value");
    let diagnostic = format!("{error:?}");
    assert!(diagnostic.contains("settings.pkl"), "{diagnostic}");
}

#[test]
fn an_unreadable_imported_module_is_a_named_error() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("patchula.pkl");
    // `sub` exists but is a directory: reading it is a real error, not a
    // missing module, so it must not pass for the schema's stand-in.
    std::fs::create_dir(directory.path().join("sub")).unwrap();
    std::fs::write(&path, "amends \"PatchulaConfig.pkl\"\nimport \"sub\"\n").unwrap();
    let error = patchula_config::evaluate_local(
        &path,
        patchula_config::SCHEMA_NAME,
        patchula_config::SCHEMA,
    )
    .unwrap_err();
    let diagnostic = format!("{error:?}");
    assert!(
        diagnostic.contains("cannot read config module"),
        "{diagnostic}"
    );
}

/// A config that sets every field read as a compiled pattern, filter or
/// regex.
const COMPILED_FIELDS: &str = r#"
ignore = new Listing { "left-pad"; "!regex:^@acme/" }
exclude = new Listing { "vendor/**"; "glob:third_party/*" }
defaults { permitted = "!regex:-rc\\." }
rules = new Listing {
  new Rule {
    select {
      packages = new Listing { "react*"; "!react-native" }
      dependencies = new Listing { "regex:^@types/" }
      files = new Listing { "apps/**/package.json" }
      current = "semver:>=1"
    }
    apply { permitted = "semver:<3"; waitHours = 2 }
  }
}
files = new Listing { new FileSet { manager = "flux"; paths = new Listing { "clusters/**/*.yaml" } } }
extractors = new Listing {
  new Extractor {
    paths = new Listing { "versions.txt" }
    patterns = new Listing { "tool=(?<current>\\S+)"; "other: (?<current>.+)" }
    source = "github-releases"
    dependency = "acme/tool"
    package = "acme/tool"
    extract = "^v(?<version>.+)$"
  }
}
security { apply { permitted = "regex:^1\\." }; quietImages { ["zeta/*"] = "z"; ["alpha/*"] = "a" } }
"#;

/// The bytes a config serializes to, which the engine hashes to key its
/// extraction cache, for every example and a config setting each compiled
/// field. `config-serialized.txt` was recorded from the build that kept
/// these fields as plain strings, so compiling them as the config is read
/// leaves every config hash as it was.
#[test]
fn serialized_configs_keep_their_bytes() {
    let mut examples: Vec<_> = std::fs::read_dir(workspace().join("examples"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "pkl"))
        .collect();
    examples.sort();
    let mut actual = String::new();
    for example in examples {
        let config = load(&example).unwrap();
        let name = example.file_name().unwrap().to_string_lossy().into_owned();
        actual += &format!("{name}\t{}\n", serde_json::to_string(&config).unwrap());
    }
    let (_directory, path) = fixture(COMPILED_FIELDS);
    let config = load(&path).unwrap();
    actual += &format!("compiled\t{}\n", serde_json::to_string(&config).unwrap());
    let recorded = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/config-serialized.txt"
    ));
    assert_eq!(actual, std::fs::read_to_string(recorded).unwrap());
}

/// A pattern, filter or regex that does not compile is reported at its
/// field's path, index included, as the config is read.
#[test]
fn compile_errors_name_the_field_path() {
    for (body, expected) in [
        (
            r#"rules = new Listing { new Rule { select { packages = new Listing { "ok"; "regex:[" } } } }"#,
            "rules[0].select.packages[1]: invalid regex",
        ),
        (
            r#"exclude = new Listing { "glob:" }"#,
            "exclude[0]: glob must not be empty",
        ),
        (
            r#"rules = new Listing { new Rule {}; new Rule { select { current = "^1" } } }"#,
            "rules[1].select.current: expected regex:... or semver:...",
        ),
        (
            r#"security { apply { permitted = "regex:(" } }"#,
            "security.apply.permitted: invalid regex",
        ),
        (
            r#"extractors = new Listing { new Extractor { paths = new Listing { "*.txt" }; patterns = new Listing { "(?<current>.+)"; "(" } } }"#,
            "extractors[0].patterns[1]: invalid regex",
        ),
        (
            r#"security { quietImages { ["regex:("] = "noisy" } }"#,
            "invalid regex",
        ),
    ] {
        let (_directory, path) = fixture(&body.replace("; ", "\n"));
        let message = load(&path).unwrap_err().to_string();
        assert!(
            message.contains(expected),
            "expected {expected:?} in {message}"
        );
    }
}

/// A `security.quietImages` key that does not compile is reported as the
/// map entry it is, and highlights `quietImages`: the key's own dots and
/// brackets never point at an unrelated property such as `images`.
#[test]
fn a_bad_quiet_image_key_points_at_quiet_images() {
    let (_directory, path) = fixture(
        "security {\n  images = true\n  quietImages { [\"[unclosed.images\"] = \"noisy\" }\n}",
    );
    let error = load(&path).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("security.quietImages[[unclosed.images]: invalid glob"),
        "{message}"
    );
    let source = std::fs::read_to_string(&path).unwrap();
    let offsets: Vec<_> = error
        .labels()
        .into_iter()
        .flatten()
        .map(|label| label.offset())
        .collect();
    assert_eq!(offsets, [source.find("quietImages").unwrap()], "{error:?}");
}
