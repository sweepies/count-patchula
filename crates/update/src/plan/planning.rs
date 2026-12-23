//! Planning and batching tests — `plan()`, `batch_plan()`, `maintenance()`
//! and `job()` — plus the goldens pinning the bytes the lockfile contract
//! freezes: `Job`'s wire shape and set order, the built and maintenance
//! fingerprints, the maintenance `update_key` and the report reasons
//! `job()` errors and generation failures produce. Tests that run a tool
//! live in patchula-tools.
use super::*;
use crate::maintenance::{LastCreation, LastRefresh, creation, maintenance, record_refresh};
use crate::plan::Hold;
use crate::pull_requests::merge_requested;
use patchula_lockfiles::{self as contract, Ecosystem, Job, Scope};
use patchula_words::Manager;

/// `job()` over a snapshot's path set, as callers hold it.
fn jobs(dep: &Dependency, update: &Update, snapshot: &Snapshot) -> Result<Vec<Job>, String> {
    contract::job(dep, update, &snapshot.paths)
}

/// The one job of the managers and layouts these tests give one, if any.
fn job(dep: &Dependency, update: &Update, snapshot: &Snapshot) -> Result<Option<Job>, String> {
    let mut jobs = jobs(dep, update, snapshot)?;
    assert!(jobs.len() <= 1, "{jobs:?}");
    Ok(jobs.pop())
}

fn config() -> Config {
    config_with("")
}
fn config_with(amend: &str) -> Config {
    patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            format!("amends \"PatchulaConfig.pkl\"\n{amend}\n"),
        )]),
    )
    .unwrap()
}
fn repo() -> Repository {
    Repository {
        repository: "demo/app".into(),
        commit: Some("a".repeat(40)),
        default_branch: Some("main".into()),
        status: patchula_report::Status::Complete,
        reason: None,
        warnings: Vec::new(),
        skipped: Vec::new(),
        notices: Vec::new(),
        lookup_failures: Vec::new(),
        tooling: Vec::new(),
        package_files: Vec::new(),
    }
}
fn snapshot(files: &BTreeMap<String, String>) -> Snapshot {
    Snapshot {
        cargo_cooldowns: Default::default(),
        lockable: Default::default(),
        blobs: Default::default(),
        paths: files.keys().cloned().collect(),
        files: files
            .iter()
            .map(|(p, c)| {
                (
                    p.clone(),
                    contract::BaseFile {
                        sha: blob_sha(c),
                        mode: "100644".into(),
                        content: c.as_str().into(),
                    },
                )
            })
            .collect(),
        public_only: Default::default(),
    }
}
fn monday() -> chrono::DateTime<chrono::Utc> {
    "2026-10-19T01:00:00Z".parse().unwrap()
}

/// The refresh plan of a repository with a `Cargo.lock`, under `rules`.
fn refresh_at(
    rules: &str,
    since: Option<&str>,
    now: &str,
    last: Option<&LastRefresh>,
    open: bool,
) -> Option<Plan> {
    let files = BTreeMap::from([("Cargo.lock".into(), "version = 4\n".into())]);
    let open = open.then(|| "patchula/lock-file-maintenance".to_owned());
    maintenance(
        &repo(),
        &Planning::new(&config_with(rules), &[], &snapshot(&files)).unwrap(),
        since.map(|since| since.parse().unwrap()),
        now.parse().unwrap(),
        last,
        &open.into_iter().collect(),
    )
    .unwrap()
}
/// What a refresh that ended in `hold` at `at` is recorded as.
async fn recorded(at: &str, hold: Hold) -> Option<LastRefresh> {
    let cache = patchula_cache::Cache::open(":memory:", Default::default())
        .await
        .unwrap();
    let mut plan = refresh_at("", None, at, None, false).unwrap();
    plan.hold(hold);
    record_refresh(&cache, &[plan], &[], at.parse().unwrap())
        .await
        .unwrap();
    cache
        .state(&crate::maintenance::refresh_scope("demo/app"))
        .await
        .unwrap()
}

/// Lockfiles are refreshed on the first run of each day, and an ordinary run
/// in between keeps only the PR a refresh left open, or its refusal.
#[tokio::test]
async fn lockfiles_are_refreshed_once_a_day() {
    let run = |now, last, open| refresh_at("", None, now, last, open);
    let first = run("2026-10-19T15:00:00Z", None, false).unwrap();
    assert_eq!(first.action().branch, "patchula/lock-file-maintenance");
    assert_eq!(first.action().status, BranchStatus::Planned);

    let refused = Hold::Refused("too new".into());
    let last = recorded("2026-10-19T15:00:00Z", refused.clone()).await;
    let later = run("2026-10-19T23:00:00Z", last.as_ref(), false).unwrap();
    assert!(later.held(&refused), "{:?}", later.action());
    let kept = run("2026-10-19T23:00:00Z", last.as_ref(), true).unwrap();
    assert_eq!(kept.action().status, BranchStatus::Planned);
    assert!(!kept.retry(), "its receipt may restore it");
    let next = run("2026-10-20T00:10:00Z", last.as_ref(), true).unwrap();
    assert!(next.retry(), "a new day refreshes the open PR too");
    // Closing the PR holds it for the day it was refreshed on.
    assert_eq!(kept.update_key(), first.update_key());
    assert_ne!(next.update_key(), first.update_key());

    // The base branch already has what the open PR would change.
    let last = recorded("2026-10-19T15:00:00Z", Hold::LockfilesCurrent).await;
    assert!(run("2026-10-19T23:00:00Z", last.as_ref(), true).is_none());

    // An error is no answer, so the next run tries again.
    let blocked = Hold::Blocked("error".into());
    assert!(recorded("2026-10-19T15:00:00Z", blocked).await.is_none());
}

/// Windows replace the daily refresh: one that opened since the last refresh
/// is due, however long ago the last run was.
#[tokio::test]
async fn a_refresh_follows_its_windows() {
    let monday = "defaults { windows { new Window { cron { \"0 3 * * 1\" } } } }";
    let due = |since, now, last: Option<&LastRefresh>| {
        refresh_at(monday, since, now, last, false).is_some()
    };
    assert!(!due(None, "2026-10-19T15:00:00Z", None));
    let before = Some("2026-10-19T02:00:00Z");
    assert!(due(before, "2026-10-19T15:00:00Z", None));
    let last = recorded("2026-10-19T15:00:00Z", Hold::LockfilesCurrent).await;
    let last = last.as_ref();
    assert!(!due(None, "2026-10-25T15:00:00Z", last));
    let ran = Some("2026-10-27T09:00:00Z");
    assert!(due(ran, "2026-10-27T10:00:00Z", last));
}

/// Rules that select `lockfile` updates, or every update, give the refresh
/// its policy; a rule about packages does not.
#[test]
fn rules_apply_to_lockfile_updates() {
    let rule = |select: &str, apply: &str| {
        refresh_at(
            &format!("rules {{ new Rule {{ select {{ {select} }} apply {{ {apply} }} }} }}"),
            None,
            "2026-10-19T15:00:00Z",
            None,
            false,
        )
    };
    let merges = |select| merge_requested(&rule(select, "merge = true").unwrap());
    assert!(merges("updates { \"lockfile\" }"));
    assert!(merges("managers { \"cargo\" }"));
    assert!(merges("files { \"Cargo.lock\" }"));
    assert!(!merges("updates { \"patch\" }"));
    assert!(!merges("managers { \"npm\" }"));
    assert!(!merges("packages { \"serde\" }"));
    assert!(rule("updates { \"lockfile\" }", "active = false").is_none());
}

/// The plan that creates the lockfiles of two crates, `a` without one and
/// `b` with one, under `rules`.
fn creation_at(rules: &str, version: &str, last: Option<&LastCreation>) -> Option<Plan> {
    creation_on(rules, version, monday(), last, &Default::default())
}
fn creation_on(
    rules: &str,
    version: &str,
    now: chrono::DateTime<chrono::Utc>,
    last: Option<&LastCreation>,
    open: &BTreeSet<String>,
) -> Option<Plan> {
    let manifest =
        |version: &str| format!("[package]\nname='p'\n[dependencies]\nserde='{version}'\n");
    let files = BTreeMap::from([
        ("a/Cargo.toml".into(), manifest(version)),
        ("b/Cargo.toml".into(), manifest("1")),
        ("b/Cargo.lock".into(), "version = 4\n".into()),
    ]);
    let config = config_with(rules);
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let mut snapshot = snapshot(&files);
    snapshot.lockable = extraction.lockable;
    creation(
        &repo(),
        &Planning::new(
            &config,
            &extraction.dependencies.iter().collect::<Vec<_>>(),
            &snapshot,
        )
        .unwrap(),
        None,
        now,
        last,
        open,
    )
    .unwrap()
}

/// A project without a lockfile gets one in a PR apart from the daily
/// refresh. Closing it declines the lockfiles whatever the manifests say
/// later, and only its owner merges it.
#[tokio::test]
async fn missing_lockfiles_get_a_pr_of_their_own() {
    let plan = creation_at("defaults { merge = true }", "1", None).unwrap();
    assert_eq!(plan.action().branch, "patchula/add-lockfiles");
    assert_eq!(plan.action().status, BranchStatus::Planned);
    assert!(!merge_requested(&plan));
    let jobs: Vec<_> = plan
        .lock_jobs()
        .iter()
        .map(|job| (job.directory.as_str(), job.lockfile.as_deref()))
        .collect();
    assert_eq!(jobs, [("a", Some("Cargo.lock"))]);
    let edited = creation_at("", "2", None).unwrap();
    assert_eq!(edited.update_key(), plan.update_key());
    assert_ne!(
        edited.input_fingerprint(),
        plan.input_fingerprint(),
        "a changed manifest makes the open PR's lockfile stale"
    );
    let off = "rules { new Rule { select { updates { \"lockfile\" } } apply { active = false } } }";
    assert!(creation_at(off, "1", None).is_none());
    let window = "defaults { windows { new Window { cron { \"0 3 * * 1\" } } } }";
    assert!(creation_at(window, "1", None).unwrap().held(&Hold::Window));

    // The repository ignores the lockfile: nothing to do until tomorrow, or
    // until a manifest changes.
    let cache = patchula_cache::Cache::open(":memory:", Default::default())
        .await
        .unwrap();
    let mut current = creation_at("", "1", None).unwrap();
    current.hold(Hold::LockfilesCurrent);
    record_refresh(&cache, &[current], &[], monday())
        .await
        .unwrap();
    let last = cache
        .state::<LastCreation>(&crate::maintenance::refresh_scope("demo/app"))
        .await
        .unwrap();
    assert!(creation_at("", "1", last.as_ref()).is_none());
    assert!(creation_at("", "2", last.as_ref()).is_some());

    // The open PR is made again on a new day, in case the last run left a
    // lockfile out.
    let open = BTreeSet::from(["patchula/add-lockfiles".to_owned()]);
    let tomorrow = monday() + chrono::Duration::days(1);
    let again = creation_on("", "1", tomorrow, last.as_ref(), &open).unwrap();
    assert!(again.retry());
    let mut refused = creation_at("", "1", None).unwrap();
    refused.hold(Hold::Refused("no".into()));
    record_refresh(&cache, &[refused], &[], monday())
        .await
        .unwrap();
    let last = cache
        .state::<LastCreation>(&crate::maintenance::refresh_scope("demo/app"))
        .await
        .unwrap();
    let same_day = creation_on("", "1", monday(), last.as_ref(), &open).unwrap();
    assert!(!same_day.retry());
}

#[test]
fn mise_lock_is_refreshed_and_unlocked_manifests_need_no_job() {
    let files = BTreeMap::from([("mise.toml".into(), "[tools]\nnode='22.0.0'\n".into())]);
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .remove(0);
    let update: Update =
        serde_json::from_value(serde_json::json!({"updateType":"major","newVersion":"24.0.0"}))
            .unwrap();
    assert!(job(&dep, &update, &snapshot).unwrap().is_none());
    snapshot.paths.insert("mise.lock".into());
    assert!(
        job(&dep, &update, &snapshot).unwrap().is_some(),
        "ordinary updates must still refresh a committed lock"
    );
    let plan = maintenance(
        &repo(),
        &Planning::new(&config, &[], &snapshot).unwrap(),
        None,
        monday(),
        None,
        &Default::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.lock_jobs().len(), 1);
    assert_eq!(plan.lock_jobs()[0].ecosystem, Ecosystem::Mise);
}

