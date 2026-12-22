//! GitHub Actions and forge action lookups: refs resolve to commits, a bare
//! SHA pin is named by the tag at its commit, a forge ref missing from its
//! catalog never reaches GitHub, and a failed release-catalog batch falls
//! back to per-package reads.
use patchula_cache::Cache;
use patchula_engine::{Engine, Options};
use patchula_http::{Exchange, Response, Transport};
use patchula_testkit::github::{FakeGitHub, Hosts, Matcher};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const CONFIG: &str =
    "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"github-actions\" }\n";

/// The shared GitHub plus its router; `forge` serves the scripted forge
/// host's tag pages, keyed by `{owner}/{repo}/tags`.
struct Sandbox {
    github: Arc<FakeGitHub>,
    hosts: Arc<Hosts>,
    forge: Arc<Mutex<BTreeMap<&'static str, Value>>>,
}

impl Sandbox {
    fn log(&self) -> Vec<(String, String, Value)> {
        self.hosts.log()
    }
    fn clear_log(&self) {
        self.hosts.clear();
    }
}

impl Transport for Sandbox {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        self.hosts.send(request)
    }
}

/// `demo/app`: `files` on `main` at head `head`; the forge host answers its
/// tag pages from `forge`.
fn sandbox(files: BTreeMap<String, String>) -> Arc<Sandbox> {
    let github = Arc::new(FakeGitHub::new("demo/app"));
    github.seed_files("main", "head", &files, vec![]);
    let hosts = Arc::new(Hosts::new(github.clone()));
    let forge: Arc<Mutex<BTreeMap<&'static str, Value>>> = Default::default();
    let catalog = forge.clone();
    hosts.script("forgejo.acme.dev", move |request, _| {
        let spec = request
            .url()
            .path()
            .strip_prefix("/api/v1/repos/")
            .unwrap_or_default();
        let key = spec.strip_suffix("/tags").unwrap_or(spec);
        let body = catalog
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or(json!([]));
        Response {
            status: reqwest::StatusCode::OK,
            headers: Default::default(),
            body: serde_json::to_vec(&body).unwrap().into(),
            stale: None,
        }
    });
    Arc::new(Sandbox {
        github,
        hosts,
        forge,
    })
}

/// `{repo}`'s tag catalog lists `name` at `sha`: tags and matching-refs
/// reads serve it, and the release catalog carries the release node.
fn tag(github: &FakeGitHub, repo: &str, name: &str, sha: &str) {
    let mut state = github.state();
    let repo = state.repositories.get_mut(repo).unwrap();
    repo.refs.insert(format!("refs/tags/{name}"), sha.into());
    repo.releases.push(json!({
        "tagName":name,"publishedAt":"2026-10-01T00:00:00Z",
        "isDraft":false,"isPrerelease":false}));
}

/// `commits/{reference}` and `object(expression:)` on `{repo}` resolve
/// `reference` to commit `sha`.
fn commit(github: &FakeGitHub, repo: &str, reference: &str, sha: &str) {
    let mut state = github.state();
    let repo = state.repositories.get_mut(repo).unwrap();
    repo.refs
        .insert(format!("refs/heads/{reference}"), sha.into());
    repo.commits.insert(sha.into(), json!({"sha":sha}));
}

async fn engine(fake: Arc<Sandbox>) -> Engine {
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    Engine::with_transport("offline-token", cache, 4, fake)
        .unwrap()
        .with_versions_host(false)
}

fn files(workflow: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("patchula.pkl".to_owned(), CONFIG.to_owned()),
        (".github/workflows/ci.yml".to_owned(), workflow.to_owned()),
    ])
}

fn lookup(report: &patchula_report::Report) -> &patchula_report::Repository {
    &report.repositories[0]
}

/// Package counts of each release-catalog query, in order — batched
/// variables come in `{o,n}` pairs.
fn release_batch_sizes(fake: &Sandbox) -> Vec<usize> {
    fake.log()
        .iter()
        .filter(|(_, path, body)| {
            path == "/graphql"
                && body["query"]
                    .as_str()
                    .is_some_and(|q| q.contains("releases(first:100"))
        })
        .map(|(_, _, body)| body["variables"].as_object().unwrap().len() / 2)
        .collect()
}

