//! The quiet sweep: a repository whose stored answer stands is skipped
//! with nothing but the batch's probe, and each forcing condition — a
//! changed answer, a passed due or a probe that finds GitHub changed by
//! anyone but the run — keeps it running in full.
use patchula_cache::Cache;
use patchula_engine::{Engine, Options};
use patchula_http::{Exchange, Transport};
use patchula_testkit::github::{FakeGitHub, Hosts};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

/// `demo/app` behind the shared GitHub router: `files` on `main` at head.
struct Sandbox {
    github: Arc<FakeGitHub>,
    hosts: Arc<Hosts>,
}
impl Transport for Sandbox {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        self.hosts.send(request)
    }
}

fn sandbox(files: BTreeMap<String, String>) -> Arc<Sandbox> {
    let github = Arc::new(FakeGitHub::new("demo/app"));
    github.seed_files("main", "head", &files, vec![]);
    Arc::new(Sandbox {
        hosts: Arc::new(Hosts::new(github.clone())),
        github,
    })
}

async fn engine(fake: Arc<Sandbox>) -> Engine {
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    Engine::with_transport("offline-token", cache, 4, fake)
        .unwrap()
        .with_versions_host(false)
}

/// `{repo}`'s tag catalog lists `name` at `sha` — tags and matching-refs
/// reads serve it and `commits/{name}` resolves it — and the release
/// catalog carries the release node published at `published`.
fn tag(github: &FakeGitHub, repo: &str, name: &str, sha: &str, published: &str) {
    let mut state = github.state();
    let repo = state.repositories.get_mut(repo).unwrap();
    repo.refs.insert(format!("refs/tags/{name}"), sha.into());
    repo.commits.insert(sha.into(), json!({"sha":sha}));
    repo.releases.insert(
        0,
        json!({
            "tagName":name,"publishedAt":published,
            "isDraft":false,"isPrerelease":false}),
    );
}

fn at(value: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&chrono::Utc)
}
fn options() -> Options {
    Options {
        repositories: vec!["demo/app".into()],
        ..Default::default()
    }
}
fn quiet_set(names: &[&str]) -> std::collections::BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// A repository with one github-actions dependency; `waitHours` holds
/// freshly published releases back.
fn files(config: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("patchula.pkl".into(), config.into()),
        (
            ".github/workflows/ci.yml".into(),
            "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@v20.0.0\n".into(),
        ),
    ])
}
const WAITING: &str = "amends \"PatchulaConfig.pkl\"\nprs { dashboard = false }\ndefaults { waitHours = 2\n releaseNotes = false }\nmanagers = new Listing { \"github-actions\" }\n";
const NOWAIT: &str = "amends \"PatchulaConfig.pkl\"\nprs { dashboard = false }\ndefaults { waitHours = 0\n releaseNotes = false }\nmanagers = new Listing { \"github-actions\" }\n";
const EMPTY: &str =
    "amends \"PatchulaConfig.pkl\"\nprs { dashboard = false }\nmanagers = new Listing {}\n";

/// Hash this test's recorded requests and compare them with the snapshot;
/// `PATCHULA_UPDATE_TRANSCRIPTS=1` rewrites it instead.
fn check_transcript() {
    let snapshot = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv");
    patchula_testkit::transcripts::check(&snapshot);
}

/// The probe queries: the sweep's only GitHub requests for a repository
/// whose stored answer stands.
fn probes(github: &FakeGitHub) -> usize {
    github
        .log()
        .iter()
        .filter(|(_, _, body)| {
            body["query"]
                .as_str()
                .is_some_and(|query| query.starts_with("query Probe("))
        })
        .count()
}

/// Nothing extracted and nothing pending: the sweep's answer is the stored
/// one, reached with the probe's one query and nothing else.
#[tokio::test]
async fn an_unchanged_repository_is_quiet_with_only_the_probe() {
    let fake = sandbox(BTreeMap::from([("patchula.pkl".into(), EMPTY.to_owned())]));
    let engine = engine(fake.clone()).await;
    engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    fake.github.state().log.clear();
    for instant in ["2026-10-15T01:00:00Z", "2026-10-16T01:00:00Z"] {
        let quiet = engine
            .sweep_quiet(&["demo/app".into()], at(instant))
            .await
            .unwrap()
            .repositories;
        assert_eq!(quiet, quiet_set(&["demo/app"]), "{instant}");
    }
    let requests = fake.github.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(probes(&fake.github), 2);
    check_transcript();
}