/// A declaration two configurations share through `include` is recorded
/// by each one's lockfile: extraction names both, and the plan carries a
/// job for each.
#[test]
fn a_shared_mise_declaration_plans_a_job_for_each_lockfile_recording_it() {
    let include = "include = [\"../shared.toml\"]\n".to_owned();
    let files = BTreeMap::from([
        ("a/mise.toml".to_owned(), include.clone()),
        ("a/mise.lock".to_owned(), String::new()),
        ("b/mise.toml".to_owned(), include),
        ("b/mise.lock".to_owned(), String::new()),
        (
            "shared.toml".to_owned(),
            "[tools]\njq = \"1.7.1\"\n".to_owned(),
        ),
    ]);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let dep = extraction
        .dependencies
        .iter()
        .find(|dep| dep.name == "jq")
        .unwrap_or_else(|| panic!("jq not extracted: {:?}", extraction.dependencies));
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": dep.file,
        "dependencies": [{
            "manager": dep.manager, "name": dep.name, "package": dep.package,
            "current": {"value": dep.current, "version": dep.resolved, "digest": null},
            "updates": [{"newValue": "1.8.0", "newVersion": "1.8.0", "newDigest": null,
                "updateType": "minor", "group": null}],
            "metadata": {"source": dep.source, "kinds": [dep.kind], "locations": []}
        }]
    }]))
    .unwrap();
    let plans = crate::plan(
        &repository,
        &Planning::new(
            &config,
            &extraction.dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert_eq!(plans.len(), 1);
    let scope = Scope::Package {
        package: "jq".into(),
        current: Some("1.7.1".into()),
        target: Some("1.8.0".into()),
    };
    assert_eq!(
        plans[0].lock_jobs(),
        ["a", "b"].map(|directory| Job {
            ecosystem: Ecosystem::Mise,
            directory: directory.into(),
            scope: scope.clone(),
            exact_version: false,
            request: None,
            publish_age_allow: false,
            wait_hours: 0,
            redirected: Default::default(),
            lockfile: None,
        })
    );
}

/// Maintenance plans an Actions job for `.github/workflows/actions.lock`
/// when the file exists and the Actions manager is enabled, beside the
/// repository's other refresh jobs; workflows without the lockfile plan
/// none.
#[test]
fn actions_lock_maintenance_needs_the_lockfile() {
    let workflow = "name: ci\non: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v7\n";
    let mut files = BTreeMap::from([
        (".github/workflows/ci.yml".to_owned(), workflow.to_owned()),
        ("Cargo.lock".to_owned(), "version = 4\n".to_owned()),
    ]);
    let config = config();
    let jobs = |files: &BTreeMap<String, String>| {
        maintenance(
            &repo(),
            &Planning::new(&config, &[], &snapshot(files)).unwrap(),
            None,
            monday(),
            None,
            &Default::default(),
        )
        .unwrap()
        .unwrap()
        .lock_jobs()
        .iter()
        .map(|job| (job.ecosystem, job.directory.clone()))
        .collect::<Vec<_>>()
    };
    assert_eq!(jobs(&files), [(Ecosystem::Cargo, String::new())]);
    files.insert(
        contract::ACTIONS_LOCK.to_owned(),
        "version: 'v0.0.3'\nworkflows: {}\ndependencies: {}\n".to_owned(),
    );
    assert_eq!(
        jobs(&files),
        [
            (Ecosystem::Cargo, String::new()),
            (Ecosystem::Actions, ".github/workflows".to_owned()),
        ]
    );
    // The same leaf outside `.github/workflows/` is not the lockfile.
    let elsewhere = BTreeMap::from([(
        ".github/actions.lock".to_owned(),
        "version: 'v0.0.3'\n".to_owned(),
    )]);
    assert!(
        maintenance(
            &repo(),
            &Planning::new(&config, &[], &snapshot(&elsewhere)).unwrap(),
            None,
            monday(),
            None,
            &Default::default()
        )
        .unwrap()
        .is_none()
    );
}

/// A job's scope is an enum in memory but its wire shape is the flat field
/// layout it always was: job identities feed branch and plan hashes, so the
/// bytes cannot drift.
#[test]
fn lock_jobs_keep_their_serialized_field_layout() {
    let targeted = Job {
        ecosystem: Ecosystem::Cargo,
        directory: "crates/api".into(),
        scope: Scope::Package {
            package: "serde".into(),
            current: Some("1.0.0".into()),
            target: Some("1.0.1".into()),
        },
        exact_version: true,
        request: None,
        publish_age_allow: false,
        wait_hours: 0,
        redirected: Default::default(),
        lockfile: None,
    };
    assert_eq!(
        serde_json::to_string(&targeted).unwrap(),
        r#"{"ecosystem":"Cargo","directory":"crates/api","package":"serde","current":"1.0.0","target":"1.0.1","lock_only":true,"publish_age_allow":false,"wait_hours":0}"#
    );
    let whole = Job {
        ecosystem: Ecosystem::Node,
        directory: String::new(),
        scope: Scope::Directory,
        exact_version: false,
        request: None,
        publish_age_allow: false,
        wait_hours: 0,
        redirected: Default::default(),
        lockfile: None,
    };
    assert_eq!(
        serde_json::to_string(&whole).unwrap(),
        r#"{"ecosystem":"Node","directory":"","package":null,"current":null,"target":null,"lock_only":false,"publish_age_allow":false,"wait_hours":0}"#
    );
}

/// A chart update beside a committed Chart.lock regenerates it.
#[test]
fn chart_updates_with_a_committed_chart_lock_regenerate_it() {
    let mut config = config();
    config.managers = vec![Manager::Helm];
    let chart = "dependencies:\n  - name: redis\n    version: 1.0.0\n    repository: https://charts.example.test\n";
    let deps = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::Files::from([(
            "Chart.yaml".into(),
            chart.into(),
        )]))
        .unwrap()
        .dependencies;
    let update = patchula_report::Update {
        cooldown: None,
        new_value: Some("2.0.0".into()),
        new_version: Some("2.0.0".into()),
        new_digest: None,
        update_type: patchula_words::Update::Major,
        group: None,
        policy: None,
        release_age: None,
        fixes: Vec::new(),
        image: None,
    };
    let unlocked = snapshot(&BTreeMap::from([("Chart.yaml".into(), chart.into())]));
    assert!(matches!(job(&deps[0], &update, &unlocked), Ok(None)));
    let locked = snapshot(&BTreeMap::from([
        ("Chart.yaml".into(), chart.into()),
        ("Chart.lock".into(), "dependencies: []\n".into()),
    ]));
    assert_eq!(
        job(&deps[0], &update, &locked)
            .unwrap()
            .map(|j| j.ecosystem),
        Some(Ecosystem::Helm)
    );
}

/// A `Pipfile.lock`, which nothing here regenerates, holds the update
/// rather than leaving the lock stale behind a manifest-only change.
#[test]
fn a_python_lockfile_nothing_regenerates_holds_the_update() {
    let manifest =
        "[project]\nname = 'app'\nversion = '1.0.0'\ndependencies = ['requests==2.0.0']\n";
    let update: Update = serde_json::from_value(
        serde_json::json!({"updateType":"major","newVersion":"3.0.0","newValue":"==3.0.0"}),
    )
    .unwrap();
    // The locks beside or above `packages/app/pyproject.toml`; the closest
    // governs it, and an unsupported one beside a supported one still holds.
    for (locks, held) in [
        (vec!["packages/app/pylock.toml"], false),
        (vec!["packages/app/Pipfile.lock"], true),
        (vec!["packages/app/uv.lock"], false),
        (
            vec!["packages/app/uv.lock", "packages/app/Pipfile.lock"],
            true,
        ),
        (vec!["Pipfile.lock", "packages/app/uv.lock"], false),
        (vec!["uv.lock", "packages/app/Pipfile.lock"], true),
        (vec!["Pipfile.lock"], true),
    ] {
        let mut files = BTreeMap::from([(
            "packages/app/pyproject.toml".to_string(),
            manifest.to_string(),
        )]);
        for lock in &locks {
            files.insert((*lock).into(), String::new());
        }
        let dep = patchula_manager::Scanner::new(&config())
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap()
            .dependencies
            .remove(0);
        let result = job(&dep, &update, &snapshot(&files));
        if held {
            assert_eq!(
                result.as_ref().unwrap_err(),
                contract::PIPFILE_LOCK_REFUSED,
                "{locks:?}"
            );
        } else {
            assert!(result.unwrap().is_some(), "{locks:?}");
        }
    }
}

