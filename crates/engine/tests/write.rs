//! The same in-repo Pkl and token-only engine entry point used by the sandbox.
use patchula_cache::Cache;
use patchula_engine::{Engine, Options};
use patchula_http::{Exchange, Transport};
use patchula_report::{BranchStatus, Report, Status};
use patchula_testkit::github::{self, FakeGitHub, Hosts, State};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
};

/// The sandbox repository and the scripted registry and advisory hosts
/// every write test shares: GitHub comes from the shared
/// [`FakeGitHub`]; `registry.npmjs.org` and `api.osv.dev` are scripted
/// routes on a [`Hosts`] router.
struct Sandbox {
    github: Arc<FakeGitHub>,
    hosts: Arc<Hosts>,
    /// The npm registry document.
    catalog: Arc<Mutex<Value>>,
    /// Registry reads fail while set.
    fail_lookup: Arc<std::sync::atomic::AtomicBool>,
}
impl Sandbox {
    /// The locked GitHub state: arrange what the server holds and read
    /// what it recorded.
    fn state(&self) -> MutexGuard<'_, State> {
        self.github.state()
    }
    /// `(method, path, body)` for every request — GitHub and scripted
    /// hosts together — in arrival order.
    fn log(&self) -> Vec<(String, String, Value)> {
        self.hosts.log()
    }
    /// Forget every recorded request.
    fn clear_log(&self) {
        self.hosts.clear();
    }
}
impl Transport for Sandbox {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        self.hosts.send(request)
    }
}

/// The files every sandboxed repository starts with. No lockfile plans: a
/// project with none would be offered one, and a refresh takes Bun's serial
/// lock after an update's run, where waiting stops a paused clock.
fn base_files() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"npm\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } } }\n".into(),
        ),
        (
            "package.json".into(),
            "{\n  \"dependencies\": {\"fixture\": \"1.0.0\"}\n}\n".into(),
        ),
    ])
}

/// A `demo/sandbox` repository holding `files` — `lock` names an extra
/// lock-file entry whose blob serves `{}`; `extra` entries join the tree
/// verbatim — behind a router scripting the npm registry and OSV.
fn sandbox(files: BTreeMap<String, String>, lock: Option<&str>, extra: Vec<Value>) -> Arc<Sandbox> {
    let github = Arc::new(FakeGitHub::new("demo/sandbox"));
    let hosts = Arc::new(Hosts::new(github.clone()));
    let catalog = Arc::new(Mutex::new(
        json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}}}),
    ));
    let fail_lookup = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let osv = Arc::new(Mutex::new(json!({"results":[{}]})));
    {
        let catalog = catalog.clone();
        let fail = fail_lookup.clone();
        hosts.script("registry.npmjs.org", move |_, _| {
            if fail.load(std::sync::atomic::Ordering::Relaxed) {
                github::json(503, json!({}))
            } else {
                github::json(200, catalog.lock().unwrap().clone())
            }
        });
    }
    {
        let osv = osv.clone();
        hosts.script("api.osv.dev", move |_, _| {
            github::json(200, osv.lock().unwrap().clone())
        });
    }
    let mut extra = extra;
    if let Some(lock) = lock {
        extra.push(json!({"path":lock,"sha":"unselected-lock","type":"blob","mode":"100644"}));
    }
    github.seed_files("main", "base", &files, extra);
    {
        let mut state = github.state();
        let repo = state.repo_mut();
        if lock.is_some() {
            repo.blobs.insert("unselected-lock".into(), "{}".into());
        }
        repo.checks =
            vec![json!({"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"})];
    }
    Arc::new(Sandbox {
        github,
        hosts,
        catalog,
        fail_lookup,
    })
}

/// The one signed patchula commit a branch head carries — the same commit
/// the write path proves it owns before deleting.
fn ours(sha: &str) -> Value {
    json!({"sha":sha,"tree":{"sha":"base-tree"},
           "message":format!("update\n\nPatchula: v1\nPatchula-Branch: b\nPatchula-Base: {}", "b".repeat(40)),
           "verification":{"verified":true}})
}

/// A `heads/name` ref at `sha` — one owned patchula commit — for the
/// `/branches` listing cleanup inspects.
fn branch(github: &FakeGitHub, name: &str, sha: &str) {
    let mut state = github.state();
    let repo = state.repo_mut();
    repo.refs.insert(format!("refs/heads/{name}"), sha.into());
    repo.commits.insert(sha.into(), ours(sha));
}

struct Rotating(std::sync::atomic::AtomicUsize);
struct Authenticated(Arc<Sandbox>);
impl Transport for Authenticated {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        if request.url().host_str() == Some("api.github.com") {
            let auth = &request.headers()["authorization"];
            assert!(auth.is_sensitive());
            assert!(auth.to_str().unwrap().starts_with("Bearer offline-token-"));
        } else {
            assert!(!request.headers().contains_key("authorization"));
        }
        self.0.send(request)
    }
}
impl patchula_github::Credentials for Rotating {
    fn scope(&self) -> &str {
        "offline-app:1/installation:10"
    }
    fn token(&self) -> patchula_github::Token<'_> {
        let count = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move { Ok(format!("offline-token-{count}")) })
    }
}

/// Hash this test's recorded requests and compare them with the snapshot;
/// `PATCHULA_UPDATE_TRANSCRIPTS=1` rewrites it instead.
fn check_transcript() {
    let snapshot = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv");
    patchula_testkit::transcripts::check(&snapshot);
}

/// Pin this test's run depths: each `elapsed` is a repetition's virtual
/// time on the paused clock divided by the fake's per-request `latency` —
/// the round trips on the run's critical path. The pin is exact: every
/// repetition must end the pinned number of waves after it began, and an
/// elapsed off the latency grid fails too — a wobble means a real wait
/// reached the run without the clock seeing it. The transcript multiset
/// still pins which requests are made; depth only pins when they are
/// sent.
fn check_depth(latency: std::time::Duration, samples: Vec<std::time::Duration>) {
    let snapshot = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/depth.tsv");
    patchula_testkit::transcripts::depth(&snapshot, latency, samples);
}
#[tokio::test]
async fn installation_and_caller_token_batches_match_and_token_rotation_keeps_receipts_warm() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-15T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let cli_fake = sandbox(base_files(), None, vec![]);
    let server_fake = sandbox(base_files(), None, vec![]);
    let cli_cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let server_cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let credentials = Arc::new(Rotating(Default::default()));
    let cli = Engine::with_transport("offline-caller-token", cli_cache, 4, cli_fake)
        .unwrap()
        .with_versions_host(false)
        .with_recheck(patchula_words::Recheck::Now);
    let server = Engine::with_credentials(
        credentials.clone(),
        server_cache,
        4,
        Arc::new(Authenticated(server_fake.clone())),
        Default::default(),
        Default::default(),
    )
    .unwrap()
    .with_recheck(patchula_words::Recheck::Now);
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let mut cli_report = cli.run_at(options(), false, false, now).await.unwrap();
    let mut server_report = server.run_at(options(), false, false, now).await.unwrap();
    cli_report.stats = None;
    server_report.stats = None;
    assert_eq!(cli_report, server_report);
    server_fake.state().log.clear();
    let repeated = server.run_at(options(), false, false, now).await.unwrap();
    assert_eq!(
        repeated.actions.unwrap().branches[0].status,
        BranchStatus::Unchanged
    );
    assert!(server_fake.state().writes().is_empty());
    assert!(credentials.0.load(std::sync::atomic::Ordering::Relaxed) > 2);
    check_transcript();
}

/// A new commit that leaves the files the scan reads as they were reuses the
/// earlier extraction and config, and reads no blob again.
#[tokio::test]
async fn a_commit_that_changes_no_read_file_reuses_the_extraction() {
    let fake = sandbox(base_files(), None, vec![]);
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let run = || {
        engine.run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            true,
            false,
        )
    };
    let first = run().await.unwrap();
    assert_eq!(first.stats.as_ref().unwrap().extraction_hits, 0);
    {
        let mut state = fake.state();
        let repo = state.repo_mut();
        repo.move_base("moved");
        repo.refs.insert("refs/heads/main".into(), "moved".into());
        repo.commits.insert("moved".into(), ours("moved"));
    }
    fake.clear_log();
    let second = run().await.unwrap();
    assert_eq!(second.repositories[0].commit.as_deref(), Some("moved"));
    assert_eq!(second.stats.as_ref().unwrap().extraction_hits, 1);
    let reads = fake.log();
    assert!(
        !reads
            .iter()
            .any(|(_, path, body)| path.contains("/git/blobs/")
                || body["query"]
                    .as_str()
                    .is_some_and(|q| q.contains("... on Blob"))),
        "{reads:?}"
    );
    let found = |report: &patchula_report::Report| {
        report.repositories[0]
            .package_files
            .iter()
            .flat_map(|file| &file.dependencies)
            .map(|dep| (dep.name.clone(), dep.current.clone(), dep.updates.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(found(&second), found(&first));
    check_transcript();
}

/// A repository keeps one row of each state derived from its files however
/// many commits it is scanned at, whether a push changed a file the scan
/// reads or not, and the extraction row does not carry the text of a file
/// with no dependency in it.
#[tokio::test]
async fn saved_extractions_do_not_accumulate_per_commit() {
    let mut files = base_files();
    // A large manifest the scan reads and finds nothing in, made of hex so
    // compression alone cannot shrink it away.
    let mut seed: u64 = 1;
    let noise: String = (0..1 << 18)
        .map(|_| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            format!("{:02x}", (seed >> 56) as u8)
        })
        .collect();
    files.insert(
        "tools/package.json".into(),
        format!("{{\"name\": \"tools\", \"description\": \"{noise}\"}}\n"),
    );
    let fake = sandbox(files.clone(), None, vec![]);
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-installation", cache.clone(), 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let run = || {
        engine.run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            true,
            false,
        )
    };
    let first = run().await.unwrap();
    assert_eq!(first.repositories[0].status, Status::Complete);
    for commit in ["second", "third"] {
        fake.state().repo_mut().move_base(commit);
        let report = run().await.unwrap();
        assert_eq!(report.repositories[0].commit.as_deref(), Some(commit));
    }
    files.insert(
        "package.json".into(),
        "{\n  \"dependencies\": {\"fixture\": \"1.0.0\", \"other\": \"1.0.0\"}\n}\n".into(),
    );
    fake.github.seed_files("main", "fourth", &files, vec![]);
    let last = run().await.unwrap();
    assert_eq!(last.repositories[0].commit.as_deref(), Some("fourth"));
    for name in [
        "config",
        "config-files",
        "extract",
        "extract-texts",
        "files",
    ] {
        let rows = cache.state_rows(name).await.unwrap();
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
    }
    let extract = cache.state_rows("extract").await.unwrap();
    assert!(extract[0].1 < 64 * 1024, "{extract:?}");
    check_transcript();
}

/// A lookup saves the texts only planning reads beside its extraction, and
/// a later dry run plans from them as a cold one does. A run that finds
/// the texts row missing extracts again rather than plan without them.
#[tokio::test]
async fn a_run_plans_from_the_texts_a_lookup_saved() {
    let fake = sandbox(base_files(), None, vec![]);
    let directory = tempfile::tempdir().unwrap();
    let engine = |cache: Cache| {
        Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false)
    };
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let planned = |report: &Report| {
        assert_eq!(report.repositories[0].status, Status::Complete);
        let branches = &report.actions.as_ref().unwrap().branches;
        assert_eq!(branches.len(), 1, "{branches:?}");
        assert!(
            branches[0].files[0].diff.contains("\"fixture\": \"2.0.0\""),
            "{:?}",
            branches[0].files
        );
        serde_json::to_value(branches).unwrap()
    };
    let cold_cache = Cache::open(directory.path().join("cold.sqlite"), Default::default())
        .await
        .unwrap();
    let cold = planned(
        &engine(cold_cache)
            .run(options(), true, false)
            .await
            .unwrap(),
    );

    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let looked = engine(cache.clone()).lookup(options()).await.unwrap();
    assert_eq!(looked.repositories[0].status, Status::Complete);
    assert_eq!(cache.state_rows("extract-texts").await.unwrap().len(), 1);
    let warm = engine(cache.clone())
        .run(options(), true, false)
        .await
        .unwrap();
    assert_eq!(warm.stats.as_ref().unwrap().extraction_hits, 1);
    assert_eq!(planned(&warm), cold);

    let copy = cache
        .copy_without(&directory.path().join("copy.sqlite"), &["extract-texts"])
        .await
        .unwrap();
    let rerun = engine(copy.clone())
        .run(options(), true, false)
        .await
        .unwrap();
    assert_eq!(planned(&rerun), cold);
    assert_eq!(copy.state_rows("extract-texts").await.unwrap().len(), 1);
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn steady_runs_only_lookup_and_one_inventory_with_open_or_closed_updates() {
    let mut keep = Vec::new();
    for closed in [false, true] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        fake.state().settings.latency = std::time::Duration::from_millis(200);
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
            .await
            .unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let run = || {
            engine.run(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    ..Default::default()
                },
                false,
                false,
            )
        };
        let first = run().await.unwrap();
        assert_eq!(
            first.actions.as_ref().unwrap().branches[0].status,
            BranchStatus::Created
        );
        if closed {
            fake.state().repo_mut().prs.get_mut(&1).unwrap()["state"] = json!("closed");
            let verified = run().await.unwrap();
            assert_eq!(
                verified.actions.as_ref().unwrap().branches[0].status,
                BranchStatus::Skipped
            );
        }
        // Reopen the persistent cache with a new engine: no process-local proof.
        drop(engine);
        let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
            .await
            .unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        fake.clear_log();
        fake.state().log.clear();
        let started = tokio::time::Instant::now();
        let report = engine
            .run(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    ..Default::default()
                },
                false,
                false,
            )
            .await
            .unwrap();
        assert_eq!(report.repositories[0].status, Status::Complete);
        assert!(
            fake.state().writes().is_empty(),
            "steady dashboard must not mutate"
        );
        assert_eq!(
            report.actions.as_ref().unwrap().branches[0].status,
            if closed {
                BranchStatus::Skipped
            } else {
                BranchStatus::Unchanged
            }
        );
        let requests = fake.log();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(
            requests
                .iter()
                .filter(|(_, path, body)| path == "/graphql"
                    && body["query"] == patchula_update::INVENTORY_QUERY)
                .count(),
            1
        );
        // The scan's head comes from the inventory.
        assert_eq!(
            requests
                .iter()
                .filter(|(method, path, _)| method == "GET"
                    && matches!(
                        path.as_str(),
                        "/repos/demo/sandbox" | "/repos/demo/sandbox/branches/main"
                    ))
                .count(),
            0
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(method, path, _)| method == "GET" && path == "/fixture")
                .count(),
            1
        );
        eprintln!(
            "steady closed={closed}: {} requests (npm lookup + inventory), {:?} at 200ms synthetic latency",
            requests.len(),
            started.elapsed()
        );
    }
    check_transcript();
}