/// A push whose webhook never arrived: the next sweep's probe finds the
/// head moved and the repository runs in full.
#[tokio::test]
async fn a_lost_push_is_caught_by_the_next_probe() {
    let fake = sandbox(BTreeMap::from([("patchula.pkl".into(), EMPTY.to_owned())]));
    let engine = engine(fake.clone()).await;
    engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    fake.github.seed_files(
        "main",
        "pushed",
        &BTreeMap::from([
            ("patchula.pkl".into(), EMPTY.to_owned()),
            ("README.md".into(), "# app\n".into()),
        ]),
        vec![],
    );
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    // The run reads the push, and the sweep after it is quiet again.
    engine
        .run_at(options(), false, false, at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    check_transcript();
}

/// `waitHours` makes the run's `next_due` the held-back release's
/// eligibility: quiet an instant before it, running at the instant — a
/// release becoming eligible exactly at `next_due` is a full run.
#[tokio::test]
async fn a_held_back_release_runs_exactly_at_its_due() {
    let fake = sandbox(files(WAITING));
    tag(
        &fake.github,
        "actions/checkout",
        "v20.0.0",
        &"d".repeat(40),
        "2026-01-01T00:00:00Z",
    );
    tag(
        &fake.github,
        "actions/checkout",
        "v22.0.0",
        &"e".repeat(40),
        "2026-10-14T23:00:00Z",
    );
    let engine = engine(fake.clone()).await;
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let held: Vec<_> = repo
        .package_files
        .iter()
        .flat_map(|file| &file.dependencies)
        .flat_map(|dep| dep.metadata.iter().flat_map(|metadata| &metadata.held_back))
        .collect();
    assert_eq!(held.len(), 1, "{repo:#?}");
    assert_eq!(held[0].eligible_at, "2026-10-15T01:00:00Z");
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T00:59:59Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

/// `prs.perHour` admits two of four updates and holds the rest: the
/// stored answer must free as the run's own PRs leave the hour window —
/// quiet an instant before, running at the instant.
#[tokio::test]
async fn a_per_hour_hold_frees_as_the_counted_prs_age_out() {
    const PERHOUR: &str = "amends \"PatchulaConfig.pkl\"\nprs { perHour = 2\n dashboard = false }\ndefaults { releaseNotes = false }\nmanagers = new Listing { \"github-actions\" }\n";
    let fake = sandbox(BTreeMap::from([
        ("patchula.pkl".into(), PERHOUR.to_owned()),
        (
            ".github/workflows/ci.yml".into(),
            format!(
                "on: push\njobs:\n  t:\n    steps:\n{}",
                [
                    ("actions/checkout", "v20.0.0"),
                    ("actions/setup-node", "v3.0.0"),
                    ("actions/cache", "v3.0.0"),
                    ("docker/login-action", "v2.0.0"),
                ]
                .iter()
                .enumerate()
                .map(|(index, (repo, version))| {
                    let sha = format!("{}{index}", "a".repeat(39));
                    format!("      - uses: {repo}@{sha} # {version}\n")
                })
                .collect::<String>()
            ),
        ),
    ]));
    for repo in ["actions/setup-node", "actions/cache", "docker/login-action"] {
        fake.github.add_repository(repo, false);
    }
    for (index, (repo, old, new)) in [
        ("actions/checkout", "v20.0.0", "v21.0.0"),
        ("actions/setup-node", "v3.0.0", "v4.0.0"),
        ("actions/cache", "v3.0.0", "v4.0.0"),
        ("docker/login-action", "v2.0.0", "v3.0.0"),
    ]
    .into_iter()
    .enumerate()
    {
        tag(
            &fake.github,
            repo,
            old,
            &format!("{}{index}", "a".repeat(39)),
            "2026-01-01T00:00:00Z",
        );
        tag(
            &fake.github,
            repo,
            new,
            &format!("{}{index}", "b".repeat(39)),
            "2026-01-02T00:00:00Z",
        );
    }
    let engine = engine(fake.clone()).await;
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    let actions = report.actions.as_ref().unwrap();
    assert_eq!(
        actions
            .pull_requests
            .iter()
            .filter(|a| a.status == patchula_report::PullRequestStatus::Created)
            .count(),
        2,
        "{actions:?}"
    );
    assert_eq!(
        actions
            .branches
            .iter()
            .filter(|a| a.reason.as_deref() == Some("prs.perHour limit reached"))
            .count(),
        2,
        "{actions:?}"
    );
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T00:59:59Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

/// A new release in the catalog changes the answer: the hash differs and
/// the repository runs in full even though nothing about it moved. The
/// config waits on nothing, so the sweep refetches the catalog rather than
/// reusing the stored view — within the reuse window a change is honestly
/// invisible and the repository correctly stays quiet.
#[tokio::test]
async fn a_changed_answer_forces_a_full_run() {
    let fake = sandbox(files(NOWAIT));
    tag(
        &fake.github,
        "actions/checkout",
        "v20.0.0",
        &"d".repeat(40),
        "2026-01-01T00:00:00Z",
    );
    tag(
        &fake.github,
        "actions/checkout",
        "v22.0.0",
        &"e".repeat(40),
        "2026-10-14T23:00:00Z",
    );
    let engine = engine(fake.clone()).await;
    engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T00:30:00Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    // Published long ago, it is eligible at once: the update lands in the row.
    tag(
        &fake.github,
        "actions/checkout",
        "v23.0.0",
        &"f".repeat(40),
        "2026-01-02T00:00:00Z",
    );
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T00:30:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

/// Inventory listings the run started: the `InventoryQuery` first pages.
fn inventory_reads(github: &FakeGitHub) -> usize {
    github
        .log()
        .iter()
        .filter(|(_, _, body)| {
            body["query"]
                .as_str()
                .is_some_and(|query| query.contains("query InventoryQuery("))
        })
        .count()
}

/// A repository without a config settles: its full run stores that, and
/// the sweep skips it with only the probe, which asks whether a config
/// appeared; once a push adds one without its webhook, it runs in full.
#[tokio::test]
async fn a_repository_without_a_config_settles_until_one_appears() {
    let fake = sandbox(BTreeMap::from([("README.md".into(), "# app\n".into())]));
    let engine = engine(fake.clone()).await;
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Skipped, "{repo:?}");
    fake.github.state().log.clear();
    for instant in ["2026-10-15T01:00:00Z", "2026-10-16T01:00:00Z"] {
        let quiet = engine
            .sweep_quiet(&["demo/app".into()], at(instant))
            .await
            .unwrap()
            .repositories;
        assert_eq!(quiet, quiet_set(&["demo/app"]), "{instant}");
    }
    let requests = fake.github.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(probes(&fake.github), 2);
    fake.github.seed_files(
        "main",
        "pushed",
        &BTreeMap::from([("patchula.pkl".into(), EMPTY.to_owned())]),
        vec![],
    );
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-16T02:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

/// A full run of a repository whose last run found no config reads no
/// inventory, and its scan reads the head; once a push adds a config, the next
/// full run reads the inventory after the scan, completes, and stores a
/// configured answer the sweep then reproduces.
#[tokio::test]
async fn a_config_added_to_a_settled_repository_takes_the_config_path() {
    let fake = sandbox(BTreeMap::from([("README.md".into(), "# app\n".into())]));
    let engine = engine(fake.clone()).await;
    engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    fake.github.state().log.clear();
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T00:10:00Z"))
        .await
        .unwrap();
    assert_eq!(
        report.repositories[0].status,
        patchula_report::Status::Skipped
    );
    assert_eq!(inventory_reads(&fake.github), 0);
    fake.github.seed_files(
        "main",
        "pushed",
        &BTreeMap::from([("patchula.pkl".into(), EMPTY.to_owned())]),
        vec![],
    );
    fake.github.state().log.clear();
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T00:20:00Z"))
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    assert_eq!(repo.commit.as_deref(), Some("pushed"));
    assert_eq!(inventory_reads(&fake.github), 1);
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    check_transcript();
}

/// A repository the sweep has no stored answer for runs in full.
#[tokio::test]
async fn an_unseen_repository_runs() {
    let fake = sandbox(BTreeMap::from([("patchula.pkl".into(), EMPTY.to_owned())]));
    let engine = engine(fake.clone()).await;
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T00:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

/// A run reads only the digests its own dependencies ask for, so its
/// inputs list every digest its report reads. The last run's hint still
/// prefetches the action's tag, but this run's config turns digest pins
/// off: the report must not read the prefetched commit, which no input
/// lists (the completeness guard fails a run whose report does).
#[tokio::test]
async fn a_prefetched_digest_the_repository_no_longer_asks_for_is_not_read() {
    let sha = "d".repeat(40);
    let workflow = format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@{sha} # v20.0.0\n"
    );
    let with = |config: &str| {
        BTreeMap::from([
            ("patchula.pkl".into(), config.to_owned()),
            (".github/workflows/ci.yml".into(), workflow.clone()),
        ])
    };
    let fake = sandbox(with(WAITING));
    tag(
        &fake.github,
        "actions/checkout",
        "v20.0.0",
        &sha,
        "2026-01-01T00:00:00Z",
    );
    let engine = engine(fake.clone()).await;
    let key = serde_json::to_string(&("actions/checkout", "v20.0.0")).unwrap();
    let (_, settled) = engine
        .lookup_settled_at(options(), at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    assert!(
        settled["demo/app"].iter().any(|input| input.key == key),
        "the pinned tag's commit is read and listed: {settled:#?}"
    );
    let unpinned = WAITING.replace(
        "releaseNotes = false",
        "releaseNotes = false\n actionDigests = false",
    );
    fake.github
        .seed_files("main", "head-2", &with(&unpinned), vec![]);
    let (report, settled) = engine
        .lookup_settled_at(options(), at("2026-10-15T00:30:00Z"))
        .await
        .unwrap();
    assert_eq!(
        report.repositories[0].status,
        patchula_report::Status::Complete
    );
    assert!(
        !settled["demo/app"].iter().any(|input| input.key == key),
        "nothing asks for the commit any more: {settled:#?}"
    );
    check_transcript();
}

/// A git digest input's kind and source follow from the dependencies that
/// asked for it, never from another dependency that only shares the package
/// name: an image named like the action, read from a registry, leaves the
/// action's tag a mutable tag read from its GitHub tag catalog.
#[tokio::test]
async fn a_same_named_dependency_from_another_source_does_not_classify_a_digest() {
    let sha = "d".repeat(40);
    let config = WAITING.replace(
        "managers = new Listing { \"github-actions\" }",
        "managers = new Listing { \"github-actions\" \"dockerfile\" }",
    );
    let fake = sandbox(BTreeMap::from([
        ("patchula.pkl".into(), config),
        (
            ".github/workflows/ci.yml".into(),
            format!(
                "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@{sha} # v20.0.0\n"
            ),
        ),
        ("Dockerfile".into(), "FROM actions/checkout:20.0.0\n".into()),
    ]));
    tag(
        &fake.github,
        "actions/checkout",
        "v20.0.0",
        &sha,
        "2026-01-01T00:00:00Z",
    );
    // Docker Hub has no such image; what matters is the dependency.
    for host in ["registry-1.docker.io", "auth.docker.io", "mirror.gcr.io"] {
        fake.hosts.script(host, |_, _| patchula_http::Response {
            status: reqwest::StatusCode::NOT_FOUND,
            headers: Default::default(),
            body: b"{}".to_vec().into(),
            stale: None,
        });
    }
    let engine = engine(fake.clone()).await;
    let (report, settled) = engine
        .lookup_settled_at(options(), at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let packages: Vec<&str> = repo
        .package_files
        .iter()
        .flat_map(|file| &file.dependencies)
        .map(|dep| dep.package.as_str())
        .collect();
    assert_eq!(
        packages
            .iter()
            .filter(|p| **p == "actions/checkout")
            .count(),
        2,
        "the image shares the action's package name: {packages:?}"
    );
    let key = serde_json::to_string(&("actions/checkout", "v20.0.0")).unwrap();
    let input = settled["demo/app"]
        .iter()
        .find(|input| input.key == key && input.kind != patchula_cache::watch::Kind::Image)
        .unwrap_or_else(|| panic!("the action's tag is an input: {settled:#?}"));
    assert_eq!(input.kind, patchula_cache::watch::Kind::Tag);
    assert_eq!(input.source, "github-tags");
    check_transcript();
}

/// One update and the dashboard: the first run opens a pull request and
/// writes the dashboard issue.
const DASHBOARD: &str = "amends \"PatchulaConfig.pkl\"\ndefaults { waitHours = 0\n releaseNotes = false }\nmanagers = new Listing { \"github-actions\" }\n";

fn dashboard_sandbox() -> Arc<Sandbox> {
    let fake = sandbox(files(DASHBOARD));
    tag(
        &fake.github,
        "actions/checkout",
        "v20.0.0",
        &"d".repeat(40),
        "2026-01-01T00:00:00Z",
    );
    tag(
        &fake.github,
        "actions/checkout",
        "v22.0.0",
        &"e".repeat(40),
        "2026-01-02T00:00:00Z",
    );
    fake
}

#[tokio::test]
async fn disabled_issues_leave_prs_working_and_reenabling_wakes_the_sweep() {
    let fake = dashboard_sandbox();
    fake.github.state().repo_mut().issues_enabled = false;
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-token", cache.clone(), 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let run = |instant| engine.run_at(options(), false, false, at(instant));
    let report = run("2026-10-15T00:00:00Z").await.unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete);
    assert!(
        repo.warnings
            .iter()
            .any(|w| w.scope == patchula_report::Scope::Run)
    );
    assert_eq!(fake.github.state().repo().prs.len(), 2);
    assert!(fake.github.state().repo().issues.is_empty());

    for (instant, enabled) in [
        ("2026-10-15T01:00:00Z", false),
        ("2026-10-15T02:00:00Z", true),
    ] {
        fake.github.state().repo_mut().issues_enabled = enabled;
        let quiet = engine
            .sweep_quiet(&["demo/app".into()], at(instant))
            .await
            .unwrap();
        assert_eq!(quiet.repositories.is_empty(), enabled);
    }
    let report = run("2026-10-15T02:00:00Z").await.unwrap();
    assert!(report.repositories[0].warnings.is_empty());
    assert_eq!(fake.github.state().repo().issues.len(), 1);
    assert!(
        patchula_update::dashboard::issue_number(&cache, "demo/app")
            .await
            .is_some()
    );

    fake.github.state().repo_mut().issues_enabled = false;
    fake.github.state().log.clear();
    let report = run("2026-10-15T03:00:00Z").await.unwrap();
    assert_eq!(
        report.repositories[0].status,
        patchula_report::Status::Complete
    );
    assert!(fake.github.writes().is_empty());
    assert!(
        patchula_update::dashboard::issue_number(&cache, "demo/app")
            .await
            .is_none()
    );
    check_transcript();
}

#[tokio::test]
async fn an_unexpected_dashboard_410_still_fails_the_repository() {
    let fake = sandbox(BTreeMap::from([(
        "patchula.pkl".into(),
        DASHBOARD.to_owned(),
    )]));
    fake.github
        .on(patchula_testkit::github::Matcher::Route {
            method: reqwest::Method::POST,
            path: "/repos/demo/app/issues".into(),
        })
        .respond(410, json!({"message":"Gone"}));
    let engine = engine(fake.clone()).await;
    let report = engine.run(options(), false, false).await.unwrap();
    assert!(
        fake.github
            .requests()
            .iter()
            .any(|(method, path)| { method == "POST" && path == "/repos/demo/app/issues" })
    );
    assert_eq!(
        report.repositories[0].status,
        patchula_report::Status::Error
    );
    check_transcript();
}

/// A repository whose first run wrote two branches (the update and the
/// pins), their pull requests and the dashboard.
async fn written() -> (Arc<Sandbox>, Engine) {
    let fake = dashboard_sandbox();
    let engine = engine(fake.clone()).await;
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    {
        let state = fake.github.state();
        let repo = state.repo();
        assert_eq!(repo.prs.len(), 2, "{:?}", report.actions);
        assert_eq!(repo.issues.len(), 1);
    }
    (fake, engine)
}

/// The number of the Count's first pull request.
fn pull(fake: &Sandbox) -> u64 {
    *fake.github.state().repo().prs.keys().next().unwrap()
}

/// What a run that wrote left is its own: the probe accepts it, and the
/// sweeps after it stay quiet without running the repository again.
#[tokio::test]
async fn a_writing_run_is_not_run_again_by_the_probe() {
    let (fake, engine) = written().await;
    fake.github.state().log.clear();
    for instant in ["2026-10-15T01:00:00Z", "2026-10-15T02:00:00Z"] {
        let quiet = engine
            .sweep_quiet(&["demo/app".into()], at(instant))
            .await
            .unwrap()
            .repositories;
        assert_eq!(quiet, quiet_set(&["demo/app"]), "{instant}");
    }
    assert_eq!(probes(&fake.github), 2);
    assert!(fake.github.writes().is_empty());
    check_transcript();
}

/// A close of the Count's pull request whose webhook never arrived.
#[tokio::test]
async fn a_lost_pull_request_close_is_caught() {
    let (fake, engine) = written().await;
    let number = pull(&fake);
    fake.github.state().repo_mut().prs.get_mut(&number).unwrap()["state"] = json!("closed");
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

/// An edit of the Count's pull request whose webhook never arrived, the
/// probe having accepted what the run that opened it left (`settled`) or
/// not yet.
async fn lost_edit(settled: bool) {
    let (fake, engine) = written().await;
    if settled {
        let quiet = engine
            .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
            .await
            .unwrap()
            .repositories;
        assert_eq!(quiet, quiet_set(&["demo/app"]));
    }
    let number = pull(&fake);
    fake.github.state().repo_mut().prs.get_mut(&number).unwrap()["updated_at"] =
        json!("2100-01-01T00:00:00Z");
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

#[tokio::test]
async fn a_lost_pull_request_edit_after_the_writing_run_is_caught() {
    lost_edit(false).await;
}

#[tokio::test]
async fn a_lost_pull_request_edit_after_a_settled_probe_is_caught() {
    lost_edit(true).await;
}

/// A dashboard tick whose webhook never arrived: the issue's `updatedAt`
/// moved past the run's writes.
#[tokio::test]
async fn a_lost_dashboard_tick_is_caught() {
    let (fake, engine) = written().await;
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    {
        let mut state = fake.github.state();
        let issue = state.repo_mut().issues.values_mut().next().unwrap();
        issue["updatedAt"] = json!("2100-01-01T00:00:00Z");
    }
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    check_transcript();
}

/// One update the Count merges himself once its checks pass.
const MERGING: &str = "amends \"PatchulaConfig.pkl\"\nprs { dashboard = false }\ndefaults { waitHours = 0\n releaseNotes = false\n merge = true }\nmanagers = new Listing { \"github-actions\" }\n";

/// A repository whose first run opened the update's pull request, which
/// the Count merges on a later run once its checks pass. The checks have
/// not run yet.
async fn merging() -> (Arc<Sandbox>, Engine, u64) {
    let fake = sandbox(files(MERGING));
    tag(
        &fake.github,
        "actions/checkout",
        "v20.0.0",
        &"d".repeat(40),
        "2026-01-01T00:00:00Z",
    );
    tag(
        &fake.github,
        "actions/checkout",
        "v22.0.0",
        &"e".repeat(40),
        "2026-01-02T00:00:00Z",
    );
    let engine = engine(fake.clone()).await;
    engine
        .run_at(options(), false, false, at("2026-10-15T00:00:00Z"))
        .await
        .unwrap();
    let number = {
        let state = fake.github.state();
        *state
            .repo()
            .prs
            .iter()
            .find(|(_, pr)| pr["head"]["ref"].as_str().unwrap().contains("checkout-22"))
            .unwrap()
            .0
    };
    (fake, engine, number)
}

fn checks_pass(fake: &Sandbox) {
    fake.github.state().repo_mut().checks =
        vec![json!({"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"})];
}

/// The checks of a pull request the Count merges once green pass, and the
/// check delivery is lost: nothing else about the repository changed, but
/// the next sweep's probe reads the head's rollup and runs it, and that
/// run merges the pull request.
#[tokio::test]
async fn a_lost_check_delivery_is_caught_and_the_pull_request_merges() {
    let (fake, engine, number) = merging().await;
    // Still pending: nothing to merge yet.
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    checks_pass(&fake);
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    engine
        .run_at(options(), false, false, at("2026-10-15T02:00:00Z"))
        .await
        .unwrap();
    let pr = fake.github.state().repo().prs[&number].clone();
    assert!(!pr["merged_at"].is_null(), "{pr}");
    check_transcript();
}

/// A run the probe started for passing checks that still cannot merge the
/// pull request (GitHub reports it blocked) is not started again for the
/// same head on every sweep.
#[tokio::test]
async fn passing_checks_run_the_repository_once_per_head() {
    let (fake, engine, number) = merging().await;
    checks_pass(&fake);
    fake.github.state().repo_mut().prs.get_mut(&number).unwrap()["mergeable_state"] =
        json!("blocked");
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert!(quiet.is_empty());
    engine
        .run_at(options(), false, false, at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
    assert!(fake.github.state().repo().prs[&number]["merged_at"].is_null());
    for instant in ["2026-10-15T02:00:00Z", "2026-10-15T03:00:00Z"] {
        let quiet = engine
            .sweep_quiet(&["demo/app".into()], at(instant))
            .await
            .unwrap()
            .repositories;
        assert_eq!(quiet, quiet_set(&["demo/app"]), "{instant}");
    }
    check_transcript();
}

/// A repository whose config never lets the Count merge pays nothing for
/// checks: its probe asks for no rollup.
#[tokio::test]
async fn a_repository_the_count_never_merges_probes_no_checks() {
    let (fake, engine) = written().await;
    fake.github.state().log.clear();
    engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
    let probes: Vec<String> = fake
        .github
        .log()
        .iter()
        .filter_map(|(_, _, body)| body["query"].as_str().map(str::to_owned))
        .filter(|query| query.starts_with("query Probe("))
        .collect();
    assert_eq!(probes.len(), 1);
    assert!(!probes[0].contains("statusCheckRollup"), "{}", probes[0]);
    check_transcript();
}

/// A run that closes its own dashboard (the config turned it off) is not
/// run again by the probe for the issue it closed.
#[tokio::test]
async fn a_dashboard_the_run_closed_is_not_run_again() {
    let (fake, engine) = written().await;
    let config = DASHBOARD.replace("defaults {", "prs { dashboard = false }\ndefaults {");
    let mut files = files(&config);
    files.insert("README.md".into(), "# app\n".into());
    fake.github.seed_files("main", "pushed", &files, vec![]);
    engine
        .run_at(options(), false, false, at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
    {
        let state = fake.github.state();
        let issue = state.repo().issues.values().next().unwrap();
        assert_eq!(issue["state"], "CLOSED", "{issue}");
    }
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap()
        .repositories;
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    check_transcript();
}

// The skip: on the server, a repository whose every input is watched is
// quiet without a lookup while its settled input rows hold what the watch
// rows hold, each confirmed within its bound. Test builds check every skip
// against the lookup it saved (the shadow), so each test below also proves
// the lookup would have answered the same.

/// One npm dependency, read through the watched catalog and no digest, with
/// no offer of the missing lockfile.
fn npm(dashboard: bool, wait: u32) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "patchula.pkl".into(),
            format!(
                "amends \"PatchulaConfig.pkl\"\nprs {{ dashboard = {dashboard} }}\ndefaults {{ waitHours = {wait}\n releaseNotes = false }}\nmanagers = new Listing {{ \"npm\" }}\nrules {{ new Rule {{ select {{ updates {{ \"lockfile\" }} }} apply {{ active = false }} }} }}\n"
            ),
        ),
        (
            "package.json".into(),
            "{\"dependencies\":{\"left-pad\":\"1.0.0\"}}\n".into(),
        ),
    ])
}

/// npm, and its mirror at `mirror.example`, serving left-pad at 1.0.0 and
/// each release in `releases`, dated; `latest` is the last that is not a
/// prerelease.
fn registry(hosts: &Hosts, releases: Arc<std::sync::Mutex<Vec<(String, String)>>>) {
    for host in ["registry.npmjs.org", "mirror.example"] {
        npm_host(hosts, host, releases.clone());
    }
}

fn npm_host(hosts: &Hosts, host: &str, releases: Arc<std::sync::Mutex<Vec<(String, String)>>>) {
    hosts.script(host, move |request, _| {
        assert_eq!(request.url().path(), "/left-pad");
        let mut versions = serde_json::Map::new();
        let mut time = serde_json::Map::new();
        let mut latest = "1.0.0".to_owned();
        versions.insert("1.0.0".into(), json!({}));
        time.insert("1.0.0".into(), json!("2026-01-01T00:00:00Z"));
        for (version, published) in releases.lock().unwrap().iter() {
            versions.insert(version.clone(), json!({}));
            time.insert(version.clone(), json!(published));
            if !version.contains('-') {
                latest.clone_from(version);
            }
        }
        patchula_http::Response {
            status: reqwest::StatusCode::OK,
            headers: Default::default(),
            body: serde_json::to_vec(&json!({
                "name": "left-pad",
                "dist-tags": {"latest": latest},
                "versions": versions,
                "time": time,
            }))
            .unwrap()
            .into(),
            stale: None,
        }
    });
}

/// The no-wait bound of the server engines below: an hour.
const POLL_MS: i64 = 3_600_000;

/// A server installation: `demo/app` with `files`, its npm releases, its
/// engine (watching for installation 1, with the poll interval `poll_ms`)
/// and the cache it shares.
struct Server {
    fake: Arc<Sandbox>,
    releases: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    cache: Cache,
    engine: Engine,
}

impl Server {
    async fn new(files: BTreeMap<String, String>) -> Self {
        let fake = sandbox(files);
        let releases = Arc::new(std::sync::Mutex::new(Vec::new()));
        registry(&fake.hosts, releases.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .repositories_added(1, vec![("demo/app".into(), false)], 0)
            .await
            .unwrap();
        let engine = Self::engine(&fake, &cache, POLL_MS);
        Self {
            fake,
            releases,
            cache,
            engine,
        }
    }

    fn engine(fake: &Arc<Sandbox>, cache: &Cache, poll_ms: i64) -> Engine {
        Self::engine_with(fake, cache, poll_ms, Vec::new())
    }

    /// A server engine with the operator registry entries `credentials`.
    fn engine_with(
        fake: &Arc<Sandbox>,
        cache: &Cache,
        poll_ms: i64,
        credentials: Vec<patchula_http::Credential>,
    ) -> Engine {
        let options = patchula_http::Options {
            credentials,
            ..Default::default()
        };
        let mut engine =
            Engine::with_http_options("offline-token", cache.clone(), 4, fake.clone(), options)
                .unwrap()
                .with_versions_host(false);
        engine.set_watch(Some(patchula_engine::Watch {
            installation: 1,
            poll_ms,
        }));
        engine
    }

    /// A full run at `instant`, its inputs settled with its claim as the
    /// server settles them.
    async fn run(&self, instant: &str) {
        let now = at(instant);
        let ran = self
            .engine
            .run_settled_at(options(), false, false, now)
            .await
            .unwrap();
        let repo = &ran.report.repositories[0];
        assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
        self.settle(ran.settled, now).await;
    }

    /// Settles `settled` with a claim on `demo/app` that finishes done.
    async fn settle(&self, settled: patchula_engine::Settled, now: chrono::DateTime<chrono::Utc>) {
        let now = now.timestamp_millis();
        self.cache
            .enqueue(
                None,
                vec![patchula_cache::queue::Work::repository(1, "demo/app")],
                now,
                0,
            )
            .await
            .unwrap();
        let claims = self.cache.claim_batch(now, 10).await.unwrap();
        assert_eq!(claims.len(), 1);
        let finished = claims
            .into_iter()
            .map(|claim| (claim, patchula_cache::queue::Finish::Done))
            .collect();
        self.cache
            .finish_work(finished, settled, now, 0)
            .await
            .unwrap();
    }

    /// The sweep at `instant`; what it settles is settled as the server
    /// would.
    async fn sweep(&self, instant: &str) -> patchula_engine::Quiet {
        let mut quiet = self
            .engine
            .sweep_quiet(&["demo/app".into()], at(instant))
            .await
            .unwrap();
        if !quiet.settled.is_empty() {
            self.settle(std::mem::take(&mut quiet.settled), at(instant))
                .await;
        }
        quiet
    }

    /// The poller's pass over every catalog row at `instant`, as the
    /// server's poller makes it: the view read again and stored, and the
    /// row moved to what it read.
    async fn poll(&self, instant: &str) {
        let now = at(instant);
        let due: Vec<_> = self
            .cache
            .due_watches(i64::MAX - 1, 100)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == patchula_cache::watch::Kind::Catalog)
            .collect();
        assert!(!due.is_empty());
        let mut polls = Vec::new();
        for row in due {
            let found = self
                .engine
                .poll_catalogs(std::slice::from_ref(&row.key), row.scope.is_empty(), now)
                .await
                .unwrap();
            polls.push((row.id, found.into_iter().next().unwrap()));
        }
        self.cache
            .polled(polls, now.timestamp_millis())
            .await
            .unwrap();
    }
}

/// Whether the sweep found `demo/app` quiet, and whether without a lookup.
fn verdict(quiet: &patchula_engine::Quiet) -> (bool, bool) {
    (
        quiet.repositories.contains("demo/app"),
        quiet.skipped.contains("demo/app"),
    )
}

/// Nothing changed: the sweep skips the lookup, and a lookup the shadow
/// runs answers the same. A sweep's lookup that found the answer standing
/// settles what it read, so the sweep after it skips again.
#[tokio::test]
async fn unchanged_inputs_skip_the_lookup() {
    let server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    let inputs = server.cache.standing(1, "demo/app".into()).await.unwrap();
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:30:00Z").await),
        (true, true)
    );
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:59:00Z").await),
        (true, true)
    );
    check_transcript();
}

/// A watch row whose content moved (a poll found a new release) stops the
/// skip: the lookup runs, and a release it would propose runs the
/// repository in full.
#[tokio::test]
async fn a_changed_catalog_stops_the_skip() {
    let server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:10:00Z").await),
        (true, true)
    );
    server
        .releases
        .lock()
        .unwrap()
        .push(("1.1.0".into(), "2026-02-01T00:00:00Z".into()));
    server.poll("2026-10-15T00:20:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:30:00Z").await),
        (false, false)
    );
    check_transcript();
}