/// Inputs of different flakes never share a branch name, even when the root
/// flake's input name spells out the other flake's directory.
#[test]
fn flake_branches_keep_the_directory_apart_from_the_input() {
    let lock = |name: &str| {
        flake_lock(false).replace(
            "\"nixpkgs\":\"nixpkgs\"",
            &format!("\"{name}\":\"nixpkgs\""),
        )
    };
    let files = BTreeMap::from([
        (
            "flake.nix".to_string(),
            "{ outputs = _: { }; }\n".to_string(),
        ),
        ("flake.lock".to_string(), lock("dev-nixpkgs")),
        (
            "dev/flake.nix".to_string(),
            "{ outputs = _: { }; }\n".to_string(),
        ),
        ("dev/flake.lock".to_string(), lock("nixpkgs")),
    ]);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let entry = |path: &str, name: &str| {
        serde_json::json!({
            "path": path,
            "dependencies": [{
                "manager": "nix", "name": name, "package": "https://github.com/NixOS/nixpkgs",
                "current": {"value": "github:NixOS/nixpkgs/nixos-unstable", "version": null, "digest": NIXPKGS},
                "updates": [{"newValue": null, "newVersion": null, "newDigest": MOVED,
                    "updateType": "digest", "group": null}]
            }]
        })
    };
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([
        entry("flake.lock", "dev-nixpkgs"),
        entry("dev/flake.lock", "nixpkgs"),
    ]))
    .unwrap();
    let plans = crate::plan(
        &repository,
        &Planning::new(
            &config,
            &extraction.dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    let branches: BTreeSet<_> = plans.iter().map(|p| p.action().branch.as_str()).collect();
    assert_eq!(
        branches,
        BTreeSet::from(["patchula/nix-dev--nixpkgs", "patchula/nix-dev-nixpkgs"])
    );
}

/// A generated Flux bundle's new release is one branch that regenerates the
/// bundle whole: a lockfile job naming the bundle, and no manifest edit.
#[test]
fn a_flux_release_regenerates_its_bundle_whole() {
    let path = "clusters/demo/flux-system/gotk-components.yaml";
    let bundle = "---\n# This manifest was generated by flux. DO NOT EDIT.\n# Flux Version: v2.9.5\n# Components: source-controller\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: source-controller\nspec:\n  template:\n    spec:\n      containers:\n      - image: ghcr.io/fluxcd/source-controller:v1.9.0\n        name: manager\n";
    let files = BTreeMap::from([(path.to_string(), bundle.to_string())]);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nfiles = new Listing { new FileSet { manager = \"flux\"; paths = new Listing { #\"regex:\\.yaml$\"# } } }\n".into(),
        )]),
    )
    .unwrap();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    assert!(
        extraction
            .dependencies
            .iter()
            .any(|d| d.package == "fluxcd/flux2"),
        "{:?}",
        extraction.dependencies
    );
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": path,
        "dependencies": [{
            "manager": "flux", "name": "fluxcd/flux2", "package": "fluxcd/flux2",
            "current": {"value": "v2.9.5", "version": "v2.9.5", "digest": null},
            "updates": [{"newValue": "v2.10.1", "newVersion": "v2.10.1", "newDigest": null,
                "updateType": "minor", "group": null}]
        }]
    }]))
    .unwrap();
    let snapshot = snapshot(&files);
    let plans = crate::plan(
        &repository,
        &Planning::new(
            &config,
            &extraction.dependencies.iter().collect::<Vec<_>>(),
            &snapshot,
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    let [plan] = plans.as_slice() else {
        panic!("one plan: {plans:?}");
    };
    assert!(plan.contents().is_empty(), "no manifest edit");
    let work = plan.lock_work(&snapshot).expect("lockfile work");
    assert_eq!(
        work.jobs,
        [Job::new(
            Ecosystem::FluxBundle,
            "clusters/demo/flux-system",
            Scope::Package {
                package: path.into(),
                current: Some("v2.9.5".into()),
                target: Some("v2.10.1".into()),
            },
        )]
    );
}

/// The branches `plan` names for `files`, with each reported dependency
/// (`path`, `manager`, `name`, `current`, `group`) moving to 1.9.0.
fn named_branches(
    files: &BTreeMap<String, String>,
    reported: &[(&str, &str, &str, &str, Option<&str>)],
) -> Vec<String> {
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(files))
        .unwrap();
    let mut package_files = BTreeMap::<&str, Vec<serde_json::Value>>::new();
    for (path, manager, name, current, group) in reported {
        package_files.entry(path).or_default().push(serde_json::json!({
            "manager": manager, "name": name, "package": name,
            "current": {"value": current, "version": current.trim_start_matches('v'), "digest": null},
            "updates": [{"newValue": current.replace("1.0.0", "1.9.0"), "newVersion": "1.9.0",
                "newDigest": null, "updateType": "minor", "group": group}]
        }));
    }
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::Value::Array(
        package_files
            .into_iter()
            .map(|(path, dependencies)| serde_json::json!({"path": path, "dependencies": dependencies}))
            .collect(),
    ))
    .unwrap();
    let plans = crate::plan(
        &repository,
        &Planning::new(
            &config,
            &extraction.dependencies.iter().collect::<Vec<_>>(),
            &snapshot(files),
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    let mut branches: Vec<_> = plans.iter().map(|p| p.action().branch.clone()).collect();
    branches.sort();
    branches
}

/// Plans for hk's mise tool at `tool` and hk's Pkl package at `package`,
/// with each update proposed by lookup against releases up to `release`.
fn hk_plans(config: &Config, tool: &str, package: &str, release: &str) -> Vec<Plan> {
    let files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            format!("[tools]\nhk = \"{tool}\"\n"),
        ),
        (
            "hk.pkl".to_string(),
            format!(
                "amends \"package://pkg.pkl-lang.org/github.com/jdx/hk/hk@{package}#/Config.pkl\"\n"
            ),
        ),
    ]);
    let dependencies = patchula_manager::Scanner::new(config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    assert_eq!(dependencies.len(), 2, "{dependencies:?}");
    let evaluator = patchula_lookup::Evaluator::new(
        config,
        patchula_lookup::Context {
            dependencies: dependencies.iter().collect(),
            ..Default::default()
        },
    )
    .unwrap();
    let catalog = patchula_datasource::Catalog {
        versions: [tool, package, release]
            .iter()
            .map(|v| patchula_datasource::Version {
                version: (*v).into(),
                published_at: None,
                digest: None,
                deprecated: false,
                yanked: false,
                prerelease: false,
                unchecked: false,
                pending: false,
            })
            .collect(),
        dist_tags: Default::default(),
        ..Default::default()
    };
    let mut package_files = BTreeMap::<&str, Vec<serde_json::Value>>::new();
    for dep in &dependencies {
        // An inherited reference rides its root entry whatever lookup
        // proposed for it, so a rule only it selects may fail to evaluate.
        let updates = match &dep.form {
            patchula_manager::EditForm::Inherited { .. } => {
                evaluator.propose(dep, &catalog).unwrap_or_default()
            }
            _ => evaluator.propose(dep, &catalog).unwrap(),
        };
        assert_eq!(updates.len(), 1, "{updates:?}");
        package_files
            .entry(&dep.file)
            .or_default()
            .push(serde_json::json!({
                "manager": dep.manager, "name": dep.name, "package": dep.package,
                "current": {"value": dep.current, "version": dep.current, "digest": null},
                "updates": updates,
            }));
    }
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::Value::Array(
        package_files
            .into_iter()
            .map(|(path, dependencies)| serde_json::json!({"path": path, "dependencies": dependencies}))
            .collect(),
    ))
    .unwrap();
    crate::plan(
        &repository,
        &Planning::new(
            config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap()
}

/// A Pkl package and the mise tool from the same repository, which lookup
/// puts in the built-in `jdx/hk` group, move on one branch named after the
/// repository, with one title for the one release.
#[test]
fn a_pkl_repository_group_is_one_branch_with_one_title() {
    let plans = hk_plans(&config(), "2.10.0", "2.10.0", "2.11.0");
    assert_eq!(plans.len(), 1);
    let action = plans[0].action();
    assert_eq!(action.branch, "patchula/jdx-hk");
    assert_eq!(action.message, "chore(deps): update hk to 2.11.0");
    assert_eq!(plans[0].changes().len(), 2);
}

/// A patch prefix differs from the minor's on the shared non-major branch,
/// so the tool's minor and the package's patch form no group, and neither
/// is held for conflicting prefixes.
#[test]
fn a_pkl_repository_group_never_holds_for_conflicting_prefixes() {
    let mut config = config();
    config.rules.push(
        serde_json::from_value(serde_json::json!({
            "note": "patches are fixes",
            "select": {"packages": [], "dependencies": [], "managers": [], "files": [],
                "updates": ["patch"], "sources": [], "kinds": [], "current": null},
            "apply": {"commitPrefix": "fix(deps):"},
        }))
        .unwrap(),
    );
    let plans = hk_plans(&config, "2.10.0", "2.11.0", "2.11.1");
    let branches: BTreeSet<_> = plans.iter().map(|p| p.action().branch.as_str()).collect();
    assert_eq!(branches.len(), 2, "{branches:?}");
    assert!(!branches.contains("patchula/jdx-hk"), "{branches:?}");
    for plan in &plans {
        assert_eq!(plan.action().reason, None, "{:?}", plan.action());
    }
}

#[test]
fn names_that_differ_only_in_case_or_punctuation_take_a_stable_hash() {
    let go = |module: &str, path: &str| {
        format!("module example.com/{module}\n\ngo 1.22\n\nrequire {path} v1.0.0\n")
    };
    let files = BTreeMap::from([
        (
            "a/go.mod".to_string(),
            go("a", "github.com/Sirupsen/logrus"),
        ),
        (
            "b/go.mod".to_string(),
            go("b", "github.com/sirupsen/logrus"),
        ),
    ]);
    let reported = [
        (
            "a/go.mod",
            "go",
            "github.com/Sirupsen/logrus",
            "v1.0.0",
            None,
        ),
        (
            "b/go.mod",
            "go",
            "github.com/sirupsen/logrus",
            "v1.0.0",
            None,
        ),
    ];
    let branches = named_branches(&files, &reported);
    assert_eq!(branches.len(), 2, "{branches:?}");
    assert_ne!(branches[0], branches[1]);
    for branch in &branches {
        let suffix = branch
            .strip_prefix("patchula/go-go-github-com-sirupsen-logrus-1.x-")
            .unwrap_or_else(|| panic!("{branch}"));
        assert!(
            suffix.len() == 8 && suffix.chars().all(|c| c.is_ascii_hexdigit()),
            "{branch}"
        );
    }
    // The same names on every run, whatever order the files are reported in.
    let mut reversed = reported;
    reversed.reverse();
    assert_eq!(named_branches(&files, &reversed), branches);

    // Groups whose names differ only in case get the same treatment.
    let files = BTreeMap::from([(
        "package.json".to_string(),
        "{\"devDependencies\":{\"eslint\":\"1.0.0\",\"prettier\":\"1.0.0\"}}\n".to_string(),
    )]);
    let reported = [
        ("package.json", "npm", "eslint", "1.0.0", Some("Linters")),
        ("package.json", "npm", "prettier", "1.0.0", Some("linters")),
    ];
    let branches = named_branches(&files, &reported);
    assert_eq!(branches.len(), 2, "{branches:?}");
    assert_ne!(branches[0], branches[1]);
    assert!(
        branches
            .iter()
            .all(|b| b.starts_with("patchula/npm-linters-")
                && b.len() == "patchula/npm-linters-".len() + 8),
        "{branches:?}"
    );
    assert_eq!(named_branches(&files, &reported), branches);
}

/// Bundler, Composer and Poetry lock-only updates, with the lock they start from.
/// Manager, source, files, manifest, package, locked version and ecosystem.
type LockOnlyCase = (
    &'static str,
    &'static str,
    BTreeMap<String, String>,
    &'static str,
    &'static str,
    &'static str,
    Ecosystem,
);
fn lock_only_cases() -> Vec<LockOnlyCase> {
    vec![
        (
            "bundler",
            "rubygems",
            BTreeMap::from([
                (
                    "Gemfile".to_string(),
                    "source \"https://rubygems.org\"\ngem \"rake\", \"~> 13.0\"\n".to_string(),
                ),
                (
                    "Gemfile.lock".to_string(),
                    "GEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.6)\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  rake (~> 13.0)\n".to_string(),
                ),
            ]),
            "Gemfile",
            "rake",
            "13.0.6",
            Ecosystem::Ruby,
        ),
        (
            "composer",
            "packagist",
            BTreeMap::from([
                (
                    "composer.json".to_string(),
                    "{\"require\": {\"psr/log\": \"^3.0\"}}\n".to_string(),
                ),
                (
                    "composer.lock".to_string(),
                    "{\"packages\": [{\"name\": \"psr/log\", \"version\": \"3.0.0\", \"notification-url\": \"https://packagist.org/downloads/\"}]}\n".to_string(),
                ),
            ]),
            "composer.json",
            "psr/log",
            "3.0.0",
            Ecosystem::Php,
        ),
        (
            "pyproject",
            "pypi",
            BTreeMap::from([
                (
                    "pyproject.toml".to_string(),
                    "[project]\nname = \"app\"\ndependencies = [\"six>=1.15\"]\n".to_string(),
                ),
                (
                    "uv.lock".to_string(),
                    "version = 1\n\n[[package]]\nname = \"six\"\nversion = \"1.15.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n".to_string(),
                ),
            ]),
            "pyproject.toml",
            "six",
            "1.15.0",
            Ecosystem::Python,
        ),
        (
            "pyproject",
            "pypi",
            BTreeMap::from([
                (
                    "pyproject.toml".to_string(),
                    "[project]\nname = \"app\"\ndependencies = [\"six>=1.15\"]\n".to_string(),
                ),
                (
                    "poetry.lock".to_string(),
                    "[[package]]\nname = \"six\"\nversion = \"1.15.0\"\n".to_string(),
                ),
            ]),
            "pyproject.toml",
            "six",
            "1.15.0",
            Ecosystem::Python,
        ),
    ]
}

/// One in-range update of a direct dependency, as the report carries it: no
/// `newValue`, because the declaration stays as it is.
fn lock_only_plan(
    manager: &str,
    source: &str,
    files: &BTreeMap<String, String>,
    manifest: &str,
    name: &str,
    current: &str,
    target: &str,
) -> (Plan, Vec<patchula_manager::Dependency>) {
    let (mut plans, dependencies) = lock_only_plans(
        &config(),
        "minor",
        (manager, source),
        files,
        manifest,
        name,
        current,
        target,
    );
    assert_eq!(plans.len(), 1);
    (plans.remove(0), dependencies)
}
#[allow(clippy::too_many_arguments)]
fn lock_only_plans(
    config: &Config,
    kind: &str,
    (manager, source): (&str, &str),
    files: &BTreeMap<String, String>,
    manifest: &str,
    name: &str,
    current: &str,
    target: &str,
) -> (Vec<Plan>, Vec<patchula_manager::Dependency>) {
    let extraction = patchula_manager::Scanner::new(config)
        .unwrap()
        .extract(&patchula_manager::all_read(files))
        .unwrap();
    let dep = extraction
        .dependencies
        .iter()
        .find(|d| d.package == name)
        .unwrap_or_else(|| panic!("{name} not extracted: {:?}", extraction.dependencies));
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": manifest,
        "dependencies": [{
            "manager": manager, "name": dep.name, "package": dep.package,
            "current": {"value": dep.current, "version": dep.resolved, "digest": null},
            "updates": [{"newValue": null, "newVersion": target, "newDigest": null,
                "updateType": kind, "group": null}],
            "metadata": {"source": source, "kinds": ["production"], "locations": []}
        }]
    }]))
    .unwrap();
    let plans = crate::plan(
        &repository,
        &Planning::new(
            config,
            &extraction.dependencies.iter().collect::<Vec<_>>(),
            &snapshot(files),
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert_eq!(current, dep.resolved.as_deref().unwrap());
    (plans, extraction.dependencies)
}

/// The daily refresh carries in-range releases, so only a rule that gives a
/// dependency a group, `""` for none, gets it a PR.
#[test]
fn an_in_range_release_has_its_own_pr_only_when_a_rule_gives_a_group() {
    let (manager, source, files, manifest, package, locked, _) = lock_only_cases().remove(0);
    let plans = |group: Option<&str>| {
        let mut config = config();
        config.defaults.group = group.map(str::to_owned);
        lock_only_plans(
            &config,
            "lockfile",
            (manager, source),
            &files,
            manifest,
            package,
            locked,
            "13.2.1",
        )
        .0
    };
    assert!(plans(None).is_empty());
    for group in ["", "gems"] {
        let own = plans(Some(group));
        assert_eq!(own.len(), 1, "{group}");
        assert_eq!(own[0].action().status, BranchStatus::Planned);
        assert_eq!(own[0].lock_jobs().len(), 1);
    }
}

#[test]
fn an_in_range_release_is_a_lock_only_plan_for_bundler_composer_and_pyproject() {
    for (manager, source, files, manifest, package, locked, ecosystem) in lock_only_cases() {
        // A release inside each declared range: `~> 13.0`, `^3.0` and `>=1.15`.
        let target = match ecosystem {
            Ecosystem::Ruby => "13.2.1",
            Ecosystem::Php => "3.0.2",
            _ => "1.17.0",
        };
        let (plan, dependencies) =
            lock_only_plan(manager, source, &files, manifest, package, locked, target);
        {
            let dep = &dependencies[0];
            let scheme = patchula_versioning::Ecosystem::of(dep.scheme, dep.source);
            assert!(
                scheme
                    .matches(&dep.current, &scheme.parse(target).unwrap())
                    .unwrap(),
                "{manager}: {target} is outside {}",
                dep.current
            );
        }
        assert_eq!(
            plan.action().status,
            BranchStatus::Planned,
            "{manager}: {:?}",
            plan.action()
        );
        assert!(plan.contents().is_empty(), "{manager}");
        assert_eq!(
            plan.action().message,
            format!("chore(deps): update {package} to {target}"),
            "{manager}"
        );
        assert_eq!(
            plan.lock_jobs(),
            [Job {
                ecosystem,
                directory: String::new(),
                scope: Scope::Package {
                    package: dependencies[0].package.clone(),
                    current: Some(locked.into()),
                    target: Some(target.into()),
                },
                exact_version: true,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            }],
            "{manager}"
        );
    }
}

/// With no lockfile committed, the same update has no job and so no branch.
#[test]
fn a_lock_only_update_without_a_committed_lockfile_plans_nothing_to_do() {
    let files = BTreeMap::from([(
        "Gemfile".to_string(),
        "source \"https://rubygems.org\"\ngem \"rake\", \"~> 13.0\"\n".to_string(),
    )]);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    assert_eq!(
        extraction.dependencies[0]
            .proposing()
            .lock
            .locked(extraction.dependencies[0].resolved.as_deref()),
        None
    );
    let update = patchula_report::Update {
        cooldown: None,
        new_value: None,
        new_version: Some("13.2.1".into()),
        new_digest: None,
        update_type: patchula_words::Update::Minor,
        group: None,
        policy: None,
        release_age: None,
        fixes: Vec::new(),
        image: None,
    };
    assert_eq!(
        job(&extraction.dependencies[0], &update, &snapshot(&files)),
        Ok(None)
    );
}

/// A branch that carries a security fix takes that fix's commit prefix, even
/// when another occurrence of the package moves to the same version without
/// needing the fix.
#[test]
fn a_branch_with_a_security_fix_takes_its_commit_prefix() {
    let manifest = |name: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.0\"\n"
        )
    };
    let files = BTreeMap::from([
        ("a/Cargo.toml".to_string(), manifest("a")),
        ("b/Cargo.toml".to_string(), manifest("b")),
    ]);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let update = |prefix: &str, fixes: serde_json::Value| {
        serde_json::json!({"newValue": "=1.40.0", "newVersion": "1.40.0", "newDigest": null,
            "updateType": "minor", "group": null, "fixes": fixes,
            "policy": {"waitHours": 0, "windows": [], "merge": false,
                "labels": ["dependencies"], "commitPrefix": prefix,
                "releaseNotes": true, "bodyNotes": []}})
    };
    let file = |path: &str, update: serde_json::Value| {
        serde_json::json!({"path": path, "dependencies": [{
            "manager": "cargo", "name": "tokio", "package": "tokio",
            "current": {"value": "1.0", "version": null, "digest": null},
            "updates": [update],
            "metadata": {"source": "crates", "kinds": ["production"], "locations": []}
        }]})
    };
    for (vulnerable, plain, expected) in [
        (
            "fix(deps):",
            "chore(deps):",
            "fix(deps): update tokio to 1.40.0 [security]",
        ),
        (
            "fix(deps):",
            "fix(deps):",
            "fix(deps): update tokio to 1.40.0 [security]",
        ),
    ] {
        let mut repository = repo();
        repository.package_files = serde_json::from_value(serde_json::json!([
            file(
                "a/Cargo.toml",
                update(vulnerable, serde_json::json!(["GHSA-test"]))
            ),
            file("b/Cargo.toml", update(plain, serde_json::json!([]))),
        ]))
        .unwrap();
        let plans = crate::plan(
            &repository,
            &Planning::new(
                &config,
                &extraction.dependencies.iter().collect::<Vec<_>>(),
                &snapshot(&files),
            )
            .unwrap(),
            false,
            None,
            monday(),
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(
            plans[0].action().status,
            BranchStatus::Planned,
            "{:?}",
            plans[0].action()
        );
        assert_eq!(plans[0].action().message, expected);
    }
}

fn cargo_change(package: &str, current: &str, version: &str) -> crate::plan::Change {
    crate::plan::Change {
        registry: None,
        source: patchula_words::Source::Crates,
        package: package.into(),
        file: "Cargo.toml".into(),
        current: current.into(),
        current_version: None,
        value: None,
        version: Some(version.into()),
        digest: None,
        kind: patchula_words::Update::Patch,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    }
}

/// One batch item carrying `targets`, as a ticked PR's marker held them.
fn batched(targets: Vec<crate::plan::Change>) -> Vec<crate::batch::Item> {
    vec![crate::batch::Item {
        origin: "o".repeat(64),
        number: None,
        title: "batched".into(),
        targets,
        grouped: false,
        green: None,
    }]
}

/// A lock that already records the target, whatever build metadata its release
/// carries, has nothing left to do: `zstd-sys` 2.1.2 is locked as
/// `2.1.2+zstd.1.5.7`.
#[test]
fn a_batched_lock_only_target_is_complete_once_the_lock_holds_the_release() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nzstd-sys = \"2\"\n"
                .to_string(),
        ),
        (
            "Cargo.lock".to_string(),
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"zstd-sys\"]\n\n[[package]]\nname = \"zstd-sys\"\nversion = \"2.1.2+zstd.1.5.7\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
                .to_string(),
        ),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    assert_eq!(
        dependencies[0].resolved.as_deref(),
        Some("2.1.2+zstd.1.5.7")
    );
    let batch = |version: &str| {
        crate::plan::batch_plan(
            &repo(),
            &Planning::new(
                &config,
                &dependencies.iter().collect::<Vec<_>>(),
                &snapshot(&files),
            )
            .unwrap(),
            batched(vec![cargo_change("zstd-sys", "2", version)]),
            false,
            None,
            monday(),
        )
        .unwrap()
    };
    assert!(batch("2.1.2").is_none());
    assert!(batch("2.1.2+zstd.1.5.7").is_none());
    assert!(batch("2.1.3").is_some());
}

