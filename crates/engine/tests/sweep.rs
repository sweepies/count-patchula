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
            .unwrap();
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
        .unwrap();
    assert!(quiet.is_empty());
    // The run reads the push, and the sweep after it is quiet again.
    engine
        .run_at(options(), false, false, at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap();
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
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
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
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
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
        .unwrap();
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
        .unwrap();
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
            .unwrap();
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
        .unwrap();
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
        .unwrap();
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
        .unwrap();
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

/// A repository whose first run wrote two branches (the update and the
/// pins), their pull requests and the dashboard.
async fn written() -> (Arc<Sandbox>, Engine) {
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
            .unwrap();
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
        .unwrap();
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
            .unwrap();
        assert_eq!(quiet, quiet_set(&["demo/app"]));
    }
    let number = pull(&fake);
    fake.github.state().repo_mut().prs.get_mut(&number).unwrap()["updated_at"] =
        json!("2100-01-01T00:00:00Z");
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap();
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
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    {
        let mut state = fake.github.state();
        let issue = state.repo_mut().issues.values_mut().next().unwrap();
        issue["updatedAt"] = json!("2100-01-01T00:00:00Z");
    }
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap();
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
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    checks_pass(&fake);
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T02:00:00Z"))
        .await
        .unwrap();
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
        .unwrap();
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
            .unwrap();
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
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    check_transcript();
}