/// A registry's publish event stops the skip before any poll finds the
/// release: the store no longer serves the catalog, and the run that lists
/// it reads it live and settles an observation made after the event.
#[tokio::test]
async fn a_publish_event_reads_the_catalog_live() {
    let server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    let read = async || {
        let rows = server.cache.standing(1, "demo/app".into()).await.unwrap();
        rows[0].read.clone()
    };
    let before = read().await;
    server
        .releases
        .lock()
        .unwrap()
        .push(("1.1.0".into(), "2026-02-01T00:00:00Z".into()));
    // Unannounced, the row the run confirmed still answers for the hour.
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:10:00Z").await),
        (true, true)
    );
    let published = at("2026-10-15T00:20:00Z").timestamp_millis();
    assert_eq!(
        server
            .cache
            .published("left-pad".into(), published)
            .await
            .unwrap(),
        [(1, "demo/app".to_owned())]
    );
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:30:00Z").await),
        (false, false)
    );
    server.run("2026-10-15T00:31:00Z").await;
    assert_ne!(read().await, before);
    let unobserved = server.cache.unobserved(1, "demo/app".into()).await.unwrap();
    assert!(unobserved.is_empty(), "{unobserved:?}");
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:40:00Z").await),
        (true, true)
    );
    check_transcript();
}