fn cargo_lock(version: &str) -> String {
    format!(
        "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tokio\"]\n\n[[package]]\nname = \"tokio\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
    )
}

/// With no Cargo.lock committed, no update has a lockfile to move; cargo would
/// otherwise generate a lock and publish it.
#[test]
fn a_cargo_update_without_a_committed_lock_has_no_job() {
    let files = BTreeMap::from([(
        "Cargo.toml".to_string(),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1\"\n"
            .to_string(),
    )]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let update = |value: Option<&str>| patchula_report::Update {
        cooldown: None,
        new_value: value.map(Into::into),
        new_version: Some("1.40.0".into()),
        new_digest: None,
        update_type: patchula_words::Update::Minor,
        group: None,
        policy: None,
        release_age: None,
        fixes: Vec::new(),
        image: None,
    };
    let mut with_lock = files.clone();
    with_lock.insert("Cargo.lock".into(), cargo_lock("1.39.0"));
    for value in [None, Some("=1.40.0")] {
        assert_eq!(
            job(&dependencies[0], &update(value), &snapshot(&files)),
            Ok(None)
        );
        assert!(
            job(&dependencies[0], &update(value), &snapshot(&with_lock))
                .unwrap()
                .is_some()
        );
    }
}

/// A PR records each file once, but a workflow can use the same action in
/// several jobs; the batch moves every one of them, as the PR did.
#[test]
fn a_batch_moves_every_declaration_of_a_dependency_in_a_file() {
    let workflow = "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4.1.0\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4.1.0\n  c:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4.1.0\n";
    let files = BTreeMap::from([(".github/workflows/ci.yml".to_string(), workflow.to_string())]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .filter(|d| d.package == "actions/checkout")
        .collect::<Vec<_>>();
    assert_eq!(dependencies.len(), 3, "{dependencies:?}");
    let target = crate::plan::Change {
        registry: None,
        source: dependencies[0].source,
        package: dependencies[0].package.clone(),
        file: ".github/workflows/ci.yml".into(),
        current: dependencies[0].current.clone(),
        current_version: None,
        value: Some("v4.2.0".into()),
        version: Some("4.2.0".into()),
        digest: None,
        kind: patchula_words::Update::Minor,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    };
    let plan = crate::plan::batch_plan(
        &repo(),
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![target]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    let written = &plan.contents()[".github/workflows/ci.yml"];
    assert_eq!(
        written.matches("actions/checkout@v4.2.0").count(),
        3,
        "{written}"
    );
    assert!(!written.contains("@v4.1.0"), "{written}");
}

/// A Pkl release URI writes its version twice. When the file moved on since
/// the PR, the batch still moves both copies, or the URI would name no release.
#[test]
fn a_batch_moves_both_copies_of_a_moved_pkl_release_uri() {
    let uri = |v: &str| {
        format!(
            "amends \"package://github.com/jdx/hk/releases/download/v{v}/hk@{v}#/Config.pkl\"\n"
        )
    };
    let files = BTreeMap::from([("hk.pkl".to_string(), uri("2.10.0"))]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    assert_eq!(dependencies.len(), 2, "{dependencies:?}");
    let target = crate::plan::Change {
        registry: None,
        source: dependencies[0].source,
        package: dependencies[0].package.clone(),
        file: "hk.pkl".into(),
        // The PR moved 2.9.0; the base has since reached 2.10.0.
        current: "2.9.0".into(),
        current_version: None,
        value: Some("2.11.1".into()),
        version: Some("2.11.1".into()),
        digest: None,
        kind: patchula_words::Update::Minor,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    };
    let plan = crate::plan::batch_plan(
        &repo(),
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![target]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    assert_eq!(plan.contents()["hk.pkl"], uri("2.11.1"));
}

/// When the declarations of a package in a file disagree and none still
/// holds the value the PR moved, the batch cannot tell which one the PR
/// meant, so it moves none rather than rewrite another line's declaration.
#[test]
fn a_batch_leaves_disagreeing_declarations_alone() {
    let uri = |v: &str| {
        format!("import \"package://github.com/jdx/hk/releases/download/v{v}/hk@{v}#/X.pkl\"\n")
    };
    let files = BTreeMap::from([("hk.pkl".to_string(), uri("2.8.0") + &uri("2.10.0"))]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    assert_eq!(dependencies.len(), 4, "{dependencies:?}");
    let target = crate::plan::Change {
        registry: None,
        source: dependencies[0].source,
        package: dependencies[0].package.clone(),
        file: "hk.pkl".into(),
        current: "2.9.0".into(),
        current_version: None,
        value: Some("2.11.1".into()),
        version: Some("2.11.1".into()),
        digest: None,
        kind: patchula_words::Update::Minor,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    };
    let plan = crate::plan::batch_plan(
        &repo(),
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![target]),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert!(plan.is_none(), "{:?}", plan.map(|p| p.contents().clone()));
}

/// A batch marker keeps the target but not the cooldown: the reported
/// update that proposed a security fix inside the committed window hands
/// its marker over, so the rebuilt Cargo job keeps `publish_age_allow`
/// where a marker of its own would have dropped it.
#[test]
fn a_batch_keeps_a_security_fixs_cooldown_on_its_job() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.39.0\"\n"
                .to_string(),
        ),
        ("Cargo.lock".to_string(), cargo_lock("1.39.0")),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let mut repo = repo();
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.toml".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "tokio".into(),
            occurrence: None,
            package: "tokio".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("1.39.0".into()),
                version: Some("1.39.0".into()),
                digest: None,
            },
            updates: vec![patchula_report::Update {
                new_value: None,
                new_version: Some("1.40.0".into()),
                new_digest: None,
                update_type: patchula_words::Update::Patch,
                group: None,
                policy: None,
                release_age: None,
                fixes: vec!["GHSA-1".into()],
                image: None,
                cooldown: Some(Box::new(patchula_report::Cooldown {
                    hours: 336,
                    file: ".cargo/config.toml".into(),
                })),
            }],
            metadata: None,
        }],
    });
    let plan = crate::plan::batch_plan(
        &repo,
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![cargo_change("tokio", "1.39.0", "1.40.0")]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    let job = plan
        .lock_jobs()
        .iter()
        .find(|job| job.ecosystem == Ecosystem::Cargo)
        .expect("a Cargo job");
    assert!(job.publish_age_allow, "{job:?}");
}

/// With no committed cooldown, a fix moved into a batch runs Cargo under
/// `security.apply`'s wait (none by default), not the routine 24 hours,
/// so Cargo does not refuse a fix lookup proposed fresh.
#[test]
fn a_batched_fix_waits_only_what_security_apply_says() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.39.0\"\n"
                .to_string(),
        ),
        ("Cargo.lock".to_string(), cargo_lock("1.39.0")),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let mut repo = repo();
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.toml".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "tokio".into(),
            occurrence: None,
            package: "tokio".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("1.39.0".into()),
                version: Some("1.39.0".into()),
                digest: None,
            },
            updates: vec![patchula_report::Update {
                new_value: None,
                new_version: Some("1.40.0".into()),
                new_digest: None,
                update_type: patchula_words::Update::Patch,
                group: None,
                policy: None,
                release_age: None,
                fixes: vec!["GHSA-1".into()],
                image: None,
                cooldown: None,
            }],
            metadata: None,
        }],
    });
    let plan = crate::plan::batch_plan(
        &repo,
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![cargo_change("tokio", "1.39.0", "1.40.0")]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    let job = plan
        .lock_jobs()
        .iter()
        .find(|job| job.ecosystem == Ecosystem::Cargo)
        .expect("a Cargo job");
    assert!(!job.publish_age_allow, "{job:?}");
    assert_eq!(job.wait_hours, 0, "{job:?}");
}

/// A routine update moved into a batch waits as its own kind.
#[test]
fn a_batched_routine_update_keeps_the_routine_wait() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.39.0\"\n"
                .to_string(),
        ),
        ("Cargo.lock".to_string(), cargo_lock("1.39.0")),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let mut repo = repo();
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.toml".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "tokio".into(),
            occurrence: None,
            package: "tokio".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("1.39.0".into()),
                version: Some("1.39.0".into()),
                digest: None,
            },
            updates: vec![patchula_report::Update {
                new_value: None,
                new_version: Some("1.40.0".into()),
                new_digest: None,
                update_type: patchula_words::Update::Patch,
                group: None,
                policy: None,
                release_age: None,
                fixes: vec![],
                image: None,
                cooldown: None,
            }],
            metadata: None,
        }],
    });
    let plan = crate::plan::batch_plan(
        &repo,
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![cargo_change("tokio", "1.39.0", "1.40.0")]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    let job = plan
        .lock_jobs()
        .iter()
        .find(|job| job.ecosystem == Ecosystem::Cargo)
        .expect("a Cargo job");
    assert!(!job.publish_age_allow, "{job:?}");
    assert_eq!(job.wait_hours, 24, "{job:?}");
}

/// A routine update moved into a batch waits as its own kind, not the
/// strictest wait any kind carries: a batched minor under a 720-hour major
/// rule still waits its 24.
#[test]
fn a_batched_minor_waits_as_a_minor_not_the_strictest_kind() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.39.0\"\n"
                .to_string(),
        ),
        ("Cargo.lock".to_string(), cargo_lock("1.39.0")),
    ]);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nrules { new Rule { select { updates { \"major\" } } apply { waitHours = 720 } } }\n"
                .into(),
        )]),
    )
    .unwrap();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let mut repo = repo();
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.toml".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "tokio".into(),
            occurrence: None,
            package: "tokio".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("1.39.0".into()),
                version: Some("1.39.0".into()),
                digest: None,
            },
            updates: vec![patchula_report::Update {
                new_value: None,
                new_version: Some("1.40.0".into()),
                new_digest: None,
                update_type: patchula_words::Update::Minor,
                group: None,
                policy: None,
                release_age: None,
                fixes: vec![],
                image: None,
                cooldown: None,
            }],
            metadata: None,
        }],
    });
    let mut change = cargo_change("tokio", "1.39.0", "1.40.0");
    change.kind = patchula_words::Update::Minor;
    let plan = crate::plan::batch_plan(
        &repo,
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![change]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    let job = plan
        .lock_jobs()
        .iter()
        .find(|job| job.ecosystem == Ecosystem::Cargo)
        .expect("a Cargo job");
    assert!(!job.publish_age_allow, "{job:?}");
    assert_eq!(job.wait_hours, 24, "{job:?}");
}

/// A fix moved into a batch keeps its advisory records: the rebuilt change
/// lists them, so the batch's body shows what it fixes and
/// `SecurityMergeWithoutDelivery` sees a fix it holds.
#[test]
fn a_batched_fix_keeps_its_advisories() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.39.0\"\n"
                .to_string(),
        ),
        ("Cargo.lock".to_string(), cargo_lock("1.39.0")),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let mut repo = repo();
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.toml".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "tokio".into(),
            occurrence: None,
            package: "tokio".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("1.39.0".into()),
                version: Some("1.39.0".into()),
                digest: None,
            },
            updates: vec![patchula_report::Update {
                new_value: None,
                new_version: Some("1.40.0".into()),
                new_digest: None,
                update_type: patchula_words::Update::Patch,
                group: None,
                policy: None,
                release_age: None,
                fixes: vec!["GHSA-1".into()],
                image: None,
                cooldown: None,
            }],
            metadata: Some(patchula_report::DependencyMetadata {
                tag_digests: Default::default(),
                source: patchula_words::Source::Crates,
                kinds: vec![patchula_words::DependencyKind::Production],
                locations: Vec::new(),
                via: Vec::new(),
                held_back: Vec::new(),
                stale: Default::default(),
                lookup: None,
                resolution: None,
                advisories: vec![
                    patchula_report::Advisory {
                        id: "GHSA-1".into(),
                        aliases: vec!["CVE-2026-0001".into()],
                        severity: Some(patchula_words::Severity::High),
                        summary: Some("a flaw".into()),
                        url: "https://osv.dev/GHSA-1".into(),
                        fixed_in: Some("1.40.0".into()),
                    },
                    // An advisory the update does not fix stays off it.
                    patchula_report::Advisory {
                        id: "GHSA-2".into(),
                        aliases: Vec::new(),
                        severity: None,
                        summary: None,
                        url: "https://osv.dev/GHSA-2".into(),
                        fixed_in: None,
                    },
                ],
                image: None,
                credentialed: false,
                deprecated: None,
            }),
        }],
    });
    let plan = crate::plan::batch_plan(
        &repo,
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![cargo_change("tokio", "1.39.0", "1.40.0")]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    let change = plan
        .changes()
        .iter()
        .find(|change| change.package == "tokio")
        .expect("a tokio change");
    assert_eq!(
        change
            .advisories
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["GHSA-1"]
    );
}

/// A lockfile-only package's group holds its fix alone: routine evaluation
/// never sees the advisory's catalog, so no Major joins the branch whose
/// job could not lock it and fail the fix with it.
#[test]
fn a_grouped_branch_with_a_transitive_fix_plans_only_the_fix() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0.0\"\n"
                .to_string(),
        ),
        (
            "Cargo.lock".to_string(),
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"serde\", \"time\"]\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"time\"\nversion = \"0.3.20\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
                .to_string(),
        ),
    ]);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let mut dependencies = extraction.dependencies;
    // The engine pushes a vulnerable lockfile-only package in as a
    // transitive dependency, so its fix can plan a lockfile job.
    dependencies.push(
        extraction
            .locked
            .iter()
            .find(|locked| locked.package == "time")
            .expect("time locked")
            .dependency(),
    );
    let update = |version: &str, fixes: Vec<String>| patchula_report::Update {
        new_value: None,
        new_version: Some(version.into()),
        new_digest: None,
        update_type: patchula_words::Update::Patch,
        group: Some("sec".into()),
        policy: None,
        release_age: None,
        fixes,
        image: None,
        cooldown: None,
    };
    let mut repo = repo();
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.toml".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "serde".into(),
            occurrence: None,
            package: "serde".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("1.0.0".into()),
                version: Some("1.0.0".into()),
                digest: None,
            },
            updates: vec![update("1.0.1", Vec::new())],
            metadata: Some(patchula_report::DependencyMetadata {
                tag_digests: Default::default(),
                source: patchula_words::Source::Crates,
                kinds: vec![patchula_words::DependencyKind::Production],
                locations: Vec::new(),
                via: Vec::new(),
                held_back: Vec::new(),
                stale: Default::default(),
                lookup: None,
                resolution: None,
                advisories: Vec::new(),
                image: None,
                credentialed: false,
                deprecated: None,
            }),
        }],
    });
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.lock".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "time".into(),
            occurrence: None,
            package: "time".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("0.3.20".into()),
                version: Some("0.3.20".into()),
                digest: None,
            },
            updates: vec![update("0.3.23", vec!["RUSTSEC-1".into()])],
            metadata: Some(patchula_report::DependencyMetadata {
                tag_digests: Default::default(),
                source: patchula_words::Source::Crates,
                kinds: vec![patchula_words::DependencyKind::Transitive],
                locations: Vec::new(),
                via: Vec::new(),
                held_back: Vec::new(),
                stale: Default::default(),
                lookup: None,
                resolution: None,
                advisories: vec![patchula_report::Advisory {
                    id: "RUSTSEC-1".into(),
                    aliases: Vec::new(),
                    severity: None,
                    summary: None,
                    url: "https://osv.dev/RUSTSEC-1".into(),
                    fixed_in: Some("0.3.23".into()),
                }],
                image: None,
                credentialed: false,
                deprecated: None,
            }),
        }],
    });
    let plans = crate::plan::plan(
        &repo,
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert_eq!(plans.len(), 1, "{plans:?}");
    let changes = plans[0].changes();
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert!(
        changes
            .iter()
            .all(|change| change.kind != patchula_words::Update::Major),
        "{changes:?}"
    );
    let fix = changes
        .iter()
        .find(|change| change.package == "time")
        .expect("a time change");
    assert_eq!(fix.version.as_deref(), Some("0.3.23"));
    assert!(fix.lock_only(), "{fix:?}");
    assert_eq!(
        fix.advisories
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["RUSTSEC-1"]
    );
}