/// GitHub's branch rename keeps an open pull request and repoints its
/// head: moved outside `prs.branch`, the branch is invisible to the
/// steady-state refs walk. The receipts still name it, so the run must
/// take the full write path — the REST pull listing and cleanup's own
/// branch list see every branch — and the renamed branch's pull request
/// is closed as obsolete and the branch deleted, exactly as an
/// unfiltered run would.
#[tokio::test(start_paused = true)]
async fn a_branch_renamed_outside_the_prefix_still_takes_the_full_write_path() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let run = || {
        engine.run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
        )
    };
    let first = run().await.unwrap();
    assert_eq!(
        first.actions.as_ref().unwrap().branches[0].status,
        BranchStatus::Created
    );
    {
        let mut state = fake.state();
        let repo = state.repo_mut();
        // The rename: the ref moves outside the prefix and the open pull
        // request's head follows it — the filtered refs walk cannot see
        // either.
        let (name, sha) = repo
            .refs
            .iter()
            .find(|(name, _)| name.starts_with("refs/heads/patchula/"))
            .map(|(name, sha)| (name.clone(), sha.clone()))
            .unwrap();
        repo.refs.remove(&name);
        repo.refs.insert("refs/heads/human/renamed".into(), sha);
        repo.prs.get_mut(&1).unwrap()["head"]["ref"] = json!("human/renamed");
        // Drop the update itself, so no plan names the receipted branch.
        let content = "{\"dependencies\":{\"fixture\":\"2.0.0\"}}\n";
        let sha = patchula_github::blob_sha(content.as_bytes());
        repo.blobs.insert(sha.clone(), content.into());
        for entry in repo
            .trees
            .get_mut("base-tree")
            .unwrap()
            .as_array_mut()
            .unwrap()
        {
            if entry["path"] == "package.json" {
                entry["sha"] = json!(sha);
            }
        }
    }
    fake.clear_log();
    let report = run().await.unwrap();
    assert_eq!(report.repositories[0].status, Status::Complete);
    {
        let state = fake.state();
        let repo = state.repo();
        assert_eq!(repo.prs[&1]["state"], "closed");
        assert!(!repo.refs.contains_key("refs/heads/human/renamed"));
    }
    // The filtered walk ran — `refs(query:)` held the prefix — and the
    // receipted branch's absence took the full write path: the REST pull
    // listing and cleanup's own branch list, not the settled run's few
    // requests.
    let requests = fake.log();
    assert!(
        requests
            .iter()
            .any(|(_, path, body)| path == "/graphql"
                && body["variables"]["refQuery"] == "patchula/"),
        "{requests:?}"
    );
    for listed in ["pulls", "branches"] {
        assert!(
            requests.iter().any(|(method, path, _)| method == "GET"
                && path == &format!("/repos/demo/sandbox/{listed}")),
            "{listed}: {requests:?}"
        );
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn dashboard_renames_are_preserved_and_disabling_closes_only_the_owned_issue() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache.clone(), 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let run = |config| {
        engine.run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config,
                ..Default::default()
            },
            false,
            false,
        )
    };
    run(None).await.unwrap();
    fake.state().repo_mut().issues.get_mut(&100).unwrap()["title"] = json!("Owner dashboard title");
    fake.state().log.clear();
    run(None).await.unwrap();
    assert!(fake.state().writes().is_empty());
    assert_eq!(
        fake.state().repo().issues[&100]["title"],
        "Owner dashboard title"
    );
    // Simulate the previous layout while retaining the cached content hash.
    {
        let mut state = fake.state();
        let issue = state.repo_mut().issues.get_mut(&100).unwrap();
        let body = issue["body"].as_str().unwrap();
        let (actions, details) = body.split_once("\n<details>").unwrap();
        let (intro, prs) = actions.split_once("\n## Open PRs").unwrap();
        issue["body"] = json!(format!("{intro}\n<details>{details}\n## Open PRs{prs}"));
    }
    run(None).await.unwrap();
    {
        let writes = fake.state().writes().clone();
        assert_eq!(
            writes.len(),
            1,
            "layout migration must only patch the dashboard"
        );
        assert!(writes[0].0.contains("/issues/"));
    }
    fake.state().log.clear();
    run(None).await.unwrap();
    assert!(
        fake.state().writes().is_empty(),
        "unchanged content hash must converge after one patch"
    );
    let mut config = default_config();
    config.prs.dashboard = false;
    config.defaults.wait_hours = 0;
    assert!(
        patchula_update::dashboard::issue_number(&cache, "demo/sandbox")
            .await
            .is_some()
    );
    run(Some(config)).await.unwrap();
    assert_eq!(fake.state().repo().issues[&100]["state"], "CLOSED");
    assert_eq!(
        patchula_update::dashboard::issue_number(&cache, "demo/sandbox").await,
        None,
        "a closed dashboard is forgotten"
    );
    fake.state().log.clear();
    let mut config = default_config();
    config.prs.dashboard = false;
    config.defaults.wait_hours = 0;
    run(Some(config)).await.unwrap();
    assert!(fake.state().writes().is_empty());
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn owner_closure_during_publication_keeps_repository_successful() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let run = || {
        engine.run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
        )
    };
    run().await.unwrap();
    // Invalidate the write receipt without changing the ownership marker.
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["title"] = json!("operator title");
    fake.github.close_pulls_on_read();
    let report = run().await.unwrap();
    assert_eq!(report.repositories[0].status, Status::Complete);
    let pr = &report.actions.as_ref().unwrap().pull_requests[0];
    assert_eq!(pr.status, patchula_report::PullRequestStatus::Skipped);
    assert!(pr.reason.as_deref().unwrap().contains("closed-by-owner"));
    check_transcript();
}
#[tokio::test(start_paused = true)]
async fn token_only_run_uses_repository_config_cold_and_cached_and_reports_actions() {
    let mut keep = Vec::new();
    for (lock, allow, dry_run) in [
        (false, false, true),
        (false, false, false),
        (true, false, false),
        (true, true, true),
        (true, true, false),
    ] {
        let fake = sandbox(base_files(), lock.then_some("bun.lockb"), vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        for repeat in 0..2 {
            let report = engine
                .run(
                    Options {
                        repositories: vec!["demo/sandbox".into()],
                        ..Default::default()
                    },
                    dry_run,
                    allow,
                )
                .await
                .unwrap();
            assert_eq!(
                report.repositories[0].status,
                Status::Complete,
                "{report:?}"
            );
            Report::from_json(&serde_json::to_vec(&report).unwrap()).unwrap();
            let actions = report.actions.as_ref().unwrap();
            assert_eq!(
                actions.schema_version,
                patchula_report::ACTIONS_SCHEMA_VERSION
            );
            assert_eq!(actions.dry_run, dry_run);
            assert_eq!(actions.branches.len(), 1, "{actions:?}");
            let action = &actions.branches[0];
            assert_eq!(action.lockfile_pending, lock);
            assert_eq!(
                action.status,
                if lock && !allow {
                    BranchStatus::Skipped
                } else if dry_run {
                    BranchStatus::Planned
                } else {
                    if repeat == 0 {
                        BranchStatus::Created
                    } else {
                        BranchStatus::Unchanged
                    }
                },
                "{action:?}"
            );
            assert!(
                action.files[0]
                    .diff
                    .contains("+  \"dependencies\": {\"fixture\": \"2.0.0\"}")
            );
            if dry_run {
                assert!(fake.state().writes().is_empty());
            } else if lock && !allow {
                assert!(
                    fake.state()
                        .writes()
                        .iter()
                        .all(|(p, _)| p.contains("/issues"))
                );
            }
            if repeat == 1 {
                assert_eq!(report.stats.as_ref().unwrap().extraction_hits, 1);
            }
        }
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn an_advertised_server_is_hidden_in_the_pr_and_the_dashboard() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Options::default()
    };
    // Turning it on later still reaches the PR the first run wrote.
    for server in [None, Some("https://patchula.acme.dev")] {
        fake.state().log.clear();
        engine.set_advertised_server(server.map(str::to_owned));
        let report = engine.run(options(), false, false).await.unwrap();
        assert_eq!(
            report.repositories[0].status,
            Status::Complete,
            "{report:?}"
        );
    }
    let writes = fake.state().writes().clone();
    for kind in ["/pulls", "/issues"] {
        let body = writes
            .iter()
            .filter(|(path, _)| path.contains(kind))
            .find_map(|(_, body)| body["body"].as_str())
            .unwrap_or_else(|| panic!("no {kind} write: {writes:?}"));
        assert_eq!(
            patchula_update::advertise::find(body),
            Some("https://patchula.acme.dev"),
            "{kind}"
        );
    }
    check_transcript();
}

struct FailTools;

/// GitHub offers native auto-merge only on a PR that cannot be merged yet, so
/// a PR whose merge state is CLEAN, UNSTABLE (non-required checks failing or
/// pending) or HAS_HOOKS is refused with "is in <state> status". That is not an
/// error, and no licence to merge: the Count's own merge takes over on a later
/// run, behind the same state and check gate. Other states stay errors.
#[tokio::test(start_paused = true)]
async fn a_pr_github_finds_mergeable_now_is_merged_by_the_count_only_when_clean_and_green() {
    // (state in the refusal, state of the PR on the next run, checks, merges)
    let mut keep = Vec::new();
    for (refusal, state, checks, merges) in [
        ("clean", "clean", "none", false),
        ("clean", "clean", "pass", true),
        ("unstable", "unstable", "fail", false),
        ("unstable", "clean", "pass", true),
        ("has_hooks", "has_hooks", "pass", false),
        ("dirty", "dirty", "pass", false),
    ] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        fake.state().repo_mut().merge.auto_merge = true;
        // GitHub answers UNPROCESSABLE for a PR it finds mergeable already.
        fake.github
            .on(github::Matcher::Graphql("enablePullRequestAutoMerge"))
            .respond(
                200,
                json!({"data":{"enablePullRequestAutoMerge":null},
                       "errors":[{"type":"UNPROCESSABLE",
                                  "message":format!("Pull request Pull request is in {refusal} status")}]}),
            );
        match checks {
            "none" => fake.state().repo_mut().checks.clear(),
            "fail" => fake.state().repo_mut().checks[0]["conclusion"] = json!("FAILURE"),
            _ => {}
        }
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let mut config = checkbox_config();
        config.defaults.merge = true;
        let now = "2026-10-15T12:00:00Z".parse().unwrap();
        let first = engine
            .run_at(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    config: Some(config.clone()),
                    ..Default::default()
                },
                false,
                false,
                now,
            )
            .await
            .unwrap();
        let actions = first.actions.unwrap();
        // The refusal of a state that is not mergeable now is still an error.
        assert_eq!(
            actions
                .pull_requests
                .iter()
                .any(|a| a.status == patchula_report::PullRequestStatus::Error),
            refusal == "dirty",
            "{refusal}: {actions:?}"
        );
        if refusal == "dirty" {
            continue;
        }
        assert_eq!(
            actions.branches[0].status,
            BranchStatus::Created,
            "{refusal}"
        );
        let enables = fake
            .state()
            .writes()
            .iter()
            .filter(|(_, b)| {
                b["query"]
                    .as_str()
                    .is_some_and(|q| q.contains("enablePullRequestAutoMerge"))
            })
            .count();
        assert_eq!(enables, 1, "{refusal}: GitHub is asked once");
        assert!(fake.state().repo_mut().prs[&1]["auto_merge"].is_null());
        assert!(
            !fake
                .log()
                .iter()
                .any(|(_, path, body)| path.ends_with("/merge")
                    || body["query"] == patchula_update::automerge::CHECKS_QUERY),
            "{refusal}: a new PR waits for a later run"
        );
        fake.state().repo_mut().prs.get_mut(&1).unwrap()["mergeable_state"] = json!(state);
        fake.clear_log();
        let report = engine
            .run_at(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    config: Some(config.clone()),
                    ..Default::default()
                },
                false,
                false,
                now,
            )
            .await
            .unwrap();
        let actions = &report.actions.as_ref().unwrap().pull_requests;
        assert!(
            actions
                .iter()
                .all(|a| a.status != patchula_report::PullRequestStatus::Error),
            "{refusal}: {actions:?}"
        );
        assert_eq!(
            actions
                .iter()
                .any(|a| a.status == patchula_report::PullRequestStatus::Merged),
            merges,
            "{refusal}/{state}/{checks}: {actions:?}"
        );
        let merged = fake
            .log()
            .iter()
            .any(|(_, path, _)| path.ends_with("/merge"));
        assert_eq!(merged, merges, "{refusal}/{state}/{checks}");
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn fallback_auto_merge_requires_a_prior_receipt_and_every_current_head_check() {
    let mut keep = Vec::new();
    for case in [
        "green",
        "neutral-skipped-status",
        "status-only",
        "pending",
        "failure",
        "cancelled",
        "no-checks",
        "pending-status",
        "failed-status",
        "late-page-failure",
        "draft",
        "conflict",
        "protected",
        "behind",
        "unknown",
        "head-race",
        "human-head",
        "human-owner",
        "api-refusal",
        "delete-race",
    ] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache.clone(), 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let mut config = checkbox_config();
        config.defaults.merge = true;
        let now = "2026-10-15T12:00:00Z".parse().unwrap();
        let first = checkbox_run(&engine, &config, now).await;
        assert_eq!(
            first.actions.unwrap().branches[0].status,
            BranchStatus::Created
        );
        assert!(
            !fake
                .log()
                .iter()
                .any(|(_, path, body)| path.ends_with("/merge")
                    || body["query"] == patchula_update::automerge::CHECKS_QUERY),
            "{case}: new PR must wait for another run"
        );
        match case {
            "neutral-skipped-status" => fake.state().repo_mut().checks = vec![
                json!({"__typename":"CheckRun","status":"COMPLETED","conclusion":"NEUTRAL"}),
                json!({"__typename":"CheckRun","status":"COMPLETED","conclusion":"SKIPPED"}),
                json!({"__typename":"StatusContext","state":"SUCCESS"}),
            ],
            "status-only" => fake.state().repo_mut().checks = vec![json!({"__typename":"StatusContext","state":"SUCCESS"})],
            "pending" => fake.state().repo_mut().checks[0]["status"] = json!("IN_PROGRESS"),
            "failure" => fake.state().repo_mut().checks[0]["conclusion"] = json!("FAILURE"),
            "cancelled" => fake.state().repo_mut().checks[0]["conclusion"] = json!("CANCELLED"),
            "no-checks" => fake.state().repo_mut().checks.clear(),
            "pending-status" | "failed-status" => fake.state().repo_mut().checks.push(json!({"__typename":"StatusContext","state":if case == "pending-status" {"PENDING"} else {"FAILURE"}})),
            "late-page-failure" => {
                let green = fake.state().repo_mut().checks[0].clone();
                fake.state().repo_mut().checks = vec![green; 101];
                fake.state().repo_mut().checks[100]["conclusion"] = json!("FAILURE");
            }
            "draft" => fake.state().repo_mut().prs.get_mut(&1).unwrap()["draft"] = json!(true),
            "conflict" => fake.state().repo_mut().prs.get_mut(&1).unwrap()["mergeable"] = json!(false),
            "protected" | "behind" | "unknown" => fake.state().repo_mut().prs.get_mut(&1).unwrap()["mergeable_state"] = json!(if case == "protected" {"blocked"} else {case}),
            // A human push lands between the pull read and the checks read.
            "head-race" => fake
                .github
                .on(github::Matcher::Graphql("statusCheckRollup"))
                .times(1)
                .mutate(|state, _| {
                    state.repo_mut().prs.values_mut().next().unwrap()["head"]["sha"] =
                        json!("human-commit");
                }),
            "human-head" => fake.state().repo_mut().prs.get_mut(&1).unwrap()["head"]["sha"] = json!("human-commit"),
            "human-owner" => fake.state().repo_mut().prs.get_mut(&1).unwrap()["user"]["login"] = json!("human"),
            // GitHub declines the merge without saying why.
            "api-refusal" => fake
                .github
                .on(github::Matcher::PullMerge {
                    repo: "demo/sandbox".into(),
                    number: None,
                })
                .respond(200, json!({"merged":false,"sha":"merged-base"})),
            "delete-race" => fake.github.ref_delete_fails("head changed"),
            _ => {}
        }
        // The head the client knows before this run (delete-race zeroes the
        // recorded PR head when the branch ref is deleted).
        let head = fake.state().repo().prs[&1]["head"]["sha"].clone();
        fake.clear_log();
        fake.state().log.clear();
        let report = engine
            .run_at(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    config: Some(config.clone()),
                    ..Default::default()
                },
                false,
                false,
                now,
            )
            .await
            .unwrap();
        let merges = matches!(
            case,
            "green" | "neutral-skipped-status" | "status-only" | "delete-race"
        );
        let actions = &report.actions.as_ref().unwrap().pull_requests;
        assert_eq!(
            actions
                .iter()
                .any(|a| a.status == patchula_report::PullRequestStatus::Merged),
            merges,
            "{case}: {report:?}"
        );
        let requests = fake.log();
        let merge_requests: Vec<_> = requests
            .iter()
            .filter(|(_, path, _)| path.ends_with("/merge"))
            .collect();
        assert_eq!(
            merge_requests.len(),
            usize::from(merges || case == "api-refusal"),
            "{case}: {requests:?}"
        );
        if let Some((method, _, body)) = merge_requests.first() {
            assert_eq!(method, "PUT");
            assert_eq!(*body, json!({"sha":head,"merge_method":"squash"}));
        }
        let deletes: Vec<_> = requests
            .iter()
            .filter(|(_, _, b)| {
                b["query"] == patchula_update::REF_UPDATE
                    && b["variables"]["input"]["refUpdates"][0]["afterOid"]
                        == "0000000000000000000000000000000000000000"
            })
            .collect();
        assert_eq!(deletes.len(), usize::from(merges), "{case}");
        if let Some((_, _, body)) = deletes.first() {
            assert_eq!(
                body["variables"]["input"]["refUpdates"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                body["variables"]["input"]["refUpdates"][0]["beforeOid"],
                head
            );
        }
        let dashboard = fake.state().repo().issues[&100]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        if merges {
            assert!(
                dashboard.contains("## Merged") && dashboard.contains("merged by patchula"),
                "{case}: {dashboard}"
            );
            let receipts = patchula_update::stored_receipts(&cache, "demo/sandbox", "patchula/")
                .await
                .unwrap()
                .unwrap();
            assert!(
                receipts["writes"].as_object().unwrap().is_empty(),
                "merged heads must not remain eligible for another merge"
            );
            let github = patchula_github::Client::with_transport(
                "offline-installation",
                cache.clone(),
                Default::default(),
                fake.clone(),
            )
            .unwrap();
            let inventory =
                patchula_update::Inventory::read(&github, &cache, &report.repositories[0], &config)
                    .await
                    .unwrap();
            let prs = patchula_update::automerge::dashboard_history(
                &inventory,
                inventory.pull_requests("demo/sandbox"),
                &[],
            );
            let next_dashboard = patchula_update::dashboard::render(
                &report.repositories[0],
                &[],
                &prs.open,
                &prs.merged,
                Default::default(),
                None,
            );
            assert!(
                next_dashboard.contains("## Merged")
                    && next_dashboard.contains("merged by patchula"),
                "merged outcomes must survive the next inventory: {next_dashboard}"
            );
        } else if !matches!(case, "human-head" | "head-race" | "human-owner") {
            assert!(dashboard.contains("auto-merge"), "{case}: {dashboard}");
        }
        if case == "delete-race" {
            assert!(actions.iter().any(|a| {
                a.reason
                    .as_deref()
                    .is_some_and(|r| r.contains("cleanup deferred"))
            }));
        }
        if case == "late-page-failure" {
            assert_eq!(
                requests
                    .iter()
                    .filter(|(_, _, b)| b["query"] == patchula_update::automerge::CHECKS_QUERY)
                    .count(),
                2
            );
        }
        if matches!(case, "human-head" | "human-owner") {
            assert!(
                !requests
                    .iter()
                    .any(|(_, _, b)| b["query"] == patchula_update::automerge::CHECKS_QUERY)
            );
        }
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn auto_merge_uses_inventory_methods_and_prefers_native_without_status_reads() {
    let mut keep = Vec::new();
    for method in ["native", "squash", "merge", "rebase", "none"] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        {
            let mut state = fake.state();
            let merge = &mut state.repo_mut().merge;
            merge.auto_merge = method == "native";
            merge.squash = matches!(method, "native" | "squash");
            merge.merge_commit = matches!(method, "native" | "squash" | "merge");
            merge.rebase = method != "none";
            merge.delete_branch = true;
        }
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let mut config = checkbox_config();
        config.defaults.merge = true;
        let now = chrono::Utc::now();
        checkbox_run(&engine, &config, now).await;
        fake.clear_log();
        let report = engine
            .run_at(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    config: Some(config),
                    ..Default::default()
                },
                false,
                false,
                now,
            )
            .await
            .unwrap();
        let requests = fake.log();
        assert_eq!(
            requests
                .iter()
                .filter(|(_, _, b)| b["query"] == patchula_update::INVENTORY_QUERY)
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(_, path, _)| path == "/repos/demo/sandbox")
                .count(),
            0,
            "the scan takes the head and visibility from the inventory"
        );
        assert!(
            !requests
                .iter()
                .any(|(_, _, b)| b["query"] == patchula_update::REF_UPDATE),
            "GitHub deletes branches in this case"
        );
        if method == "native" {
            assert!(!fake.state().repo_mut().prs[&1]["auto_merge"].is_null());
            assert!(!requests.iter().any(|(_, path, b)| path.ends_with("/merge")
                || b["query"] == patchula_update::automerge::CHECKS_QUERY));
            assert_eq!(
                requests.len(),
                2,
                "native steady run retains one inventory and no merge precondition reads: {requests:?}"
            );
        } else if method == "none" {
            assert_eq!(report.repositories[0].status, Status::Error);
            assert!(!requests.iter().any(|(_, path, _)| path.ends_with("/merge")));
        } else {
            assert!(
                requests
                    .iter()
                    .any(|(_, path, b)| path.ends_with("/merge") && b["merge_method"] == method),
                "{method}: {requests:?}"
            );
        }
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn manual_create_age_and_schedule_permits_do_not_authorize_fallback_merging() {
    let mut keep = Vec::new();
    for hold in ["age", "schedule"] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let mut config = checkbox_config();
        config.defaults.merge = true;
        let now: chrono::DateTime<chrono::Utc> = "2026-10-15T12:00:00Z".parse().unwrap();
        if hold == "age" {
            config.defaults.wait_hours = 24;
            *fake.catalog.lock().unwrap() = json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}},"time":{"2.0.0":now.to_rfc3339()}});
        } else {
            config.defaults.windows = vec![patchula_config::Window {
                cron: vec!["0 0 1 1 *".into()],
                zone: "UTC".into(),
            }];
        }
        checkbox_run(&engine, &config, now).await;
        tick_dashboard(&fake, "create");
        checkbox_run(&engine, &config, now).await;
        assert_eq!(fake.state().repo().prs.len(), 1);
        fake.clear_log();
        checkbox_run(&engine, &config, now).await;
        assert!(
            !fake
                .log()
                .iter()
                .any(|(_, path, b)| path.ends_with("/merge")
                    || b["query"] == patchula_update::automerge::CHECKS_QUERY),
            "{hold}"
        );
        if hold == "age" {
            let later = checkbox_run(&engine, &config, now + chrono::Duration::hours(25)).await;
            assert!(
                later
                    .actions
                    .unwrap()
                    .pull_requests
                    .iter()
                    .any(|a| a.status == patchula_report::PullRequestStatus::Merged)
            );
        }
    }
    check_transcript();
}

/// The defaults, without lockfile plans, as [`base_files`] has it.
fn default_config() -> patchula_config::Config {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    config.rules.push(
        serde_json::from_value(json!({
            "note": "",
            "select": {"packages": [], "dependencies": [], "managers": [], "files": [],
                "updates": ["lockfile"], "sources": [], "kinds": [], "current": null},
            "apply": {"active": false},
        }))
        .unwrap(),
    );
    config
}

fn checkbox_config() -> patchula_config::Config {
    let mut config = default_config();
    config.prs.dashboard = true;
    config.defaults.wait_hours = 0;
    config
}

#[tokio::test(start_paused = true)]
async fn age_cached_catalogs_refresh_for_checked_pr_and_repository_controls_only() {
    let mut files = base_files();
    files.insert(
        "package.json".into(),
        json!({"dependencies":{"fixture":"1.0.0","other":"1.0.0"}}).to_string(),
    );
    let fake = sandbox(files, None, vec![]);
    *fake.catalog.lock().unwrap() = json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}},"time":{"1.0.0":"2020-01-01T00:00:00Z","2.0.0":"2021-01-01T00:00:00Z"}});
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.defaults.wait_hours = 24;
    let now: chrono::DateTime<chrono::Utc> = "2026-10-15T12:00:00Z".parse().unwrap();
    checkbox_run(&engine, &config, now).await;
    fake.clear_log();
    let warm = checkbox_run(&engine, &config, now + chrono::Duration::minutes(1)).await;
    assert!(
        warm.repositories[0].package_files[0]
            .dependencies
            .iter()
            .all(|dep| dep
                .metadata
                .as_ref()
                .unwrap()
                .lookup
                .as_ref()
                .unwrap()
                .catalog
                .as_ref()
                .unwrap()
                .reused)
    );
    assert!(
        !fake
            .log()
            .iter()
            .any(|(_, path, _)| matches!(path.as_str(), "/fixture" | "/other"))
    );
    {
        let mut state = fake.state();
        let pr = state
            .repo_mut()
            .prs
            .values_mut()
            .find(|pr| pr["head"]["ref"].as_str().unwrap().contains("fixture-"))
            .unwrap();
        pr["body"] = json!(
            pr["body"]
                .as_str()
                .unwrap()
                .replace("- [ ] Re-check", "- [x] Re-check")
        );
    }
    *fake.catalog.lock().unwrap() = json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}},"time":{"1.0.0":"2020-01-01T00:00:00Z","2.0.0":"2022-01-01T00:00:00Z"}});
    fake.clear_log();
    let selected = checkbox_run(&engine, &config, now + chrono::Duration::minutes(2)).await;
    for dep in &selected.repositories[0].package_files[0].dependencies {
        let evidence = dep
            .metadata
            .as_ref()
            .unwrap()
            .lookup
            .as_ref()
            .unwrap()
            .catalog
            .as_ref()
            .unwrap();
        assert_eq!(evidence.reused, dep.name != "fixture");
        assert_eq!(
            dep.updates[0].release_age.as_ref().unwrap().published_at,
            if dep.name == "fixture" {
                "2022-01-01T00:00:00Z"
            } else {
                "2021-01-01T00:00:00Z"
            }
        );
        assert!(
            dep.updates
                .iter()
                .any(|update| update.new_version.as_deref() == Some("2.0.0"))
        );
    }
    {
        let reads = fake.log();
        assert_eq!(
            reads
                .iter()
                .filter(|(_, path, _)| path == "/fixture")
                .count(),
            1
        );
        assert!(!reads.iter().any(|(_, path, _)| path == "/other"));
    }
    tick_dashboard(&fake, "recheck");
    fake.clear_log();
    let all = checkbox_run(&engine, &config, now + chrono::Duration::minutes(3)).await;
    assert!(
        all.repositories[0].package_files[0]
            .dependencies
            .iter()
            .all(|dep| !dep
                .metadata
                .as_ref()
                .unwrap()
                .lookup
                .as_ref()
                .unwrap()
                .catalog
                .as_ref()
                .unwrap()
                .reused)
    );
    for package in ["/fixture", "/other"] {
        assert_eq!(
            fake.log()
                .iter()
                .filter(|(_, path, _)| path == package)
                .count(),
            1
        );
    }
    assert_unticked(&fake);
    check_transcript();
}
async fn checkbox_run(
    engine: &Engine,
    config: &patchula_config::Config,
    now: chrono::DateTime<chrono::Utc>,
) -> Report {
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(config.clone()),
                ..Default::default()
            },
            false,
            false,
            now,
        )
        .await
        .unwrap();
    assert_eq!(
        report.repositories[0].status,
        Status::Complete,
        "{report:?}"
    );
    report
}
/// Tick the dashboard issue's `action` checkbox as a person's edit
/// would — the wording deliberately changes, since only the hidden
/// marker may select behavior. On the locked `State`, so a `mutate`
/// rule can land the edit mid-run as easily as a test lands it between
/// runs.
fn tick_issue(state: &mut State, action: &str) {
    let issue = state.repo_mut().issues.get_mut(&100).unwrap();
    let body = issue["body"].as_str().unwrap();
    let line = body
        .lines()
        .find(|l| l.contains(&format!("\"action\":\"{action}\"")))
        .unwrap();
    let marker = line.split_once("<!-- patchula-action:").unwrap().1;
    issue["body"] = json!(body.replace(
        line,
        &format!("- [X] Operator-edited wording <!-- patchula-action:{marker}")
    ));
}
fn tick_dashboard(fake: &Sandbox, action: &str) {
    tick_issue(&mut fake.state(), action);
}
fn assert_unticked(fake: &Sandbox) {
    for issue in fake
        .state()
        .repo()
        .issues
        .values()
        .filter(|i| i["state"] == "OPEN" && i["author"]["login"] == "patchula")
    {
        let body = issue["body"].as_str().unwrap();
        assert!(!body.contains("- [x]") && !body.contains("- [X]"), "{body}");
    }
}

