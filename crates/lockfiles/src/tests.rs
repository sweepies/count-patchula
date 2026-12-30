//! Unit tests of the crate's private helpers: the path subtree walk and
//! maintenance's `Refresh` claims.
use super::*;

fn paths(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| (*p).to_owned()).collect()
}

#[test]
fn subtree_lists_only_paths_under_the_directory() {
    let paths = paths(&["a/x", "a/b/y", "a-b/z", "ab/w", "c"]);
    let under = |dir| subtree(&paths, dir).cloned().collect::<Vec<_>>();
    assert_eq!(under("a"), ["a/b/y", "a/x"]);
    assert_eq!(under("a/b"), ["a/b/y"]);
    assert_eq!(under("d"), Vec::<String>::new());
    assert_eq!(under("").len(), 5);
}

#[test]
fn refresh_claims_locks_and_manifests_only_when_the_manager_is_enabled() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus");
    let mut config = patchula_config::load(&root).unwrap();
    config.managers = vec![Manager::Cargo];
    let paths = paths(&["app/flake.nix"]);
    // Locks: a supported lockfile claims only while its manager is enabled.
    let cargo = refresh(Ecosystem::Cargo);
    assert!(cargo.claims(&config, "Cargo.lock", "app", &paths));
    config.managers = vec![Manager::Go];
    assert!(!cargo.claims(&config, "Cargo.lock", "app", &paths));
    // Manifests: the manifest itself is the work.
    assert!(refresh(Ecosystem::Go).claims(&config, "go.mod", "app", &paths));
    assert!(!refresh(Ecosystem::Go).claims(&config, "go.sum", "app", &paths));
    // LocksBesideManifest: a lock claims only beside its manifest.
    config.managers = vec![Manager::Nix];
    let nix = refresh(Ecosystem::Nix);
    assert!(nix.claims(&config, "flake.lock", "app", &paths));
    assert!(!nix.claims(&config, "flake.lock", "other", &paths));
    assert!(!nix.claims(&config, "flake.nix", "app", &paths));
    assert!(!refresh(Ecosystem::GradleWrapper).claims(
        &config,
        "gradle-wrapper.properties",
        "app",
        &paths
    ));
    // The Gradle wrapper is never maintenance work, even at its own path.
    let wrapper = BTreeSet::from(["gradle/wrapper/gradle-wrapper.properties".to_owned()]);
    assert!(!refresh(Ecosystem::GradleWrapper).claims(
        &config,
        "gradle-wrapper.properties",
        "gradle/wrapper",
        &wrapper
    ));
    // Path: actions.lock claims maintenance at its one committed path,
    // while the Actions manager is enabled; the same leaf elsewhere is not
    // the lock.
    config.managers = vec![Manager::GithubActions];
    let actions = refresh(Ecosystem::Actions);
    assert!(actions.claims(&config, "actions.lock", ".github/workflows", &paths));
    assert!(!actions.claims(&config, "actions.lock", "app", &paths));
    assert!(!actions.claims(&config, "actions.lock", ".forgejo/workflows", &paths));
    let jobs = refresh_jobs(&config, &[ACTIONS_LOCK.to_owned()].into());
    assert_eq!(
        jobs.into_keys().collect::<Vec<_>>(),
        [Job {
            ecosystem: Ecosystem::Actions,
            directory: ".github/workflows".into(),
            scope: Scope::Directory,
            exact_version: false,
            request: None,
            publish_age_allow: false,
            wait_hours: 0,
            redirected: Default::default(),
            lockfile: None,
        }]
    );
    // Without the lockfile there is no job, and without the manager none.
    assert!(refresh_jobs(&config, &[".github/workflows/ci.yml".to_owned()].into()).is_empty());
    config.managers = vec![Manager::Cargo];
    assert!(!actions.claims(&config, "actions.lock", ".github/workflows", &paths));
    // A Pkl project's lock moves only with an update: a refresh within its
    // exact versions would move nothing.
    config.managers = vec![Manager::Pkl];
    let project = BTreeSet::from([
        "app/PklProject".to_owned(),
        "app/PklProject.deps.json".to_owned(),
    ]);
    assert!(refresh_jobs(&config, &project).is_empty());
}