/// Hash this test's recorded requests and compare them with the snapshot;
/// `PATCHULA_UPDATE_TRANSCRIPTS=1` rewrites it instead.
fn check_transcript() {
    let snapshot = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv");
    patchula_testkit::transcripts::check(&snapshot);
}

/// A mutable ref is not a version; its commit is read up front so a digest
/// pin can quote it.
#[tokio::test]
async fn an_action_on_a_branch_ref_resolves_its_commit() {
    let fake = sandbox(files(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@main\n",
    ));
    commit(&fake.github, "actions/checkout", "main", &"c".repeat(40));
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    assert!(
        fake.log().iter().any(|(_, path, body)| path == "/graphql"
            && body["variables"]
                .as_object()
                .is_some_and(|variables| variables.values().any(|v| v == "refs/tags/main"))),
        "{:?}",
        fake.log()
    );
    let dep = &repo.package_files[0].dependencies[0];
    let resolution = dep
        .metadata
        .as_ref()
        .and_then(|m| m.resolution.as_ref())
        .unwrap_or_else(|| panic!("no resolution recorded: {dep:?}"));
    assert_eq!(resolution.kind, patchula_words::ResolutionKind::FloatingRef);
    assert_eq!(resolution.version, "main");
    assert!(
        dep.updates
            .iter()
            .any(|u| u.new_digest.as_deref() == Some(&"c".repeat(40))),
        "the resolved commit must land in the report: {dep:?}"
    );
    check_transcript();
}

/// A bare SHA pin has no version comment: the tags at its commit name it,
/// the most specific of them, and the newest tag is proposed pinned by its
/// commit. A commit no version tag points at warns why nothing replaces it.
#[tokio::test]
async fn a_sha_pin_without_a_version_comment_is_named_by_its_tag() {
    let (pin, newest, branch) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let fake = sandbox(files(&format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: acme/tool@{pin}\n      - uses: acme/other@{branch}\n"
    )));
    fake.github.add_repository("acme/tool", false);
    for (name, sha) in [
        ("v4.1", &pin),
        ("v4.1.0", &pin),
        ("v4", &newest),
        ("v4.2.0", &newest),
    ] {
        tag(&fake.github, "acme/tool", name, sha);
    }
    fake.github.add_repository("acme/other", false);
    tag(&fake.github, "acme/other", "v1.0.0", &"d".repeat(40));
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let tool = repo.package_files[0]
        .dependencies
        .iter()
        .find(|dep| dep.name == "acme/tool")
        .unwrap();
    assert!(
        tool.updates
            .iter()
            .any(|u| u.new_version.as_deref() == Some("v4.2.0")
                && u.new_digest.as_deref() == Some(newest.as_str())),
        "{tool:#?}"
    );
    assert!(
        !repo
            .warnings
            .iter()
            .any(|w| w.message.starts_with("acme/tool")),
        "{:?}",
        repo.warnings
    );
    assert!(
        repo.warnings.iter().any(|w| w.message.contains(&format!(
            "no version tag of acme/other points at commit {branch}"
        ))),
        "{:?}",
        repo.warnings
    );
    check_transcript();
}

/// A tag catalog that comes back empty is a warning, not an error: version
/// lookup is unavailable for the action.
#[tokio::test]
async fn an_empty_tag_catalog_warns_the_lookup_is_unavailable() {
    let fake = sandbox(files(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: acme/tool@v4.2.1\n",
    ));
    fake.github.add_repository("acme/tool", false);
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert!(
        repo.warnings.iter().any(|w| w
            .message
            .contains("registry returned an empty tag catalog; version lookup is unavailable")),
        "{repo:#?}"
    );
    check_transcript();
}