#[tokio::test(start_paused = true)]
async fn dashboard_age_click_bypasses_only_the_selected_target_and_survives_unticking() {
    let fake = sandbox(base_files(), None, vec![]);
    let now = chrono::Utc::now();
    *fake.catalog.lock().unwrap() = json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}},"time":{"2.0.0":now.to_rfc3339()}});
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.defaults.wait_hours = 24;
    let first = checkbox_run(&engine, &config, now).await;
    assert!(first.actions.as_ref().unwrap().branches.is_empty());
    assert!(
        fake.state().repo().issues[&100]["body"]
            .as_str()
            .unwrap()
            .contains(" UTC</sub>")
    );
    assert!(
        !fake.state().repo().issues[&100]["body"]
            .as_str()
            .unwrap()
            .contains("catalog")
    );
    fake.clear_log();
    fake.state().log.clear();
    checkbox_run(&engine, &config, now).await;
    assert!(fake.state().writes().is_empty());
    assert!(
        !fake.log().iter().any(|(_, p, _)| p.ends_with("/pulls")),
        "empty steady repo must use inventory only"
    );
    tick_dashboard(&fake, "create");
    let created = checkbox_run(&engine, &config, now).await;
    assert_eq!(
        created.actions.as_ref().unwrap().branches[0].status,
        BranchStatus::Created
    );
    assert_unticked(&fake);
    drop(engine);
    // A successful manual age decision is carried in the bot PR, not just in receipts.
    let cache = Cache::open(
        directory.path().join("fresh-cache.sqlite"),
        Default::default(),
    )
    .await
    .unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let recovered = checkbox_run(&engine, &config, now).await;
    assert!(
        recovered.repositories[0].package_files[0].dependencies[0]
            .updates
            .iter()
            .any(|u| u.new_version.as_deref() == Some("2.0.0"))
    );
    assert_eq!(fake.state().repo().prs.len(), 1);
    fake.state().log.clear();
    let steady = checkbox_run(&engine, &config, now).await;
    assert_eq!(
        steady.actions.unwrap().branches[0].status,
        BranchStatus::Unchanged
    );
    assert!(fake.state().writes().is_empty());
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn dashboard_create_click_bypasses_concurrent_hourly_and_schedule_holds() {
    let mut keep = Vec::new();
    for reason in ["concurrent", "hourly", "schedule"] {
        let mut files = base_files();
        if reason != "schedule" {
            files.insert(
                "package.json".into(),
                "{\"dependencies\":{\"fixture\":\"1.0.0\",\"other\":\"1.0.0\"}}".into(),
            );
        }
        let fake = sandbox(files, None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let mut config = checkbox_config();
        if reason == "concurrent" {
            config.prs.concurrent = Some(1);
        }
        if reason == "hourly" {
            config.prs.per_hour = Some(1);
        }
        if reason == "schedule" {
            config.defaults.windows = vec![patchula_config::Window {
                cron: vec!["0 0 1 1 *".into()],
                zone: "UTC".into(),
            }];
        }
        let now = "2026-10-15T12:00:00Z".parse().unwrap();
        let first = checkbox_run(&engine, &config, now).await;
        assert!(
            first
                .actions
                .as_ref()
                .unwrap()
                .branches
                .iter()
                .any(|b| b.status == BranchStatus::Skipped),
            "{reason}: {first:?}"
        );
        tick_dashboard(&fake, "create");
        let next = checkbox_run(&engine, &config, now).await;
        assert!(
            next.actions
                .unwrap()
                .branches
                .iter()
                .all(|b| matches!(b.status, BranchStatus::Created | BranchStatus::Unchanged)),
            "{reason}"
        );
        assert_unticked(&fake);
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn targeted_clicks_keep_unrelated_open_and_closed_receipts_fast() {
    let mut keep = Vec::new();
    for origin in ["recreate", "create", "pr", "banner", "retry"] {
        let mut request_counts = Vec::new();
        for dependencies in [3, 6] {
            let mut files = base_files();
            let deps: BTreeMap<_, _> = (0..dependencies)
                .map(|i| (format!("fixture{i}"), "1.0.0"))
                .collect();
            files.insert(
                "package.json".into(),
                json!({"dependencies":deps}).to_string(),
            );
            let fake = sandbox(files, None, vec![]);
            keep.push(fake.clone());
            let cache = Cache::open(":memory:", Default::default()).await.unwrap();
            let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
                .unwrap()
                .with_versions_host(false);
            let mut config = checkbox_config();
            if origin == "create" {
                config.prs.concurrent = Some(dependencies - 1);
            }
            let now = chrono::Utc::now();
            checkbox_run(&engine, &config, now).await;
            if origin == "recreate" {
                // Include another owner-closed receipt as well as untouched open PRs.
                for pr in fake.state().repo_mut().prs.values_mut().take(2) {
                    pr["state"] = json!("closed");
                }
                checkbox_run(&engine, &config, now).await;
            }
            if origin == "banner" {
                // An owner-closed PR beside the untouched open ones.
                for pr in fake
                    .state()
                    .repo_mut()
                    .prs
                    .values_mut()
                    .filter(|p| p["number"] != 1)
                    .take(1)
                {
                    pr["state"] = json!("closed");
                }
                checkbox_run(&engine, &config, now).await;
            }
            if origin == "pr" || origin == "banner" {
                {
                    let mut state = fake.state();
                    let pr = state.repo_mut().prs.get_mut(&1).unwrap();
                    pr["body"] = json!(
                        pr["body"]
                            .as_str()
                            .unwrap()
                            .replace("- [ ] Re-check", "- [x] Re-check")
                    );
                }
                if origin == "banner" {
                    // The server's acknowledgement got there first.
                    assert!(
                        patchula_update::pull_requests::acknowledge_tick(
                            engine.github(),
                            "demo/sandbox",
                            1,
                            "patchula[bot]",
                        )
                        .await
                        .unwrap()
                    );
                }
            } else if origin == "retry" {
                // An unknown/stale target is consumed without invalidating any write receipt.
                let mut state = fake.state();
                let issue = state.repo_mut().issues.get_mut(&100).unwrap();
                let body = issue["body"].as_str().unwrap();
                issue["body"] = json!(format!(
                    "{body}\n- [x] Retry <!-- patchula-action:{{\"action\":\"retry\",\"target\":\"{}\"}} -->",
                    "a".repeat(64)
                ));
            } else {
                tick_dashboard(&fake, origin);
            }
            let untouched: Vec<_> = fake
                .state()
                .repo()
                .prs
                .values()
                .filter(|p| {
                    !matches!(origin, "pr" | "banner")
                        || !p["body"].as_str().unwrap().contains("- [x]")
                })
                .map(|p| {
                    (
                        p["number"].as_u64().unwrap(),
                        p["head"]["ref"].as_str().unwrap().to_owned(),
                    )
                })
                .collect();
            fake.clear_log();
            let report = checkbox_run(&engine, &config, now).await;
            assert_unticked(&fake);
            for pr in fake.state().repo().prs.values() {
                assert!(
                    !pr["body"].as_str().unwrap().contains(REBASING),
                    "{origin}: {pr}"
                );
            }
            let requests = fake.log();
            if origin == "banner" {
                // No unrelated PR was announced: the only body writes are
                // the ticked PR's rewrite.
                assert_eq!(
                    requests
                        .iter()
                        .filter(|(m, p, _)| m == "PATCH" && p.contains("/pulls/"))
                        .count(),
                    1,
                    "{requests:?}"
                );
            }
            assert_eq!(
                requests
                    .iter()
                    .filter(|(_, _, body)| body["query"] == patchula_update::INVENTORY_QUERY)
                    .count(),
                1
            );
            let branch_reads: Vec<_> = requests
                .iter()
                .filter(|(_, path, _)| path.contains("/git/ref/heads/") && !path.ends_with("/main"))
                .collect();
            // A ticked PR's branch is receipted at the inventory's tip, so
            // its rewrite reads no ref; a branch a click creates or
            // recreates has no write receipt and is read.
            assert_eq!(
                branch_reads.len(),
                usize::from(matches!(origin, "recreate" | "create")),
                "{origin}: {requests:?}"
            );
            for (number, branch) in &untouched {
                if branch_reads
                    .iter()
                    .any(|(_, path, _)| path.ends_with(&branch.replace("/", "%2F")))
                {
                    continue;
                }
                assert!(
                    !requests
                        .iter()
                        .any(|(_, path, _)| path == &format!("/repos/demo/sandbox/pulls/{number}")),
                    "{origin}: untouched PR #{number} was fetched"
                );
                assert!(
                    report
                        .actions
                        .as_ref()
                        .unwrap()
                        .branches
                        .iter()
                        .any(|b| &b.branch == branch
                            && matches!(b.status, BranchStatus::Unchanged | BranchStatus::Skipped)),
                    "{origin}: {report:?}"
                );
            }
            // Source lookups scale with dependencies; branch verification must not.
            let write_requests = requests
                .iter()
                .filter(|(_, path, _)| !path.starts_with("/fixture"))
                .count();
            eprintln!(
                "targeted {origin}, dependencies={dependencies}: {write_requests} repository requests"
            );
            request_counts.push(write_requests);
            fake.state().log.clear();
            checkbox_run(&engine, &config, now).await;
            assert!(
                fake.state().writes().is_empty(),
                "{origin}: next run must converge"
            );
        }
        assert_eq!(
            request_counts[0], request_counts[1],
            "{origin}: unrelated branches added requests"
        );
        // A write's prepare sends only the two fresh precondition reads:
        // the base commit and tree are immutable reads answered by the scan's
        // own earlier fetch of this run's commit. A dashboard write adds
        // one more: the issue's re-check before its PATCH.
        assert_eq!(
            request_counts[0],
            match origin {
                "retry" => 3,
                // The ticked PR's rebasing banner adds a fresh read of
                // the PR and its PATCH. Its branch is receipted at the
                // inventory's tip: no ref, tip, compare or tree read.
                "pr" => 7,
                // The server's banner is already up: the run neither reads
                // nor writes it again before its rewrite takes it down.
                "banner" => 5,
                // The held-back plan's branch has no open pull: one batched
                // `ClosedPulls` read checks it before admission.
                "create" => 12,
                _ => 11,
            }
        );
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn dashboard_recreate_click_opens_a_new_pr_and_does_not_repeat_the_old_owner_hold() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["state"] = json!("closed");
    checkbox_run(&engine, &config, now).await;
    tick_dashboard(&fake, "recreate");
    checkbox_run(&engine, &config, now).await;
    assert_eq!(fake.state().repo().prs.len(), 2);
    assert_eq!(fake.state().repo_mut().prs[&1]["state"], "closed");
    assert_unticked(&fake);
    let next = checkbox_run(&engine, &config, now).await;
    assert_eq!(
        next.actions.unwrap().branches[0].status,
        BranchStatus::Unchanged
    );
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn repository_and_pr_recheck_clicks_force_branch_work_and_clear_the_checkboxes() {
    let mut keep = Vec::new();
    for origin in ["dashboard", "pr"] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let config = checkbox_config();
        let now = chrono::Utc::now();
        checkbox_run(&engine, &config, now).await;
        if origin == "dashboard" {
            tick_dashboard(&fake, "recheck");
        } else {
            let mut state = fake.state();
            let pr = state.repo_mut().prs.get_mut(&1).unwrap();
            pr["body"] = json!(
                pr["body"]
                    .as_str()
                    .unwrap()
                    .replace("- [ ] Re-check", "- [x] Re-check")
            );
        }
        fake.state().log.clear();
        fake.clear_log();
        checkbox_run(&engine, &config, now).await;
        // The click is consumed (its checkbox is patched back) and the branch
        // is re-evaluated: an up-to-date branch needs no new commit.
        assert!(
            !fake.state().writes().is_empty(),
            "{origin}: the click must produce the untick write"
        );
        // The write path's base check runs only for a plan it decides.
        assert!(
            fake.log()
                .iter()
                .any(|(m, p, _)| m == "GET" && p == "/repos/demo/sandbox/git/ref/heads/main"),
            "{origin}: the click must re-evaluate the branch"
        );
        assert!(
            !fake.state().repo_mut().prs[&1]["body"]
                .as_str()
                .unwrap()
                .contains("- [x]")
        );
        assert_unticked(&fake);
        fake.state().log.clear();
        checkbox_run(&engine, &config, now).await;
        assert!(fake.state().writes().is_empty());
        // A stale branch still forces real work on a recheck: a head that
        // is marked but carries the old manifest must be rewritten, not
        // merely re-read.
        let branch = fake.state().repo().prs[&1]["head"]["ref"]
            .as_str()
            .unwrap()
            .to_owned();
        {
            let mut state = fake.state();
            let mut commit = state.repo().commits["commit-1"].clone();
            commit["sha"] = json!("stale");
            commit["tree"]["sha"] = json!("base-tree");
            state.repo_mut().commits.insert("stale".into(), commit);
            state
                .repo_mut()
                .refs
                .insert(format!("refs/heads/{branch}"), "stale".into());
        }
        if origin == "dashboard" {
            tick_dashboard(&fake, "recheck");
        } else {
            let mut state = fake.state();
            let pr = state.repo_mut().prs.get_mut(&1).unwrap();
            pr["body"] = json!(
                pr["body"]
                    .as_str()
                    .unwrap()
                    .replace("- [ ] Re-check", "- [x] Re-check")
            );
        }
        fake.state().log.clear();
        checkbox_run(&engine, &config, now).await;
        assert!(
            fake.state()
                .writes()
                .iter()
                .any(|(p, _)| p.ends_with("/git/commits")),
            "{origin}: a stale branch must be rewritten on re-check"
        );
        assert_unticked(&fake);
    }
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn failed_lookup_click_retries_the_source_and_unticks_even_when_it_still_fails() {
    let fake = sandbox(base_files(), None, vec![]);
    fake.fail_lookup
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    tick_dashboard(&fake, "retry");
    fake.clear_log();
    let report = checkbox_run(&engine, &config, now).await;
    let failures = &report.repositories[0].lookup_failures;
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].name, "fixture");
    assert_eq!(
        fake.log()
            .iter()
            .filter(|(_, p, _)| p == "/fixture")
            .count(),
        1
    );
    assert_unticked(&fake);
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn human_authored_dashboard_checkboxes_never_request_branch_work() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    tick_dashboard(&fake, "recheck");
    fake.state().repo_mut().issues.get_mut(&100).unwrap()["author"] =
        json!({"__typename":"User","login":"human"});
    fake.state().log.clear();
    checkbox_run(&engine, &config, now).await;
    assert!(
        !fake
            .state()
            .writes()
            .iter()
            .any(|(p, _)| p.ends_with("/git/commits"))
    );
    assert!(
        fake.state().repo().issues[&100]["body"]
            .as_str()
            .unwrap()
            .contains("- [X]")
    );
    assert_eq!(fake.state().repo().issues.len(), 2);
    check_transcript();
}
/// The paths a checkout's `git checkout` names in its NUL-separated
/// pathspec file.
fn pathspecs(args: &[String]) -> Vec<String> {
    let file = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--pathspec-from-file="))
        .expect("a checkout names its paths in a file");
    std::fs::read(file)
        .unwrap()
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8(path.to_vec()).unwrap())
        .collect()
}
impl patchula_process::Executor for FailTools {
    fn run(
        &self,
        _: patchula_process::CommandSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<u8>, patchula_process::Failure>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async {
            Err(patchula_process::Failure::Io(
                "fixture tool unavailable".into(),
            ))
        })
    }
}
#[tokio::test(start_paused = true)]
async fn lockfile_failure_is_a_branch_error_and_publishes_no_manifest_only_branch() {
    let fake = sandbox(base_files(), Some("bun.lock"), vec![]);
    let temp = tempfile::tempdir().unwrap();
    let runner = patchula_tools::Runner::new(temp.path().join("worktrees"), "offline-installation")
        .with_executor(Arc::new(FailTools));
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false)
        .with_lockfile_runner(runner);
    let report = engine
        .run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(report.repositories[0].status, Status::Error, "{report:?}");
    let branch = &report.actions.unwrap().branches[0];
    assert_eq!(branch.status, BranchStatus::Error);
    assert!(
        branch
            .reason
            .as_ref()
            .unwrap()
            .contains("fixture tool unavailable")
    );
    assert!(
        fake.state()
            .writes()
            .clone()
            .iter()
            .all(|(p, _)| p.contains("/issues"))
    );
    check_transcript();
}

/// A lockfile executor for an Actions job: the repository's git calls
/// materialize `files`, and the shell-wrapped `gh-actions-lock` reports
/// success through the stream and status files the driver reads, then
/// leaves `lock` as the regenerated `.github/workflows/actions.lock`.
struct ActionsTools {
    files: BTreeMap<String, String>,
    lock: String,
    /// What every run prints as its `--json` findings.
    stdout: String,
}
impl patchula_process::Executor for ActionsTools {
    fn run(
        &self,
        spec: patchula_process::CommandSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<u8>, patchula_process::Failure>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            if spec.args.iter().any(|s| s == "uninstall") {
                return Ok(Vec::new());
            }
            if spec.program == std::path::Path::new("git") {
                if let Some(i) = spec.args.iter().position(|s| s == "init") {
                    let path = std::path::Path::new(&spec.args[i + 2]);
                    std::fs::create_dir_all(path).unwrap();
                    std::fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
                }
                if spec.args.iter().any(|s| s == "ls-tree") {
                    return Ok(self
                        .files
                        .iter()
                        .map(|(path, content)| {
                            format!(
                                "100644 blob {}\t{path}\0",
                                patchula_github::blob_sha(content.as_bytes())
                            )
                        })
                        .collect::<String>()
                        .into_bytes());
                }
                if spec.args.iter().any(|s| s == "checkout") {
                    let root = std::path::Path::new(
                        spec.args
                            .iter()
                            .find_map(|s| s.strip_prefix("--work-tree="))
                            .unwrap(),
                    );
                    for path in &pathspecs(&spec.args) {
                        let target = root.join(path);
                        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                        std::fs::write(target, &self.files[path]).unwrap();
                    }
                }
                return Ok(Vec::new());
            }
            if spec.args.iter().any(|s| s == "/bin/sh") {
                let env = |key: &str| {
                    spec.env
                        .get(std::ffi::OsStr::new(key))
                        .map(|value| value.to_string_lossy().into_owned())
                        .unwrap_or_default()
                };
                std::fs::write(env("ACTIONS_LOCK_STDOUT"), &self.stdout).unwrap();
                std::fs::write(env("ACTIONS_LOCK_STDERR"), "").unwrap();
                std::fs::write(env("ACTIONS_LOCK_STATUS"), "0").unwrap();
                let lock = std::path::Path::new(&env("GH_ACTIONS_LOCK_REPO_ROOT"))
                    .join(".github/workflows/actions.lock");
                std::fs::write(lock, &self.lock).unwrap();
            }
            Ok(Vec::new())
        })
    }
}

/// [`ActionsTools`] with aube, which leaves `lock` as the regenerated
/// lockfile of the given name, and counts its runs.
struct NodeTools(
    ActionsTools,
    &'static str,
    Arc<std::sync::atomic::AtomicUsize>,
);
impl patchula_process::Executor for NodeTools {
    fn run(
        &self,
        spec: patchula_process::CommandSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<u8>, patchula_process::Failure>>
                + Send
                + '_,
        >,
    > {
        if let Some(i) = spec.args.iter().position(|s| s == "-C")
            && spec.args.iter().any(|s| s == "aube")
        {
            self.2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::path::Path::new(&spec.args[i + 1]);
            std::fs::write(root.join(self.1), &self.0.lock).unwrap();
            return Box::pin(std::future::ready(Ok(Vec::new())));
        }
        self.0.run(spec)
    }
}

/// A repository whose lockfile refresh moves the lockfile-only `fixture`.
struct Refreshed {
    fake: Arc<Sandbox>,
    engine: Engine,
    /// How often aube ran.
    runs: Arc<std::sync::atomic::AtomicUsize>,
    _temp: tempfile::TempDir,
}
impl Refreshed {
    /// `fixture` moves from `before` to `after`. 1.0.0 is years old and 2.0.0
    /// was published at `published`; without one the registry is down.
    async fn new(
        lockfile: &'static str,
        before: &str,
        after: &str,
        published: Option<&str>,
    ) -> Self {
        let lock = |version: &str| {
            json!({"lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/fixture":{
                "version":version,
                "resolved":format!("https://registry.npmjs.org/fixture/-/fixture-{version}.tgz")}}})
            .to_string()
        };
        let files = BTreeMap::from([
            (
                "patchula.pkl".into(),
                "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"npm\" }\n".into(),
            ),
            ("package.json".into(), "{\"name\":\"app\"}\n".into()),
            (lockfile.into(), lock(before)),
        ]);
        let fake = sandbox(files.clone(), None, vec![]);
        fake.github
            .seed_files("main", &"b".repeat(40), &files, vec![]);
        match published {
            Some(at) => {
                *fake.catalog.lock().unwrap() = json!({
                    "dist-tags":{"latest":"2.0.0"},
                    "versions":{"1.0.0":{},"2.0.0":{}},
                    "time":{"1.0.0":"2020-01-01T00:00:00Z","2.0.0":at}})
            }
            None => fake
                .fail_lookup
                .store(true, std::sync::atomic::Ordering::Relaxed),
        }
        let temp = tempfile::tempdir().unwrap();
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tools = ActionsTools {
            files,
            lock: lock(after),
            stdout: String::new(),
        };
        let runner =
            patchula_tools::Runner::new(temp.path().join("worktrees"), "offline-installation")
                .with_executor(Arc::new(NodeTools(tools, lockfile, runs.clone())));
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false)
            .with_lockfile_runner(runner);
        Self {
            fake,
            engine,
            runs,
            _temp: temp,
        }
    }
    /// The refresh's branch after a run at `now`.
    async fn run(&self, now: &str) -> Option<patchula_report::BranchAction> {
        let options = Options {
            repositories: vec!["demo/sandbox".into()],
            ..Default::default()
        };
        let now = now.parse().unwrap();
        let report = self
            .engine
            .run_at(options, false, false, now)
            .await
            .unwrap();
        let branches = report.actions.unwrap().branches;
        branches
            .into_iter()
            .find(|b| b.branch.contains("lock-file-maintenance"))
    }
    fn runs(&self) -> usize {
        self.runs.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The refresh's branch after one run at 01:00 UTC on 2026-10-12.
async fn refresh_fixture(
    fakes: &mut Vec<Arc<Sandbox>>,
    before: &str,
    after: &str,
    published: Option<&str>,
) -> patchula_report::BranchAction {
    let refreshed = Refreshed::new("package-lock.json", before, after, published).await;
    fakes.push(refreshed.fake.clone());
    refreshed.run("2026-10-12T01:00:00Z").await.unwrap()
}

/// The lockfiles are refreshed once a day. Until the next day, the open PR is
/// kept from its receipt, even once the base moves, whether or not extraction reads the lockfile.
#[tokio::test(start_paused = true)]
async fn an_open_lockfile_refresh_is_kept_until_the_next_day() {
    let old = Some("2026-10-01T00:00:00Z");
    // Each run's requests are part of the transcript checked at the end.
    let mut fakes = Vec::new();
    for lockfile in ["package-lock.json", "npm-shrinkwrap.json"] {
        let refreshed = Refreshed::new(lockfile, "1.0.0", "2.0.0", old).await;
        let created = refreshed.run("2026-10-12T01:00:00Z").await.unwrap();
        assert_eq!(created.status, BranchStatus::Created, "{created:?}");
        assert_eq!(refreshed.runs(), 1);

        let kept = refreshed.run("2026-10-12T02:00:00Z").await.unwrap();
        assert_eq!(kept.status, BranchStatus::Unchanged, "{kept:?}");
        refreshed.fake.state().repo_mut().move_base(&"c".repeat(40));
        let kept = refreshed.run("2026-10-12T03:00:00Z").await.unwrap();
        assert_eq!(kept.status, BranchStatus::Unchanged, "{kept:?}");
        assert_eq!(kept.commit, created.commit);
        assert_eq!(refreshed.runs(), 1);

        let next = refreshed.run("2026-10-13T01:00:00Z").await.unwrap();
        assert_eq!(refreshed.runs(), 2, "{next:?}");

        // A closed PR is not opened again the same day, and its branch goes.
        refreshed.fake.state().repo_mut().prs.get_mut(&1).unwrap()["state"] = json!("closed");
        let closed = refreshed.run("2026-10-13T02:00:00Z").await.unwrap();
        assert_eq!(closed.status, BranchStatus::Deleted, "{closed:?}");
        assert_eq!(refreshed.runs(), 2);
        fakes.push(refreshed.fake.clone());
    }
    check_transcript();
}

/// A lockfile refresh is held while a release it newly locks is inside the
/// release-age wait, or while the release it went back from is: aube held
/// that one back because of the wait.
#[tokio::test(start_paused = true)]
async fn a_lockfile_refresh_waits_for_the_releases_it_moves() {
    // Each run's requests are part of the transcript checked at the end.
    let mut fakes = Vec::new();
    let held = |branch: &patchula_report::BranchAction, reason: &str| {
        assert_eq!(branch.status, BranchStatus::Skipped, "{branch:?}");
        let given = branch.reason.as_deref().unwrap_or_default();
        assert!(given.contains(reason), "{given}");
    };
    let (fresh, old) = (Some("2026-10-11T23:00:00Z"), Some("2026-10-01T00:00:00Z"));
    held(
        &refresh_fixture(&mut fakes, "1.0.0", "2.0.0", fresh).await,
        "fixture 2.0.0 is old enough at 2026-10-12T23:00:00Z",
    );
    held(
        &refresh_fixture(&mut fakes, "2.0.0", "1.0.0", fresh).await,
        "fixture 2.0.0 would go back to an older release, and is old enough at 2026-10-12T23:00:00Z",
    );
    held(
        &refresh_fixture(&mut fakes, "1.0.0", "2.0.0", None).await,
        "the date of fixture 2.0.0 could not be read",
    );
    for (before, after) in [("1.0.0", "2.0.0"), ("2.0.0", "1.0.0")] {
        let branch = refresh_fixture(&mut fakes, before, after, old).await;
        assert_eq!(branch.status, BranchStatus::Created, "{branch:?}");
    }
    check_transcript();
}

/// A `uses:` digest update in a listed workflow commits the workflow and
/// the regenerated `actions.lock` together.
#[tokio::test(start_paused = true)]
async fn an_actions_update_commits_the_workflow_and_its_lock() {
    let old = "d".repeat(40);
    let new = "e".repeat(40);
    let workflow = |pin: &str| {
        format!(
            "name: ci\non: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@{pin} # v4.3.0\n"
        )
    };
    let lock = |pin: &str| {
        format!(
            "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@{pin}'\ndependencies:\n    'actions/checkout@{pin}':\n        ref: 'v4.3.0'\n        commit: 'sha1-{pin}'\n"
        )
    };
    let files = BTreeMap::from([
        (
            "patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"github-actions\" }\n".into(),
        ),
        (".github/workflows/ci.yml".into(), workflow(&old)),
        (".github/workflows/actions.lock".into(), lock(&old)),
    ]);
    let fake = sandbox(files.clone(), None, vec![]);
    fake.github
        .seed_files("main", &"b".repeat(40), &files, vec![]);
    {
        let github = fake.github.clone();
        fake.hosts
            .script("mise-versions.jdx.dev", move |request, _| {
                let path = request.url().path().to_owned();
                let (repo, kind) = path
                    .strip_prefix("/data/github/")
                    .and_then(|doc| doc.rsplit_once('/'))
                    .expect("a versions-host read");
                let state = github.state();
                let upstream = &state.repositories[repo];
                github::json(
                    200,
                    match kind {
                        "releases.json" => upstream.mirror_releases.clone(),
                        "tags.json" => upstream.mirror_tags.clone(),
                        _ => panic!("unexpected read {path}"),
                    },
                )
            });
    }
    {
        let mut state = fake.state();
        let repo = state.repositories.get_mut("actions/checkout").unwrap();
        for (tag, sha) in [("v4.3.0", &old), ("v4.3.1", &new)] {
            repo.refs.insert(format!("refs/tags/{tag}"), sha.clone());
            repo.commits.insert(sha.clone(), json!({"sha":sha}));
            repo.releases.push(json!({
                "tagName":tag,"publishedAt":"2026-10-01T00:00:00Z",
                "isDraft":false,"isPrerelease":false}));
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let runner = patchula_tools::Runner::new(temp.path().join("worktrees"), "offline-installation")
        .with_executor(Arc::new(ActionsTools {
            files: files.clone(),
            lock: lock(&new),
            stdout: "{}".into(),
        }));
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false)
        .with_lockfile_runner(runner);
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
            // The refresh's update key names the day.
            "2026-10-12T01:00:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        report.repositories[0].status,
        Status::Complete,
        "{report:?}"
    );
    // The report says which steps of the write the time went to.
    let phases = report.stats.unwrap().phase_micros;
    for step in [
        "write.lockfiles",
        "write.branches",
        "write.pull-requests",
        "write.settle",
        "lockfiles.checkout",
        "lockfiles.tool",
    ] {
        assert!(phases.contains_key(step), "no {step} in {phases:?}");
    }
    let branch = &report.actions.unwrap().branches[0];
    assert_eq!(branch.status, BranchStatus::Created, "{branch:?}");
    let written: BTreeSet<&str> = branch.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        written,
        BTreeSet::from([".github/workflows/ci.yml", ".github/workflows/actions.lock"]),
        "{written:?}"
    );
    {
        let state = fake.state();
        let blobs: Vec<&str> = state.repo().blobs.values().map(String::as_str).collect();
        assert!(
            blobs.iter().any(|blob| blob.contains(&new)),
            "no written workflow pins the update"
        );
        assert!(
            blobs
                .iter()
                .any(|blob| blob.contains(&format!("sha1-{new}"))),
            "no written lockfile records the update"
        );
    }
    check_transcript();
}

/// Lockfile maintenance relocks `actions.lock`: the commit holds the
/// lockfile alone, and the pull request body lists the ref that moved.
#[tokio::test(start_paused = true)]
async fn actions_lock_maintenance_commits_only_the_lock() {
    let old = "d".repeat(40);
    let new = "e".repeat(40);
    let lock = |pin: &str| {
        format!(
            "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7'\ndependencies:\n    'actions/checkout@v7':\n        ref: 'v7'\n        commit: 'sha1-{pin}'\n"
        )
    };
    let files = BTreeMap::from([
        (
            "patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\nmanagers = new Listing { \"github-actions\" }\n".into(),
        ),
        (
            ".github/workflows/ci.yml".into(),
            "name: ci\non: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@v7\n".into(),
        ),
        (".github/workflows/actions.lock".into(), lock(&old)),
    ]);
    let fake = sandbox(files.clone(), None, vec![]);
    fake.github
        .seed_files("main", &"b".repeat(40), &files, vec![]);
    {
        let github = fake.github.clone();
        fake.hosts
            .script("mise-versions.jdx.dev", move |request, _| {
                let path = request.url().path().to_owned();
                let (repo, kind) = path
                    .strip_prefix("/data/github/")
                    .and_then(|doc| doc.rsplit_once('/'))
                    .expect("a versions-host read");
                let state = github.state();
                let upstream = &state.repositories[repo];
                github::json(
                    200,
                    match kind {
                        "releases.json" => upstream.mirror_releases.clone(),
                        "tags.json" => upstream.mirror_tags.clone(),
                        _ => panic!("unexpected read {path}"),
                    },
                )
            });
    }
    {
        let mut state = fake.state();
        let repo = state.repositories.get_mut("actions/checkout").unwrap();
        repo.refs.insert("refs/tags/v7".into(), new.clone());
        repo.commits.insert(new.clone(), json!({"sha":new}));
        repo.releases.push(json!({
            "tagName":"v7","publishedAt":"2026-10-01T00:00:00Z",
            "isDraft":false,"isPrerelease":false}));
    }
    let stdout = json!({
        "valid": true,
        "findings": [{
            "workflow": ".github/workflows/ci.yml",
            "category": "ref-moved",
            "severity": "warning",
            "dependency": "actions/checkout@v7",
            "detail": "ref v7 now resolves to eeeeeee, lockfile pins ddddddd"
        }]
    })
    .to_string();
    let temp = tempfile::tempdir().unwrap();
    let runner = patchula_tools::Runner::new(temp.path().join("worktrees"), "offline-installation")
        .with_executor(Arc::new(ActionsTools {
            files: files.clone(),
            lock: lock(&new),
            stdout,
        }));
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false)
        .with_lockfile_runner(runner);
    let now = "2026-10-12T01:00:00Z".parse().unwrap();
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
            now,
        )
        .await
        .unwrap();
    let branches = &report.actions.as_ref().unwrap().branches;
    let maintenance = branches
        .iter()
        .find(|b| b.branch.contains("lock-file-maintenance"))
        .unwrap_or_else(|| panic!("no maintenance plan: {branches:?}"));
    assert_eq!(maintenance.status, BranchStatus::Created, "{maintenance:?}");
    let written: BTreeSet<&str> = maintenance.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        written,
        BTreeSet::from([".github/workflows/actions.lock"]),
        "{written:?}"
    );
    let prs = open_prs(&fake);
    let body = prs
        .iter()
        .find(|pr| {
            pr["head"]["ref"]
                .as_str()
                .is_some_and(|r| r.contains("lock-file-maintenance"))
        })
        .and_then(|pr| pr["body"].as_str())
        .unwrap_or_else(|| panic!("no maintenance PR: {prs:?}"));
    assert!(
        body.contains(
            "\n- `.github/workflows/ci.yml`\n  - `actions/checkout@v7` now resolves to `eeeeeee`; the lock had `ddddddd`"
        ),
        "{body}"
    );
    check_transcript();
}