/// A target the dependency has already moved past is dropped, never written
/// backwards: node 24.22.2 ticked into the batch after a batch took node to
/// 26.13.0 must not take it back down.
#[test]
fn a_batch_drops_a_target_older_than_the_current_version() {
    let files = BTreeMap::from([(
        "mise.toml".to_string(),
        "[tools]\nnode = \"26.13.0\"\n".to_string(),
    )]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let target = |version: &str| crate::plan::Change {
        registry: None,
        source: dependencies[0].source,
        package: dependencies[0].package.clone(),
        file: "mise.toml".into(),
        current: "24.21.0".into(),
        current_version: None,
        value: Some(version.into()),
        version: Some(version.into()),
        digest: None,
        kind: patchula_words::Update::Minor,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    };
    let batch = |version: &str| {
        crate::plan::batch_plan(
            &repo(),
            &Planning::new(
                &config,
                &dependencies.iter().collect::<Vec<_>>(),
                &snapshot(&files),
            )
            .unwrap(),
            batched(vec![target(version)]),
            false,
            None,
            monday(),
        )
        .unwrap()
    };
    assert!(batch("24.22.2").is_none());
    assert!(batch("26.13.0").is_none());
    let newer = batch("26.14.0").expect("a newer target is still batched");
    assert!(newer.contents()["mise.toml"].contains("26.14.0"));
}

/// Supersession reads the lock: a lockfile-only target older than the locked
/// release, and a manifest target behind a ranged declaration's locked release,
/// are both dropped.
#[test]
fn a_batch_measures_targets_against_the_locked_release() {
    let lock = |version: &str| {
        format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tokio\"]\n\n[[package]]\nname = \"tokio\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )
    };
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"^1.40\"\n"
                .to_string(),
        ),
        ("Cargo.lock".to_string(), lock("1.40.0")),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    assert_eq!(dependencies[0].resolved.as_deref(), Some("1.40.0"));
    let batch = |change: crate::plan::Change| {
        crate::plan::batch_plan(
            &repo(),
            &Planning::new(
                &config,
                &dependencies.iter().collect::<Vec<_>>(),
                &snapshot(&files),
            )
            .unwrap(),
            batched(vec![change]),
            false,
            None,
            monday(),
        )
        .unwrap()
    };
    // A lockfile-only target behind the lock.
    assert!(batch(cargo_change("tokio", "^1.40", "1.39.0")).is_none());
    // A ranged declaration names no version; its locked release still counts.
    let mut ranged = cargo_change("tokio", "^1.39", "1.39.0");
    ranged.value = Some("^1.39".into());
    assert!(batch(ranged).is_none());
    // A newer lockfile-only target is still batched.
    assert!(batch(cargo_change("tokio", "^1.40", "1.41.0")).is_some());
}

const NIXPKGS: &str = "1111111111111111111111111111111111111111";
const MOVED: &str = "9999999999999999999999999999999999999999";
/// The inputs `flake.nix` declares for `flake_lock(true)`: `private` is the
/// ssh input the lock already refuses.
fn flake_lock(private: bool) -> String {
    let private_node = r#""private":{"locked":{"lastModified":5,"narHash":"sha256-g","rev":"5555555555555555555555555555555555555555","type":"git","url":"ssh://git@example.com/private.git"},"original":{"type":"git","url":"ssh://git@example.com/private.git"}},"#;
    format!(
        r#"{{"nodes":{{"nixpkgs":{{"locked":{{"lastModified":1,"narHash":"sha256-a","owner":"NixOS","repo":"nixpkgs","rev":"{NIXPKGS}","type":"github"}},"original":{{"owner":"NixOS","ref":"nixos-unstable","repo":"nixpkgs","type":"github"}}}},{}"root":{{"inputs":{{"nixpkgs":"nixpkgs"{}}}}}}},"root":"root","version":7}}
"#,
        if private { private_node } else { "" },
        if private {
            r#","private":"private""#
        } else {
            ""
        },
    )
}