/// A catalog whose content moved without changing the answer costs one
/// lookup: it finds the answer standing and settles what it read, and the
/// next sweep skips again.
#[tokio::test]
async fn a_lookup_that_finds_the_answer_standing_restores_the_skip() {
    let server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    // A prerelease of a version nobody proposes: the catalog's content
    // moves, the answer does not.
    server
        .releases
        .lock()
        .unwrap()
        .push(("2.0.0-beta.1".into(), "2026-02-01T00:00:00Z".into()));
    server.poll("2026-10-15T00:20:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:30:00Z").await),
        (true, false)
    );
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:40:00Z").await),
        (true, true)
    );
    check_transcript();
}

/// A push moves the head: the probe runs the repository in full before any
/// input is compared.
#[tokio::test]
async fn a_changed_head_stops_the_skip() {
    let server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    let mut files = npm(false, 0);
    files.insert("README.md".into(), "# app\n".into());
    server
        .fake
        .github
        .seed_files("main", "pushed", &files, vec![]);
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:30:00Z").await),
        (false, false)
    );
    check_transcript();
}

/// A watch row past its bound is not vouched for: the sweep looks up, and
/// a poll that confirms the content restores the skip.
#[tokio::test]
async fn a_stale_input_stops_the_skip() {
    let server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T01:00:01Z").await),
        (true, false)
    );
    server.poll("2026-10-15T02:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T02:10:00Z").await),
        (true, true)
    );
    check_transcript();
}