fn open_prs(fake: &Sandbox) -> Vec<Value> {
    fake.state()
        .repo()
        .prs
        .values()
        .filter(|p| p["state"] == "open")
        .cloned()
        .collect()
}
fn tick_pr(fake: &Sandbox, number: u64, label: &str) {
    let mut state = fake.state();
    let pr = state
        .repo_mut()
        .prs
        .values_mut()
        .find(|p| p["number"] == number)
        .unwrap();
    let body = pr["body"].as_str().unwrap();
    let line = body.lines().find(|l| l.contains(label)).unwrap();
    pr["body"] = json!(body.replace(line, &line.replacen("- [ ]", "- [x]", 1)));
}

#[tokio::test(start_paused = true)]
async fn batching_moves_updates_into_one_pr_and_never_suppresses_them() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    let update = open_prs(&fake);
    assert_eq!(update.len(), 1);
    let (number, branch) = (
        update[0]["number"].as_u64().unwrap(),
        update[0]["head"]["ref"].as_str().unwrap().to_owned(),
    );
    assert!(
        update[0]["body"]
            .as_str()
            .unwrap()
            .contains("patchula-batch-add")
    );

    // Ticking the box moves the update into the batch PR and closes the PR.
    tick_pr(&fake, number, "patchula-batch-add");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["head"]["ref"], "patchula/batch");
    let batch = open[0]["number"].as_u64().unwrap();
    let body = open[0]["body"].as_str().unwrap();
    assert!(body.contains(&format!("(from #{number})")), "{body}");
    let closed = fake
        .state()
        .repo()
        .prs
        .values()
        .find(|p| p["number"] == number)
        .unwrap()
        .clone();
    assert_eq!(closed["state"], "closed");
    let closed_body = closed["body"].as_str().unwrap();
    assert!(
        closed_body.contains("patchula-closed:batched"),
        "{closed_body}"
    );
    assert!(
        closed_body.contains(&format!("Moved to the batch PR #{batch}.")),
        "{closed_body}"
    );
    // Moving to the batch notes the link in the body instead of posting a comment.
    assert!(
        !fake
            .state()
            .writes()
            .iter()
            .any(|(p, _)| p.ends_with(&format!("/issues/{number}/comments")))
    );
    // The source PR had passing checks on the same base commit, so the batch
    // commit carries `Patchula-Batch-Green: true`.
    let batch_sha = open[0]["head"]["sha"].as_str().unwrap();
    let batch_message = fake.state().repo().commits[batch_sha]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        batch_message.ends_with("\nPatchula-Batch-Green: true"),
        "{batch_message}"
    );

    let dashboard = fake.state().repo().issues[&100]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(dashboard.contains("Batched"), "{dashboard}");

    // A steady run keeps the batch and does not reopen the update.
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0]["number"], batch);

    // Removing the item returns the update to its own PR; the empty batch closes.
    tick_pr(&fake, batch, "patchula-batch-remove");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["head"]["ref"], branch.as_str());
    let returned = open[0]["number"].as_u64().unwrap();

    // Closing a batch without merging returns its updates too.
    tick_pr(&fake, returned, "patchula-batch-add");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open[0]["head"]["ref"], "patchula/batch");
    let second = open[0]["number"].as_u64().unwrap();
    fake.state()
        .repo_mut()
        .prs
        .values_mut()
        .find(|p| p["number"] == second)
        .unwrap()["state"] = json!("closed");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["head"]["ref"], branch.as_str());
    check_transcript();
}

/// Ticking an open PR's batch box on the dependency dashboard moves it into the
/// batch PR without editing the PR body; the `Patchula-Batch-Green: true`
/// trailer appears only while every item came from a PR green on the current base.
#[tokio::test(start_paused = true)]
async fn dashboard_batch_moves_updates_and_green_trailer_tracks_checks_and_base() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.prs.rebase = patchula_config::Rebase::Behind;
    let now = chrono::Utc::now();

    // First run opens the update PR and lists it with a batch checkbox on the dashboard.
    checkbox_run(&engine, &config, now).await;
    let update = open_prs(&fake);
    assert_eq!(update.len(), 1);
    let number = update[0]["number"].as_u64().unwrap();
    let dashboard = fake.state().repo().issues[&100]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(dashboard.contains("\"action\":\"batch\""), "{dashboard}");

    // With failing checks on the source PR, batching via the dashboard works
    // but omits `Patchula-Batch-Green: true`.
    fake.state().repo_mut().checks[0]["conclusion"] = json!("FAILURE");
    tick_dashboard(&fake, "batch");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["head"]["ref"], "patchula/batch");
    let batch_number = open[0]["number"].as_u64().unwrap();
    let red_sha = open[0]["head"]["sha"].as_str().unwrap().to_owned();
    let red_message = fake.state().repo().commits[&red_sha]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !red_message.contains("Patchula-Batch-Green:"),
        "{red_message}"
    );
    assert!(
        !fake
            .state()
            .writes()
            .iter()
            .any(|(p, _)| p.ends_with(&format!("/issues/{number}/comments")))
    );

    // Send the item back, make its checks green, and batch it from the dashboard again.
    tick_pr(&fake, batch_number, "patchula-batch-remove");
    checkbox_run(&engine, &config, now).await;
    fake.state().repo_mut().checks[0]["conclusion"] = json!("SUCCESS");
    tick_dashboard(&fake, "batch");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["head"]["ref"], "patchula/batch");
    let green_sha = open[0]["head"]["sha"].as_str().unwrap().to_owned();
    let green_message = fake.state().repo().commits[&green_sha]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        green_message.ends_with("\nPatchula-Batch-Green: true"),
        "{green_message}"
    );

    // Advancing main forces a rebase onto a new base commit; the item was green
    // only on the old base, so the rebased commit drops the trailer.
    {
        let mut state = fake.state();
        let repo = state.repo_mut();
        let base_tree = repo.commits["base"]["tree"]["sha"].clone();
        repo.move_base("base2");
        repo.commits.insert(
            "base2".into(),
            json!({"sha":"base2","tree":{"sha":base_tree},"message":"advance main","parents":[{"sha":"base"}],"verification":{"verified":true}}),
        );
        repo.refs.insert("refs/heads/main".into(), "base2".into());
    }
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    let rebased_sha = open[0]["head"]["sha"].as_str().unwrap().to_owned();
    assert_ne!(rebased_sha, green_sha);
    let rebased_message = fake.state().repo().commits[&rebased_sha]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !rebased_message.contains("Patchula-Batch-Green:"),
        "{rebased_message}"
    );
    check_transcript();
}

/// A source PR whose checks pass but whose GitHub mergeability is not `clean`
/// does not earn `Patchula-Batch-Green: true`, and when an unchanged batch tree
/// on the same base flips from un-green to green (e.g. a still-open ticked
/// source PR becomes clean), the commit is rewritten to add the trailer.
#[tokio::test(start_paused = true)]
async fn batch_green_requires_clean_mergeability_and_updates_trailer_on_unchanged_tree() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = chrono::Utc::now();

    checkbox_run(&engine, &config, now).await;
    let update = open_prs(&fake);
    assert_eq!(update.len(), 1);
    let source_number = update[0]["number"].as_u64().unwrap();

    // Checks pass, but mergeable_state is blocked (e.g. required checks or
    // review still missing). Batching must omit the green trailer.
    fake.state().repo_mut().prs.get_mut(&source_number).unwrap()["mergeable_state"] =
        json!("blocked");
    tick_pr(&fake, source_number, "patchula-batch-add");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["head"]["ref"], "patchula/batch");
    let first_sha = open[0]["head"]["sha"].as_str().unwrap().to_owned();
    let first_message = fake.state().repo().commits[&first_sha]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !first_message.contains("Patchula-Batch-Green:"),
        "{first_message}"
    );

    // Simulate a previous run where closing the source PR had failed so it
    // stayed open and ticked, and its mergeability is now clean. Even though
    // the batch tree bytes are identical on the same base, the batch commit
    // is rewritten to carry `Patchula-Batch-Green: true`.
    {
        let mut state = fake.state();
        let pr = state.repo_mut().prs.get_mut(&source_number).unwrap();
        pr["state"] = json!("open");
        pr["mergeable_state"] = json!("clean");
        let body = pr["body"].as_str().unwrap().to_owned();
        pr["body"] = json!(body.replace("<!-- patchula-closed:batched -->", ""));
    }
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    let second_sha = open[0]["head"]["sha"].as_str().unwrap().to_owned();
    assert_ne!(second_sha, first_sha);
    let second_message = fake.state().repo().commits[&second_sha]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        second_message.ends_with("\nPatchula-Batch-Green: true"),
        "{second_message}"
    );
    check_transcript();
}

/// The batch PR replaces the PRs it carries, which count toward
/// `prs.concurrent` until it exists; at the limit it is still created.
#[tokio::test(start_paused = true)]
async fn a_batch_is_created_at_the_concurrent_limit() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.prs.concurrent = Some(1);
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    let update = open_prs(&fake);
    assert_eq!(update.len(), 1);
    let number = update[0]["number"].as_u64().unwrap();
    tick_pr(&fake, number, "patchula-batch-add");
    checkbox_run(&engine, &config, now).await;
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0]["head"]["ref"], "patchula/batch");
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn tooling_warnings_reach_the_pr_and_dashboard_and_clear_with_the_condition() {
    let fake = sandbox(base_files(), None, vec![]);
    let protection = |rules: Value| {
        let mut state = fake.state();
        let repo = &mut state.repo_mut();
        repo.merge.auto_merge = true;
        repo.default_branch_ref = Some(json!({
            "name":"main",
            "target":{"__typename":"Commit","oid":"base","history":{"nodes":[{"statusCheckRollup":{"state":"SUCCESS"}}]}},
            "rules":rules,
            "refUpdateRule":null
        }));
    };
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.defaults.merge = true;
    let now = chrono::Utc::now();
    let latest = |kind: &str| {
        fake.state()
            .writes()
            .clone()
            .iter()
            .rev()
            .filter(|(path, _)| path.contains(kind))
            .find_map(|(_, body)| body["body"].as_str().map(str::to_owned))
    };
    let callout = "> **Nothing makes this PR pass its checks before GitHub merges it.** The Count uses GitHub's auto-merge here, and `main` requires no status checks";
    protection(
        json!({"nodes":[{"type":"DELETION","parameters":null}],"pageInfo":{"hasNextPage":false}}),
    );
    let report = checkbox_run(&engine, &config, now).await;
    assert_eq!(
        report.repositories[0].tooling,
        [patchula_report::ToolingWarning {
            rule: patchula_words::ToolingRule::MergeWithoutRequiredChecks,
            detail: None,
            branches: vec![
                fake.state().repo_mut().prs[&1]["head"]["ref"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            ],
            silenced: None,
        }]
    );
    assert!(latest("/pulls").unwrap().contains(callout));
    let dashboard = latest("/issues").unwrap();
    assert!(dashboard.contains("## Tooling warnings\n"), "{dashboard}");
    assert!(dashboard.contains("Open now: #"), "{dashboard}");
    protection(
        json!({"nodes":[{"type":"REQUIRED_STATUS_CHECKS","parameters":{"__typename":"RequiredStatusChecksParameters","requiredStatusChecks":[{"context":"ci"}]}}],"pageInfo":{"hasNextPage":false}}),
    );
    let report = checkbox_run(&engine, &config, now).await;
    assert!(report.repositories[0].tooling.is_empty());
    let pr = fake.state().repo_mut().prs[&1]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!pr.contains("[!CAUTION]"), "{pr}");
    assert!(!latest("/issues").unwrap().contains("Tooling warnings"));
    protection(Value::Null);
    let report = checkbox_run(&engine, &config, now).await;
    assert!(
        report.repositories[0].tooling.is_empty(),
        "unreadable protection never warns"
    );
    check_transcript();
}

/// A repository that commits its own registry credentials is refused during
/// extraction: no lookup and no write happens for it.
#[tokio::test(start_paused = true)]
async fn a_repository_that_commits_credentials_is_refused() {
    let mut files = base_files();
    files.insert(
        ".npmrc".into(),
        "//npm.acme.test/:_authToken=t0ken\n".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let report = engine
        .run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(report.repositories[0].status, Status::Error, "{report:?}");
    let reason = report.repositories[0].reason.as_deref().unwrap();
    assert!(
        reason.contains(".npmrc holds a credential in repository config"),
        "{reason}"
    );
    // No package lookup and no API write: extraction refused the repository.
    assert!(
        !fake.log().iter().any(|(_, path, _)| path == "/fixture"),
        "{:?}",
        fake.log()
    );
    assert!(fake.state().writes().is_empty());
    check_transcript();
}

/// A credentialed URL in a file no lockfile tool or registry lookup reads —
/// a CI workflow — never reaches the credential scan, so the repository
/// still runs.
#[tokio::test(start_paused = true)]
async fn a_credential_in_a_ci_workflow_is_not_refused() {
    let mut files = base_files();
    files.insert(
        "patchula.pkl".into(),
        "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"npm\"; \"github-actions\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } } }\n"
            .into(),
    );
    // Built at runtime so no credential-shaped string sits in the tree.
    let url = format!(
        "https://{}:{}@packages.acme.test/x",
        "ci",
        "s3".to_owned() + "cret"
    );
    files.insert(
        ".github/workflows/ci.yml".into(),
        format!("on: push\njobs:\n  test:\n    steps:\n      - run: curl {url}\n"),
    );
    let fake = sandbox(files, None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let report = engine
        .run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        report.repositories[0].status,
        Status::Complete,
        "{report:?}"
    );
    check_transcript();
}

/// The write path reads the viewer login once, inside the run's inventory;
/// lifecycle preparation, cleanup and branch publication reuse it.
#[tokio::test(start_paused = true)]
async fn the_write_path_reads_the_viewer_login_once() {
    let fake = sandbox(base_files(), None, vec![]);
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let run = || {
        engine.run(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
        )
    };
    run().await.unwrap();
    *fake.catalog.lock().unwrap() =
        json!({"dist-tags":{"latest":"2.1.0"},"versions":{"1.0.0":{},"2.0.0":{},"2.1.0":{}}});
    fake.clear_log();
    run().await.unwrap();
    let requests = fake.log();
    assert_eq!(
        requests
            .iter()
            .filter(|(_, _, body)| body["query"] == "query{viewer{login}}")
            .count(),
        0,
        "{requests:?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|(_, path, body)| path == "/graphql"
                && body["query"] == patchula_update::INVENTORY_QUERY)
            .count(),
        1,
        "{requests:?}"
    );
    check_transcript();
}

/// The write inventory and the dashboard controls are read inside the scan;
/// either failing fails the repository before any write is attempted.
#[tokio::test(start_paused = true)]
async fn inventory_and_controls_failures_fail_the_repository_before_writes() {
    let mut keep = Vec::new();
    for failure in ["inventory", "controls"] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let config = checkbox_config();
        let now = chrono::Utc::now();
        let options = || Options {
            repositories: vec!["demo/sandbox".into()],
            config: Some(config.clone()),
            ..Default::default()
        };
        if failure == "inventory" {
            fake.github.inventory_fails();
        } else {
            // Two bot-owned dashboards cannot be told apart; the run refuses.
            checkbox_run(&engine, &config, now).await;
            let mut dupe = fake.state().repo().issues[&100].clone();
            dupe["number"] = json!(999);
            fake.state().repo_mut().issues.insert(999, dupe);
            fake.state().log.clear();
        }
        let report = engine.run_at(options(), false, false, now).await.unwrap();
        let repo = &report.repositories[0];
        assert_eq!(repo.status, Status::Error, "{failure}: {repo:?}");
        let reason = repo.reason.as_deref().unwrap();
        if failure == "controls" {
            assert!(
                reason.contains("multiple bot-owned dependency dashboards"),
                "{reason}"
            );
        }
        assert!(fake.state().writes().is_empty(), "{failure}");
    }
    check_transcript();
}

/// A branch plan that cannot be computed fails the repository rather than
/// being dropped: the invalid `prs.branch` names the step's failure.
#[tokio::test(start_paused = true)]
async fn an_invalid_branch_prefix_fails_the_repository() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.prs.branch = "bad..prefix/".into();
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(config),
                ..Default::default()
            },
            false,
            false,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Error, "{repo:?}");
    assert!(
        repo.reason
            .as_deref()
            .unwrap()
            .contains("prs.branch produces an invalid Git branch name"),
        "{repo:?}"
    );
    assert!(fake.state().writes().is_empty());
    check_transcript();
}

/// A write receipt that cannot be decoded is a cache miss, not an error:
/// the run reconciles and writes fresh rather than failing closed on a
/// value it cannot read.
#[tokio::test(start_paused = true)]
async fn an_undecodable_write_receipt_is_a_miss_and_rewritten() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    // Written under the receipts' namespace and version in a shape they
    // cannot decode; the scope matches patchula_update's.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Receipts(Value);
    #[derive(serde::Serialize)]
    struct ReceiptsScope {
        repository: String,
        branch_prefix: String,
    }
    impl patchula_cache::State for Receipts {
        const NAMESPACE: &'static str = "verified-write-receipts";
        const VERSION: u32 = 1;
        type Scope = ReceiptsScope;
    }
    cache
        .set_state(
            &ReceiptsScope {
                repository: "demo/sandbox".into(),
                branch_prefix: "patchula/".into(),
            },
            &Receipts(json!("corrupted")),
        )
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(checkbox_config()),
                ..Default::default()
            },
            false,
            true,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Complete, "{repo:?}");
    assert!(
        fake.state()
            .writes()
            .clone()
            .iter()
            .any(|(p, _)| p.ends_with("/git/commits")),
        "a missed receipt must reconcile by writing"
    );
    check_transcript();
}

/// A pull-request listing that fails after the receipt check ends the
/// repository's write with the API error as the reason.
#[tokio::test(start_paused = true)]
async fn a_pulls_listing_failure_fails_the_repository() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    fake.github
        .on(github::Matcher::Route {
            method: reqwest::Method::GET,
            path: "/repos/demo/sandbox/pulls".into(),
        })
        .respond(500, json!({"message":"pulls boom"}));
    // A ref whose open PRs fill more than their page leaves the inventory
    // unable to stand in for the listing, so the lifecycle lists over REST.
    fake.github.state().settings.pr_next_page = Some("main".into());
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(checkbox_config()),
                ..Default::default()
            },
            false,
            true,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Error, "{repo:?}");
    assert!(
        !fake
            .log()
            .iter()
            .any(|(_, path, _)| path.ends_with("/merge")),
        "a failed lifecycle read must not merge"
    );
    check_transcript();
}

/// A lockfile-maintenance plan this repository's config cannot name fails
/// the repository, not the run: the batch still reports, and the other
/// repositories' rows and schedule turns survive. The prefix is longer than
/// config validation allows, so only a config built in code reaches here.
#[tokio::test(start_paused = true)]
async fn an_unnameable_maintenance_branch_fails_only_its_repository() {
    let fake = sandbox(base_files(), Some("package-lock.json"), vec![]);
    // The registry offers nothing newer, so no update branch is named first.
    *fake.catalog.lock().unwrap() = json!({"dist-tags":{"latest":"1.0.0"},"versions":{"1.0.0":{}}});
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.rules.clear();
    config.prs.branch = format!("{}/", "a".repeat(224));
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(config),
                ..Default::default()
            },
            false,
            false,
            chrono::Utc::now(),
        )
        .await
        .expect("a repository's planning failure never fails the run");
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Error, "{repo:?}");
    assert_eq!(
        repo.reason.as_deref(),
        Some("prs.branch produces an invalid Git branch name"),
        "{repo:?}"
    );
    check_transcript();
}

/// An obsolete owned branch whose deletion GitHub refuses fails the
/// repository rather than being retried silently.
#[tokio::test(start_paused = true)]
async fn a_failed_branch_deletion_fails_the_repository() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    // An owned branch the plans no longer want is a cleanup candidate.
    branch(&fake.github, "patchula/stale", "stale-head");
    fake.github.ref_delete_fails("update refused");
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(checkbox_config()),
                ..Default::default()
            },
            false,
            true,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Error, "{repo:?}");
    assert!(
        fake.state().writes().iter().any(|(_, body)| {
            body["variables"]["input"]["refUpdates"]
                .as_array()
                .is_some_and(|refs| {
                    refs.iter()
                        .any(|r| r["afterOid"] == "0000000000000000000000000000000000000000")
                })
        }),
        "a deletion refUpdate must have been attempted: {:?}",
        fake.state().writes().clone()
    );
    assert!(
        repo.reason.as_deref().unwrap().contains("update refused"),
        "{repo:?}"
    );
    check_transcript();
}

/// A dashboard write failure fails the repository with the step's reason,
/// leaving the branch work reported.
#[tokio::test(start_paused = true)]
async fn a_dashboard_write_failure_fails_the_repository() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    // Dashboard issue writes, create and patch, answer 422.
    fake.github
        .on(github::Matcher::Route {
            method: reqwest::Method::POST,
            path: "/repos/demo/sandbox/issues".into(),
        })
        .respond(422, json!({"message":"issue boom"}));
    fake.github
        .on(github::Matcher::IssuePatch {
            repo: "demo/sandbox".into(),
            number: None,
        })
        .respond(422, json!({"message":"issue boom"}));
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(checkbox_config()),
                ..Default::default()
            },
            false,
            true,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Error, "{repo:?}");
    assert!(
        repo.reason
            .as_deref()
            .unwrap()
            .contains("dependency dashboard:"),
        "{repo:?}"
    );
    check_transcript();
}

/// Lockfile maintenance plans its own branch; without a disk
/// cache or an injected runner the generation failure is a branch error
/// that stops publication.
#[tokio::test(start_paused = true)]
async fn lockfile_maintenance_plans_and_a_missing_runner_fails_the_branch() {
    let fake = sandbox(base_files(), Some("package-lock.json"), vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.rules.clear();
    let now = "2026-10-12T01:00:00Z".parse().unwrap();
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(config),
                ..Default::default()
            },
            false,
            true,
            now,
        )
        .await
        .unwrap();
    let branches = &report.actions.as_ref().unwrap().branches;
    let maintenance = branches
        .iter()
        .find(|b| b.branch.contains("lock-file-maintenance"))
        .unwrap_or_else(|| panic!("no maintenance plan: {branches:?}"));
    assert_eq!(maintenance.status, BranchStatus::Error, "{maintenance:?}");
    assert!(
        maintenance
            .reason
            .as_deref()
            .unwrap()
            .contains("lockfile generation requires a disk cache or an injected runner"),
        "{maintenance:?}"
    );
    check_transcript();
}

/// A blob the batch cannot produce is a repository error, not an empty file:
/// the read fails closed.
#[tokio::test(start_paused = true)]
async fn an_unfetchable_blob_fails_the_repository() {
    let fake = sandbox(
        base_files(),
        None,
        vec![
            json!({"path":"nested/package.json","sha":"0".repeat(40),"mode":"100644","type":"blob"}),
        ],
    );
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Error, "{repo:?}");
    assert!(repo.reason.is_some(), "{repo:?}");
    check_transcript();
}

/// A recheck click revalidates every dependency: the advisory query is sent
/// again through the bypassing source rather than served from the cache.
#[tokio::test(start_paused = true)]
async fn a_recheck_click_revalidates_advisories() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let config = checkbox_config();
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    let osv_requests = || {
        fake.log()
            .iter()
            .filter(|(_, path, _)| path.contains("querybatch"))
            .count()
    };
    assert_eq!(osv_requests(), 1);
    tick_dashboard(&fake, "recheck");
    fake.clear_log();
    checkbox_run(&engine, &config, now).await;
    assert_eq!(osv_requests(), 1, "the retry must bypass the cached answer");
    check_transcript();
}

/// A PR recheck box ticked against saved controls retries the branch it
/// names: on a warm cache an unticked run writes nothing, so the commit a
/// ticked run writes can only be the tick driving the revalidation.
/// The rebasing banner's opening marker.
const REBASING: &str = "<!-- patchula-rebasing -->";