/// A dependency as extraction would report it, for `job()` dispatch cases.
fn mkdep(manager: Manager, file: &str, kind: patchula_words::DependencyKind) -> Dependency {
    Dependency {
        cooldown: None,
        manager,
        file: file.into(),
        location: patchula_manager::Location {
            start: 0,
            end: 1,
            line: 1,
            column: 1,
            pointer: String::new(),
        },
        form: patchula_manager::EditForm::Scalar(patchula_manager::Syntax::Json),
        name: "dep".into(),
        package: "dep".into(),
        kind,
        current: "1.0.0".into(),
        resolved: Some("1.0.0".into()),
        digest: None,
        source: Source::Npm,
        scheme: patchula_words::Scheme::Semver,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }
}
fn update() -> Update {
    Update {
        new_value: Some("1.2.0".into()),
        new_version: Some("1.2.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"minor"})).unwrap()
    }
}

/// `job()` places each manager's lock work on the lockfile it owns — NuGet's
/// beside the project, Gradle's wrapper at its properties file, Go's and
/// Terraform's at the manifest — and refuses or skips what it cannot do.
#[test]
fn jobs_find_each_managers_lockfile_root() {
    let mkfiles = |paths: &[&str]| {
        snapshot(
            &paths
                .iter()
                .map(|p| (p.to_string(), "x".to_string()))
                .collect(),
        )
    };
    // APM's lock sits beside apm.yml; without it there is no work.
    let d = mkdep(
        Manager::Apm,
        "apm.yml",
        patchula_words::DependencyKind::Production,
    );
    assert_eq!(
        job(&d, &update(), &mkfiles(&["apm.yml", "apm.lock.yaml"]))
            .unwrap()
            .map(|j| (j.ecosystem, j.directory)),
        Some((Ecosystem::Apm, String::new()))
    );
    assert!(
        job(&d, &update(), &mkfiles(&["apm.yml"]))
            .unwrap()
            .is_none()
    );
    // NuGet restores the directory holding locks below the manifest.
    let d = mkdep(
        Manager::Nuget,
        "src/app.csproj",
        patchula_words::DependencyKind::Production,
    );
    let locked = job(
        &d,
        &update(),
        &mkfiles(&["src/app.csproj", "src/packages.lock.json"]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(locked.ecosystem, Ecosystem::Dotnet);
    assert_eq!(locked.directory, "src");
    assert_eq!(locked.package(), None, "a directory job moves no package");
    for snap in [
        mkfiles(&["src/app.csproj"]),
        mkfiles(&["src/app.csproj", "obj/project.assets.json"]),
    ] {
        assert!(job(&d, &update(), &snap).unwrap().is_none(), "{snap:?}");
    }
    // Tool manifests and dotnet's local tool manifest never produce a job.
    let toolchain = mkdep(
        Manager::Nuget,
        "src/app.csproj",
        patchula_words::DependencyKind::Toolchain,
    );
    let snap = mkfiles(&["src/app.csproj", "src/packages.lock.json"]);
    assert!(job(&toolchain, &update(), &snap).unwrap().is_none());
    let tools = mkdep(
        Manager::Nuget,
        "src/dotnet-tools.json",
        patchula_words::DependencyKind::Production,
    );
    assert!(job(&tools, &update(), &snap).unwrap().is_none());
    // The wrapper properties file is Gradle's only regenerable work.
    let d = mkdep(
        Manager::Gradle,
        "gradle/wrapper/gradle-wrapper.properties",
        patchula_words::DependencyKind::Production,
    );
    let wrapper = job(
        &d,
        &update(),
        &mkfiles(&["gradle/wrapper/gradle-wrapper.properties"]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(wrapper.ecosystem, Ecosystem::GradleWrapper);
    assert_eq!(wrapper.directory, "gradle/wrapper");
    // Dependency locking needs the build itself; a committed gradle.lockfile
    // holds the update instead of planning a job.
    let d = mkdep(
        Manager::Gradle,
        "app/build.gradle.kts",
        patchula_words::DependencyKind::Production,
    );
    let error = job(
        &d,
        &update(),
        &mkfiles(&["app/build.gradle.kts", "gradle.lockfile"]),
    )
    .unwrap_err();
    assert!(error.contains("unsupported lockfile format"), "{error}");
    assert!(
        job(&d, &update(), &mkfiles(&["app/build.gradle.kts"]))
            .unwrap()
            .is_none()
    );
    // Go and Terraform modules lock beside their manifests.
    let d = mkdep(
        Manager::Go,
        "go.mod",
        patchula_words::DependencyKind::Production,
    );
    let jobbed = job(&d, &update(), &mkfiles(&["go.mod"])).unwrap().unwrap();
    assert_eq!(
        (jobbed.ecosystem, jobbed.directory.as_str()),
        (Ecosystem::Go, "")
    );
    let mut d = mkdep(
        Manager::Terraform,
        "main.tf",
        patchula_words::DependencyKind::Production,
    );
    d.source = Source::Terraform;
    let jobbed = job(&d, &update(), &mkfiles(&["main.tf"])).unwrap().unwrap();
    assert_eq!(
        (jobbed.ecosystem, jobbed.directory.as_str()),
        (Ecosystem::Terraform, "")
    );
    d.source = Source::Npm;
    assert!(
        job(&d, &update(), &mkfiles(&["main.tf"]))
            .unwrap()
            .is_none()
    );
}

mod goldens {
    //! Frozen bytes the lockfile split must not move: `Job`'s serde shape and
    //! `BTreeSet` order, the built-plan fingerprint recipe, the maintenance
    //! fingerprint and `update_key` that reach the PR ownership marker, and
    //! the report reasons `job()` errors and generation failures produce.
    use super::*;

    /// `Job` serializes every ecosystem and both scope shapes as the flat
    /// wire layout it always had, and reads back the same.
    #[test]
    fn job_serde_is_frozen_for_every_ecosystem_and_scope() {
        const ECOSYSTEMS: &[(Ecosystem, &str)] = &[
            (Ecosystem::Node, "Node"),
            (Ecosystem::Cargo, "Cargo"),
            (Ecosystem::Go, "Go"),
            (Ecosystem::Terraform, "Terraform"),
            (Ecosystem::Mise, "Mise"),
            (Ecosystem::Python, "Python"),
            (Ecosystem::GradleWrapper, "GradleWrapper"),
            (Ecosystem::Dotnet, "Dotnet"),
            (Ecosystem::Ruby, "Ruby"),
            (Ecosystem::Php, "Php"),
            (Ecosystem::Nix, "Nix"),
            (Ecosystem::Apm, "Apm"),
        ];
        for &(ecosystem, name) in ECOSYSTEMS {
            let directory = Job {
                ecosystem,
                directory: "web".into(),
                scope: Scope::Directory,
                exact_version: false,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            };
            let json = serde_json::to_string(&directory).unwrap();
            assert_eq!(
                json,
                format!(
                    r#"{{"ecosystem":"{name}","directory":"web","package":null,"current":null,"target":null,"lock_only":false,"publish_age_allow":false,"wait_hours":0}}"#
                ),
                "{name} directory job"
            );
            let targeted = Job {
                ecosystem,
                directory: "web".into(),
                scope: Scope::Package {
                    package: "left-pad".into(),
                    current: Some("1.0.0".into()),
                    target: Some("1.2.0".into()),
                },
                exact_version: true,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            };
            let json = serde_json::to_string(&targeted).unwrap();
            assert_eq!(
                json,
                format!(
                    r#"{{"ecosystem":"{name}","directory":"web","package":"left-pad","current":"1.0.0","target":"1.2.0","lock_only":true,"publish_age_allow":false,"wait_hours":0}}"#
                ),
                "{name} package job"
            );
        }
        // The package scope's optional fields serialize as null, and a
        // directory job honors `exact_version`.
        for (job, expected) in [
            (
                Job {
                    ecosystem: Ecosystem::Node,
                    directory: String::new(),
                    scope: Scope::Package {
                        package: "p".into(),
                        current: None,
                        target: None,
                    },
                    exact_version: false,
                    request: None,
                    publish_age_allow: false,
                    wait_hours: 0,
                    redirected: Default::default(),
                    lockfile: None,
                },
                r#"{"ecosystem":"Node","directory":"","package":"p","current":null,"target":null,"lock_only":false,"publish_age_allow":false,"wait_hours":0}"#,
            ),
            (
                Job {
                    ecosystem: Ecosystem::Node,
                    directory: String::new(),
                    scope: Scope::Package {
                        package: "p".into(),
                        current: Some("1.0.0".into()),
                        target: None,
                    },
                    exact_version: false,
                    request: None,
                    publish_age_allow: false,
                    wait_hours: 0,
                    redirected: Default::default(),
                    lockfile: None,
                },
                r#"{"ecosystem":"Node","directory":"","package":"p","current":"1.0.0","target":null,"lock_only":false,"publish_age_allow":false,"wait_hours":0}"#,
            ),
            (
                Job {
                    ecosystem: Ecosystem::Node,
                    directory: String::new(),
                    scope: Scope::Package {
                        package: "p".into(),
                        current: None,
                        target: Some("2.0.0".into()),
                    },
                    exact_version: false,
                    request: None,
                    publish_age_allow: false,
                    wait_hours: 0,
                    redirected: Default::default(),
                    lockfile: None,
                },
                r#"{"ecosystem":"Node","directory":"","package":"p","current":null,"target":"2.0.0","lock_only":false,"publish_age_allow":false,"wait_hours":0}"#,
            ),
            (
                Job {
                    ecosystem: Ecosystem::Node,
                    directory: String::new(),
                    scope: Scope::Directory,
                    exact_version: true,
                    request: None,
                    publish_age_allow: false,
                    wait_hours: 0,
                    redirected: Default::default(),
                    lockfile: None,
                },
                r#"{"ecosystem":"Node","directory":"","package":null,"current":null,"target":null,"lock_only":true,"publish_age_allow":false,"wait_hours":0}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&job).unwrap(), expected);
        }
    }

    /// The derived `Ord` orders a mixed job set by ecosystem, directory,
    /// scope then `exact_version`; the serialized set keeps that order.
    #[test]
    fn a_job_set_serializes_in_ord_order() {
        let jobs = [
            Job {
                ecosystem: Ecosystem::Apm,
                directory: "b".into(),
                scope: Scope::Directory,
                exact_version: false,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
            Job {
                ecosystem: Ecosystem::Cargo,
                directory: String::new(),
                scope: Scope::Package {
                    package: "z".into(),
                    current: None,
                    target: Some("2.0.0".into()),
                },
                exact_version: true,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
            Job {
                ecosystem: Ecosystem::Node,
                directory: String::new(),
                scope: Scope::Directory,
                exact_version: false,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
            Job {
                ecosystem: Ecosystem::Cargo,
                directory: String::new(),
                scope: Scope::Package {
                    package: "a".into(),
                    current: Some("1.0.0".into()),
                    target: Some("2.0.0".into()),
                },
                exact_version: false,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
            Job {
                ecosystem: Ecosystem::Cargo,
                directory: "sub".into(),
                scope: Scope::Directory,
                exact_version: false,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
            Job {
                ecosystem: Ecosystem::Nix,
                directory: "f".into(),
                scope: Scope::Package {
                    package: "nixpkgs".into(),
                    current: Some("old".into()),
                    target: Some("new".into()),
                },
                exact_version: false,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
            Job {
                ecosystem: Ecosystem::Php,
                directory: String::new(),
                scope: Scope::Directory,
                exact_version: true,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
        ];
        let set: BTreeSet<Job> = jobs.into_iter().collect();
        assert_eq!(
            serde_json::to_string(&set).unwrap(),
            r#"[{"ecosystem":"Node","directory":"","package":null,"current":null,"target":null,"lock_only":false,"publish_age_allow":false,"wait_hours":0},{"ecosystem":"Cargo","directory":"","package":"a","current":"1.0.0","target":"2.0.0","lock_only":false,"publish_age_allow":false,"wait_hours":0},{"ecosystem":"Cargo","directory":"","package":"z","current":null,"target":"2.0.0","lock_only":true,"publish_age_allow":false,"wait_hours":0},{"ecosystem":"Cargo","directory":"sub","package":null,"current":null,"target":null,"lock_only":false,"publish_age_allow":false,"wait_hours":0},{"ecosystem":"Php","directory":"","package":null,"current":null,"target":null,"lock_only":true,"publish_age_allow":false,"wait_hours":0},{"ecosystem":"Nix","directory":"f","package":"nixpkgs","current":"old","target":"new","lock_only":false,"publish_age_allow":false,"wait_hours":0},{"ecosystem":"Apm","directory":"b","package":null,"current":null,"target":null,"lock_only":false,"publish_age_allow":false,"wait_hours":0}]"#
        );
    }

    /// The built-stage fingerprint hashes contents, message, the pending
    /// flag and the serialized jobs; the jobs inside it are `Job` serde.
    #[test]
    fn the_built_plan_fingerprint_is_frozen() {
        let contents = BTreeMap::from([("Cargo.toml".to_owned(), "new".to_owned())]);
        let jobs = [
            Job {
                ecosystem: Ecosystem::Cargo,
                directory: String::new(),
                scope: Scope::Package {
                    package: "tokio".into(),
                    current: Some("1.39.0".into()),
                    target: Some("1.40.0".into()),
                },
                exact_version: true,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
            Job {
                ecosystem: Ecosystem::Node,
                directory: String::new(),
                scope: Scope::Directory,
                exact_version: false,
                request: None,
                publish_age_allow: false,
                wait_hours: 0,
                redirected: Default::default(),
                lockfile: None,
            },
        ];
        let built = fingerprint(FingerprintStage::Built {
            contents: &contents,
            message: "chore(deps): update tokio to 1.40.0",
            lockfile_pending: false,
            lock_jobs: &jobs,
        });
        assert_eq!(
            built,
            "4205caa57f71901465d28ea1747d5eb379e3095bed2b2e66db0e9848c119cc9b"
        );
    }

    /// The maintenance plan's fingerprint covers the ISO week, the claimed
    /// job set and the lockfiles config; `update_key` hashes it into the PR
    /// ownership marker. Both are pinned for fixed inputs.
    #[test]
    fn the_maintenance_fingerprint_and_update_key_are_frozen() {
        let files = BTreeMap::from([
            (
                "package.json".to_string(),
                "{\"name\":\"app\"}\n".to_string(),
            ),
            ("package-lock.json".to_string(), "{}\n".to_string()),
            ("Cargo.lock".to_string(), "version = 4\n".to_string()),
            (
                "Gemfile".to_string(),
                "source \"https://rubygems.org\"\n".to_string(),
            ),
            ("Gemfile.lock".to_string(), "GEM\n".to_string()),
            ("composer.json".to_string(), "{}\n".to_string()),
            ("composer.lock".to_string(), "{}\n".to_string()),
            (
                "pyproject.toml".to_string(),
                "[project]\nname = \"app\"\n".to_string(),
            ),
            ("poetry.lock".to_string(), "[[package]]\n".to_string()),
            ("go.mod".to_string(), "module example.com/app\n".to_string()),
            ("go.sum".to_string(), "\n".to_string()),
            ("flake.nix".to_string(), "{ }\n".to_string()),
            ("flake.lock".to_string(), "{}\n".to_string()),
            ("mise.toml".to_string(), "[tools]\n".to_string()),
            ("mise.lock".to_string(), "{}\n".to_string()),
            ("apm.yml".to_string(), "name: app\n".to_string()),
            (
                "apm.lock.yaml".to_string(),
                "lockfile_version: '1'\n".to_string(),
            ),
            ("app.csproj".to_string(), "<Project/>\n".to_string()),
            ("packages.lock.json".to_string(), "{}\n".to_string()),
            ("main.tf".to_string(), "terraform {}\n".to_string()),
            (".terraform.lock.hcl".to_string(), "# lock\n".to_string()),
        ]);
        let plan = maintenance(
            &repo(),
            &Planning::new(&config(), &[], &snapshot(&files)).unwrap(),
            None,
            monday(),
            None,
            &Default::default(),
        )
        .unwrap()
        .unwrap();
        assert!(plan.is_maintenance());
        assert_eq!(
            plan.fingerprint(),
            "e25d310afeda916b3a11e86ac84e63bc89e69db4d0ee2fc094150b292a5b27a5"
        );
        assert_eq!(plan.input_fingerprint(), plan.fingerprint());
        assert_eq!(
            plan.identity(),
            "066510027b40697776d9e4eddb977f9302a2e648de2f0d4c8371579d1b1f94f4"
        );
        assert_eq!(
            plan.update_key(),
            "1aabdb36cdc284765fe61fbc49188414daf4dc4545e75d1435d0d75630c87154"
        );
    }

    /// An update plan's `update_key` — the hash the PR ownership marker
    /// carries for the branch and its targets — is pinned for fixed inputs.
    #[test]
    fn an_update_plans_update_key_is_frozen() {
        let config = config();
        let evaluator = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
        let files = BTreeMap::from([(
            "package.json".to_string(),
            "{\"dependencies\":{\"dep\":\"1.0.0\"}}\n".to_string(),
        )]);
        let dep = mkdep(
            Manager::Npm,
            "package.json",
            patchula_words::DependencyKind::Production,
        );
        let update = update();
        let plan = build(
            &repo(),
            &config,
            &evaluator,
            &snapshot(&files),
            false,
            None,
            monday(),
            "golden",
            "patchula/golden".into(),
            &[Item {
                dep: &dep,
                update: &update,
                current_version: None,
                advisories: &[],
                via: &[],
                deprecated: None,
            }],
            Kind::Update,
        )
        .unwrap();
        assert_eq!(
            plan.update_key(),
            "15b8ee4e4771104763996d169c7b732b4a162bf1fa7fc90f5c7737972d3872f3"
        );
    }

    /// The batch plan's fingerprint — the built-stage hash the trailer and
    /// the write receipts carry — and its `update_key` are pinned for fixed
    /// inputs.
    #[test]
    fn a_batch_plans_fingerprint_and_update_key_are_frozen() {
        let workflow = "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4.1.0\n";
        let files =
            BTreeMap::from([(".github/workflows/ci.yml".to_string(), workflow.to_string())]);
        let config = config();
        let dependencies = patchula_manager::Scanner::new(&config)
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap()
            .dependencies
            .into_iter()
            .filter(|d| d.package == "actions/checkout")
            .collect::<Vec<_>>();
        let target = crate::plan::Change {
            registry: None,
            source: dependencies[0].source,
            package: dependencies[0].package.clone(),
            file: ".github/workflows/ci.yml".into(),
            current: dependencies[0].current.clone(),
            current_version: None,
            value: Some("v4.2.0".into()),
            version: Some("4.2.0".into()),
            digest: None,
            kind: patchula_words::Update::Minor,
            merge: false,
            labels: Vec::new(),
            release_notes: false,
            body_notes: Vec::new(),
            advisories: Vec::new(),
            image: None,
            via: Vec::new(),
            deprecated: None,
        };
        let plan = crate::plan::batch_plan(
            &repo(),
            &Planning::new(
                &config,
                &dependencies.iter().collect::<Vec<_>>(),
                &snapshot(&files),
            )
            .unwrap(),
            batched(vec![target]),
            false,
            None,
            monday(),
        )
        .unwrap()
        .expect("a batch plan");
        assert_eq!(
            plan.fingerprint(),
            "7b4481e59fd80abacc94f9b8e9d0b1b9ebd8c3bf8a67730a9565d72d36389f34"
        );
        assert_eq!(
            plan.update_key(),
            "e6336e6849029ee6bc95f8f5ce7751b009895228b45b809be41efab34a8cb9f8"
        );
    }

    /// Every `job()` error reaches the report as the pending reason the
    /// branch is held with, naming the lockfile it could not handle.
    #[test]
    fn lockfile_job_errors_reach_the_report_pending() {
        let config = config();
        let evaluator = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
        let update = Update {
            cooldown: None,
            new_value: None,
            new_version: Some("2.0.0".into()),
            new_digest: None,
            update_type: UpdateKind::Minor,
            group: None,
            policy: None,
            release_age: None,
            fixes: vec![],
            image: None,
        };
        let plan_for = |files: &BTreeMap<String, String>, dep: &Dependency| {
            build(
                &repo(),
                &config,
                &evaluator,
                &snapshot(files),
                false,
                None,
                monday(),
                "golden",
                "patchula/golden".into(),
                &[Item {
                    dep,
                    update: &update,
                    current_version: None,
                    advisories: &[],
                    via: &[],
                    deprecated: None,
                }],
                Kind::Update,
            )
            .unwrap()
        };
        for (files, dep, error) in [
            (
                BTreeMap::from([
                    ("package.json".to_string(), "{}\n".to_string()),
                    ("bun.lockb".to_string(), "x".to_string()),
                ]),
                mkdep(
                    Manager::Npm,
                    "package.json",
                    patchula_words::DependencyKind::Production,
                ),
                "unsupported lockfile format",
            ),
            (
                BTreeMap::from([
                    (
                        "app/build.gradle.kts".to_string(),
                        "plugins {}\n".to_string(),
                    ),
                    ("gradle.lockfile".to_string(), "# lock\n".to_string()),
                ]),
                mkdep(
                    Manager::Gradle,
                    "app/build.gradle.kts",
                    patchula_words::DependencyKind::Production,
                ),
                "unsupported lockfile format: gradle.lockfile",
            ),
            (
                BTreeMap::from([
                    (
                        "pyproject.toml".to_string(),
                        "[project]\nname = 'app'\n".to_string(),
                    ),
                    ("Pipfile.lock".to_string(), "{}\n".to_string()),
                ]),
                mkdep(
                    Manager::Pyproject,
                    "pyproject.toml",
                    patchula_words::DependencyKind::Production,
                ),
                contract::PIPFILE_LOCK_REFUSED,
            ),
        ] {
            let plan = plan_for(&files, &dep);
            let expected = format!(
                "lockfile pending: {error}; --allow-lockfile-pending permits manifest-only testing"
            );
            assert_eq!(plan.action().status, BranchStatus::Skipped, "{error}");
            assert_eq!(
                plan.action().reason.as_deref(),
                Some(expected.as_str()),
                "{error}"
            );
            assert!(plan.action().lockfile_pending, "{error}");
        }
    }

    /// A plan whose lockfile jobs fail for several reasons is held naming
    /// every one, each once, however many updates hit it.
    #[test]
    fn every_distinct_lockfile_job_error_reaches_the_pending_reason() {
        let config = config();
        let evaluator = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
        let update = Update {
            cooldown: None,
            new_value: None,
            new_version: Some("2.0.0".into()),
            new_digest: None,
            update_type: UpdateKind::Minor,
            group: None,
            policy: None,
            release_age: None,
            fixes: vec![],
            image: None,
        };
        let files = BTreeMap::from([
            ("Chart.yaml".to_string(), "dependencies: []\n".to_string()),
            ("Chart.lock".to_string(), "dependencies: []\n".to_string()),
            ("charts/sub-1.0.0.tgz".to_string(), String::new()),
            (
                "pyproject.toml".to_string(),
                "[project]\nname = 'app'\n".to_string(),
            ),
            ("Pipfile.lock".to_string(), "{}\n".to_string()),
        ]);
        let chart = |name: &str| {
            let mut dep = mkdep(
                Manager::Helm,
                "Chart.yaml",
                patchula_words::DependencyKind::Production,
            );
            dep.name = name.into();
            dep.package = name.into();
            dep
        };
        let (first, second) = (chart("first"), chart("second"));
        let python = mkdep(
            Manager::Pyproject,
            "pyproject.toml",
            patchula_words::DependencyKind::Production,
        );
        let item = |dep| Item {
            dep,
            update: &update,
            current_version: None,
            advisories: &[],
            via: &[],
            deprecated: None,
        };
        let plan = build(
            &repo(),
            &config,
            &evaluator,
            &snapshot(&files),
            false,
            None,
            monday(),
            "golden",
            "patchula/golden".into(),
            &[item(&first), item(&python), item(&second)],
            Kind::Update,
        )
        .unwrap();
        assert_eq!(plan.action().status, BranchStatus::Skipped);
        assert!(plan.action().lockfile_pending);
        let reason = plan.action().reason.as_deref().unwrap();
        for cause in [
            "charts/sub-1.0.0.tgz is a committed chart archive",
            "Pipfile.lock is not regenerated",
        ] {
            assert_eq!(reason.matches(cause).count(), 1, "{reason}");
        }
    }

    /// An in-repository composite is planned against actions.lock from the
    /// contents: an Actions job when a listed workflow calls it through
    /// `$/`, none for a `./` composite, and a hold naming the cause when a
    /// listed workflow cannot be read to tell.
    #[test]
    fn a_composite_bump_plans_the_actions_job_only_for_self_repository_callers() {
        let config = config();
        let evaluator = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
        let update = Update {
            cooldown: None,
            new_value: Some("v6.1.0".into()),
            new_version: Some("v6.1.0".into()),
            new_digest: Some("b".repeat(40)),
            update_type: UpdateKind::Minor,
            group: None,
            policy: None,
            release_age: None,
            fixes: vec![],
            image: None,
        };
        let plan_for = |workflow: &str, extra: Option<(&str, &str)>| {
            let mut files = BTreeMap::from([
                (
                    ".github/workflows/ci.yml".to_string(),
                    format!("on: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: {workflow}\n"),
                ),
                (
                    ".github/actions/setup/action.yml".to_string(),
                    format!("name: setup\nruns:\n  using: composite\n  steps:\n    - uses: actions/setup-node@{} # v6.0.0\n", "a".repeat(40)),
                ),
                (
                    ".github/workflows/actions.lock".to_string(),
                    "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml': []\n    '.github/workflows/other.yml': []\ndependencies: {}\n".to_string(),
                ),
            ]);
            if let Some((path, text)) = extra {
                files.insert(path.into(), text.into());
            }
            let dep = patchula_manager::Scanner::new(&config)
                .unwrap()
                .extract(&patchula_manager::all_read(&files))
                .unwrap()
                .dependencies
                .into_iter()
                .find(|dep| dep.package == "actions/setup-node")
                .unwrap();
            build(
                &repo(),
                &config,
                &evaluator,
                &snapshot(&files),
                false,
                None,
                monday(),
                "golden",
                "patchula/golden".into(),
                &[Item {
                    dep: &dep,
                    update: &update,
                    current_version: None,
                    advisories: &[],
                    via: &[],
                    deprecated: None,
                }],
                Kind::Update,
            )
            .unwrap()
        };
        let called = plan_for("$/.github/actions/setup", None);
        assert_eq!(
            called.action().status,
            BranchStatus::Planned,
            "{:?}",
            called.action()
        );
        assert_eq!(
            called
                .lock_jobs()
                .iter()
                .map(|job| job.ecosystem)
                .collect::<Vec<_>>(),
            [Ecosystem::Actions]
        );
        let local = plan_for("./.github/actions/setup", None);
        assert_eq!(
            local.action().status,
            BranchStatus::Planned,
            "{:?}",
            local.action()
        );
        assert!(local.lock_jobs().is_empty());
        let unknown = plan_for(
            "./.github/actions/setup",
            Some((".github/workflows/other.yml", "jobs: [\n")),
        );
        assert_ne!(unknown.action().status, BranchStatus::Planned);
        assert!(
            unknown
                .action()
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("other.yml does not parse")),
            "{:?}",
            unknown.action()
        );
    }

    /// A failed generation reports `lockfile generation failed: …` with the
    /// tool's context or the plain reason, whichever `Error` carries.
    #[test]
    fn a_lockfile_generation_failure_reason_is_frozen() {
        let action = || BranchAction {
            repository: "demo/app".into(),
            branch: "patchula/x".into(),
            base_commit: "a".repeat(40),
            status: BranchStatus::Planned,
            reason: None,
            message: "m".into(),
            previous_commit: None,
            commit: None,
            verified: None,
            lockfile_pending: false,
            files: Vec::new(),
        };
        let mut plan = testing::Draft::new(action()).build();
        plan.lockfiles_failed(patchula_lockfiles::Failure::Text(
            "the fixture failed".into(),
        ));
        assert_eq!(plan.action().status, BranchStatus::Error);
        assert_eq!(
            plan.action().reason.as_deref(),
            Some("lockfile generation failed: the fixture failed")
        );
        let mut plan = testing::Draft::new(action()).build();
        plan.lockfiles_failed(patchula_lockfiles::Failure::Tool {
            context: "cargo".into(),
            failure: patchula_process::Failure::Io("disk full".into()),
        });
        assert_eq!(
            plan.action().reason.as_deref(),
            Some("lockfile generation failed: cargo: disk full")
        );
    }
}

/// A config whose one rule's `current` filter is an invalid Cargo
/// requirement: evaluating it on a crates.io dependency is a rule error.
fn broken_current_rule() -> Config {
    patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nrules { new Rule { select { current = \"semver:>>1\" } apply { waitHours = 72 } } }\n"
                .into(),
        )]),
    )
    .unwrap()
}
fn tokio_files() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.39.0\"\n"
                .to_string(),
        ),
        ("Cargo.lock".to_string(), cargo_lock("1.39.0")),
    ])
}

/// A batched Cargo update whose wait the rules cannot evaluate holds the
/// branch with the rule error, and never runs Cargo with a wait of 0.
#[test]
fn a_rule_error_holds_a_batched_cargo_job() {
    let files = tokio_files();
    let config = broken_current_rule();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let mut repo = repo();
    repo.package_files.push(patchula_report::PackageFile {
        path: "Cargo.toml".into(),
        dependencies: vec![patchula_report::Dependency {
            manager: patchula_words::Manager::Cargo,
            name: "tokio".into(),
            occurrence: None,
            package: "tokio".into(),
            registry: None,
            current: patchula_report::Current {
                value: Some("1.39.0".into()),
                version: Some("1.39.0".into()),
                digest: None,
            },
            updates: vec![patchula_report::Update {
                new_value: None,
                new_version: Some("1.40.0".into()),
                new_digest: None,
                update_type: patchula_words::Update::Patch,
                group: None,
                policy: None,
                release_age: None,
                fixes: vec![],
                image: None,
                cooldown: None,
            }],
            metadata: None,
        }],
    });
    let plan = crate::plan::batch_plan(
        &repo,
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![cargo_change("tokio", "1.39.0", "1.40.0")]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    assert_eq!(plan.action().status, BranchStatus::Skipped);
    let reason = plan.action().reason.as_deref().unwrap_or_default();
    assert!(reason.starts_with("tokio: "), "{reason}");
    assert!(
        plan.lock_jobs()
            .iter()
            .all(|job| job.ecosystem != Ecosystem::Cargo),
        "{:?}",
        plan.lock_jobs()
    );
}

/// Lockfile maintenance whose Cargo wait the rules cannot evaluate is held
/// with the rule error rather than relocking under a wait of 0.
#[test]
fn a_rule_error_holds_lockfile_maintenance() {
    let files = tokio_files();
    let config = broken_current_rule();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let plan = maintenance(
        &repo(),
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        None,
        monday(),
        None,
        &Default::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.action().status, BranchStatus::Skipped);
    let reason = plan.action().reason.as_deref().unwrap_or_default();
    assert_eq!(reason, "tokio: invalid version or requirement: >>1");
}

/// Plans for `files`, each extracted dependency, inherited references
/// included, proposed by lookup against a catalog of `versions`.
fn proposed_plans(
    config: &Config,
    files: &BTreeMap<String, String>,
    versions: &[&str],
) -> Vec<Plan> {
    let dependencies = patchula_manager::Scanner::new(config)
        .unwrap()
        .extract(&patchula_manager::all_read(files))
        .unwrap()
        .dependencies;
    let evaluator = patchula_lookup::Evaluator::new(
        config,
        patchula_lookup::Context {
            dependencies: dependencies.iter().collect(),
            ..Default::default()
        },
    )
    .unwrap();
    let catalog = patchula_datasource::Catalog {
        versions: versions
            .iter()
            .map(|v| patchula_datasource::Version {
                version: (*v).into(),
                published_at: None,
                digest: None,
                deprecated: false,
                yanked: false,
                prerelease: false,
                unchecked: false,
                pending: false,
            })
            .collect(),
        dist_tags: Default::default(),
        ..Default::default()
    };
    let mut package_files = BTreeMap::<&str, Vec<serde_json::Value>>::new();
    for dep in &dependencies {
        // An inherited reference rides its root entry whatever lookup
        // proposed for it, so a rule only it selects may fail to evaluate.
        let updates = match &dep.form {
            patchula_manager::EditForm::Inherited { .. } => {
                evaluator.propose(dep, &catalog).unwrap_or_default()
            }
            _ => evaluator.propose(dep, &catalog).unwrap(),
        };
        package_files
            .entry(&dep.file)
            .or_default()
            .push(serde_json::json!({
                "manager": dep.manager, "name": dep.name, "package": dep.package,
                "current": {"value": dep.current, "version": dep.resolved.as_deref().unwrap_or(&dep.current), "digest": null},
                "updates": updates,
            }));
    }
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::Value::Array(
        package_files
            .into_iter()
            .map(|(path, dependencies)| serde_json::json!({"path": path, "dependencies": dependencies}))
            .collect(),
    ))
    .unwrap();
    crate::plan(
        &repository,
        &Planning::new(
            config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(files),
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap()
}
/// A Cargo workspace whose root declares `serde = "1.0"`: `a` inherits it,
/// `b` inherits it as a dev-dependency, and `c` declares its own.
fn cargo_workspace() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "Cargo.toml".into(),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde = \"1.0\"\n".into(),
        ),
        (
            "crates/a/Cargo.toml".into(),
            "[package]\nname = \"a\"\n[dependencies]\nserde.workspace = true\n".into(),
        ),
        (
            "crates/b/Cargo.toml".into(),
            "[package]\nname = \"b\"\n[dev-dependencies]\nserde = { workspace = true, features = [\"derive\"] }\n".into(),
        ),
        (
            "crates/c/Cargo.toml".into(),
            "[package]\nname = \"c\"\n[dependencies]\nserde = \"1.0.5\"\n".into(),
        ),
        (
            "Cargo.lock".into(),
            "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\ndependencies = [\"serde\"]\n\n[[package]]\nname = \"b\"\nversion = \"0.1.0\"\ndependencies = [\"serde\"]\n\n[[package]]\nname = \"c\"\nversion = \"0.1.0\"\ndependencies = [\"serde\"]\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.5\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n".into(),
        ),
    ])
}
/// Only a major release: no in-range lock-only branch beside it.
const SERDE: [&str; 3] = ["1.0.0", "1.0.5", "2.0.0"];
/// The files each plan's changes name, sorted.
fn changed_files(plan: &Plan) -> BTreeSet<&str> {
    plan.changes().iter().map(|c| c.file.as_str()).collect()
}
fn rule(files: &str, apply: serde_json::Value) -> patchula_config::Rule {
    serde_json::from_value(serde_json::json!({
        "note": "test",
        "select": {"packages": [], "dependencies": [], "managers": [], "files": [files],
            "updates": [], "sources": [], "kinds": [], "current": null},
        "apply": apply,
    }))
    .unwrap()
}

/// One edit to the workspace root moves every member that inherits the
/// entry: one branch writes the root and the member with its own
/// requirement, names every member, and leaves the inheriting manifests
/// as they are.
#[test]
fn a_workspace_root_entry_moves_its_members_on_one_branch() {
    let files = cargo_workspace();
    let plans = proposed_plans(&config(), &files, &SERDE);
    assert_eq!(
        plans.len(),
        1,
        "{:#?}",
        plans.iter().map(Plan::action).collect::<Vec<_>>()
    );
    let plan = &plans[0];
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["Cargo.toml", "crates/c/Cargo.toml"]
    );
    assert!(plan.contents()["Cargo.toml"].contains("serde = \"2.0\""));
    assert_eq!(
        changed_files(plan),
        BTreeSet::from([
            "Cargo.toml",
            "crates/a/Cargo.toml",
            "crates/b/Cargo.toml",
            "crates/c/Cargo.toml"
        ])
    );
    // Every member moves to the root entry's target.
    for change in plan.changes() {
        assert_eq!(change.version.as_deref(), Some("2.0.0"), "{change:?}");
    }
    assert!(plan.lock_jobs().iter().all(|job| job.directory.is_empty()));
    assert!(!plan.lock_jobs().is_empty());
}

/// A rule that selects only a member's manifest does not split its
/// inherited reference from the root entry: the reference rides the
/// root's branch, and no branch is held for want of an edit.
#[test]
fn a_member_rule_never_splits_an_inherited_reference_from_its_root() {
    let files = cargo_workspace();
    let mut config = config();
    config
        .rules
        .push(rule("crates/a/**", serde_json::json!({"group": "a-stack"})));
    let plans = proposed_plans(&config, &files, &SERDE);
    assert_eq!(
        plans.len(),
        1,
        "{:#?}",
        plans.iter().map(Plan::action).collect::<Vec<_>>()
    );
    assert_eq!(plans[0].action().status, BranchStatus::Planned);
    assert!(changed_files(&plans[0]).contains("crates/a/Cargo.toml"));
    assert!(plans[0].contents().contains_key("Cargo.toml"));
}

/// The root entry decides: when its rules leave it alone, no branch claims
/// to move the members that inherit it.
#[test]
fn an_inactive_root_entry_moves_no_member() {
    let files = cargo_workspace();
    let mut config = config();
    config
        .rules
        .push(rule("Cargo.toml", serde_json::json!({"active": false})));
    let plans = proposed_plans(&config, &files, &SERDE);
    for plan in &plans {
        assert_eq!(
            plan.action().status,
            BranchStatus::Planned,
            "{:?}",
            plan.action()
        );
        let named = changed_files(plan);
        assert!(!named.contains("crates/a/Cargo.toml"), "{named:?}");
        assert!(!named.contains("crates/b/Cargo.toml"), "{named:?}");
        assert!(!plan.contents().contains_key("Cargo.toml"));
    }
    assert!(
        plans
            .iter()
            .any(|plan| plan.contents().contains_key("crates/c/Cargo.toml"))
    );
}

/// A pnpm catalog entry moves once, in `pnpm-workspace.yaml`, on one branch
/// that names every member using it and regenerates the workspace lock.
#[test]
fn a_catalog_entry_moves_its_members_on_one_branch() {
    let files = BTreeMap::from([
        (
            "pnpm-workspace.yaml".to_string(),
            "packages: [packages/*]\ncatalog:\n  zod: 3.23.8\n".to_string(),
        ),
        ("package.json".into(), "{\"private\":true}".into()),
        (
            "packages/a/package.json".into(),
            "{\"dependencies\":{\"zod\":\"catalog:\"}}".into(),
        ),
        (
            "packages/b/package.json".into(),
            "{\"devDependencies\":{\"zod\":\"catalog:default\"}}".into(),
        ),
        ("pnpm-lock.yaml".into(), "lockfileVersion: '9.0'\n".into()),
    ]);
    let plans = proposed_plans(&config(), &files, &["3.23.8", "3.24.0"]);
    assert_eq!(
        plans.len(),
        1,
        "{:#?}",
        plans.iter().map(Plan::action).collect::<Vec<_>>()
    );
    let plan = &plans[0];
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["pnpm-workspace.yaml"]
    );
    assert!(plan.contents()["pnpm-workspace.yaml"].contains("zod: 3.24.0"));
    assert_eq!(
        changed_files(plan),
        BTreeSet::from([
            "packages/a/package.json",
            "packages/b/package.json",
            "pnpm-workspace.yaml"
        ])
    );
    assert!(!plan.lock_jobs().is_empty());
    assert!(plan.lock_jobs().iter().all(|job| job.directory.is_empty()));
}

/// Under NuGet central package management the version moves in
/// `Directory.Packages.props`, and the branch names each project that
/// inherits it.
#[test]
fn a_central_package_version_moves_its_projects_on_one_branch() {
    let files = BTreeMap::from([
        (
            "Directory.Packages.props".to_string(),
            "<Project><ItemGroup><PackageVersion Include=\"Serilog\" Version=\"4.0.0\" /></ItemGroup></Project>\n".to_string(),
        ),
        (
            "src/App/App.csproj".into(),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"Serilog\" /></ItemGroup></Project>\n".into(),
        ),
        (
            "src/Lib/Lib.csproj".into(),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"Serilog\" /></ItemGroup></Project>\n".into(),
        ),
    ]);
    let plans = proposed_plans(&config(), &files, &["4.0.0", "4.1.0"]);
    assert_eq!(
        plans.len(),
        1,
        "{:#?}",
        plans.iter().map(Plan::action).collect::<Vec<_>>()
    );
    let plan = &plans[0];
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["Directory.Packages.props"]
    );
    assert!(plan.contents()["Directory.Packages.props"].contains("Version=\"4.1.0\""));
    assert_eq!(
        changed_files(plan),
        BTreeSet::from([
            "Directory.Packages.props",
            "src/App/App.csproj",
            "src/Lib/Lib.csproj"
        ])
    );
}

/// A batch that carries a workspace PR's targets moves the root entry once
/// for the root and its members alike.
#[test]
fn a_batch_moves_an_inherited_reference_through_its_root_entry() {
    let files = cargo_workspace();
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let target = |file: &str| crate::plan::Change {
        file: file.into(),
        current: "1.0".into(),
        value: Some("2.0".into()),
        version: Some("2.0.0".into()),
        kind: patchula_words::Update::Major,
        ..cargo_change("serde", "1.0", "2.0.0")
    };
    let plan = crate::plan::batch_plan(
        &repo(),
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![target("Cargo.toml"), target("crates/a/Cargo.toml")]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        plan.contents()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["Cargo.toml"]
    );
    assert!(plan.contents()["Cargo.toml"].contains("serde = \"2.0\""));
    assert!(changed_files(&plan).contains("crates/a/Cargo.toml"));
}

/// The one plan `files` give, which must be planned.
fn single_planned(config: &Config, files: &BTreeMap<String, String>, versions: &[&str]) -> Plan {
    let mut plans = proposed_plans(config, files, versions);
    assert_eq!(
        plans.len(),
        1,
        "{:#?}",
        plans.iter().map(Plan::action).collect::<Vec<_>>()
    );
    let plan = plans.remove(0);
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    plan
}

/// A member that rides its root entry adds no lock job of its own: the
/// root entry's job covers it. A stray lock beside a member, one the Count
/// cannot run or one it can, neither holds nor widens the shared branch.
#[test]
fn a_member_lockfile_adds_no_lock_job_to_its_root_branch() {
    let files = BTreeMap::from([
        (
            "pnpm-workspace.yaml".to_string(),
            "packages: [packages/*]\ncatalog:\n  zod: 3.23.8\n".to_string(),
        ),
        ("package.json".into(), "{\"private\":true}".into()),
        ("pnpm-lock.yaml".into(), "lockfileVersion: '9.0'\n".into()),
        (
            "packages/a/package.json".into(),
            "{\"dependencies\":{\"zod\":\"catalog:\"}}".into(),
        ),
        ("packages/a/bun.lockb".into(), String::new()),
        (
            "packages/b/package.json".into(),
            "{\"devDependencies\":{\"zod\":\"catalog:\"}}".into(),
        ),
        (
            "packages/b/package-lock.json".into(),
            "{\"lockfileVersion\":3,\"packages\":{}}".into(),
        ),
    ]);
    let plan = single_planned(&config(), &files, &["3.23.8", "3.24.0"]);
    assert_eq!(
        changed_files(&plan),
        BTreeSet::from([
            "packages/a/package.json",
            "packages/b/package.json",
            "pnpm-workspace.yaml"
        ])
    );
    assert!(!plan.lock_jobs().is_empty());
    assert!(
        plan.lock_jobs().iter().all(|job| job.directory.is_empty()),
        "{:?}",
        plan.lock_jobs()
    );
}

/// A Cargo member with a stray `Cargo.lock` of its own still relocks only
/// the workspace lock.
#[test]
fn a_cargo_member_lockfile_is_not_relocked() {
    let mut files = cargo_workspace();
    files.insert("crates/a/Cargo.lock".into(), files["Cargo.lock"].clone());
    let plan = single_planned(&config(), &files, &SERDE);
    assert!(!plan.lock_jobs().is_empty());
    assert!(
        plan.lock_jobs().iter().all(|job| job.directory.is_empty()),
        "{:?}",
        plan.lock_jobs()
    );
}

/// The shared lock waits as the root entry's rules say: a member-scoped
/// `waitHours` changes nothing, and a member rule that cannot be evaluated
/// does not hold the shared branch.
#[test]
fn member_rules_do_not_change_the_shared_cargo_wait() {
    let files = cargo_workspace();
    let cargo_waits = |plan: &Plan| -> Vec<u32> {
        plan.lock_jobs()
            .iter()
            .filter(|job| job.ecosystem == Ecosystem::Cargo)
            .map(|job| job.wait_hours)
            .collect()
    };
    let root_only = cargo_waits(&single_planned(&config(), &files, &SERDE));
    assert_eq!(root_only.len(), 1, "{root_only:?}");

    let mut lowered = config();
    lowered
        .rules
        .push(rule("crates/a/**", serde_json::json!({"waitHours": 0})));
    lowered
        .rules
        .push(rule("crates/b/**", serde_json::json!({"waitHours": 9000})));
    assert_eq!(
        cargo_waits(&single_planned(&lowered, &files, &SERDE)),
        root_only
    );

    let mut broken = config();
    broken.rules.push(
        serde_json::from_value(serde_json::json!({
            "note": "test",
            "select": {"packages": [], "dependencies": [], "managers": [], "files": ["crates/a/**"],
                "updates": [], "sources": [], "kinds": [], "current": "semver:>>1"},
            "apply": {"waitHours": 72},
        }))
        .unwrap(),
    );
    assert_eq!(
        cargo_waits(&single_planned(&broken, &files, &SERDE)),
        root_only
    );
}

/// A batch drops an inherited reference whose root entry's target left it:
/// here the root file moved on and now declares the crate twice with
/// different requirements, so the root target cannot be told apart. The
/// member leaves with it rather than holding the batch, and the rest of the
/// batch still moves.
#[test]
fn a_batch_drops_a_member_whose_root_target_left() {
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"root\"\n[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde = \"1.1\"\n[dev-dependencies]\nserde = \"1.0.5\"\n".to_string(),
        ),
        (
            "crates/a/Cargo.toml".into(),
            "[package]\nname = \"a\"\n[dependencies]\nserde.workspace = true\n".into(),
        ),
        (
            "crates/c/Cargo.toml".into(),
            "[package]\nname = \"c\"\n[dependencies]\nserde = \"1.0.5\"\n".into(),
        ),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let target = |file: &str, current: &str| crate::plan::Change {
        file: file.into(),
        current: current.into(),
        value: Some("2.0".into()),
        version: Some("2.0.0".into()),
        kind: patchula_words::Update::Major,
        ..cargo_change("serde", current, "2.0.0")
    };
    let plan = crate::plan::batch_plan(
        &repo(),
        &Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot(&files),
        )
        .unwrap(),
        batched(vec![
            target("Cargo.toml", "1.0"),
            target("crates/a/Cargo.toml", "1.0"),
            target("crates/c/Cargo.toml", "1.0.5"),
        ]),
        false,
        None,
        monday(),
    )
    .unwrap()
    .expect("a batch plan");
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        changed_files(&plan),
        BTreeSet::from(["crates/c/Cargo.toml"])
    );
}