/// A git ref the poller never reads (the action's tag, read on every run)
/// is read again in the sweep's prefetch: while it answers the commit the
/// answer read, the lookup is skipped; once the tag moves, the lookup runs,
/// and the answer it stores is skipped with again.
#[tokio::test]
async fn a_moved_tag_stops_the_skip() {
    let server = Server::new(files(NOWAIT)).await;
    tag(
        &server.fake.github,
        "actions/checkout",
        "v20.0.0",
        &"d".repeat(40),
        "2026-01-01T00:00:00Z",
    );
    server.run("2026-10-15T00:00:00Z").await;
    let inputs = server.cache.standing(1, "demo/app".into()).await.unwrap();
    assert!(
        inputs.iter().any(|input| matches!(
            input.kind,
            Some(patchula_cache::watch::Kind::Ref | patchula_cache::watch::Kind::Tag)
        )),
        "{inputs:?}"
    );
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:20:00Z").await),
        (true, true)
    );
    {
        let mut state = server.fake.github.state();
        let repo = state.repositories.get_mut("actions/checkout").unwrap();
        let moved = "e".repeat(40);
        repo.refs.insert("refs/tags/v20.0.0".into(), moved.clone());
        repo.commits.insert(moved.clone(), json!({"sha": moved}));
    }
    assert!(!verdict(&server.sweep("2026-10-15T00:30:00Z").await).1);
    check_transcript();
}