/// A first run that opens PR #1, then a ticked box on it carrying the
/// server's banner, as the acknowledgement leaves it before the batch.
/// With `config`, the runs use that override; without it, the
/// repository's own `patchula.pkl`, which the sweep's stored answer needs.
async fn server_acknowledged(
    fake: &Sandbox,
    engine: &Engine,
    now: chrono::DateTime<chrono::Utc>,
    config: Option<patchula_config::Config>,
) {
    let report = engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config,
                ..Default::default()
            },
            false,
            false,
            now,
        )
        .await
        .unwrap();
    assert_eq!(
        report.repositories[0].status,
        Status::Complete,
        "{report:?}"
    );
    {
        let mut state = fake.state();
        let pr = state.repo_mut().prs.get_mut(&1).unwrap();
        pr["body"] = json!(
            pr["body"]
                .as_str()
                .unwrap()
                .replace("- [ ] Re-check", "- [x] Re-check")
        );
    }
    assert!(
        patchula_update::pull_requests::acknowledge_tick(
            engine.github(),
            "demo/sandbox",
            1,
            "patchula[bot]",
        )
        .await
        .unwrap()
    );
}

/// The server's banner is up when someone closes the PR mid-run. The run
/// leaves the PR closed and takes the banner down. Its inventory saw the PR
/// open, so the next sweep's probe finds it closed and runs the repository
/// once more; the sweep after that may skip it. When the write fails, the
/// repository fails and the earlier run's answer is forgotten, so the
/// sweep runs it again instead of skipping it with the banner up. The
/// runs read the repository's own config, so the sweep can match.
#[tokio::test(start_paused = true)]
async fn a_server_banner_comes_down_when_the_pr_closes_mid_run_or_the_repository_fails() {
    let mut keep = Vec::new();
    for fails in [false, true] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let now = chrono::Utc::now();
        server_acknowledged(&fake, &engine, now, None).await;
        fake.github.close_pulls_on_read();
        if fails {
            fake.github
                .on(github::Matcher::Route {
                    method: reqwest::Method::PATCH,
                    path: "/repos/demo/sandbox/pulls/1".into(),
                })
                .respond(500, json!({"message":"patch boom"}));
        }
        let at = now + chrono::Duration::minutes(1);
        let report = engine
            .run_at(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    ..Default::default()
                },
                false,
                false,
                at,
            )
            .await
            .unwrap();
        let repo = &report.repositories[0];
        let pr = fake.state().repo().prs[&1].clone();
        assert_eq!(pr["state"], "closed");
        assert_eq!(
            pr["body"].as_str().unwrap().contains(REBASING),
            fails,
            "{pr}"
        );
        if fails {
            assert_eq!(repo.status, Status::Error, "{repo:?}");
            assert!(
                repo.reason
                    .as_deref()
                    .is_some_and(|r| r.contains("acknowledgement")),
                "{repo:?}"
            );
        } else {
            assert_eq!(repo.status, Status::Complete, "{repo:?}");
        }
        let quiet = engine
            .sweep_quiet(&["demo/sandbox".into()], at + chrono::Duration::minutes(1))
            .await
            .unwrap()
            .repositories;
        assert!(quiet.is_empty(), "fails={fails}: {quiet:?}");
        if !fails {
            let at = at + chrono::Duration::minutes(2);
            let options = Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            };
            let report = engine.run_at(options, false, false, at).await.unwrap();
            assert_eq!(report.repositories[0].status, Status::Complete);
            let quiet = engine
                .sweep_quiet(&["demo/sandbox".into()], at + chrono::Duration::minutes(1))
                .await
                .unwrap()
                .repositories;
            assert_eq!(quiet.len(), 1, "{quiet:?}");
        }
    }
    check_transcript();
}

/// A transport that forwards to the sandbox until it answers the request
/// `stop_after` names, then leaves every later request unanswered for good:
/// a run stopped there, as a kill or a time limit would stop it. Tasks the
/// stopped run spawned stay stopped with it.
struct Halt {
    sandbox: Arc<Sandbox>,
    stop_after: (reqwest::Method, &'static str),
    stopped: std::sync::atomic::AtomicBool,
}
impl Transport for Halt {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        Box::pin(async move {
            if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                return std::future::pending().await;
            }
            let last =
                request.method() == self.stop_after.0 && request.url().path() == self.stop_after.1;
            let response = self.sandbox.send(request).await;
            if last {
                self.stopped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            response
        })
    }
}

/// A run that may leave a banner up forgets the sweep's stored answer
/// before it shows one, so a run stopped right after its banner write never
/// reaches `record_runs` with the earlier answer still standing. A plain
/// rebuild, stopped at the same point, leaves the answer alone.
#[tokio::test(start_paused = true)]
async fn a_run_stopped_after_its_banner_leaves_the_sweep_no_answer_to_skip_with() {
    // No release notes: their prefetch runs beside the banner write, so a
    // stop right after that write would race it and vary the transcript.
    let mut files = base_files();
    files.insert(
        "patchula.pkl".into(),
        "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\ndefaults { waitHours = 0\n  releaseNotes = false }\nmanagers = new Listing { \"npm\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } } }\n".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache.clone(), 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    // Each stopped run gets an engine of its own over the same cache, so
    // nothing it left running ever answers again.
    let stopped_after = |method, path| {
        let halt = Arc::new(Halt {
            sandbox: fake.clone(),
            stop_after: (method, path),
            stopped: Default::default(),
        });
        Engine::with_transport("offline-installation", cache.clone(), 4, halt)
            .unwrap()
            .with_versions_host(false)
    };
    let now = chrono::Utc::now();
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let report = engine.run_at(options(), false, false, now).await.unwrap();
    assert_eq!(
        report.repositories[0].status,
        Status::Complete,
        "{report:?}"
    );
    let repositories = vec!["demo/sandbox".to_owned()];
    let quiet = |at| engine.sweep_quiet(&repositories, at);
    let later = now + chrono::Duration::minutes(5);
    assert_eq!(quiet(later).await.unwrap().repositories.len(), 1);
    // A repository-wide re-check rebuilds without a banner; stopped at its
    // PR's fresh read, it leaves the stored answer as it was.
    tick_dashboard(&fake, "recheck");
    let plain = stopped_after(reqwest::Method::GET, "/repos/demo/sandbox/pulls/1");
    let stopped = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        plain.run_at(options(), false, false, now + chrono::Duration::minutes(1)),
    )
    .await;
    assert!(stopped.is_err(), "the plain run was not stopped");
    assert_eq!(quiet(later).await.unwrap().repositories.len(), 1);
    // A ticked PR: stopped right after its banner went up, the banner
    // stays, and so does nothing the sweep could skip it with.
    {
        let mut state = fake.state();
        let pr = state.repo_mut().prs.get_mut(&1).unwrap();
        pr["body"] = json!(
            pr["body"]
                .as_str()
                .unwrap()
                .replace("- [ ] Re-check", "- [x] Re-check")
        );
    }
    let ticked = stopped_after(reqwest::Method::PATCH, "/repos/demo/sandbox/pulls/1");
    let stopped = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        ticked.run_at(options(), false, false, now + chrono::Duration::minutes(2)),
    )
    .await;
    assert!(stopped.is_err(), "the ticked run was not stopped");
    assert!(
        fake.state().repo().prs[&1]["body"]
            .as_str()
            .unwrap()
            .contains(REBASING)
    );
    assert!(quiet(later).await.unwrap().repositories.is_empty());
    check_transcript();
}

/// A run that fails before rebuilding, here on cleanup's branch listing,
/// takes the server's banner down and leaves the tick for the next run,
/// also when someone closed the PR meanwhile.
#[tokio::test(start_paused = true)]
async fn a_cleanup_failure_withdraws_the_banner_and_keeps_the_tick() {
    let mut keep = Vec::new();
    for closes in [false, true] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let now = chrono::Utc::now();
        server_acknowledged(&fake, &engine, now, Some(checkbox_config())).await;
        if closes {
            fake.github.close_pulls_on_read();
        }
        fake.github
            .on(github::Matcher::Route {
                method: reqwest::Method::GET,
                path: "/repos/demo/sandbox/branches".into(),
            })
            .respond(500, json!({"message":"branches boom"}));
        // An unsettled ref sends cleanup to the REST branch listing.
        let head = fake.state().repo().prs[&1]["head"]["ref"]
            .as_str()
            .unwrap()
            .to_owned();
        fake.github.state().settings.pr_next_page = Some(head);
        let report = engine
            .run_at(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    config: Some(checkbox_config()),
                    ..Default::default()
                },
                false,
                false,
                now + chrono::Duration::minutes(1),
            )
            .await
            .unwrap();
        assert_eq!(report.repositories[0].status, Status::Error, "{report:?}");
        let pr = fake.state().repo().prs[&1].clone();
        let body = pr["body"].as_str().unwrap();
        assert!(!body.contains(REBASING), "{body}");
        assert!(body.contains("- [x] Re-check"), "{body}");
        assert_eq!(pr["state"], if closes { "closed" } else { "open" });
    }
    check_transcript();
}

/// A banner left up by a run that stopped mid-rebuild keeps the next run
/// off the receipts path, and that run takes it down, leaving the body as
/// it was before; the run after it settles from receipts again.
#[tokio::test(start_paused = true)]
async fn a_banner_left_by_a_stopped_run_is_taken_down_by_the_next() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    let body = fake.state().repo().prs[&1]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    let stale = body.replacen(
        "<!-- patchula-begin -->\n",
        &format!(
            "<!-- patchula-begin -->\n{REBASING}\n> [!NOTE]\n> **The Count is sinking his teeth into this branch.**\n> Re-checking against `main`. Hold off merging until this is done.\n<!-- patchula-rebasing-end -->\n\n"
        ),
        1,
    );
    assert_ne!(stale, body);
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["body"] = json!(stale);
    fake.state().log.clear();
    checkbox_run(&engine, &config, now + chrono::Duration::minutes(1)).await;
    assert_eq!(fake.state().repo().prs[&1]["body"].as_str().unwrap(), body);
    fake.state().log.clear();
    checkbox_run(&engine, &config, now + chrono::Duration::minutes(2)).await;
    assert!(
        fake.state().writes().is_empty(),
        "{:?}",
        fake.state().writes().clone()
    );
    check_transcript();
}

#[tokio::test(start_paused = true)]
async fn a_ticked_pr_retries_the_branch_it_names() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = chrono::Utc::now();
    checkbox_run(&engine, &config, now).await;
    fake.state().log.clear();
    checkbox_run(&engine, &config, now + chrono::Duration::minutes(1)).await;
    assert!(
        !fake
            .state()
            .writes()
            .iter()
            .any(|(p, _)| p.ends_with("/git/commits")),
        "an unticked run on a warm cache writes nothing: {:?}",
        fake.state().writes().clone()
    );
    let body = fake.state().repo_mut().prs[&1]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        body.contains("- [ ] Re-check"),
        "the re-check marker drifted: {body}"
    );
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["body"] =
        json!(body.replace("- [ ] Re-check", "- [x] Re-check"));
    fake.state().log.clear();
    fake.clear_log();
    checkbox_run(&engine, &config, now + chrono::Duration::minutes(2)).await;
    assert!(
        !fake.state().writes().is_empty(),
        "the tick must be consumed and written back"
    );
    // The run said so on the PR before rebuilding, and its rewrite took
    // the banner down with the tick.
    let patches: Vec<_> = fake
        .log()
        .into_iter()
        .filter(|(m, p, _)| m == "PATCH" && p == "/repos/demo/sandbox/pulls/1")
        .map(|(_, _, body)| body["body"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        patches[0].contains(REBASING) && patches[0].contains("- [x] Re-check"),
        "{patches:?}"
    );
    let body = fake.state().repo().prs[&1]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !body.contains(REBASING) && !body.contains("- [x]"),
        "{body}"
    );
    // The write path's base check runs only for a plan it decides.
    assert!(
        fake.log()
            .iter()
            .any(|(m, p, _)| m == "GET" && p == "/repos/demo/sandbox/git/ref/heads/main"),
        "the tick must re-evaluate the branch"
    );
    // A stale branch still forces real work: a head that is marked but
    // carries the old manifest makes the next tick write a new commit,
    // not just re-read it.
    let branch = fake.state().repo().prs[&1]["head"]["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let mut state = fake.state();
        let mut commit = state.repo().commits["commit-1"].clone();
        commit["sha"] = json!("stale");
        commit["tree"]["sha"] = json!("base-tree");
        state.repo_mut().commits.insert("stale".into(), commit);
        state
            .repo_mut()
            .refs
            .insert(format!("refs/heads/{branch}"), "stale".into());
    }
    let body = fake.state().repo_mut().prs[&1]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["body"] =
        json!(body.replace("- [ ] Re-check", "- [x] Re-check"));
    fake.state().log.clear();
    checkbox_run(&engine, &config, now + chrono::Duration::minutes(3)).await;
    assert!(
        fake.state()
            .writes()
            .iter()
            .any(|(p, _)| p.ends_with("/git/commits")),
        "a stale branch must be rewritten"
    );
    check_transcript();
}

/// A policy that cannot evaluate a dependency — an LTS channel a catalog
/// does not carry — is a warning naming the dependency, not a scan failure.
#[tokio::test(start_paused = true)]
async fn a_policy_that_cannot_evaluate_warns_the_dependency() {
    let mut files = base_files();
    files.insert(
        "patchula.pkl".into(),
        "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"npm\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } }; new Rule { select = new Selector { packages = new Listing { \"fixture\" } }; apply = new Overrides { channel = \"lts\" } } }\n".into(),
    );
    files.insert(
        "package.json".into(),
        "{\n  \"dependencies\": {\"fixture\": \"^1.0.0\"}\n}\n".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Complete, "{repo:?}");
    assert!(
        repo.warnings.iter().any(|w| w.message.contains("fixture:")),
        "{:?}",
        repo.warnings
    );
    check_transcript();
}

/// The schedule turn a completed run records, read through the same
/// namespace and scope the engine writes — a stale run must leave it
/// untouched so the rerun keeps the window.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Debug)]
struct LastRun(i64);
impl patchula_cache::State for LastRun {
    const NAMESPACE: &'static str = "last-run";
    const VERSION: u32 = 1;
    type Scope = patchula_cache::RepositoryScope;
}

/// An owned open PR on `name` whose head is the signed `ours` commit — the
/// obsolete-closure path's inspection target.
fn owned_pr_seed(fake: &Sandbox, number: u64, name: &str, sha: &str) {
    let mut state = fake.state();
    let repo = state.repo_mut();
    repo.refs.insert(format!("refs/heads/{name}"), sha.into());
    repo.commits.insert(sha.into(), ours(sha));
    repo.prs.insert(
        number,
        json!({"number":number,"node_id":format!("pr-{number}"),
            "html_url":format!("https://github.com/demo/sandbox/pull/{number}"),
            "state":"open","title":"stale update","body":format!("<!-- patchula:{} -->",
                json!({"version":1,"identity":"0".repeat(64),"update":"1".repeat(64)})),
            "head":{"ref":name,"sha":sha,"repo":{"full_name":"demo/sandbox"}},
            "base":{"ref":"main","repo":{"full_name":"demo/sandbox"}},
            "user":{"login":"patchula[bot]"},"labels":[],"auto_merge":null,
            "created_at":"2026-01-01T00:00:00Z","merged_at":null,
            "draft":false,"mergeable":true,"mergeable_state":"clean"}),
    );
}

/// A caller-token engine over `fake`, whose cache the caller keeps so a
/// stale run can be proved not to have recorded its schedule turn.
async fn raced_engine(fake: &Arc<Sandbox>) -> (patchula_engine::Engine, Cache) {
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache.clone(), 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    (engine, cache)
}

/// One run must report the repository `stale` for `reason`, carry no
/// `error` action and record no schedule turn; once `repair` settles the
/// state the race disturbed, the next run must complete.
async fn assert_stale_then_completes(
    name: &str,
    reason: &str,
    engine: &patchula_engine::Engine,
    cache: &Cache,
    repair: impl FnOnce(),
) {
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let scope = patchula_cache::RepositoryScope {
        repository: "demo/sandbox".into(),
    };
    let turn = cache.state::<LastRun>(&scope).await.unwrap();
    let report = engine.run(options(), false, false).await.unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Stale, "{name}: {repo:?}");
    assert!(
        repo.reason.as_deref().unwrap_or_default().contains(reason),
        "{name}: {:?}",
        repo.reason
    );
    let actions = report.actions.as_ref().unwrap();
    assert!(
        actions
            .branches
            .iter()
            .all(|a| a.status != BranchStatus::Error)
            && actions
                .pull_requests
                .iter()
                .all(|a| a.status != patchula_report::PullRequestStatus::Error),
        "{name}: {actions:?}"
    );
    assert_eq!(
        cache.state::<LastRun>(&scope).await.unwrap(),
        turn,
        "{name}: a stale run must not record the schedule turn"
    );
    repair();
    let report = engine.run(options(), false, false).await.unwrap();
    assert_eq!(
        report.repositories[0].status,
        Status::Complete,
        "{name}: {report:?}"
    );
}

/// Every site the update layer reports `Error::Raced` makes the repository
/// `stale`, not `error`: the branch's publish lease (`apply::prepare`), the
/// write inventory, the obsolete-PR refresh and its closure lease, the
/// cleanup metadata read, the post-publish head read with its bounded
/// replication retries, and the dashboard issue's re-check before its
/// write (`a_dashboard_edit_mid_run_is_never_written_over_and_the_rerun_honours_it`).
#[tokio::test(start_paused = true)]
async fn races_under_the_run_are_stale_never_errors_and_the_rerun_completes() {
    use github::Matcher;
    // The publish lease: the default branch moved between the inventory
    // and the branch write, so `prepare` refuses the whole plan set.
    let fake = sandbox(base_files(), None, vec![]);
    let (engine, cache) = raced_engine(&fake).await;
    // The lifecycle's closed-PR read (`ClosedPulls`), after the inventory
    // and before the branch write.
    fake.github
        .on(Matcher::GraphqlOperation("ClosedPulls"))
        .times(1)
        .mutate(|state, _| state.repo_mut().move_base("moved"));
    assert_stale_then_completes(
        "publish lease",
        "default branch moved since extraction",
        &engine,
        &cache,
        || {},
    )
    .await;

    // The re-read inventory: a config naming another branch prefix than
    // the one the inventory was read ahead under reads it again, anchored
    // at the head the scan extracted; a head that moved in between races.
    let mut files = base_files();
    files.insert(
        "patchula.pkl".into(),
        "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true; branch = \"custom/\" }\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"npm\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } } }\n".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let (engine, cache) = raced_engine(&fake).await;
    fake.github
        .on(Matcher::Graphql("associatedPullRequests"))
        .after(1)
        .times(1)
        .mutate(|state, _| state.repo_mut().move_base("moved"));
    assert_stale_then_completes(
        "re-read inventory",
        "default branch changed since extraction",
        &engine,
        &cache,
        || {},
    )
    .await;

    // The obsolete-PR refresh: its head changed between the pulls listing
    // and the fresh read closure inspects.
    let fake = sandbox(base_files(), None, vec![]);
    owned_pr_seed(&fake, 1, "patchula/old", "old-sha");
    let (engine, cache) = raced_engine(&fake).await;
    fake.github
        .on(Matcher::PullRead {
            repo: "demo/sandbox".into(),
            number: Some(1),
        })
        .times(1)
        .mutate(|state, hit| {
            state
                .repositories
                .get_mut(hit.repo.as_deref().unwrap())
                .unwrap()
                .prs
                .get_mut(&1)
                .unwrap()["head"]["sha"] = json!("changed");
        });
    let repair = |fake: &Arc<Sandbox>| {
        fake.github.state().repo_mut().prs.get_mut(&1).unwrap()["head"]["sha"] = json!("old-sha");
    };
    assert_stale_then_completes(
        "obsolete PR refresh",
        "obsolete PR changed during inspection",
        &engine,
        &cache,
        || repair(&fake),
    )
    .await;

    // The closure lease: the repository's default branch changed between
    // the pulls read and the closure's metadata check.
    let fake = sandbox(base_files(), None, vec![]);
    owned_pr_seed(&fake, 1, "patchula/old", "old-sha");
    let (engine, cache) = raced_engine(&fake).await;
    fake.github
        .on(Matcher::PullRead {
            repo: "demo/sandbox".into(),
            number: Some(1),
        })
        .times(1)
        .mutate(|state, _| {
            state.repo_mut().default_branch = "other".into();
        });
    let repair = |fake: &Arc<Sandbox>| {
        fake.github.state().repo_mut().default_branch = "main".into();
    };
    assert_stale_then_completes(
        "closure lease",
        "default branch changed before PR closure",
        &engine,
        &cache,
        || repair(&fake),
    )
    .await;

    // The cleanup lease: the default branch changed between the ownership
    // probe and the metadata check before obsolete-branch deletion.
    let fake = sandbox(base_files(), None, vec![]);
    branch(&fake.github, "patchula/old", "old-sha");
    let (engine, cache) = raced_engine(&fake).await;
    fake.github
        .on(Matcher::Route {
            method: reqwest::Method::GET,
            path: format!("/repos/demo/sandbox/compare/{}...old-sha", "b".repeat(40)),
        })
        .times(1)
        .mutate(|state, _| {
            state.repo_mut().default_branch = "other".into();
        });
    let repair = |fake: &Arc<Sandbox>| {
        fake.github.state().repo_mut().default_branch = "main".into();
    };
    assert_stale_then_completes(
        "cleanup lease",
        "default branch changed before cleanup",
        &engine,
        &cache,
        || repair(&fake),
    )
    .await;

    // The post-publish head read: a foreign push moved the PR's head to a
    // commit the run cannot name, so it stops rather than describe someone
    // else's commit.
    let fake = sandbox(base_files(), None, vec![]);
    let (engine, cache) = raced_engine(&fake).await;
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let report = engine.run(options(), false, false).await.unwrap();
    assert_eq!(report.repositories[0].status, Status::Complete);
    *fake.catalog.lock().unwrap() =
        json!({"dist-tags":{"latest":"2.1.0"},"versions":{"1.0.0":{},"2.0.0":{},"2.1.0":{}}});
    fake.github
        .on(Matcher::PullRead {
            repo: "demo/sandbox".into(),
            number: None,
        })
        .times(1)
        .mutate(|state, hit| {
            state
                .repositories
                .get_mut(hit.repo.as_deref().unwrap())
                .unwrap()
                .prs
                .get_mut(&hit.pull.unwrap())
                .unwrap()["head"]["sha"] = json!("human-commit");
        });
    let repair = |fake: &Arc<Sandbox>| {
        let mut state = fake.github.state();
        let repo = state.repo_mut();
        let head = repo.refs["refs/heads/patchula/fixture-2.x"].clone();
        repo.prs.get_mut(&1).unwrap()["head"]["sha"] = json!(head);
    };
    assert_stale_then_completes(
        "published head read",
        "unexpected commit",
        &engine,
        &cache,
        || repair(&fake),
    )
    .await;

    // The bounded retries: replication never shows the published head, so
    // the run stops after its retries rather than trusting the stale read.
    let fake = sandbox(base_files(), None, vec![]);
    let (engine, cache) = raced_engine(&fake).await;
    let report = engine.run(options(), false, false).await.unwrap();
    assert_eq!(report.repositories[0].status, Status::Complete);
    *fake.catalog.lock().unwrap() =
        json!({"dist-tags":{"latest":"2.1.0"},"versions":{"1.0.0":{},"2.0.0":{},"2.1.0":{}}});
    fake.github.state().settings.pr_lag_reads = usize::MAX;
    let repair = |fake: &Arc<Sandbox>| {
        fake.github.state().settings.pr_lag_reads = 0;
    };
    assert_stale_then_completes(
        "bounded retries",
        "bounded retries",
        &engine,
        &cache,
        || repair(&fake),
    )
    .await;
    check_transcript();
}

/// A config naming another branch prefix reads the inventory again after
/// the scan; a repository made private between the two reads counts as
/// private, so its public record is withheld.
#[tokio::test(start_paused = true)]
async fn a_repository_made_private_before_the_re_read_counts_as_private() {
    use github::Matcher;
    let mut files = base_files();
    files.insert(
        "patchula.pkl".into(),
        "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true; branch = \"custom/\" }\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"npm\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } } }\n".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let (engine, _cache) = raced_engine(&fake).await;
    fake.github
        .on(Matcher::Graphql("associatedPullRequests"))
        .after(1)
        .times(1)
        .mutate(|state, _| state.repo_mut().private = true);
    let ran = engine
        .run_settled_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                ..Default::default()
            },
            false,
            false,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    assert_eq!(ran.report.repositories[0].status, Status::Complete);
    assert_eq!(ran.visibility.get("demo/sandbox"), Some(&true));
    check_transcript();
}

/// A run's scan takes the default branch's head from the inventory: after
/// a push it extracts at the inventory's commit and reads that commit's
/// tree, with no head request of its own.
#[tokio::test(start_paused = true)]
async fn a_push_is_scanned_at_the_inventorys_commit_and_tree() {
    let fake = sandbox(base_files(), None, vec![]);
    let (engine, _cache) = raced_engine(&fake).await;
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let report = engine.run(options(), false, false).await.unwrap();
    assert_eq!(report.repositories[0].status, Status::Complete);
    let mut files = base_files();
    files.insert("README.md".into(), "pushed\n".into());
    fake.github.seed_files("main", "pushed", &files, vec![]);
    fake.clear_log();
    let report = engine.run(options(), false, false).await.unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Complete, "{repo:?}");
    assert_eq!(repo.commit.as_deref(), Some("pushed"));
    let requests = fake.log();
    assert!(
        requests.iter().any(|(method, path, _)| method == "GET"
            && path == "/repos/demo/sandbox/git/trees/pushed-tree"),
        "the pushed commit's tree: {requests:?}"
    );
    assert!(
        !requests.iter().any(|(method, path, _)| method == "GET"
            && path == "/repos/demo/sandbox/branches/main"),
        "no head read of the scan's own: {requests:?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|(_, path, body)| path == "/graphql"
                && body["query"] == patchula_update::INVENTORY_QUERY)
            .count(),
        1,
        "{requests:?}"
    );
    check_transcript();
}