/// `plan_controls` gives each plan's branch, update key and changes exactly
/// as `plan` builds them, and fails with the same error.
fn assert_controls_match(
    repository: &Repository,
    config: &Config,
    dependencies: &[Dependency],
    snapshot: &Snapshot,
) {
    let dependencies: Vec<&Dependency> = dependencies.iter().collect();
    for allow_pending in [false, true] {
        let plans = crate::plan(
            repository,
            &Planning::new(config, &dependencies, snapshot).unwrap(),
            allow_pending,
            None,
            monday(),
        );
        let planning = Planning::new(config, &dependencies, snapshot).unwrap();
        let controls = crate::plan_controls(
            repository,
            &planning.evaluator,
            &dependencies,
            snapshot,
            allow_pending,
        );
        match (plans, controls) {
            (Ok(plans), Ok(controls)) => {
                let expected: Vec<_> = plans
                    .iter()
                    .map(|plan| crate::PlanControl {
                        branch: plan.action().branch.clone(),
                        update_key: plan.update_key(),
                        changes: plan.changes().to_vec(),
                    })
                    .collect();
                assert_eq!(controls, expected);
            }
            (Err(plan), Err(controls)) => assert_eq!(controls.to_string(), plan.to_string()),
            (plans, controls) => panic!("plan gave {plans:?}, plan_controls {controls:?}"),
        }
    }
}