/// A ref whose commit cannot be resolved reports its digest failure; a
/// proposal whose pin fails keeps no digest. On a reused catalog the refs go
/// through the mutable-tag read, whose misses fall back to REST.
#[tokio::test]
async fn unresolved_and_failed_digests_are_lookup_failures() {
    let fake = sandbox(files(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@v4.2.1\n",
    ));
    tag(&fake.github, "actions/checkout", "v4.2.1", &"d".repeat(40));
    tag(&fake.github, "actions/checkout", "v4.3.0", &"e".repeat(40));
    fake.github
        .on(Matcher::Route {
            method: reqwest::Method::GET,
            path: "/repos/actions/checkout/commits/v4.3.0".into(),
        })
        .respond(500, json!({"message":"boom"}));
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-token", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let options = || Options {
        repositories: vec!["demo/app".into()],
        ..Default::default()
    };
    let now = chrono::Utc::now();
    engine.lookup_at(options(), now).await.unwrap();
    let report = engine.lookup_at(options(), now).await.unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let messages: Vec<_> = repo
        .lookup_failures
        .iter()
        .map(|f| f.message.clone())
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("cannot resolve the digest of v4.2.1")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("cannot pin v4.3.0 to a digest")),
        "{messages:?}"
    );
    check_transcript();
}

/// On a warm run the catalog is reused, so mutable tag targets are refreshed
/// through the batched GraphQL read rather than per-ref REST calls.
#[tokio::test]
async fn a_warm_run_resolves_mutable_tags_in_one_graphql_read() {
    let fake = sandbox(files(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@v4.2.1\n",
    ));
    tag(&fake.github, "actions/checkout", "v4.2.1", &"d".repeat(40));
    tag(&fake.github, "actions/checkout", "v4.3.0", &"e".repeat(40));
    commit(&fake.github, "actions/checkout", "v4.2.1", &"d".repeat(40));
    commit(&fake.github, "actions/checkout", "v4.3.0", &"e".repeat(40));
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-token", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let options = || Options {
        repositories: vec!["demo/app".into()],
        ..Default::default()
    };
    let now = chrono::Utc::now();
    engine.lookup_at(options(), now).await.unwrap();
    fake.clear_log();
    let report = engine.lookup_at(options(), now).await.unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    // The current ref's commit and the proposal's tag digest both come from
    // the batched GraphQL read: the shared fake answers every aliased field,
    // so no per-ref REST read is needed.
    let requests = fake.log();
    assert!(
        !requests
            .iter()
            .any(|(_, path, _)| path.contains("/commits/")),
        "{requests:?}"
    );
    let digests: Vec<_> = requests
        .iter()
        .filter(|(_, path, body)| {
            path == "/graphql"
                && body["query"]
                    .as_str()
                    .is_some_and(|q| q.contains("FreshTagDigests"))
        })
        .collect();
    assert_eq!(digests.len(), 1, "{requests:?}");
    let expressions: Vec<_> = digests[0].2["variables"]
        .as_object()
        .unwrap()
        .values()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        expressions.contains(&"refs/tags/v4.2.1") && expressions.contains(&"refs/tags/v4.3.0"),
        "{requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|(_, path, _)| path == "/repos/actions/checkout/commits/v4.3.0"),
        "{requests:?}"
    );
    let dep = &repo.package_files[0].dependencies[0];
    assert!(
        dep.updates
            .iter()
            .any(|u| u.new_digest.as_deref() == Some(&"e".repeat(40))),
        "{dep:?}"
    );
    check_transcript();
}