/// `registry.example/spec/base`: tag `1.0` at the digest `current` holds,
/// and the content of every image in `images`. Anything else is not found.
fn image_registry(
    hosts: &Hosts,
    current: Arc<std::sync::Mutex<String>>,
    images: BTreeMap<String, String>,
) {
    hosts.script("registry.example", move |request, _| {
        let path = request.url().path();
        let respond = |status: u16, body: Vec<u8>| patchula_http::Response {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            headers: Default::default(),
            body: body.into(),
            stale: None,
        };
        if path == "/v2/spec/base/tags/list" {
            return respond(200, serde_json::to_vec(&json!({"tags": ["1.0"]})).unwrap());
        }
        let current = current.lock().unwrap().clone();
        if current == "fail" {
            return respond(500, Vec::new());
        }
        if path == "/v2/spec/base/manifests/1.0" {
            let mut response = respond(200, Vec::new());
            response
                .headers
                .insert("docker-content-digest", current.parse().unwrap());
            return response;
        }
        match images.get(path) {
            Some(body) => respond(200, body.clone().into_bytes()),
            None => respond(404, Vec::new()),
        }
    });
}

/// An image index for `linux/amd64`, with its SBOM as an attestation
/// inside the index when `attested`: its digest and the registry paths
/// that serve it.
fn image(seed: &str, attested: bool) -> (String, BTreeMap<String, String>) {
    use sha2::Digest as _;
    let sha = |text: &str| {
        let hex: String = sha2::Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{hex}")
    };
    let spdx = json!({
        "_type": "https://in-toto.io/Statement/v0.1",
        "predicateType": "https://spdx.dev/Document",
        "subject": [],
        "predicate": {"spdxVersion": "SPDX-2.3",
            "creationInfo": {"creators": ["Organization: Docker, Inc", "Tool: docker-scout-1.18.1"]},
            "packages": [{"name": "openssl", "externalRefs": [{"referenceType": "purl",
                "referenceLocator": "pkg:deb/debian/openssl@1?os_name=debian&os_version=12"}]}]}
    })
    .to_string();
    let child = sha(&format!("{seed}{spdx}"));
    let attestation = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","layers":[{{"mediaType":"application/vnd.in-toto+json","digest":"{}","size":{},"annotations":{{"in-toto.io/predicate-type":"https://spdx.dev/Document"}}}}]}}"#,
        sha(&spdx),
        spdx.len()
    );
    let mut manifests =
        vec![json!({"digest": child, "platform": {"os": "linux", "architecture": "amd64"}})];
    if attested {
        manifests.push(json!({"digest": sha(&attestation),
            "platform": {"os": "unknown", "architecture": "unknown"},
            "annotations": {"vnd.docker.reference.type": "attestation-manifest",
                "vnd.docker.reference.digest": child}}));
    }
    let index = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": manifests,
    })
    .to_string();
    let digest = sha(&index);
    let paths = BTreeMap::from([
        (format!("/v2/spec/base/manifests/{digest}"), index),
        (
            format!("/v2/spec/base/manifests/{}", sha(&attestation)),
            attestation,
        ),
        (format!("/v2/spec/base/blobs/{}", sha(&spdx)), spdx),
    ]);
    (digest, paths)
}