/// A mise configuration's tools are recorded by the lockfile mise writes
/// them to: `mise.lock` beside it, an environment configuration's
/// `mise.<env>.lock`, the folder above `conf.d` for a fragment; a task
/// file's by its configuration's, and a tool list by the `mise.lock` beside
/// it; a `.tool-versions` by none.
#[test]
fn mise_tools_are_recorded_where_mise_locks_their_configuration() {
    let lock = |file: &str, lockfiles: Vec<String>| {
        let dep = patchula_manager::Dependency {
            file: file.into(),
            lockfiles,
            subpath: None,
            ..patchula_manager::testing::dependency(
                Manager::Mise,
                patchula_words::DependencyKind::Tool,
                Source::Mise,
            )
        };
        mise_locks(&dep).into_iter().next().unwrap()
    };
    for (file, expected) in [
        ("mise.toml", "mise.lock"),
        (".mise.toml", "mise.lock"),
        ("app/mise.toml", "app/mise.lock"),
        (".config/mise.toml", ".config/mise.lock"),
        (".config/mise/config.toml", ".config/mise/mise.lock"),
        (".config/mise/mise.toml", ".config/mise/mise.lock"),
        (".mise/config.toml", ".mise/mise.lock"),
        ("mise/config.toml", "mise/mise.lock"),
        ("mise/conf.d/node.toml", "mise/mise.lock"),
        (
            ".config/mise/conf.d/fragment/mise.toml",
            ".config/mise/mise.lock",
        ),
        ("mise.ci.toml", "mise.ci.lock"),
        (".mise.ci.toml", "mise.ci.lock"),
        (".config/mise.ci.toml", ".config/mise.ci.lock"),
        ("mise/config.ci.toml", "mise/mise.ci.lock"),
        (
            "app/.config/mise/config.staging.toml",
            "app/.config/mise/mise.staging.lock",
        ),
        ("crates/x/defaults.toml", "crates/x/mise.lock"),
    ] {
        assert_eq!(lock(file, Vec::new()), expected, "{file}");
    }
    assert_eq!(
        lock("mise-tasks/build", vec!["mise.ci.lock".to_owned()]),
        "mise.ci.lock"
    );
    assert_eq!(
        lock("tasks.toml", vec![".config/mise.lock".to_owned()]),
        ".config/mise.lock"
    );
    // mise folds no `.tool-versions` into a lockfile.
    for file in [".tool-versions", "app/.tool-versions"] {
        let dep = patchula_manager::Dependency {
            file: file.into(),
            ..patchula_manager::testing::dependency(
                Manager::Mise,
                patchula_words::DependencyKind::Tool,
                Source::Mise,
            )
        };
        assert_eq!(mise_locks(&dep).into_iter().next(), None, "{file}");
    }
}

/// Maintenance claims every lockfile mise writes for a configuration the
/// Count reads, an environment's under its own name, and no local one.
#[test]
fn mise_maintenance_claims_environment_lockfiles() {
    let mut config = patchula_config::defaults().unwrap();
    config.managers = vec![Manager::Mise];
    let jobs = refresh_jobs(
        &config,
        &paths(&[
            "mise.lock",
            "mise.ci.lock",
            ".config/mise.lock",
            "mise.local.lock",
            "mise.ci.local.lock",
        ]),
    );
    let mut found: Vec<_> = jobs.keys().map(Job::mise_lock).collect();
    found.sort_unstable();
    assert_eq!(found, [".config/mise.lock", "mise.ci.lock", "mise.lock"]);
}

#[test]
fn maintenance_leaves_sidecar_locks_to_mise() {
    let mut config = patchula_config::defaults().unwrap();
    config.managers = vec![Manager::Mise, Manager::Npm, Manager::Pyproject];
    let jobs = refresh_jobs(
        &config,
        &paths(&[
            "web/aube-lock.yaml",
            "api/uv.lock",
            "mise.lock",
            ".mise/locks/npm-skills/1.9.1/aube-lock.yaml",
            "app/.config/mise/mise.lock",
            "app/.config/mise/locks/pipx-black/24.1.0/uv.lock",
        ]),
    );
    assert_eq!(
        jobs.into_keys().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            Job::new(Ecosystem::Node, "web", Scope::Directory),
            Job::new(Ecosystem::Python, "api", Scope::Directory),
            Job::new(Ecosystem::Mise, "", Scope::Directory),
            Job::new(Ecosystem::Mise, "app/.config/mise", Scope::Directory),
        ])
    );
    for (ecosystem, normal, sidecar) in [
        (
            Ecosystem::Node,
            "web/aube-lock.yaml",
            ".mise/locks/npm-skills/1.9.1/aube-lock.yaml",
        ),
        (
            Ecosystem::Python,
            "api/uv.lock",
            "app/.config/mise/locks/pipx-black/24.1.0/uv.lock",
        ),
    ] {
        assert!(refreshes(ecosystem, normal));
        assert!(!refreshes(ecosystem, sidecar));
    }
}