/// A dashboard edit that lands between the inventory read and the
/// reconcile is never written over: the issue re-check before the PATCH
/// sees the moved body, the run goes stale for the rerun, and that run
/// honours the edit it kept.
#[tokio::test(start_paused = true)]
async fn a_dashboard_edit_mid_run_is_never_written_over_and_the_rerun_honours_it() {
    use github::Matcher;
    let fake = sandbox(base_files(), None, vec![]);
    let (engine, _cache) = raced_engine(&fake).await;
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let report = engine.run(options(), false, false).await.unwrap();
    assert_eq!(report.repositories[0].status, Status::Complete);
    // A new proposal re-renders the dashboard, so the reconcile wants to
    // write; the person's tick lands after the inventory's read, at the
    // issue re-check the PATCH makes first.
    *fake.catalog.lock().unwrap() =
        json!({"dist-tags":{"latest":"2.1.0"},"versions":{"1.0.0":{},"2.0.0":{},"2.1.0":{}}});
    fake.github
        .on(Matcher::Route {
            method: reqwest::Method::GET,
            path: "/repos/demo/sandbox/issues/100".into(),
        })
        .times(1)
        .mutate(|state, _| tick_issue(state, "recheck"));
    fake.clear_log();
    let report = engine.run(options(), false, false).await.unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Stale, "{repo:?}");
    assert!(
        repo.reason
            .as_deref()
            .unwrap_or_default()
            .contains("dashboard changed under the run"),
        "{repo:?}"
    );
    let log = fake.log();
    assert!(
        log.iter()
            .any(|(m, p, _)| m.as_str() == "GET" && p == "/repos/demo/sandbox/issues/100"),
        "the reconcile never re-read the issue: {log:?}"
    );
    assert!(
        !log.iter()
            .any(|(m, p, _)| m.as_str() == "PATCH" && p == "/repos/demo/sandbox/issues/100"),
        "the run patched over the person's edit: {log:?}"
    );
    let body = fake.state().repo().issues[&100]["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(body.contains("- [X]"), "the tick was lost: {body}");
    // The rerun reads the ticked body: the recheck refreshes catalogs,
    // and the dashboard's own write goes through with the box unticked.
    fake.clear_log();
    let report = engine.run(options(), false, false).await.unwrap();
    assert_eq!(
        report.repositories[0].status,
        Status::Complete,
        "{report:?}"
    );
    assert!(
        fake.log().iter().any(|(_, path, _)| path == "/fixture"),
        "the ticked recheck never happened: {:?}",
        fake.log()
    );
    assert_unticked(&fake);
    check_transcript();
}

/// A repository that raced keeps its schedule turn: the window `since`
/// stays empty, so the next run still sees the cron time the raced run
/// covered. With the turn recorded the second run's window — only the
/// cron time in its last minute counts — would hold the update a day.
#[tokio::test(start_paused = true)]
async fn a_stale_run_keeps_the_schedule_window_for_its_rerun() {
    use github::Matcher;
    let mut files = base_files();
    files.insert(
        "patchula.pkl".into(),
        "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\ndefaults { waitHours = 0; windows = new Listing { new Window { cron = new Listing { \"0 12 * * *\" }; zone = \"UTC\" } } }\nmanagers = new Listing { \"npm\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } } }\n".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let (engine, _cache) = raced_engine(&fake).await;
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let at = |text: &str| chrono::DateTime::parse_from_rfc3339(text).unwrap().to_utc();
    // The lifecycle's closed-PR read (`ClosedPulls`).
    fake.github
        .on(Matcher::GraphqlOperation("ClosedPulls"))
        .times(1)
        .mutate(|state, _| state.repo_mut().move_base("moved"));
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T12:00:30Z"))
        .await
        .unwrap();
    assert_eq!(report.repositories[0].status, Status::Stale);
    // Seconds later the noon window is still inside the previous-minute
    // look-back only because the raced run recorded no turn; with the turn
    // recorded its `since` would sit after the cron time and the update
    // would wait a day.
    let report = engine
        .run_at(options(), false, false, at("2026-10-15T12:00:45Z"))
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Complete, "{repo:?}");
    let actions = report.actions.as_ref().unwrap();
    assert_eq!(actions.branches.len(), 1, "{actions:?}");
    assert_eq!(actions.branches[0].status, BranchStatus::Created);
    check_transcript();
}

/// A repository holding both a raced action and a failed action reports
/// `error`: failures outrank the stale the race would otherwise leave.
#[tokio::test(start_paused = true)]
async fn an_error_outranks_a_raced_pull_request() {
    use github::Matcher;
    let mut files = base_files();
    files.insert(
        "package.json".into(),
        "{\n  \"dependencies\": {\"fixture\": \"1.0.0\", \"other\": \"1.0.0\"}\n}\n".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let (engine, _cache) = raced_engine(&fake).await;
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    // Both updates publish, one PR each: `patchula/fixture-2.x` is #1 and
    // `patchula/other-2.x` is #2.
    let report = engine.run(options(), false, false).await.unwrap();
    assert_eq!(report.repositories[0].status, Status::Complete);
    *fake.catalog.lock().unwrap() =
        json!({"dist-tags":{"latest":"2.1.0"},"versions":{"1.0.0":{},"2.0.0":{},"2.1.0":{}}});
    // The first pull read races; the second PR's update write fails.
    fake.github
        .on(Matcher::PullRead {
            repo: "demo/sandbox".into(),
            number: Some(1),
        })
        .times(1)
        .mutate(|state, hit| {
            state
                .repositories
                .get_mut(hit.repo.as_deref().unwrap())
                .unwrap()
                .prs
                .get_mut(&hit.pull.unwrap())
                .unwrap()["head"]["sha"] = json!("human-commit");
        });
    fake.github
        .on(Matcher::Route {
            method: reqwest::Method::PATCH,
            path: "/repos/demo/sandbox/pulls/2".into(),
        })
        .times(1)
        .then_fail(500);
    let report = engine.run(options(), false, false).await.unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, Status::Error, "{repo:?}");
    assert!(
        repo.reason
            .as_deref()
            .unwrap_or_default()
            .contains("pull request actions failed"),
        "{:?}",
        repo.reason
    );
    let actions = report.actions.as_ref().unwrap();
    let statuses: Vec<_> = actions
        .pull_requests
        .iter()
        .map(|a| (a.branch.as_str(), a.status))
        .collect();
    assert!(
        statuses
            .iter()
            .any(|(_, s)| *s == patchula_report::PullRequestStatus::Stale)
            && statuses
                .iter()
                .any(|(_, s)| *s == patchula_report::PullRequestStatus::Error),
        "{statuses:?}"
    );
    check_transcript();
}

/// The latency every depth pin charges: 100 ms a request, a divisor of
/// the governor's one-second write pacing, so virtual elapsed divides
/// into whole depths.
const DEPTH_LATENCY: std::time::Duration = std::time::Duration::from_millis(100);

/// How many times a depth pin repeats its scenario: exactness makes one
/// measurement the run's depth, but a once-in-a-while slip still shows
/// in eleven.
const DEPTH_SAMPLES: usize = 11;

async fn depth_engine(fake: &Arc<Sandbox>) -> Engine {
    fake.hosts.set_latency(DEPTH_LATENCY);
    Engine::with_transport(
        "offline-installation",
        Cache::open(":memory:", Default::default()).await.unwrap(),
        4,
        fake.clone(),
    )
    .unwrap()
    .with_versions_host(false)
    .with_advisories()
}

/// The depth pins' files: `base_files` with the github-actions manager on
/// and a CI workflow pinning `actions/checkout` to a tag's commit, so a
/// run holds a GitHub-tags dependency the way a pinned repository does.
/// The rule's nonzero wait lets the tag catalog be reused on warm runs,
/// which is what makes the tag mutable and sends its ref to
/// `fresh_tag_digests` again instead of trusting the catalog.
fn depth_files() -> BTreeMap<String, String> {
    let mut files = base_files();
    files.insert(
        "patchula.pkl".into(),
        "amends \"PatchulaConfig.pkl\"\nprs { dashboard = true }\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"npm\"; \"github-actions\" }\nrules { new Rule { select { updates { \"lockfile\" } } apply { active = false } }; new Rule { select = new Selector { packages = new Listing { \"actions/checkout\" } }; apply = new Overrides { waitHours = 2 } } }\n".into(),
    );
    files.insert(
        ".github/workflows/ci.yml".into(),
        format!(
            "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@{} # v4.3.0\n",
            "e".repeat(40)
        ),
    );
    files
}

/// `sandbox(depth_files())` with `actions/checkout`'s tags, commits and
/// releases seeded in the upstream repository every fake carries. The pin
/// already matches the tag's target, so the action proposes nothing and a
/// write's plan count stays the fixture's npm updates alone.
fn depth_sandbox(files: BTreeMap<String, String>) -> Arc<Sandbox> {
    let fake = sandbox(files, None, vec![]);
    let mut state = fake.state();
    let repo = state.repositories.get_mut("actions/checkout").unwrap();
    for (tag, sha) in [("v4.3.0", 'e'), ("v4.2.1", 'd')] {
        let sha = sha.to_string().repeat(40);
        repo.refs.insert(format!("refs/tags/{tag}"), sha.clone());
        repo.commits.insert(sha.clone(), json!({"sha":sha}));
        repo.releases.push(json!({
            "tagName":tag,"publishedAt":"2026-10-01T00:00:00Z",
            "isDraft":false,"isPrerelease":false}));
    }
    drop(state);
    fake
}

/// A warm lookup's depth pin: the second and later runs' head check, OSV
/// batch and mutable-tag read are the waves the latency counts.
#[tokio::test(start_paused = true)]
async fn depth_pin_warm_lookup() {
    let fake = depth_sandbox(depth_files());
    let engine = depth_engine(&fake).await;
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    // The first lookup's catalog is too fresh to leave the mutable-tag
    // prefetch hint; the second is the first rep the tag read co-fires
    // with the lookup wave — the steady state the pin measures.
    engine.lookup(options()).await.unwrap();
    engine.lookup(options()).await.unwrap();
    let mut samples = Vec::new();
    for _ in 0..DEPTH_SAMPLES {
        fake.clear_log();
        let started = tokio::time::Instant::now();
        let warm = engine.lookup(options()).await.unwrap();
        samples.push(started.elapsed());
        assert_eq!(warm.repositories[0].status, Status::Complete);
    }
    check_depth(DEPTH_LATENCY, samples);
    check_transcript();
}

/// The sandbox with the mutable-tag prefetch (`FreshTagDigests`) charged
/// one more round trip than every other request, so it outlasts the warm
/// extraction as the real query does on a large batch.
struct SlowPrefetch(Arc<Sandbox>);
impl Transport for SlowPrefetch {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        let slow = request
            .body()
            .and_then(|body| body.as_bytes())
            .is_some_and(|body| String::from_utf8_lossy(body).contains("FreshTagDigests"));
        Box::pin(async move {
            if slow {
                tokio::time::sleep(DEPTH_LATENCY).await;
            }
            self.0.send(request).await
        })
    }
}

/// A warm lookup whose OSV listings have expired, as on an hourly run, with
/// a prefetch that outlasts extraction: the OSV batch goes out when
/// extraction ends, beside the prefetch, instead of after it.
#[tokio::test(start_paused = true)]
async fn depth_pin_warm_lookup_with_expired_advisories() {
    // Every catalog is reused under a wait, as an hourly run reuses them
    // under the default one, so no catalog read follows the prefetch.
    let mut files = depth_files();
    let config = files["patchula.pkl"].replace("waitHours = 0", "waitHours = 2");
    files.insert("patchula.pkl".into(), config);
    let fake = depth_sandbox(files);
    fake.hosts.set_latency(DEPTH_LATENCY);
    let engine = Engine::with_http_options(
        "offline-installation",
        Cache::open(":memory:", Default::default()).await.unwrap(),
        4,
        Arc::new(SlowPrefetch(fake.clone())),
        patchula_http::Options {
            advisory_freshness_secs: 0,
            ..Default::default()
        },
    )
    .unwrap()
    .with_versions_host(false)
    .with_advisories();
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    // As in `depth_pin_warm_lookup`, the second run leaves the mutable-tag
    // prefetch hint the steady state needs.
    engine.lookup(options()).await.unwrap();
    engine.lookup(options()).await.unwrap();
    let mut samples = Vec::new();
    for _ in 0..DEPTH_SAMPLES {
        fake.clear_log();
        let started = tokio::time::Instant::now();
        let warm = engine.lookup(options()).await.unwrap();
        samples.push(started.elapsed());
        assert_eq!(warm.repositories[0].status, Status::Complete);
        let log = fake.log();
        let count = |needle: &str| {
            log.iter()
                .filter(|(_, path, body)| {
                    path.contains(needle) || body.to_string().contains(needle)
                })
                .count()
        };
        assert_eq!(count("querybatch"), 1, "an expired listing is asked again");
        assert_eq!(count("FreshTagDigests"), 1, "the mutable tag is prefetched");
    }
    check_depth(DEPTH_LATENCY, samples);
    check_transcript();
}

/// A no-op real run's depth pin: the run after a write must only read.
#[tokio::test(start_paused = true)]
async fn depth_pin_noop_run() {
    let fake = depth_sandbox(depth_files());
    let engine = depth_engine(&fake).await;
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let first = engine.run(options(), false, false).await.unwrap();
    assert_eq!(
        first.actions.as_ref().unwrap().branches[0].status,
        BranchStatus::Created
    );
    fake.state().log.clear();
    // The write's catalog was too fresh to leave the mutable-tag prefetch
    // hint: one more run reaches the steady state the pin measures.
    engine.run(options(), false, false).await.unwrap();
    let mut samples = Vec::new();
    for _ in 0..DEPTH_SAMPLES {
        fake.clear_log();
        let started = tokio::time::Instant::now();
        let report = engine.run(options(), false, false).await.unwrap();
        samples.push(started.elapsed());
        assert_eq!(report.repositories[0].status, Status::Complete);
        assert!(
            fake.state().writes().is_empty(),
            "the no-op run wrote: {:?}",
            fake.state().writes()
        );
    }
    check_depth(DEPTH_LATENCY, samples);
    check_transcript();
}

/// A one-plan repository's full write: the run's latency counts its
/// publish reads, its writes and the write pacing between them.
#[tokio::test(start_paused = true)]
async fn depth_pin_full_write_of_one_plan() {
    // Every repetition's fake stays alive until the transcript check
    // marks it: a FakeGitHub dropped unchecked panics.
    let mut fakes = Vec::new();
    let mut samples = Vec::new();
    for _ in 0..DEPTH_SAMPLES {
        let fake = depth_sandbox(depth_files());
        fakes.push(fake.clone());
        let engine = depth_engine(&fake).await;
        let started = tokio::time::Instant::now();
        let report = engine
            .run(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    ..Default::default()
                },
                false,
                false,
            )
            .await
            .unwrap();
        samples.push(started.elapsed());
        let actions = report.actions.as_ref().unwrap();
        assert_eq!(actions.branches.len(), 1, "{actions:?}");
        assert_eq!(actions.branches[0].status, BranchStatus::Created);
    }
    check_depth(DEPTH_LATENCY, samples);
    check_transcript();
}

/// The same pin for three plans in one repository.
#[tokio::test(start_paused = true)]
async fn depth_pin_full_write_of_three_plans() {
    let mut fakes = Vec::new();
    let mut samples = Vec::new();
    for _ in 0..DEPTH_SAMPLES {
        let mut files = depth_files();
        let deps: BTreeMap<_, _> = (0..3).map(|i| (format!("fixture{i}"), "1.0.0")).collect();
        files.insert(
            "package.json".into(),
            json!({"dependencies":deps}).to_string(),
        );
        let fake = depth_sandbox(files);
        fakes.push(fake.clone());
        let engine = depth_engine(&fake).await;
        let started = tokio::time::Instant::now();
        let report = engine
            .run(
                Options {
                    repositories: vec!["demo/sandbox".into()],
                    ..Default::default()
                },
                false,
                false,
            )
            .await
            .unwrap();
        samples.push(started.elapsed());
        let actions = report.actions.as_ref().unwrap();
        assert_eq!(actions.branches.len(), 3, "{actions:?}");
        assert!(
            actions
                .branches
                .iter()
                .all(|b| b.status == BranchStatus::Created),
            "{actions:?}"
        );
    }
    check_depth(DEPTH_LATENCY, samples);
    check_transcript();
}

/// What `seed_files` does for the primary repository, for a repository
/// `add_repository` made: `files` become blobs and tree entries behind
/// `main` at `base`.
fn seed_repository(github: &FakeGitHub, name: &str, files: &BTreeMap<String, String>) {
    let entries: Vec<Value> = files
        .iter()
        .map(|(path, content)| {
            json!({"path":path,"sha":patchula_github::blob_sha(content.as_bytes()),"mode":"100644","type":"blob"})
        })
        .collect();
    let base = "a".repeat(40);
    let mut state = github.state();
    let repo = state.repositories.get_mut(name).unwrap();
    repo.default_branch = "main".into();
    repo.base = base.clone();
    repo.refs.insert("refs/heads/main".into(), base.clone());
    repo.trees.insert("base-tree".into(), json!(entries));
    repo.commits.insert(
        base,
        json!({"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","tree":{"sha":"base-tree"}}),
    );
    for content in files.values() {
        repo.blobs.insert(
            patchula_github::blob_sha(content.as_bytes()),
            content.clone(),
        );
    }
    repo.checks =
        vec![json!({"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"})];
}

/// The version `defaults.toml` pins for `tool`, read straight from it so a
/// pin bump does not stale the seeded usage records.
fn pinned(tool: &str) -> String {
    let defaults = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../tools/src/lockfiles/defaults.toml"
    ))
    .unwrap();
    defaults
        .lines()
        .find_map(|line| {
            line.strip_prefix(&format!("{tool} = "))
                .map(|version| version.trim().trim_matches('"').to_owned())
        })
        .unwrap_or_else(|| panic!("defaults.toml pins no {tool}"))
}

/// A scripted lockfile-tool executor covering every repository in the run.
/// `git` calls address each repository's clone by its `clones/<sha-256>`
/// path, so `ls-tree` and `checkout` materialize that repository's `files`.
/// The tool call sleeps `tool_time` before writing the lockfile its working
/// directory names; `(repository, start, end)` goes into `windows` so the
/// test can see two repositories' tool runs overlap.
struct Tools {
    /// Each repository's checkout file set, keyed by the clone directory
    /// name `checkout()` derives: `patchula_manager::hash(repository)`.
    files: BTreeMap<String, BTreeMap<String, String>>,
    /// The lockfile directory name to its repository: `pkg-a` is alpha's.
    dirs: BTreeMap<String, String>,
    /// The lockfile leaf each directory's tool writes.
    locks: BTreeMap<String, String>,
    tool_time: std::time::Duration,
    windows: Mutex<Vec<(String, tokio::time::Instant, tokio::time::Instant)>>,
}
impl Tools {
    /// The file set of the clone `--git-dir` addresses.
    fn clone_files(&self, spec: &patchula_process::CommandSpec) -> &BTreeMap<String, String> {
        let dir = spec
            .args
            .iter()
            .find_map(|arg| arg.strip_prefix("--git-dir="))
            .expect("a repository's git call");
        let name = std::path::Path::new(dir)
            .file_name()
            .and_then(|name| name.to_str())
            .expect("a named clone");
        &self.files[name]
    }
}
impl patchula_process::Executor for Tools {
    fn run(
        &self,
        spec: patchula_process::CommandSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<u8>, patchula_process::Failure>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            if spec.args.iter().any(|s| s == "uninstall") {
                return Ok(Vec::new());
            }
            if spec.program == std::path::Path::new("git") {
                if let Some(i) = spec.args.iter().position(|s| s == "init") {
                    let path = std::path::Path::new(&spec.args[i + 2]);
                    std::fs::create_dir_all(path).unwrap();
                    std::fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
                }
                if spec.args.iter().any(|s| s == "ls-tree") {
                    return Ok(self
                        .clone_files(&spec)
                        .iter()
                        .map(|(path, content)| {
                            format!(
                                "100644 blob {}\t{path}\0",
                                patchula_github::blob_sha(content.as_bytes())
                            )
                        })
                        .collect::<String>()
                        .into_bytes());
                }
                if spec.args.iter().any(|s| s == "checkout") {
                    let root = std::path::Path::new(
                        spec.args
                            .iter()
                            .find_map(|s| s.strip_prefix("--work-tree="))
                            .unwrap(),
                    );
                    for path in &pathspecs(&spec.args) {
                        let target = root.join(path);
                        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                        std::fs::write(target, &self.clone_files(&spec)[path]).unwrap();
                    }
                }
                return Ok(Vec::new());
            }
            // A lockfile tool run: take its window, then write the lockfile
            // the run would produce inside its working directory.
            let directory = spec
                .args
                .iter()
                .zip(spec.args.iter().skip(1))
                .find_map(|(flag, value)| {
                    matches!(flag.as_str(), "--cwd" | "--prefix" | "-C")
                        .then(|| std::path::PathBuf::from(value))
                })
                .expect("a lockfile tool names its working directory");
            let leaf = directory
                .file_name()
                .and_then(|name| name.to_str())
                .expect("a named tool directory");
            let repo = self.dirs[leaf].clone();
            let start = tokio::time::Instant::now();
            tokio::time::sleep(self.tool_time).await;
            let content = match self.locks[leaf].as_str() {
                "bun.lock" => {
                    "{\"lockfileVersion\":3,\"packages\":{\"fixture\":[\"fixture@2.0.0\"]}}\n"
                }
                "package-lock.json" => {
                    "{\"lockfileVersion\":3,\"packages\":{\"node_modules/fixture\":{\"version\":\"2.0.0\"}}}\n"
                }
                leaf => panic!("unexpected lockfile {leaf}"),
            };
            std::fs::write(directory.join(&self.locks[leaf]), content).unwrap();
            self.windows
                .lock()
                .unwrap()
                .push((repo, start, tokio::time::Instant::now()));
            Ok(Vec::new())
        })
    }
}

/// The three-repository sandbox plus everything a run needs to reach: the
/// scripted tools and the runner's worktree root (which must outlive the run).
struct ThreeRepos {
    engine: Engine,
    sandbox: Arc<Sandbox>,
    tools: Arc<Tools>,
    runner: patchula_tools::Runner,
    temp: tempfile::TempDir,
}
impl ThreeRepos {
    /// `demo/alpha` regenerates `pkg-a/bun.lock` and `demo/bravo`
    /// `pkg-b/package-lock.json` alongside the same dependency update
    /// `demo/charlie` publishes without lockfile work. bun's serial cache
    /// lock and npm's shared one let the two runs really overlap.
    async fn build(concurrency: usize) -> Self {
        let github = Arc::new(FakeGitHub::new("demo/alpha"));
        github.add_repository("demo/bravo", true);
        github.add_repository("demo/charlie", true);
        let hosts = Arc::new(Hosts::new(github.clone()));
        let catalog = Arc::new(Mutex::new(
            json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}}}),
        ));
        let osv = Arc::new(Mutex::new(json!({"results":[{}]})));
        {
            let catalog = catalog.clone();
            hosts.script("registry.npmjs.org", move |_, _| {
                github::json(200, catalog.lock().unwrap().clone())
            });
        }
        hosts.script("api.osv.dev", move |_, _| {
            github::json(200, osv.lock().unwrap().clone())
        });
        let files = |lock: Option<(&str, &str)>| {
            let mut files = base_files();
            if let Some((directory, leaf)) = lock {
                let manifest = files.remove("package.json").unwrap();
                files.insert(format!("{directory}/package.json"), manifest);
                files.insert(format!("{directory}/{leaf}"), "{}\n".into());
            }
            files
        };
        // npm's cache is documented concurrent-safe, so a native npm run
        // overlaps bun's serial one in the same partition; aube's is not.
        let native_npm = |files: &mut BTreeMap<String, String>| {
            files
                .get_mut("patchula.pkl")
                .unwrap()
                .push_str("lockfiles { npmEngine = \"npm\" }\n");
        };
        let mut bravo_files = files(Some(("pkg-b", "package-lock.json")));
        native_npm(&mut bravo_files);
        let manifests = [
            ("demo/alpha", Some(("pkg-a", "bun.lock"))),
            ("demo/bravo", Some(("pkg-b", "package-lock.json"))),
            ("demo/charlie", None),
        ];
        for (name, lock) in manifests {
            let seeded = if name == "demo/bravo" {
                bravo_files.clone()
            } else {
                files(lock)
            };
            seed_repository(github.as_ref(), name, &seeded);
        }
        github.state().settings.latency = std::time::Duration::from_millis(100);
        let sandbox = Arc::new(Sandbox {
            github,
            hosts,
            catalog,
            fail_lookup: Default::default(),
        });
        let tools = Arc::new(Tools {
            files: manifests
                .iter()
                .filter(|(_, lock)| lock.is_some())
                .map(|(name, lock)| {
                    let seeded = if *name == "demo/bravo" {
                        bravo_files.clone()
                    } else {
                        files(*lock)
                    };
                    (patchula_manager::hash(name.as_bytes()), seeded)
                })
                .collect(),
            dirs: manifests
                .iter()
                .filter_map(|(name, lock)| {
                    lock.map(|(directory, _)| (directory.to_owned(), name.to_string()))
                })
                .collect(),
            locks: manifests
                .iter()
                .filter_map(|(_, lock)| {
                    lock.map(|(directory, leaf)| (directory.to_owned(), leaf.to_owned()))
                })
                .collect(),
            tool_time: std::time::Duration::from_millis(800),
            windows: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let runner =
            patchula_tools::Runner::new(temp.path().join("worktrees"), "offline-installation")
                .with_executor(tools.clone());
        // A proven install takes the store's shared lock only: record both
        // tools as used so neither run's first use waits for the other.
        let usage: BTreeMap<String, i64> = [
            (format!("bun@{}", pinned("bun")), 1),
            (format!("node@{}", pinned("node")), 1),
        ]
        .into_iter()
        .collect();
        let store = temp.path().join("tools");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(
            store.join("patchula-usage.json"),
            serde_json::to_vec(&usage).unwrap(),
        )
        .unwrap();
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine =
            Engine::with_transport("offline-installation", cache, concurrency, sandbox.clone())
                .unwrap();
        Self {
            engine,
            sandbox,
            tools,
            runner,
            temp,
        }
    }
}