/// After a proposed tag moves inside the catalog's reuse window, the run
/// reads the tag's new commit for the proposal, and `tagDigests` reports
/// that same commit rather than the reused catalog's.
#[tokio::test]
async fn tag_digests_follow_a_moved_tag_inside_the_catalog_reuse_window() {
    let pin = "d".repeat(40);
    let fake = sandbox(files(&format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@{pin} # v4.2.1\n"
    )));
    tag(&fake.github, "actions/checkout", "v4.2.1", &pin);
    tag(&fake.github, "actions/checkout", "v4.3.0", &"e".repeat(40));
    commit(&fake.github, "actions/checkout", "v4.2.1", &pin);
    commit(&fake.github, "actions/checkout", "v4.3.0", &"e".repeat(40));
    let engine = engine(fake.clone()).await;
    let options = || Options {
        repositories: vec!["demo/app".into()],
        ..Default::default()
    };
    let now = chrono::Utc::now();
    engine.lookup_at(options(), now).await.unwrap();
    let moved = "f".repeat(40);
    {
        let mut state = fake.github.state();
        let repo = state.repositories.get_mut("actions/checkout").unwrap();
        repo.refs.insert("refs/tags/v4.3.0".into(), moved.clone());
        repo.refs.insert("refs/heads/v4.3.0".into(), moved.clone());
        repo.commits.insert(moved.clone(), json!({"sha":moved}));
    }
    let report = engine
        .lookup_at(options(), now + chrono::Duration::minutes(30))
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let dep = &repo.package_files[0].dependencies[0];
    let proposed: Vec<_> = dep
        .updates
        .iter()
        .filter(|u| u.new_value.as_deref() == Some("v4.3.0"))
        .map(|u| u.new_digest.clone())
        .collect();
    assert_eq!(proposed, vec![Some(moved.clone())], "{dep:?}");
    let digests = &dep.metadata.as_ref().unwrap().tag_digests;
    assert_eq!(digests.get("v4.3.0"), Some(&moved), "{dep:?}");
    check_transcript();
}

/// A major tag (`v4` → `v5`) is pinned through its full release's commit;
/// after both tags move inside the catalog's reuse window, `tagDigests`
/// reports the commit the proposal pins, not the reused catalog's.
#[tokio::test]
async fn tag_digests_follow_a_moved_major_tag_inside_the_catalog_reuse_window() {
    let pin = "d".repeat(40);
    let fake = sandbox(files(&format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@{pin} # v4\n"
    )));
    let next = "e".repeat(40);
    for (name, sha) in [
        ("v4", &pin),
        ("v4.2.1", &pin),
        ("v5", &next),
        ("v5.0.0", &next),
    ] {
        tag(&fake.github, "actions/checkout", name, sha);
        commit(&fake.github, "actions/checkout", name, sha);
    }
    let engine = engine(fake.clone()).await;
    let options = || Options {
        repositories: vec!["demo/app".into()],
        ..Default::default()
    };
    let now = chrono::Utc::now();
    engine.lookup_at(options(), now).await.unwrap();
    let moved = "f".repeat(40);
    {
        let mut state = fake.github.state();
        let repo = state.repositories.get_mut("actions/checkout").unwrap();
        for name in ["v5", "v5.0.0"] {
            repo.refs.insert(format!("refs/tags/{name}"), moved.clone());
            repo.refs
                .insert(format!("refs/heads/{name}"), moved.clone());
        }
        repo.commits.insert(moved.clone(), json!({"sha":moved}));
    }
    let report = engine
        .lookup_at(options(), now + chrono::Duration::minutes(30))
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let dep = &repo.package_files[0].dependencies[0];
    let proposed: Vec<_> = dep
        .updates
        .iter()
        .filter(|u| u.new_value.as_deref() == Some("v5"))
        .map(|u| u.new_digest.clone())
        .collect();
    assert_eq!(proposed, vec![Some(moved.clone())], "{dep:?}");
    let digests = &dep.metadata.as_ref().unwrap().tag_digests;
    assert_eq!(digests.get("v5"), Some(&moved), "{dep:?}");
    check_transcript();
}

/// A forge ref absent from its tag catalog is "not found" without ever being
/// sent to GitHub: forge refs resolve only through the forge's own tags.
#[tokio::test]
async fn a_forge_ref_missing_from_its_catalog_is_not_sent_to_github() {
    // The workflow lives in the forgejo path so the bare URL form is a forge
    // action on its own host.
    let fake = sandbox(BTreeMap::from([
        ("patchula.pkl".to_owned(), CONFIG.to_owned()),
        (
            ".forgejo/workflows/ci.yml".to_owned(),
            "on: push\njobs:\n  t:\n    steps:\n      - uses: https://forgejo.acme.dev/owner/tool@v1\n"
                .to_owned(),
        ),
    ]));
    fake.forge.lock().unwrap().insert(
        "owner/tool/tags",
        json!([{"name":"v2","commit":{"sha":"f".repeat(40)}}]),
    );
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert!(
        repo.lookup_failures
            .iter()
            .any(|f| f.message.contains("tag v1 not found")),
        "{:?}",
        repo.lookup_failures
    );
    assert!(
        !fake
            .log()
            .iter()
            .any(|(_, path, _)| path.contains("/commits/")),
        "{:?}",
        fake.log()
    );
    check_transcript();
}