/// Ungrouped, grouped, security, windowed, pinned, two-track, held and
/// failing plans all give the same controls through either entry point.
#[test]
fn plan_controls_match_the_plans() {
    let manifest = |name: &str, deps: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{deps}")
    };
    let files = BTreeMap::from([
        (
            "Cargo.toml".to_string(),
            manifest(
                "app",
                "tokio = \"1.0\"\nserde = \"1.0\"\nclap = \"4.0\"\nanyhow = \"1.0\"\nregex = \"1.0\"\nlog = \"0.4\"\n",
            ),
        ),
        (
            "a/Cargo.toml".to_string(),
            manifest("a", "tokio = \"1.0\"\n"),
        ),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let policy = |prefix: &str, windows: serde_json::Value| {
        serde_json::json!({"waitHours": 0, "windows": windows, "merge": true,
            "labels": ["dependencies", prefix], "commitPrefix": prefix,
            "releaseNotes": true, "bodyNotes": ["read me"]})
    };
    let update = |value: &str, kind: &str, group: Option<&str>, fixes: &[&str]| {
        serde_json::json!({"newValue": value, "newVersion": value.trim_start_matches('='),
            "newDigest": null, "updateType": kind, "group": group, "fixes": fixes,
            "policy": policy("chore(deps):", serde_json::json!([]))})
    };
    let dep = |name: &str, current: &str, updates: Vec<serde_json::Value>| {
        serde_json::json!({
            "manager": "cargo", "name": name, "package": name,
            "current": {"value": current, "version": null, "digest": null},
            "updates": updates,
            "metadata": {"source": "crates", "kinds": ["production"], "locations": [],
                "advisories": [{"id": "GHSA-test", "url": "https://example.com/GHSA-test"}]}
        })
    };
    let mut windowed = update("=2.0.0", "major", None, &[]);
    windowed["policy"] = policy(
        "feat(deps):",
        serde_json::json!([{"cron": ["0 0 1 1 *"], "zone": "UTC"}]),
    );
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([
        {"path": "Cargo.toml", "dependencies": [
            dep("tokio", "1.0", vec![update("=1.40.0", "minor", None, &[])]),
            dep("serde", "1.0", vec![update("=1.0.200", "minor", Some("rust"), &[])]),
            dep("clap", "4.0", vec![update("=4.5.0", "minor", Some("rust"), &[])]),
            dep("anyhow", "1.0", vec![update("=1.0.90", "patch", None, &[]), windowed]),
            dep("regex", "1.0", vec![update("=1.0.0", "pin", None, &[])]),
            // The declaration already allows the target: the plan is held.
            dep("log", "0.4", vec![update("0.4", "minor", None, &[])]),
        ]},
        {"path": "a/Cargo.toml", "dependencies": [
            dep("tokio", "1.0", vec![update("=1.40.0", "minor", None, &["GHSA-test"])]),
        ]},
    ]))
    .unwrap();
    let snapshot = snapshot(&files);
    let plans = crate::plan(
        &repository,
        &Planning::new(&config, &dependencies.iter().collect::<Vec<_>>(), &snapshot).unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert!(plans.len() >= 5, "{plans:#?}");
    assert!(plans.iter().any(|plan| plan.is_grouped()));
    assert!(plans.iter().any(|plan| plan.action().reason.is_some()));
    assert_controls_match(&repository, &config, &dependencies, &snapshot);

    // A rule that cannot be evaluated holds the Cargo jobs.
    assert_controls_match(
        &repository,
        &broken_current_rule(),
        &dependencies,
        &snapshot,
    );

    // A manifest whose mode the bot does not write is held.
    let mut linked = snapshot.clone();
    linked.files.get_mut("Cargo.toml").unwrap().mode = "120000".into();
    assert_controls_match(&repository, &config, &dependencies, &linked);

    // A manifest whose text was not kept fails both.
    let refs: Vec<_> = dependencies.iter().collect();
    let mut unread = snapshot.clone();
    unread.files.remove("a/Cargo.toml");
    let evaluator = Planning::new(&config, &refs, &snapshot).unwrap().evaluator;
    assert!(crate::plan_controls(&repository, &evaluator, &refs, &unread, false).is_err());
    assert_controls_match(&repository, &config, &dependencies, &unread);

    // A report without its extraction commit fails both.
    let mut uncommitted = repository.clone();
    uncommitted.commit = None;
    assert!(crate::plan_controls(&uncommitted, &evaluator, &refs, &snapshot, false).is_err());
    assert_controls_match(&uncommitted, &config, &dependencies, &snapshot);
}