/// `demo/app` pinning `registry.example/spec/base:1.0` at `digest`, read
/// with no release-age wait.
fn pinned(digest: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nprs { dashboard = false }\ndefaults { waitHours = 0\n releaseNotes = false }\nmanagers = new Listing { \"dockerfile\" }\n".into(),
        ),
        (
            "Dockerfile".into(),
            format!("FROM registry.example/spec/base:1.0@{digest}\n"),
        ),
    ])
}

/// A server installation pinning an image whose tag is at `current`.
async fn image_server(
    images: BTreeMap<String, String>,
    pin: &str,
    current: &Arc<std::sync::Mutex<String>>,
) -> Server {
    let server = Server::new(pinned(pin)).await;
    image_registry(&server.fake.hosts, current.clone(), images);
    server
}

/// An image tag the poller never reads is read again in the sweep's
/// prefetch: while it answers the digest the answer read, the lookup is
/// skipped; once the tag moves to another digest, the lookup runs and
/// proposes it.
#[tokio::test]
async fn a_moved_image_digest_stops_the_skip() {
    let (old, mut images) = image("old", false);
    let (new, more) = image("new", false);
    images.extend(more);
    let current = Arc::new(std::sync::Mutex::new(old.clone()));
    let server = image_server(images, &old, &current).await;
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:20:00Z").await),
        (true, true)
    );
    *current.lock().unwrap() = new;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:30:00Z").await),
        (false, false)
    );
    check_transcript();
}