/// A multi-package release-catalog query that fails falls back to one lookup
/// per package rather than failing the repository.
#[tokio::test]
async fn a_failed_release_catalog_batch_falls_back_per_package() {
    let mut files = BTreeMap::from([
        (
            "package.json".to_owned(),
            "{\"packageManager\":\"bun@1.0.0\",\"dependencies\":{}}".to_owned(),
        ),
        (
            "main.tf".to_owned(),
            "terraform {\n  required_version = \">= 1.5\"\n}\n".to_owned(),
        ),
    ]);
    files.insert(
        "patchula.pkl".to_owned(),
        "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"npm\"; \"terraform\" }\n"
            .to_owned(),
    );
    let fake = sandbox(files);
    fake.github.add_repository("oven-sh/bun", false);
    fake.github.add_repository("hashicorp/terraform", false);
    for name in ["v1.0.0", "v1.1.0"] {
        tag(&fake.github, "oven-sh/bun", name, "");
    }
    for name in ["v1.5.0", "v1.6.0"] {
        tag(&fake.github, "hashicorp/terraform", name, "");
    }
    fake.github
        .on(Matcher::Graphql("releases"))
        .times(1)
        .respond(200, json!({"errors":[{"message":"batch refused"}]}));
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    assert!(
        repo.lookup_failures.is_empty(),
        "{:?}",
        repo.lookup_failures
    );
    for (name, version) in [("bun", "v1.1.0"), ("hashicorp/terraform", "1.6.0")] {
        let dep = repo
            .package_files
            .iter()
            .flat_map(|f| &f.dependencies)
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("no {name} dependency: {repo:?}"));
        let reached = dep
            .updates
            .iter()
            .any(|u| u.new_version.as_deref() == Some(version))
            || dep
                .metadata
                .as_ref()
                .and_then(|m| m.resolution.as_ref())
                .is_some_and(|r| r.version == version);
        assert!(
            reached,
            "{name} must reach {version} through the fallback lookups: {dep:?}"
        );
        assert!(
            dep.metadata
                .as_ref()
                .and_then(|m| m.lookup.as_ref())
                .and_then(|l| l.catalog.as_ref())
                .is_some_and(|c| !c.reused),
            "{name} must have been fetched individually: {dep:?}"
        );
    }
    assert_eq!(
        release_batch_sizes(&fake),
        [2, 1, 1],
        "the failed batch must fall back to one query per package"
    );
    check_transcript();
}

/// A commit pin's version comment is the resolved value: the report says
/// `pinned-commit`, and the tag catalog drives the update lanes.
#[tokio::test]
async fn a_commit_pin_with_a_version_comment_reports_pinned_commit() {
    let pin = "b".repeat(40);
    let fake = sandbox(files(&format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@{pin} # v4.2.1\n"
    )));
    tag(&fake.github, "actions/checkout", "v4.2.1", &"d".repeat(40));
    tag(&fake.github, "actions/checkout", "v4.3.0", &"e".repeat(40));
    commit(&fake.github, "actions/checkout", "v4.2.1", &"d".repeat(40));
    commit(&fake.github, "actions/checkout", "v4.3.0", &"e".repeat(40));
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let dep = &repo.package_files[0].dependencies[0];
    let resolution = dep
        .metadata
        .as_ref()
        .and_then(|m| m.resolution.as_ref())
        .unwrap_or_else(|| panic!("no resolution recorded: {dep:?}"));
    assert_eq!(
        resolution.kind,
        patchula_words::ResolutionKind::PinnedCommit
    );
    assert_eq!(resolution.version, "v4.2.1");
    check_transcript();
}