/// Three repositories write side by side: two regenerate lockfiles while
/// every repository's writes flow. The side-by-side run must produce the
/// report the sequential one does, byte for byte.
#[tokio::test(start_paused = true)]
async fn repositories_write_side_by_side_with_an_identical_report() {
    let names = || Options {
        repositories: vec![
            "demo/alpha".into(),
            "demo/bravo".into(),
            "demo/charlie".into(),
        ],
        ..Default::default()
    };
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-15T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let sequential = ThreeRepos::build(1).await;
    let sequential_engine = sequential
        .engine
        .with_versions_host(false)
        .with_lockfile_runner(sequential.runner.clone());
    let mut sequential_report = sequential_engine
        .run_at(names(), false, false, now)
        .await
        .unwrap();

    let parallel = ThreeRepos::build(4).await;
    assert!(parallel.temp.path().is_dir());
    let parallel_engine = parallel
        .engine
        .with_versions_host(false)
        .with_lockfile_runner(parallel.runner.clone());
    let mut parallel_report = parallel_engine
        .run_at(names(), false, false, now)
        .await
        .unwrap();

    // Both repositories' tool runs overlapped under the runner's shared
    // semaphore; the sequential run's cannot.
    let overlaps =
        |a: &(String, tokio::time::Instant, tokio::time::Instant),
         b: &(String, tokio::time::Instant, tokio::time::Instant)| a.1 < b.2 && b.1 < a.2;
    let sequential_windows = sequential.tools.windows.lock().unwrap().clone();
    assert_eq!(sequential_windows.len(), 2, "{sequential_windows:?}");
    assert!(
        !overlaps(&sequential_windows[0], &sequential_windows[1]),
        "sequential tool runs overlapped: {sequential_windows:?}"
    );
    let windows = parallel.tools.windows.lock().unwrap().clone();
    assert_eq!(windows.len(), 2, "{windows:?}");
    assert!(
        overlaps(&windows[0], &windows[1]),
        "lockfile tool runs did not overlap: {windows:?}"
    );

    // Writes interleave across repositories behind the shared governor: some
    // repository's first mutation lands before another's last.
    let mutation = |method: &str, body: &Value| {
        method != "GET"
            || body["query"]
                .as_str()
                .is_some_and(|query| query.starts_with("mutation"))
    };
    let repository = |path: &str, body: &Value| {
        ["alpha", "bravo", "charlie"].into_iter().find(|name| {
            path.contains(&format!("demo/{name}"))
                || body["variables"]["name"].as_str() == Some(*name)
        })
    };
    let mut spans: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (index, (method, path, body)) in parallel.sandbox.log().iter().enumerate() {
        if !mutation(method, body) {
            continue;
        }
        if let Some(name) = repository(path, body) {
            spans
                .entry(name)
                .and_modify(|span| span.1 = index)
                .or_insert((index, index));
        }
    }
    assert!(
        ["alpha", "bravo", "charlie"]
            .iter()
            .all(|name| spans.contains_key(name)),
        "a repository wrote nothing: {spans:?}"
    );
    let overlapped = ["alpha", "bravo", "charlie"]
        .iter()
        .enumerate()
        .any(|(i, a)| {
            ["alpha", "bravo", "charlie"]
                .iter()
                .skip(i + 1)
                .any(|b| spans[a].0 < spans[b].1 && spans[b].0 < spans[a].1)
        });
    assert!(overlapped, "writes did not interleave: {spans:?}");

    sequential_report.stats = None;
    parallel_report.stats = None;
    assert_eq!(
        serde_json::to_string(&sequential_report).unwrap(),
        serde_json::to_string(&parallel_report).unwrap(),
        "the side-by-side write's report differs from the sequential one"
    );
    check_transcript();
}

/// The requests of a run that read the REST listings the inventory can
/// stand in for: the open pulls and the branches.
fn listings(fake: &Sandbox) -> (usize, usize) {
    let log = fake.log();
    let count = |path: &str| {
        log.iter()
            .filter(|(method, p, _)| method == "GET" && p == path)
            .count()
    };
    (
        count("/repos/demo/sandbox/pulls"),
        count("/repos/demo/sandbox/branches"),
    )
}

/// A run that must rewrite a PR and delete an obsolete branch of his takes
/// the full write path; with a complete inventory it lists neither the
/// open pulls nor the branches, and still rewrites the PR and deletes the
/// branch. An inventory that cannot stand in — a ref whose open PRs or a
/// PR's labels fill more than their page — lists both.
#[tokio::test(start_paused = true)]
async fn a_full_write_lists_pulls_and_branches_only_when_the_inventory_cannot_stand_in() {
    let mut keep = Vec::new();
    for unsettled in [None, Some("refs"), Some("labels")] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let config = checkbox_config();
        let now = "2026-10-15T12:00:00Z".parse().unwrap();
        checkbox_run(&engine, &config, now).await;
        // Invalidate the write receipt without changing the ownership
        // marker: the run must rewrite the PR's title.
        fake.state().repo_mut().prs.get_mut(&1).unwrap()["title"] = json!("operator title");
        branch(&fake.github, "patchula/old", "old-sha");
        match unsettled {
            Some("refs") => {
                let head = fake.state().repo().prs[&1]["head"]["ref"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                fake.github.state().settings.pr_next_page = Some(head);
            }
            Some(_) => fake.github.state().settings.label_next_page = Some(1),
            None => {}
        }
        fake.clear_log();
        let report = checkbox_run(&engine, &config, now).await;
        let pr = &report.actions.as_ref().unwrap().pull_requests[0];
        assert_eq!(
            pr.status,
            patchula_report::PullRequestStatus::Updated,
            "{unsettled:?}: {report:?}"
        );
        assert_ne!(
            fake.state().repo().prs[&1]["title"],
            "operator title",
            "{unsettled:?}"
        );
        let expected = if unsettled.is_some() { 1 } else { 0 };
        let (pulls, branches) = listings(&fake);
        assert_eq!(pulls, expected, "{unsettled:?}: {:?}", fake.log());
        assert_eq!(branches, expected, "{unsettled:?}: {:?}", fake.log());
        assert!(
            !fake
                .state()
                .repo()
                .refs
                .contains_key("refs/heads/patchula/old"),
            "{unsettled:?}"
        );
    }
    check_transcript();
}

/// A person's edit to the PR between the run's inventory and its PATCH is
/// read by the fresh read before the PATCH: the edit outside the Count's
/// section survives, however old the inventory's copy of the body is.
#[tokio::test(start_paused = true)]
async fn an_edit_after_the_inventory_survives_the_rewrite() {
    use github::Matcher;
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = "2026-10-15T12:00:00Z".parse().unwrap();
    checkbox_run(&engine, &config, now).await;
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["title"] = json!("operator title");
    fake.github
        .on(Matcher::PullRead {
            repo: "demo/sandbox".into(),
            number: Some(1),
        })
        .times(1)
        .mutate(|state, _| {
            let pr = state.repo_mut().prs.get_mut(&1).unwrap();
            let body = format!("{}\n\nA note from a person.", pr["body"].as_str().unwrap());
            pr["body"] = json!(body);
        });
    fake.clear_log();
    let report = checkbox_run(&engine, &config, now).await;
    assert_eq!(listings(&fake).0, 0, "{:?}", fake.log());
    let pr = &report.actions.as_ref().unwrap().pull_requests[0];
    assert_eq!(pr.status, patchula_report::PullRequestStatus::Updated);
    let state = fake.state();
    let pr = &state.repo().prs[&1];
    assert_ne!(pr["title"], "operator title");
    assert!(
        pr["body"]
            .as_str()
            .unwrap()
            .ends_with("A note from a person."),
        "{pr}"
    );
    drop(state);
    check_transcript();
}

/// A plan held for `prs.concurrent` was never written, so no write
/// receipt records it. Its held receipt does: while nothing else changed,
/// the next run settles from receipts with no listing, no closed-PR read
/// and no write, and still reports the plan held. Once a slot frees, the
/// held plan opens its PR.
#[tokio::test(start_paused = true)]
async fn a_plan_held_for_the_concurrent_limit_settles_from_receipts() {
    let mut files = base_files();
    files.insert(
        "package.json".into(),
        "{\"dependencies\":{\"fixture\":\"1.0.0\",\"other\":\"1.0.0\"}}".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    config.prs.concurrent = Some(1);
    let now = "2026-10-15T12:00:00Z".parse().unwrap();
    let held = |report: &Report| {
        report
            .actions
            .as_ref()
            .unwrap()
            .branches
            .iter()
            .filter(|b| {
                b.status == BranchStatus::Skipped
                    && b.reason.as_deref() == Some("prs.concurrent limit reached")
            })
            .count()
    };
    let first = checkbox_run(&engine, &config, now).await;
    assert_eq!(held(&first), 1, "{first:?}");
    assert_eq!(open_prs(&fake).len(), 1);
    fake.clear_log();
    fake.state().log.clear();
    let next = checkbox_run(&engine, &config, now).await;
    assert_eq!(held(&next), 1, "{next:?}");
    let log = fake.log();
    assert_eq!(listings(&fake), (0, 0), "{log:?}");
    assert!(
        !log.iter().any(|(_, path, body)| path == "/graphql"
            && body["query"]
                .as_str()
                .is_some_and(|q| q.contains("ClosedPulls"))),
        "{log:?}"
    );
    assert!(fake.state().writes().is_empty(), "{log:?}");
    // Another run as the same identity wrote the held plan's branch (and
    // could have opened and closed a PR on it): its tip moved, so the plan
    // goes back to admission, which reads its closed PRs again.
    let held_branch = next
        .actions
        .as_ref()
        .unwrap()
        .branches
        .iter()
        .find(|b| b.reason.as_deref() == Some("prs.concurrent limit reached"))
        .unwrap()
        .branch
        .clone();
    branch(&fake.github, &held_branch, "elsewhere");
    fake.clear_log();
    let again = checkbox_run(&engine, &config, now).await;
    assert_eq!(held(&again), 1, "{again:?}");
    assert!(
        fake.log().iter().any(|(_, path, body)| path == "/graphql"
            && body["query"]
                .as_str()
                .is_some_and(|q| q.contains("ClosedPulls"))),
        "{:?}",
        fake.log()
    );
    fake.state()
        .repo_mut()
        .refs
        .remove(&format!("refs/heads/{held_branch}"));
    // A person closes the open PR: its plan is held for its owner's
    // closure, the slot frees, and the held plan opens its own PR.
    let first_branch = open_prs(&fake)[0]["head"]["ref"].clone();
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["state"] = json!("closed");
    let freed = checkbox_run(&engine, &config, now).await;
    assert_eq!(held(&freed), 0, "{freed:?}");
    let open = open_prs(&fake);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_ne!(open[0]["head"]["ref"], first_branch);
    check_transcript();
}

/// Whether this run's inventory walk was narrowed to `prefix`.
fn narrowed(fake: &Sandbox, prefix: &str) -> bool {
    fake.log().iter().any(|(_, path, body)| {
        path == "/graphql"
            && body["query"] == patchula_update::INVENTORY_QUERY
            && body["variables"]["refQuery"] == prefix
    })
}

/// After `prs.branch` changes, the Count's PR on the old prefix is
/// obsolete. While closing it waits (here on a lookup that fails), every
/// later run walks every branch, so the next run that can close it sees it
/// and does; only then does the walk narrow to the new prefix.
#[tokio::test(start_paused = true)]
async fn an_obsolete_pr_left_outside_a_new_prefix_is_closed_by_a_later_run() {
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let mut config = checkbox_config();
    let now = "2026-10-15T12:00:00Z".parse().unwrap();
    checkbox_run(&engine, &config, now).await;
    let old = fake.state().repo().prs[&1]["head"]["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(old.starts_with("patchula/"), "{old}");
    config.prs.branch = "deps/".into();
    // The new prefix's first run: the lookup fails, so nothing is certain
    // and the old PR stays open.
    fake.fail_lookup
        .store(true, std::sync::atomic::Ordering::Relaxed);
    engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(config.clone()),
                ..Default::default()
            },
            false,
            false,
            now,
        )
        .await
        .unwrap();
    assert_eq!(fake.state().repo().prs[&1]["state"], "open");
    fake.fail_lookup
        .store(false, std::sync::atomic::Ordering::Relaxed);
    // The next run still walks every branch, sees the old PR, and closes it.
    fake.clear_log();
    checkbox_run(&engine, &config, now).await;
    assert!(!narrowed(&fake, "deps/"), "{:?}", fake.log());
    {
        let state = fake.state();
        assert_eq!(state.repo().prs[&1]["state"], "closed");
        assert!(!state.repo().refs.contains_key(&format!("refs/heads/{old}")));
    }
    // A walk of every branch now finds nothing of his outside `deps/`, and
    // the walk after narrows.
    checkbox_run(&engine, &config, now).await;
    fake.clear_log();
    checkbox_run(&engine, &config, now).await;
    assert!(narrowed(&fake, "deps/"), "{:?}", fake.log());
    check_transcript();
}

/// With the inventory standing in, cleanup takes its branch list from it
/// and still deletes an obsolete branch of his, with no REST branch
/// listing. A push to that branch after the inventory read makes the
/// deletion's lease refuse: the branch is then re-read, found no longer
/// his, and left alone, and the run completes.
#[tokio::test(start_paused = true)]
async fn cleanup_from_the_inventory_deletes_his_obsolete_branch_and_leaves_a_pushed_one() {
    use github::Matcher;
    let mut keep = Vec::new();
    for pushed in [false, true] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false);
        let config = checkbox_config();
        let now = "2026-10-15T12:00:00Z".parse().unwrap();
        checkbox_run(&engine, &config, now).await;
        branch(&fake.github, "patchula/old", "old-sha");
        if pushed {
            fake.github
                .on(Matcher::RefDelete)
                .times(1)
                .mutate(|state, _| {
                    let repo = state.repo_mut();
                    repo.commits.insert(
                        "human".into(),
                        json!({"sha":"human","tree":{"sha":"base-tree"},
                               "message":"a person's commit","actor":"human",
                               "author":{"login":"human"},"committer":{"login":"human"},
                               "verification":{"verified":false}}),
                    );
                    repo.refs
                        .insert("refs/heads/patchula/old".into(), "human".into());
                });
        }
        fake.clear_log();
        let report = checkbox_run(&engine, &config, now).await;
        assert_eq!(listings(&fake), (0, 0), "{pushed}: {:?}", fake.log());
        let deleted = report
            .actions
            .as_ref()
            .unwrap()
            .branches
            .iter()
            .any(|b| b.branch == "patchula/old" && b.status == BranchStatus::Deleted);
        assert_eq!(deleted, !pushed, "{pushed}: {report:?}");
        let refs = fake.state().repo().refs.clone();
        if pushed {
            assert_eq!(refs["refs/heads/patchula/old"], "human");
        } else {
            assert!(!refs.contains_key("refs/heads/patchula/old"));
        }
    }
    check_transcript();
}

/// A plan restored from its closed receipt keeps that receipt when another
/// plan sends the run down the full write path, so the run after settles
/// from receipts again instead of reading the closed PRs anew.
#[tokio::test(start_paused = true)]
async fn a_closed_receipt_restored_on_a_full_write_is_kept() {
    let mut files = base_files();
    files.insert(
        "package.json".into(),
        "{\"dependencies\":{\"fixture\":\"1.0.0\",\"other\":\"1.0.0\"}}".into(),
    );
    let fake = sandbox(files, None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = "2026-10-15T12:00:00Z".parse().unwrap();
    checkbox_run(&engine, &config, now).await;
    assert_eq!(open_prs(&fake).len(), 2);
    // The owner closes one PR; the next run holds its plan and receipts it.
    fake.state().repo_mut().prs.get_mut(&1).unwrap()["state"] = json!("closed");
    checkbox_run(&engine, &config, now).await;
    // The other PR's receipt no longer matches: a full write, on which the
    // closed plan restores from its receipt.
    fake.state().repo_mut().prs.get_mut(&2).unwrap()["title"] = json!("operator title");
    checkbox_run(&engine, &config, now).await;
    fake.clear_log();
    fake.state().log.clear();
    let report = checkbox_run(&engine, &config, now).await;
    let log = fake.log();
    assert_eq!(listings(&fake), (0, 0), "{log:?}");
    assert!(
        !log.iter().any(|(_, path, body)| path == "/graphql"
            && body["query"]
                .as_str()
                .is_some_and(|q| q.contains("ClosedPulls"))),
        "{log:?}"
    );
    assert!(fake.state().writes().is_empty(), "{log:?}");
    assert!(
        report
            .actions
            .as_ref()
            .unwrap()
            .branches
            .iter()
            .any(|b| b.status == BranchStatus::Skipped
                && b.reason
                    .as_deref()
                    .is_some_and(|r| r.contains("closed-by-owner"))),
        "{report:?}"
    );
    check_transcript();
}

/// Cleanup checks the default branch's head before each deletion: once the
/// base moves after one, the rest wait for the next run.
#[tokio::test(start_paused = true)]
async fn cleanup_stops_deleting_once_the_base_moves() {
    use github::Matcher;
    let fake = sandbox(base_files(), None, vec![]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let config = checkbox_config();
    let now = "2026-10-15T12:00:00Z".parse().unwrap();
    checkbox_run(&engine, &config, now).await;
    branch(&fake.github, "patchula/old-a", "old-a");
    branch(&fake.github, "patchula/old-b", "old-b");
    fake.github
        .on(Matcher::RefDelete)
        .times(1)
        .mutate(|state, _| state.repo_mut().move_base("moved"));
    engine
        .run_at(
            Options {
                repositories: vec!["demo/sandbox".into()],
                config: Some(config.clone()),
                ..Default::default()
            },
            false,
            false,
            now,
        )
        .await
        .unwrap();
    let refs = fake.state().repo().refs.clone();
    let left = ["patchula/old-a", "patchula/old-b"]
        .iter()
        .filter(|name| refs.contains_key(&format!("refs/heads/{name}")))
        .count();
    assert_eq!(left, 1, "{refs:?}");
    check_transcript();
}

/// The git reads the full check of an existing branch makes before a
/// rewrite — its ref, tip commit, compare against its recorded base and
/// tree — among `requests`.
fn history_reads<'a>(
    requests: &'a [(String, String, Value)],
    branch: &str,
    tip: &str,
    tree: &str,
) -> Vec<&'a str> {
    let ref_read = format!(
        "/repos/demo/sandbox/git/ref/heads/{}",
        branch.replace('/', "%2F")
    );
    let commit_read = format!("/repos/demo/sandbox/git/commits/{tip}");
    let tree_read = format!("/repos/demo/sandbox/git/trees/{tree}");
    requests
        .iter()
        .filter(|(method, _, _)| method == "GET")
        .map(|(_, path, _)| path.as_str())
        .filter(|path| {
            *path == ref_read
                || *path == commit_read
                || *path == tree_read
                || path.starts_with("/repos/demo/sandbox/compare/")
        })
        .collect()
}

/// The `refUpdates` every `updateRefs` mutation among `requests` sent.
/// Move the head of every open pull request on `branch` to `sha`, as
/// GitHub does when someone pushes to the branch outside `updateRefs`.
fn follow_head(repo: &mut github::Repository, branch: &str, sha: &str) {
    for pr in repo.prs.values_mut() {
        if pr["state"] == "open" && pr["head"]["ref"] == branch {
            pr["head"]["sha"] = json!(sha);
        }
    }
}

