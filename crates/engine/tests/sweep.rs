//! The quiet sweep: a repository whose stored answer stands is skipped
//! without a request of its own, its replay reading only the store, and
//! each forcing condition — a changed answer, a store miss, a passed due
//! or the six-hour bound — keeps it running in full.
use patchula_cache::Cache;
use patchula_cache::watch::{Kind, Poll};
use patchula_engine::{Engine, Options, Watch};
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

/// The installation the tests' server engine settles its inputs under.
const INSTALLATION: u64 = 1;

/// A server engine over `fake`: it serves watched rows from the store
/// within six hours, and its quiet checks replay from it.
async fn engine(fake: Arc<Sandbox>) -> Engine {
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut engine = Engine::with_transport("offline-token", cache, 4, fake)
        .unwrap()
        .with_versions_host(false);
    engine.set_watch(Some(Watch {
        installation: INSTALLATION,
        poll_ms: 6 * 3_600_000,
    }));
    engine
}

/// A run at `now`, its complete repositories' inputs settled as the
/// server's finished claim would.
async fn run(engine: &Engine, now: chrono::DateTime<chrono::Utc>) -> patchula_report::Report {
    let patchula_engine::Ran {
        report, settled, ..
    } = engine
        .run_settled_at(options(), false, false, now)
        .await
        .unwrap();
    for (repo, inputs) in settled {
        engine
            .cache()
            .settle_inputs(INSTALLATION, &repo, inputs, now.timestamp_millis())
            .await
            .unwrap();
    }
    report
}

/// The poller's pass at `now` over every watched row, as the server's
/// public and installation engines would read them; `engine` reads both.
async fn poll(engine: &Engine, now: chrono::DateTime<chrono::Utc>) {
    let cache = engine.cache();
    let due = cache.due_watches(i64::MAX - 1, 1000).await.unwrap();
    let mut results = Vec::new();
    for row in due {
        let keys = [row.key.clone()];
        let public = row.scope.is_empty();
        let polled = match row.kind {
            Kind::Catalog => engine.poll_catalogs(&keys, &[], public, now).await,
            Kind::Advisory => engine.poll_advisories(&keys, public).await,
            Kind::Ref | Kind::Tag | Kind::Image => {
                engine.poll_digests(row.kind, &keys, public).await
            }
        }
        .unwrap();
        results.push((row.id, polled.into_iter().next().unwrap_or(Poll::Failed)));
    }
    cache.polled(results, now.timestamp_millis()).await.unwrap();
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

/// Nothing extracted and nothing pending: the sweep's answer is the stored
/// one, reached without a single request of the repository's own.
#[tokio::test]
async fn an_unchanged_repository_is_quiet_without_a_request() {
    let fake = sandbox(BTreeMap::from([("patchula.pkl".into(), EMPTY.to_owned())]));
    let engine = engine(fake.clone()).await;
    run(&engine, at("2026-10-15T00:00:00Z")).await;
    fake.github.state().log.clear();
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T01:00:00Z"))
        .await
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    let requests = fake.github.requests();
    assert!(requests.is_empty(), "{requests:?}");
    check_transcript();
}

/// The bound on skipping: a repository with nothing due still runs in full
/// once its last complete run is six hours old — and stays quiet just
/// before it.
#[tokio::test]
async fn the_six_hour_bound_forces_a_full_run() {
    let fake = sandbox(BTreeMap::from([("patchula.pkl".into(), EMPTY.to_owned())]));
    let engine = engine(fake.clone()).await;
    run(&engine, at("2026-10-15T00:00:00Z")).await;
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T05:59:59Z"))
        .await
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T06:00:00Z"))
        .await
        .unwrap();
    assert!(quiet.is_empty());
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
    let report = run(&engine, at("2026-10-15T00:00:00Z")).await;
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
    let report = run(&engine, at("2026-10-15T00:00:00Z")).await;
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

/// A new release in the catalog changes the answer once the poller has
/// read it: the replay serves the polled view, the hash differs and the
/// repository runs in full even though nothing about it moved. Before the
/// poll the store still holds the old catalog inside its bound, so the
/// change is honestly invisible and the repository stays quiet, and the
/// replay sends nothing either way.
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
    run(&engine, at("2026-10-15T00:00:00Z")).await;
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
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    poll(&engine, at("2026-10-15T00:31:00Z")).await;
    fake.github.state().log.clear();
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T00:32:00Z"))
        .await
        .unwrap();
    assert!(quiet.is_empty());
    let requests = fake.github.requests();
    assert!(requests.is_empty(), "{requests:?}");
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
/// the sweep skips it without a request until the six-hour bound, which
/// runs it in full again.
#[tokio::test]
async fn a_repository_without_a_config_settles_until_the_bound() {
    let fake = sandbox(BTreeMap::from([("README.md".into(), "# app\n".into())]));
    let engine = engine(fake.clone()).await;
    let report = run(&engine, at("2026-10-15T00:00:00Z")).await;
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Skipped, "{repo:?}");
    fake.github.state().log.clear();
    for instant in ["2026-10-15T01:00:00Z", "2026-10-15T05:59:59Z"] {
        let quiet = engine
            .sweep_quiet(&["demo/app".into()], at(instant))
            .await
            .unwrap();
        assert_eq!(quiet, quiet_set(&["demo/app"]), "{instant}");
    }
    let requests = fake.github.requests();
    assert!(requests.is_empty(), "{requests:?}");
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T06:00:00Z"))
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
    run(&engine, at("2026-10-15T00:00:00Z")).await;
    fake.github.state().log.clear();
    let report = run(&engine, at("2026-10-15T00:10:00Z")).await;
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
    let report = run(&engine, at("2026-10-15T00:20:00Z")).await;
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
            body: b"{}".to_vec(),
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

/// A mise listing is watched like any catalog: a repository whose answer
/// reads one (an `.nvmrc` node version) replays from the store with no
/// request and without running mise.
#[tokio::test]
async fn a_repository_with_a_mise_tool_replays_without_running_mise() {
    let fake = sandbox(BTreeMap::from([
        (
            "patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nprs { dashboard = false }\ndefaults { releaseNotes = false }\nmanagers = new Listing { \"npm\" }\n".to_owned(),
        ),
        (".nvmrc".into(), "21.0.0\n".into()),
    ]));
    let mise = Arc::new(patchula_testkit::MiseReplay::new(vec![
        patchula_testkit::Run {
            args: ["ls-remote", "--json", "--prerelease", "--", "node"]
                .map(String::from)
                .to_vec(),
            result: patchula_testkit::Outcome::Output(json!([
                {"version": "20.1.0"},
                {"version": "21.0.0"}
            ])),
        },
    ]));
    let tools = tempfile::tempdir().unwrap();
    let runner = patchula_tools::Runner::new(tools.path().join("tools.sqlite"), "offline")
        .with_executor(mise.clone());
    let engine = engine(fake.clone()).await.with_lockfile_runner(runner);
    let report = run(&engine, at("2026-10-15T00:00:00Z")).await;
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let listed = mise.lookups().len();
    assert!(listed > 0, "the run listed node");
    fake.github.state().log.clear();
    let quiet = engine
        .sweep_quiet(&["demo/app".into()], at("2026-10-15T00:30:00Z"))
        .await
        .unwrap();
    assert_eq!(quiet, quiet_set(&["demo/app"]));
    assert_eq!(mise.lookups().len(), listed, "the replay ran no mise");
    let requests = fake.github.requests();
    assert!(requests.is_empty(), "{requests:?}");
    check_transcript();
}