/// A version a step passes in `with:` is reported as skipped, with its line,
/// and never looked up; a toolchain constraint beside it resolves through the
/// newest matching release (`supported-range`).
#[tokio::test]
async fn version_inputs_are_skipped_beside_a_resolved_toolchain() {
    let fake = sandbox(BTreeMap::from([
        (
            "patchula.pkl".to_owned(),
            "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"github-actions\"; \"terraform\" }\n"
                .to_owned(),
        ),
        (
            ".github/workflows/ci.yml".to_owned(),
            "on: push\njobs:\n  t:\n    steps:\n      - uses: golangci/golangci-lint-action@v8\n        with:\n          version: 'v2.1.6'\n"
                .to_owned(),
        ),
        (
            "main.tf".to_owned(),
            "terraform {\n  required_version = \">= 1.5\"\n}\n".to_owned(),
        ),
    ]));
    for repo in ["golangci/golangci-lint-action", "hashicorp/terraform"] {
        fake.github.add_repository(repo, false);
    }
    tag(
        &fake.github,
        "golangci/golangci-lint-action",
        "v8.0.0",
        &"f".repeat(40),
    );
    tag(&fake.github, "hashicorp/terraform", "v1.5.0", "");
    tag(&fake.github, "hashicorp/terraform", "v1.6.0", "");
    commit(
        &fake.github,
        "golangci/golangci-lint-action",
        "v8",
        &"f".repeat(40),
    );
    commit(
        &fake.github,
        "golangci/golangci-lint-action",
        "v8.0.0",
        &"f".repeat(40),
    );
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let resolution = |name: &str| {
        repo.package_files
            .iter()
            .flat_map(|f| &f.dependencies)
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("no {name} dependency: {repo:?}"))
            .metadata
            .as_ref()
            .and_then(|m| m.resolution.as_ref())
            .unwrap_or_else(|| panic!("no resolution recorded for {name}"))
            .kind
    };
    assert!(
        repo.package_files
            .iter()
            .flat_map(|f| &f.dependencies)
            .all(|d| d.name != "golangci/golangci-lint"),
        "{repo:?}"
    );
    let skipped: Vec<_> = repo
        .skipped
        .iter()
        .map(|s| (s.path.as_str(), s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [(
            ".github/workflows/ci.yml",
            Some(7),
            "golangci/golangci-lint-action version: v2.1.6"
        )]
    );
    assert_eq!(
        resolution("hashicorp/terraform"),
        patchula_words::ResolutionKind::SupportedRange
    );
    check_transcript();
}

/// A toolchain pin whose catalog cannot re-resolve it is `declared`, not
/// `supported-range`: the resolution kind says how the current value was
/// resolved, not what kind the dependency is.
#[tokio::test]
async fn a_toolchain_pin_without_a_catalog_resolution_reports_declared() {
    let fake = sandbox(BTreeMap::from([
        (
            "patchula.pkl".to_owned(),
            "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"cargo\" }\n".to_owned(),
        ),
        ("rust-toolchain".to_owned(), "1.75.0\n".to_owned()),
    ]));
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    let dep = repo
        .package_files
        .iter()
        .flat_map(|f| &f.dependencies)
        .find(|d| d.name == "rust")
        .unwrap_or_else(|| panic!("no rust toolchain dependency: {repo:?}"));
    let resolution = dep
        .metadata
        .as_ref()
        .and_then(|m| m.resolution.as_ref())
        .unwrap_or_else(|| panic!("no resolution recorded: {dep:?}"));
    assert_eq!(resolution.kind, patchula_words::ResolutionKind::Declared);
    assert_eq!(resolution.version, "1.75.0");
    check_transcript();
}