fn ref_updates(requests: &[(String, String, Value)]) -> Vec<Value> {
    requests
        .iter()
        .filter(|(_, path, body)| {
            path == "/graphql"
                && body["query"]
                    .as_str()
                    .is_some_and(|q| q.contains("updateRefs"))
        })
        .flat_map(|(_, _, body)| {
            body["variables"]["input"]["refUpdates"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

/// A first run opens the update's PR and stores its write receipt; with
/// `release`, a new release then changes the plan, so the second run
/// rewrites the branch.
/// `between` arranges what changed in between, given the fake, the branch
/// and its tip. Returns the second run's report, its requests, the branch,
/// and the tip and tree the first run wrote.
#[allow(clippy::type_complexity)]
async fn rewrite_after(
    fresh_cache: bool,
    release: bool,
    between: impl FnOnce(&Sandbox, &str, &str),
) -> (
    Arc<Sandbox>,
    Report,
    Vec<(String, String, Value)>,
    String,
    String,
    String,
) {
    let fake = sandbox(base_files(), None, vec![]);
    let engine = |cache| {
        Engine::with_transport("offline-installation", cache, 4, fake.clone())
            .unwrap()
            .with_versions_host(false)
    };
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let first_engine = engine(Cache::open(":memory:", Default::default()).await.unwrap());
    let first = first_engine.run(options(), false, false).await.unwrap();
    let action = &first.actions.as_ref().unwrap().branches[0];
    assert_eq!(action.status, BranchStatus::Created, "{action:?}");
    let branch = action.branch.clone();
    let tip = action.commit.clone().unwrap();
    let tree = fake.state().repo().commits[&tip]["tree"]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    // A minor release: the same branch, a new plan.
    if release {
        *fake.catalog.lock().unwrap() = json!({"dist-tags":{"latest":"2.1.0"},
        "versions":{"1.0.0":{},"2.0.0":{},"2.1.0":{}}});
    }
    between(&fake, &branch, &tip);
    fake.clear_log();
    let second_engine = if fresh_cache {
        engine(Cache::open(":memory:", Default::default()).await.unwrap())
    } else {
        first_engine
    };
    let report = second_engine.run(options(), false, false).await.unwrap();
    let requests = fake.log();
    (fake, report, requests, branch, tip, tree)
}

/// A branch someone took from the Count is tainted, which is no failure:
/// its PR gets the callout in one write, a repeat run writes nothing at
/// all, and once the branch is his again his next body write drops the
/// callout. A branch protected for another reason still fails the run.
#[tokio::test(start_paused = true)]
async fn a_tainted_branch_is_marked_once_and_unmarked_once_handed_back() {
    let fake = sandbox(base_files(), None, vec![]);
    let engine = Engine::with_transport(
        "offline-installation",
        Cache::open(":memory:", Default::default()).await.unwrap(),
        4,
        fake.clone(),
    )
    .unwrap()
    .with_versions_host(false);
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let run = || async { engine.run(options(), false, false).await.unwrap() };
    let first = run().await;
    let actions = first.actions.as_ref().unwrap();
    assert_eq!(actions.branches[0].status, BranchStatus::Created);
    let branch = actions.branches[0].branch.clone();
    let tip = actions.branches[0].commit.clone().unwrap();
    let number = actions
        .pull_requests
        .iter()
        .find(|pr| pr.branch == branch)
        .and_then(|pr| pr.number)
        .unwrap();
    let body = || {
        fake.state().repo().prs[&number]["body"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let callouts = |text: &str| text.matches("<!-- patchula-tainted:").count();
    let pr_writes = || {
        fake.github
            .writes()
            .iter()
            .filter(|(path, _)| *path == format!("/repos/demo/sandbox/pulls/{number}"))
            .count()
    };
    assert_eq!(callouts(&body()), 0);
    let untainted = body();

    // Someone pushes a commit of their own onto his branch.
    {
        let mut state = fake.state();
        let repo = state.repo_mut();
        let tree = repo.commits[&tip]["tree"]["sha"].clone();
        repo.commits.insert(
            "human".into(),
            json!({"sha":"human","tree":{"sha":tree},"message":"a human edit",
                   "actor":"octocat","committer_login":"octocat",
                   "parents":[{"sha":tip}],"verification":{"verified":false}}),
        );
        repo.refs
            .insert(format!("refs/heads/{branch}"), "human".into());
        follow_head(repo, &branch, "human");
    }
    let before = pr_writes();
    let second = run().await;
    let actions = second.actions.as_ref().unwrap();
    assert_eq!(
        actions.branches[0].status,
        BranchStatus::Tainted,
        "{actions:?}"
    );
    assert_eq!(
        second.repositories[0].status,
        Status::Complete,
        "{second:?}"
    );
    let pr = actions
        .pull_requests
        .iter()
        .find(|pr| pr.branch == branch)
        .unwrap();
    assert_eq!(
        pr.status,
        patchula_report::PullRequestStatus::Tainted,
        "{pr:?}"
    );
    assert_eq!(pr.number, Some(number));
    assert_eq!(pr_writes(), before + 1);
    assert_eq!(callouts(&body()), 1);
    assert_eq!(
        fake.state().repo().refs[&format!("refs/heads/{branch}")],
        "human"
    );

    // Still tainted: nothing is written at all.
    let writes = fake.github.writes().len();
    let third = run().await;
    assert_eq!(
        third.actions.as_ref().unwrap().branches[0].status,
        BranchStatus::Tainted
    );
    assert_eq!(third.repositories[0].status, Status::Complete);
    let wrote = fake.github.writes().split_off(writes);
    assert!(wrote.is_empty(), "a repeat run wrote: {wrote:?}");
    assert_eq!(callouts(&body()), 1);

    // Handed back: the human commit is gone, and the callout goes with
    // his next body write.
    {
        let mut state = fake.state();
        let repo = state.repo_mut();
        repo.refs
            .insert(format!("refs/heads/{branch}"), tip.clone());
        follow_head(repo, &branch, &tip);
    }
    let fourth = run().await;
    let actions = fourth.actions.as_ref().unwrap();
    assert_eq!(
        actions.branches[0].status,
        BranchStatus::Unchanged,
        "{actions:?}"
    );
    assert_eq!(callouts(&body()), 0);
    assert_eq!(body(), untainted);

    // Another account's PR on his branch is not his to mark: the branch
    // is protected, and that still fails the run.
    fake.state().repo_mut().prs.get_mut(&number).unwrap()["user"]["login"] = json!("octocat");
    let fifth = run().await;
    assert_eq!(
        fifth.actions.as_ref().unwrap().branches[0].status,
        BranchStatus::Protected
    );
    assert_eq!(fifth.repositories[0].status, Status::Error);
    check_transcript();
}

/// Give `sha` the message of his commit `tip` with a fixup trailer for
/// `branch` added, as `git commit -C HEAD --trailer` does: his own trailers
/// come along and must not be read as the fixup's.
fn mark_fixup(repo: &mut github::Repository, branch: &str, tip: &str, sha: &str) {
    let message = repo.commits[tip]["message"].as_str().unwrap().to_owned();
    repo.commits.get_mut(sha).unwrap()["message"] =
        json!(format!("{message}\nPatchula-Fixup: {branch}"));
}

/// A receipt for a head with a fixup does not settle it on a moved base: when
/// the base changed the file only the fixup changes, the branch is rebuilt.
#[tokio::test(start_paused = true)]
async fn a_receipted_fixup_the_moved_base_conflicts_with_is_replaced() {
    let fake = sandbox(base_files(), None, vec![]);
    let engine = Engine::with_transport(
        "offline-installation",
        Cache::open(":memory:", Default::default()).await.unwrap(),
        4,
        fake.clone(),
    )
    .unwrap()
    .with_versions_host(false);
    let config = checkbox_config();
    let now = "2026-10-15T12:00:00Z".parse().unwrap();
    let with_generated = |repo: &mut github::Repository, tree: &str, new: &str, blob: &str| {
        let mut entries = repo.trees[tree].clone();
        entries
            .as_array_mut()
            .unwrap()
            .push(json!({"path":"generated.txt","sha":blob,"mode":"100644","type":"blob"}));
        repo.trees.insert(new.into(), entries);
    };
    let first = checkbox_run(&engine, &config, now).await;
    let branch = first.actions.as_ref().unwrap().branches[0].branch.clone();
    let tip = first.actions.unwrap().branches[0].commit.clone().unwrap();
    {
        let mut state = fake.state();
        let repo = state.repo_mut();
        push_foreign(repo, &branch, &tip, "fixup");
        mark_fixup(repo, &branch, &tip, "fixup");
        let tree = repo.commits[&tip]["tree"]["sha"]
            .as_str()
            .unwrap()
            .to_owned();
        with_generated(repo, &tree, "fixup-tree", "by-ci");
        repo.commits.get_mut("fixup").unwrap()["tree"]["sha"] = json!("fixup-tree");
    }
    let second = checkbox_run(&engine, &config, now).await;
    assert_eq!(
        second.actions.unwrap().branches[0].status,
        BranchStatus::Unchanged
    );
    {
        let mut state = fake.state();
        let repo = state.repo_mut();
        let tree = repo.commits["base"]["tree"]["sha"]
            .as_str()
            .unwrap()
            .to_owned();
        with_generated(repo, &tree, "moved-tree", "on-main");
        repo.move_base("moved");
        repo.commits.get_mut("moved").unwrap()["tree"]["sha"] = json!("moved-tree");
    }
    let third = checkbox_run(&engine, &config, now).await;
    let action = &third.actions.as_ref().unwrap().branches[0];
    assert_eq!(action.status, BranchStatus::Rebased, "{action:?}");
    assert_eq!(action.previous_commit.as_deref(), Some("fixup"));
    check_transcript();
}

/// A CI job's unsigned fixup on his branch leaves the PR his: no callout,
/// and once a run has seen the new head the next one merges it on green.
/// On an update no longer wanted, he closes the PR and deletes the branch.
#[tokio::test(start_paused = true)]
async fn a_fixup_keeps_the_pr_his_to_merge_or_close() {
    let mut keep = Vec::new();
    for wanted in [true, false] {
        let fake = sandbox(base_files(), None, vec![]);
        keep.push(fake.clone());
        let engine = Engine::with_transport(
            "offline-installation",
            Cache::open(":memory:", Default::default()).await.unwrap(),
            4,
            fake.clone(),
        )
        .unwrap()
        .with_versions_host(false);
        let mut config = checkbox_config();
        config.defaults.merge = true;
        let now = "2026-10-15T12:00:00Z".parse().unwrap();
        let first = checkbox_run(&engine, &config, now).await;
        let branch = first.actions.as_ref().unwrap().branches[0].branch.clone();
        let tip = first.actions.unwrap().branches[0].commit.clone().unwrap();
        {
            let mut state = fake.state();
            let repo = state.repo_mut();
            push_foreign(repo, &branch, &tip, "fixup");
            mark_fixup(repo, &branch, &tip, "fixup");
        }
        if !wanted {
            config.defaults.active = false;
        }
        let second = checkbox_run(&engine, &config, now).await;
        let actions = second.actions.as_ref().unwrap();
        assert!(
            !fake.state().repo().prs[&1]["body"]
                .as_str()
                .unwrap()
                .contains("<!-- patchula-tainted:")
        );
        if wanted {
            assert_eq!(
                actions.branches[0].status,
                BranchStatus::Unchanged,
                "{actions:?}"
            );
            let third = checkbox_run(&engine, &config, now).await;
            assert!(
                third
                    .actions
                    .as_ref()
                    .unwrap()
                    .pull_requests
                    .iter()
                    .any(|pr| pr.status == patchula_report::PullRequestStatus::Merged),
                "{third:?}"
            );
            let merge = fake
                .log()
                .into_iter()
                .find(|(_, path, _)| path.ends_with("/merge"))
                .unwrap();
            assert_eq!(merge.2["sha"], "fixup");
        } else {
            assert_eq!(
                actions.pull_requests[0].status,
                patchula_report::PullRequestStatus::Closed,
                "{actions:?}"
            );
            assert!(
                !fake
                    .state()
                    .repo()
                    .refs
                    .contains_key(&format!("refs/heads/{branch}"))
            );
        }
    }
    check_transcript();
}

/// Push a commit `sha` of someone else's on top of `parent` onto `branch`.
fn push_foreign(repo: &mut github::Repository, branch: &str, parent: &str, sha: &str) {
    let tree = repo.commits[parent]["tree"]["sha"].clone();
    repo.commits.insert(
        sha.into(),
        json!({"sha":sha,"tree":{"sha":tree},"message":"a human edit",
               "actor":"octocat","committer_login":"octocat",
               "parents":[{"sha":parent}],"verification":{"verified":false}}),
    );
    repo.refs.insert(format!("refs/heads/{branch}"), sha.into());
    follow_head(repo, branch, sha);
}

/// Ticking the box in a tainted branch's callout hands the branch back:
/// the next run writes it as his own fresh commit on the base, leased on
/// the head the callout was ticked for, and the callout goes with the
/// rewrite. An unticked box changes nothing. A tick for a head the branch
/// has since left behind is no consent to discard what was pushed after
/// it: the branch stays as it is and the callout comes back with its box
/// clear, whether the push came before the run or between its read of the
/// branch and its ref update.
#[tokio::test(start_paused = true)]
async fn a_ticked_callout_takes_the_branch_back_over_the_head_it_names() {
    use github::Matcher;
    let fake = sandbox(base_files(), None, vec![]);
    let engine = Engine::with_transport(
        "offline-installation",
        Cache::open(":memory:", Default::default()).await.unwrap(),
        4,
        fake.clone(),
    )
    .unwrap()
    .with_versions_host(false);
    let options = || Options {
        repositories: vec!["demo/sandbox".into()],
        ..Default::default()
    };
    let run = || async { engine.run(options(), false, false).await.unwrap() };
    let first = run().await;
    let actions = first.actions.as_ref().unwrap();
    assert_eq!(actions.branches[0].status, BranchStatus::Created);
    let branch = actions.branches[0].branch.clone();
    let tip = actions.branches[0].commit.clone().unwrap();
    let number = actions
        .pull_requests
        .iter()
        .find(|pr| pr.branch == branch)
        .and_then(|pr| pr.number)
        .unwrap();
    let body = || {
        fake.state().repo().prs[&number]["body"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let untainted = body();
    let head = || fake.state().repo().refs[&format!("refs/heads/{branch}")].clone();
    let take_back = "<!-- patchula-take-back -->";
    let ticked = || {
        body()
            .lines()
            .any(|l| l.ends_with(take_back) && l.starts_with("- [x]"))
    };
    let status = |report: &Report| report.actions.as_ref().unwrap().branches[0].status;

    // Someone pushes onto his branch: tainted, the callout goes up.
    push_foreign(fake.state().repo_mut(), &branch, &tip, "human");
    let second = run().await;
    assert_eq!(status(&second), BranchStatus::Tainted, "{second:?}");
    assert_eq!(body().matches(take_back).count(), 1);
    assert!(!ticked());

    // Unticked, nothing happens.
    let writes = fake.github.writes().len();
    assert_eq!(status(&run().await), BranchStatus::Tainted);
    let wrote = fake.github.writes().split_off(writes);
    assert!(wrote.is_empty(), "an unticked run wrote: {wrote:?}");
    assert_eq!(head(), "human");

    // Ticked, then someone pushes again before the run: the tick was for
    // the head before, so the branch keeps the new push, nothing is sent
    // to the ref, and the callout comes back unticked.
    tick_pr(&fake, number, take_back);
    assert!(ticked());
    push_foreign(fake.state().repo_mut(), &branch, "human", "human2");
    fake.clear_log();
    let third = run().await;
    assert_eq!(status(&third), BranchStatus::Tainted, "{third:?}");
    assert_eq!(third.repositories[0].status, Status::Complete);
    assert!(ref_updates(&fake.log()).is_empty());
    assert_eq!(head(), "human2");
    assert_eq!(body().matches(take_back).count(), 1);
    assert!(!ticked());

    // Ticked for that head, and someone pushes between the run's read of
    // the branch and its ref update: the lease on the ticked head refuses
    // the write, the push stands, and the callout comes back unticked.
    tick_pr(&fake, number, take_back);
    {
        let branch = branch.clone();
        fake.github
            .on(Matcher::Graphql("updateRefs"))
            .times(1)
            .mutate(move |state, _| push_foreign(state.repo_mut(), &branch, "human2", "human3"));
    }
    fake.clear_log();
    let fourth = run().await;
    assert_eq!(status(&fourth), BranchStatus::Tainted, "{fourth:?}");
    assert_eq!(fourth.repositories[0].status, Status::Complete);
    assert_eq!(ref_updates(&fake.log())[0]["beforeOid"], "human2");
    assert_eq!(head(), "human3");
    assert_eq!(body().matches(take_back).count(), 1);
    assert!(!ticked());

    // An obsolete PR's ticked "close anyway" box, left over once the update
    // is wanted again, promised to keep the branch: it never takes it back.
    // The callout comes back for the current reason with its box clear.
    {
        let mut state = fake.state();
        let pr = state.repo_mut().prs.get_mut(&number).unwrap();
        let text = pr["body"].as_str().unwrap().replace(
            "<!-- patchula-tainted:commits@",
            "<!-- patchula-tainted:obsolete@",
        );
        pr["body"] = json!(text);
    }
    tick_pr(&fake, number, take_back);
    assert!(ticked());
    fake.clear_log();
    let obsolete = run().await;
    assert_eq!(status(&obsolete), BranchStatus::Tainted, "{obsolete:?}");
    assert!(ref_updates(&fake.log()).is_empty());
    assert_eq!(head(), "human3");
    assert!(
        !body().contains("<!-- patchula-tainted:obsolete@"),
        "{}",
        body()
    );
    assert!(!ticked());

    // Ticked, then unticked while the run builds the rewrite: the tick is
    // read again right before the ref moves, so nothing is sent.
    tick_pr(&fake, number, take_back);
    fake.github
        .on(Matcher::Route {
            method: reqwest::Method::POST,
            path: "/repos/demo/sandbox/git/commits".into(),
        })
        .times(1)
        .mutate(move |state, _| {
            let pr = state.repo_mut().prs.get_mut(&number).unwrap();
            let text = pr["body"].as_str().unwrap().replace("- [x]", "- [ ]");
            pr["body"] = json!(text);
        });
    fake.clear_log();
    let unticked = run().await;
    assert_eq!(status(&unticked), BranchStatus::Tainted, "{unticked:?}");
    assert_eq!(unticked.repositories[0].status, Status::Complete);
    assert!(
        fake.log()
            .iter()
            .any(|(m, p, _)| m == "POST" && p == "/repos/demo/sandbox/git/commits"),
        "the rewrite was built"
    );
    assert!(ref_updates(&fake.log()).is_empty());
    assert_eq!(head(), "human3");
    assert!(!ticked());

    // Ticked for the head it stands at: rebuilt from scratch on the base,
    // leased on that head, the foreign commits gone and the body fresh.
    tick_pr(&fake, number, take_back);
    fake.clear_log();
    let fifth = run().await;
    let action = &fifth.actions.as_ref().unwrap().branches[0];
    assert_eq!(action.status, BranchStatus::Updated, "{action:?}");
    assert_eq!(fifth.repositories[0].status, Status::Complete);
    assert_eq!(ref_updates(&fake.log())[0]["beforeOid"], "human3");
    let taken = head();
    assert_eq!(action.commit.as_deref(), Some(taken.as_str()));
    {
        let state = fake.state();
        let repo = state.repo();
        assert_eq!(
            repo.commits[&taken]["parents"][0]["sha"],
            repo.base.as_str()
        );
    }
    assert!(!body().contains(take_back), "{}", body());
    assert!(!body().contains("<!-- patchula-tainted:"), "{}", body());
    assert_eq!(body(), untainted);

    // His again: a repeat run writes nothing.
    let writes = fake.github.writes().len();
    assert_eq!(status(&run().await), BranchStatus::Unchanged);
    let wrote = fake.github.writes().split_off(writes);
    assert!(wrote.is_empty(), "a repeat run wrote: {wrote:?}");
    check_transcript();
}

/// A branch whose write receipt names this identity and the inventory's
/// tip is rewritten without reading its ref, tip, history or tree, and the
/// ref update stays leased on that tip.
#[tokio::test(start_paused = true)]
async fn a_receipted_branch_is_rewritten_without_reading_its_history() {
    let (_fake, report, requests, branch, tip, tree) =
        rewrite_after(false, true, |_, _, _| {}).await;
    let action = &report.actions.as_ref().unwrap().branches[0];
    assert_eq!(action.status, BranchStatus::Updated, "{action:?}");
    assert_eq!(
        history_reads(&requests, &branch, &tip, &tree),
        Vec::<&str>::new()
    );
    let updates = ref_updates(&requests);
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(updates[0]["name"], format!("refs/heads/{branch}"));
    assert_eq!(updates[0]["beforeOid"], tip.as_str());
    assert_eq!(updates[0]["afterOid"], action.commit.clone().unwrap());
    check_transcript();
}

/// Whenever the receipt cannot vouch for the tip — someone pushed, or
/// there is no receipt — the branch takes the full check before any
/// rewrite. Another identity's receipt and an inventory that did not
/// decode every ref are covered by
/// `receipted_needs_the_identity_tip_and_every_ref` in the update crate,
/// where the inventory is built directly.
#[tokio::test(start_paused = true)]
async fn a_branch_the_receipt_cannot_vouch_for_takes_the_full_check() {
    let pushed = |fake: &Sandbox, branch: &str, tip: &str| {
        let mut state = fake.state();
        let repo = state.repo_mut();
        let tree = repo.commits[tip]["tree"]["sha"].clone();
        repo.commits.insert(
            "human".into(),
            json!({"sha":"human","tree":{"sha":tree},"message":"a human edit",
                   "actor":"octocat","committer_login":"octocat",
                   "parents":[{"sha":tip}],"verification":{"verified":false}}),
        );
        repo.refs
            .insert(format!("refs/heads/{branch}"), "human".into());
        follow_head(repo, branch, "human");
    };
    let mut keep = Vec::new();
    for (name, fresh, between) in [
        (
            "pushed",
            false,
            Box::new(pushed) as Box<dyn FnOnce(&Sandbox, &str, &str)>,
        ),
        (
            "no receipt",
            true,
            Box::new(|_: &Sandbox, _: &str, _: &str| {}),
        ),
    ] {
        let (fake, report, requests, branch, tip, tree) = rewrite_after(fresh, true, between).await;
        keep.push(fake);
        let reads = history_reads(&requests, &branch, &tip, &tree);
        assert!(
            reads.iter().any(|path| path.contains("/git/ref/heads/")),
            "{name}: {reads:?}"
        );
        // A pushed tip without the Count's trailers is refused on its
        // commit alone, before any compare.
        assert_eq!(
            reads.iter().any(|path| path.contains("/compare/")),
            name != "pushed",
            "{name}: {reads:?}"
        );
        let action = &report.actions.as_ref().unwrap().branches[0];
        match name {
            // The pushed commit is not his: the branch is tainted and left
            // alone.
            "pushed" => {
                assert_eq!(action.status, BranchStatus::Tainted, "{name}: {action:?}");
                assert!(ref_updates(&requests).is_empty(), "{name}");
            }
            _ => {
                assert_eq!(action.status, BranchStatus::Updated, "{name}: {action:?}");
                assert_eq!(ref_updates(&requests)[0]["beforeOid"], tip.as_str());
            }
        }
    }
    check_transcript();
}

/// A push after the inventory read and before the ref update is refused by
/// the lease on the receipted tip. The branch is read again: a head that is
/// not provably his leaves the branch tainted, exactly as the full check
/// would have, and the run complete; a head still his moved under the run,
/// which ends stale for a rerun.
#[tokio::test(start_paused = true)]
async fn a_push_after_the_inventory_is_refused_by_the_lease() {
    use github::Matcher;
    let mut keep = Vec::new();
    for human in [true, false] {
        let (fake, report, requests, branch, tip, tree) =
            rewrite_after(false, true, |fake, branch, tip| {
                let branch = branch.to_owned();
                let tip = tip.to_owned();
                fake.github
                    .on(Matcher::Graphql("updateRefs"))
                    .times(1)
                    .mutate(move |state, _| {
                        let repo = state.repo_mut();
                        let tree = repo.commits[&tip]["tree"]["sha"].clone();
                        let base = repo.base.clone();
                        let pushed = if human {
                            json!({"sha":"pushed","tree":{"sha":tree},"message":"a human edit",
                                   "actor":"octocat","committer_login":"octocat",
                                   "parents":[{"sha":tip}],"verification":{"verified":false}})
                        } else {
                            // Another run as the same identity rewrote it.
                            json!({"sha":"pushed","tree":{"sha":tree},
                                   "message":format!("update\n\nPatchula: v1\nPatchula-Branch: b\nPatchula-Base: {base}"),
                                   "parents":[{"sha":base}],"verification":{"verified":true}})
                        };
                        repo.commits.insert("pushed".into(), pushed);
                        repo.refs
                            .insert(format!("refs/heads/{branch}"), "pushed".into());
                        follow_head(repo, &branch, "pushed");
                    });
            })
            .await;
        keep.push(fake);
        // Nothing of the receipted tip is read; after the refusal the branch
        // is read once, and only its new head is proved.
        let reads = history_reads(&requests, &branch, &tip, &tree);
        assert!(
            reads
                .iter()
                .all(|path| !path.contains(tip.as_str()) && !path.contains(tree.as_str())),
            "human={human}: {reads:?}"
        );
        assert_eq!(
            reads
                .iter()
                .filter(|path| path.contains("/git/ref/heads/"))
                .count(),
            1,
            "human={human}: {reads:?}"
        );
        assert_eq!(ref_updates(&requests)[0]["beforeOid"], tip.as_str());
        let action = &report.actions.as_ref().unwrap().branches[0];
        let repository = &report.repositories[0];
        if human {
            // The same outcome as a tainted branch from the full check,
            // which is no failure.
            assert_eq!(action.status, BranchStatus::Tainted, "{action:?}");
            assert_eq!(repository.status, Status::Complete, "{repository:?}");
        } else {
            assert_eq!(action.status, BranchStatus::Stale, "{action:?}");
            assert_eq!(repository.status, Status::Stale, "{repository:?}");
        }
        assert_eq!(action.commit, None, "{action:?}");
    }
    check_transcript();
}

/// On a moved base under `prs.rebase = "conflicts"`, a receipted branch is
/// decided from its receipt: a ticked re-check of the same plan leaves it
/// on its old base, and a new release rebases it, leased on the tip. Neither
/// reads the branch's history.
#[tokio::test(start_paused = true)]
async fn a_receipted_branch_on_a_moved_base_is_decided_from_its_receipt() {
    let mut keep = Vec::new();
    for release in [false, true] {
        let (fake, report, requests, branch, tip, tree) =
            rewrite_after(false, release, |fake, _, _| {
                let mut state = fake.state();
                let repo = state.repo_mut();
                repo.move_base("moved");
                // Without a new release only a ticked re-check sends the
                // plan to the write path.
                let pr = repo.prs.get_mut(&1).unwrap();
                pr["body"] = json!(
                    pr["body"]
                        .as_str()
                        .unwrap()
                        .replace("- [ ] Re-check", "- [x] Re-check")
                );
            })
            .await;
        keep.push(fake);
        let action = &report.actions.as_ref().unwrap().branches[0];
        assert_eq!(
            history_reads(&requests, &branch, &tip, &tree),
            Vec::<&str>::new(),
            "release={release}"
        );
        let updates = ref_updates(&requests);
        if release {
            assert_eq!(action.status, BranchStatus::Rebased, "{action:?}");
            assert_eq!(updates.len(), 1, "{updates:?}");
            assert_eq!(updates[0]["beforeOid"], tip.as_str());
        } else {
            assert_eq!(action.status, BranchStatus::Unchanged, "{action:?}");
            assert_eq!(action.commit.as_deref(), Some(tip.as_str()));
            assert!(updates.is_empty(), "{updates:?}");
        }
    }
    check_transcript();
}

/// A refused `updateRefs` is settled from the branch's new head only when
/// GitHub's answer could be a stale lease: its generic error. A specific
/// refusal, such as a ruleset's, fails the branch with GitHub's reason as
/// before, even when the branch also moved after the inventory read.
#[tokio::test(start_paused = true)]
async fn an_unrelated_ref_update_error_fails_the_branch_as_before() {
    let (_fake, report, requests, branch, _, _) =
        rewrite_after(false, true, |fake, branch, tip| {
            let branch = branch.to_owned();
            let tip = tip.to_owned();
            // The branch moves while the run builds its commit...
            fake.github
                .on(github::Matcher::Route {
                    method: reqwest::Method::POST,
                    path: "/repos/demo/sandbox/git/commits".into(),
                })
                .times(1)
                .mutate(move |state, _| {
                    let repo = state.repo_mut();
                    let tree = repo.commits[&tip]["tree"]["sha"].clone();
                    repo.commits.insert(
                        "pushed".into(),
                        json!({"sha":"pushed","tree":{"sha":tree},"message":"a human edit",
                               "actor":"octocat","committer_login":"octocat",
                               "parents":[{"sha":tip}],"verification":{"verified":false}}),
                    );
                    repo.refs
                        .insert(format!("refs/heads/{branch}"), "pushed".into());
                });
            // ...and GitHub refuses the update for another reason.
            fake.github
                .on(github::Matcher::Graphql("updateRefs"))
                .respond(
                    200,
                    json!({"errors":[{"message":"Repository rule violations found"}]}),
                );
        })
        .await;
    let action = &report.actions.as_ref().unwrap().branches[0];
    assert_eq!(action.status, BranchStatus::Error, "{action:?}");
    assert!(
        action
            .reason
            .as_deref()
            .is_some_and(|r| r.ends_with("Repository rule violations found")),
        "{action:?}"
    );
    // No re-read: the refusal is not a lease's.
    let ref_read = format!(
        "/repos/demo/sandbox/git/ref/heads/{}",
        branch.replace('/', "%2F")
    );
    assert!(
        !requests.iter().any(|(_, path, _)| *path == ref_read),
        "{requests:?}"
    );
    check_transcript();
}