/// A digest read that fails in the sweep's prefetch vouches for nothing:
/// the lookup runs.
#[tokio::test]
async fn a_failed_digest_read_stops_the_skip() {
    let (old, images) = image("old", false);
    let current = Arc::new(std::sync::Mutex::new(old.clone()));
    let server = image_server(images, &old, &current).await;
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:20:00Z").await),
        (true, true)
    );
    *current.lock().unwrap() = "fail".into();
    assert!(!verdict(&server.sweep("2026-10-15T00:30:00Z").await).1);
    check_transcript();
}

/// A server installation pinning an image built with `attested`, with
/// advisories read, so the image's SBOM is part of its answer.
async fn sbom_server(attested: bool) -> Server {
    let (pin, images) = image("pinned", attested);
    let current = Arc::new(std::sync::Mutex::new(pin.clone()));
    let mut server = image_server(images, &pin, &current).await;
    server.fake.hosts.script("api.osv.dev", |request, body| {
        assert_eq!(request.url().path(), "/v1/querybatch");
        let queries = body["queries"].as_array().map_or(0, Vec::len);
        patchula_http::Response {
            status: reqwest::StatusCode::OK,
            headers: Default::default(),
            body: serde_json::to_vec(&json!({ "results": vec![json!({}); queries] }))
                .unwrap()
                .into(),
            stale: None,
        }
    });
    server.engine = Server::engine(&server.fake, &server.cache, POLL_MS).with_advisories();
    server
}

/// An SBOM carried inside the content-addressed index is fixed by the
/// image's digest, so the sweep skips on it.
#[tokio::test]
async fn an_sbom_inside_the_index_allows_the_skip() {
    let server = sbom_server(true).await;
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:20:00Z").await),
        (true, true)
    );
    check_transcript();
}

/// An image whose SBOM the Count cannot find may publish one later under
/// the same digest, as a referrer or a cosign tag: its lookup always runs.
#[tokio::test]
async fn a_missing_sbom_stops_the_skip() {
    let server = sbom_server(false).await;
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:20:00Z").await),
        (true, false)
    );
    check_transcript();
}

/// A held-back release's eligibility is time alone changing the answer:
/// the skip holds an instant before it and the repository runs at it.
#[tokio::test]
async fn a_release_age_window_passing_stops_the_skip() {
    let server = Server::new(npm(false, 2)).await;
    server
        .releases
        .lock()
        .unwrap()
        .push(("1.1.0".into(), "2026-10-14T23:00:00Z".into()));
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:59:59Z").await),
        (true, true)
    );
    assert_eq!(
        verdict(&server.sweep("2026-10-15T01:00:00Z").await),
        (false, false)
    );
    check_transcript();
}

/// An answer computed under other operator settings (here the poll
/// interval that bounds a no-wait catalog) is looked up before it is
/// skipped with, and a config change arrives as a push, which the probe
/// catches.
#[tokio::test]
async fn a_settings_or_config_change_stops_the_skip() {
    let mut server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    server.engine = Server::engine(&server.fake, &server.cache, POLL_MS / 2);
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:10:00Z").await),
        (true, false)
    );
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:20:00Z").await),
        (true, true)
    );
    let files = npm(false, 6);
    server
        .fake
        .github
        .seed_files("main", "pushed", &files, vec![]);
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:25:00Z").await),
        (false, false)
    );
    check_transcript();
}

/// A registry entry that starts mirroring npm sends the same reads
/// elsewhere without changing its scope: the stored answer is looked up
/// again before it is skipped with.
#[tokio::test]
async fn a_mirror_change_stops_the_skip() {
    let entry = || {
        patchula_http::Credential::new("https://mirror.example", patchula_http::Auth::Anonymous)
            .unwrap()
    };
    let mut server = Server::new(npm(false, 0)).await;
    server.engine = Server::engine_with(&server.fake, &server.cache, POLL_MS, vec![entry()]);
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:10:00Z").await),
        (true, true)
    );
    let mirror = entry().mirroring("https://registry.npmjs.org").unwrap();
    assert_eq!(mirror.scope(), entry().scope());
    server.engine = Server::engine_with(&server.fake, &server.cache, POLL_MS, vec![mirror]);
    assert!(!verdict(&server.sweep("2026-10-15T00:20:00Z").await).1);
    check_transcript();
}

/// A dashboard tick whose webhook never arrived moves the issue's
/// `updatedAt`: the probe runs the repository in full.
#[tokio::test]
async fn a_dashboard_tick_stops_the_skip() {
    let server = Server::new(npm(true, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:10:00Z").await),
        (true, true)
    );
    {
        let mut state = server.fake.github.state();
        let issue = state.repo_mut().issues.values_mut().next().unwrap();
        issue["updatedAt"] = json!("2100-01-01T00:00:00Z");
    }
    assert_eq!(
        verdict(&server.sweep("2026-10-15T00:20:00Z").await),
        (false, false)
    );
    check_transcript();
}

/// A stored answer is looked up again a day after it was last computed,
/// whatever its input rows say.
#[tokio::test]
async fn a_day_old_answer_is_looked_up_again() {
    let server = Server::new(npm(false, 0)).await;
    server.run("2026-10-15T00:00:00Z").await;
    server.poll("2026-10-16T00:00:00Z").await;
    assert_eq!(
        verdict(&server.sweep("2026-10-16T00:10:00Z").await),
        (true, false)
    );
    assert_eq!(
        verdict(&server.sweep("2026-10-16T00:20:00Z").await),
        (true, true)
    );
    check_transcript();
}