/// Commit pins whose comments spell their tag otherwise than the catalog:
/// without the `v`, with a `v` the tag lacks, without a monorepo action's
/// directory prefix, and with it. Each is named by the tag its commit
/// carries, cold and warm, and its update keeps the comment's spelling and
/// stays within the action's own tags; none is a lookup failure.
#[tokio::test]
async fn commit_pins_are_named_by_their_tags_whatever_the_comment_spells() {
    let pins: Vec<String> = ["1", "2", "3", "4"].iter().map(|c| c.repeat(40)).collect();
    let newer: Vec<String> = ["a", "b", "c", "d"].iter().map(|c| c.repeat(40)).collect();
    let fake = sandbox(files(&format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: acme/create-pr@{} # 7.0.6\n      - uses: acme/shared/actions/vault@{} # v1.3.1\n      - uses: acme/shared/actions/token@{} # token/v0.3.1\n      - uses: acme/setup@{} # v2.40.0\n",
        pins[0], pins[1], pins[2], pins[3]
    )));
    let release = |repo: &str, name: &str, sha: &str| {
        tag(&fake.github, repo, name, sha);
        let mut state = fake.github.state();
        let repo = state.repositories.get_mut(repo).unwrap();
        repo.commits.insert(sha.into(), json!({"sha":sha}));
    };
    for repo in ["acme/create-pr", "acme/shared", "acme/setup"] {
        fake.github.add_repository(repo, false);
    }
    release("acme/create-pr", "v7.0.6", &pins[0]);
    release("acme/create-pr", "v7.0.7", &newer[0]);
    release("acme/shared", "vault/v1.3.1", &pins[1]);
    release("acme/shared", "vault/v1.3.2", &newer[1]);
    release("acme/shared", "token/v0.3.1", &pins[2]);
    release("acme/shared", "token/v0.4.0", &newer[2]);
    release("acme/shared", "v9.0.0", &"e".repeat(40));
    release("acme/setup", "2.40.0", &pins[3]);
    release("acme/setup", "2.41.0", &newer[3]);
    let engine = engine(fake.clone()).await;
    let options = || Options {
        repositories: vec!["demo/app".into()],
        ..Default::default()
    };
    let now = chrono::Utc::now();
    for at in [now, now + chrono::Duration::minutes(30)] {
        let report = engine.lookup_at(options(), at).await.unwrap();
        let repo = lookup(&report);
        assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
        assert!(
            repo.lookup_failures.is_empty(),
            "{:?}",
            repo.lookup_failures
        );
        let updates: Vec<(Option<&str>, Option<&str>, Option<&str>)> = repo.package_files[0]
            .dependencies
            .iter()
            .flat_map(|dep| &dep.updates)
            .map(|u| {
                (
                    u.new_version.as_deref(),
                    u.new_value.as_deref(),
                    u.new_digest.as_deref(),
                )
            })
            .collect();
        for expected in [
            (Some("v7.0.7"), Some("7.0.7"), Some(newer[0].as_str())),
            (
                Some("vault/v1.3.2"),
                Some("v1.3.2"),
                Some(newer[1].as_str()),
            ),
            (
                Some("token/v0.4.0"),
                Some("token/v0.4.0"),
                Some(newer[2].as_str()),
            ),
            (Some("2.41.0"), Some("v2.41.0"), Some(newer[3].as_str())),
        ] {
            assert!(updates.contains(&expected), "{expected:?} in {updates:?}");
        }
        assert_eq!(updates.len(), 4, "{updates:?}");
    }
    check_transcript();
}

/// A commit tagged as another release than its comment names is that
/// release, with a warning, never a lookup failure; a comment naming no tag
/// on an untagged commit warns why nothing replaces it.
#[tokio::test]
async fn a_stale_version_comment_warns_and_follows_the_commit() {
    let (pin, untagged) = ("1".repeat(40), "2".repeat(40));
    let fake = sandbox(files(&format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: acme/tool@{pin} # v7.0.6\n      - uses: acme/other@{untagged} # v3.0.0\n"
    )));
    let release = |repo: &str, name: &str, sha: &str| {
        tag(&fake.github, repo, name, sha);
        let mut state = fake.github.state();
        let repo = state.repositories.get_mut(repo).unwrap();
        repo.commits.insert(sha.into(), json!({"sha":sha}));
    };
    fake.github.add_repository("acme/tool", false);
    fake.github.add_repository("acme/other", false);
    release("acme/tool", "v7.0.6", &"a".repeat(40));
    release("acme/tool", "v7.0.8", &pin);
    release("acme/tool", "v7.0.9", &"b".repeat(40));
    release("acme/other", "v1.0.0", &"c".repeat(40));
    let report = engine(fake.clone())
        .await
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = lookup(&report);
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    assert!(
        repo.lookup_failures.is_empty(),
        "{:?}",
        repo.lookup_failures
    );
    let tool = repo.package_files[0]
        .dependencies
        .iter()
        .find(|dep| dep.name == "acme/tool")
        .unwrap();
    // The commit is v7.0.8: the update goes forward from it, never back to
    // the commit of v7.0.6.
    let targets: Vec<_> = tool
        .updates
        .iter()
        .map(|u| (u.new_version.as_deref(), u.new_digest.clone()))
        .collect();
    assert_eq!(
        targets,
        vec![(Some("v7.0.9"), Some("b".repeat(40)))],
        "{tool:?}"
    );
    for name in ["acme/tool", "acme/other"] {
        assert!(
            repo.warnings.iter().any(|w| w.message.starts_with(name)),
            "{name}: {:?}",
            repo.warnings
        );
    }
    check_transcript();
}

/// Two actions of one monorepo on the same release line share a branch:
/// its one commit moves each to its own tag's commit and writes each
/// comment, and the next run finds the branch as it left it.
#[tokio::test]
async fn two_monorepo_actions_on_one_branch_each_take_their_own_tag() {
    let (vault, slack) = ("1".repeat(40), "2".repeat(40));
    let (vault_next, slack_next) = ("a".repeat(40), "b".repeat(40));
    let fake = sandbox(files(&format!(
        "on: push\njobs:\n  t:\n    steps:\n      - uses: acme/shared/actions/vault@{vault} # v1.3.1\n      - uses: acme/shared/actions/slack@{slack} # v1.0.2\n"
    )));
    fake.github.add_repository("acme/shared", false);
    for (name, sha) in [
        ("vault/v1.3.1", &vault),
        ("vault/v1.3.2", &vault_next),
        ("slack/v1.0.2", &slack),
        ("slack/v1.0.3", &slack_next),
    ] {
        tag(&fake.github, "acme/shared", name, sha);
        let mut state = fake.github.state();
        let repo = state.repositories.get_mut("acme/shared").unwrap();
        repo.commits.insert(sha.clone(), json!({"sha":sha}));
    }
    let engine = engine(fake.clone()).await;
    let run = || {
        engine.run(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            false,
            false,
        )
    };
    let first = run().await.unwrap();
    let branches = &first.actions.as_ref().unwrap().branches;
    assert_eq!(branches.len(), 1, "{branches:#?}");
    assert_eq!(
        branches[0].status,
        patchula_report::BranchStatus::Created,
        "{branches:#?}"
    );
    let written: Vec<String> = fake
        .github
        .writes()
        .iter()
        .filter(|(path, _)| path.ends_with("/git/trees"))
        .flat_map(|(_, body)| body["tree"].as_array().cloned().unwrap_or_default())
        .filter(|entry| entry["path"] == ".github/workflows/ci.yml")
        .filter_map(|entry| entry["content"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        written,
        vec![format!(
            "on: push\njobs:\n  t:\n    steps:\n      - uses: acme/shared/actions/vault@{vault_next} # v1.3.2\n      - uses: acme/shared/actions/slack@{slack_next} # v1.0.3\n"
        )]
    );
    fake.github.state().log.clear();
    let second = run().await.unwrap();
    assert_eq!(
        second.actions.as_ref().unwrap().branches[0].status,
        patchula_report::BranchStatus::Unchanged
    );
    assert!(
        fake.github
            .writes()
            .iter()
            .all(|(path, _)| !path.contains("/git/")),
        "{:?}",
        fake.github.writes()
    );
    check_transcript();
}
