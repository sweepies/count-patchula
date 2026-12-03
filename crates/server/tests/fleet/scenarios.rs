//! The poller against the fleet's scripted upstreams, one small scenario at
//! a time: a hand-made world and fleet, the server's own runtime, and the
//! requests each step sends. They freeze the process-wide clock, so they
//! take turns.
use crate::fleet::{OWNER, Repo, Shape};
use crate::world::{self, Advisory, Kind, Package, Version, World};
use patchula_cache::Cache;
use patchula_config::settings::Settings;
use patchula_http::{Exchange, Transport};
use patchula_server::testing::{Server, Tick};
use patchula_testkit::github::{FakeGitHub, Hosts};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

const HOUR_MS: i64 = 3_600_000;
const BOT: &str = "patchula[bot]";
const SECRET: &[u8] = b"scenario-secret";
/// The scenarios start here, a Monday at midnight UTC.
const START: &str = "2027-01-04T00:00:00Z";
/// One scenario at a time: each freezes the process-wide clock.
pub static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One request a scenario's server sent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sent {
    host: String,
    path: String,
    /// It carried an `Authorization` header.
    credential: bool,
    /// The call site it was sent from.
    site: Option<&'static str>,
    /// A quiet check's replay sent it.
    replay: bool,
}

/// Notes every request but the differential's, then routes it to the
/// scripted hosts.
struct Recorder {
    hosts: Arc<Hosts>,
    sent: Mutex<Vec<Sent>>,
}
impl Transport for Recorder {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        if patchula_http::site::uncounted(&request) {
            return self.hosts.send(request);
        }
        self.sent.lock().unwrap().push(Sent {
            host: request.url().host_str().unwrap_or_default().to_owned(),
            path: request.url().path().to_owned(),
            credential: request.headers().contains_key("authorization"),
            site: patchula_http::site::current(),
            replay: patchula_engine::replaying(),
        });
        self.hosts.send(request)
    }
}

struct Harness {
    server: Server,
    github: Arc<FakeGitHub>,
    world: Arc<Mutex<World>>,
    settings: Settings,
    recorder: Arc<Recorder>,
    cache_path: std::path::PathBuf,
    now: i64,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

/// An npm package with these versions, all published a day before
/// [`START`].
fn npm(name: &str, versions: &[&str]) -> Package {
    let published = start() - 24 * HOUR_MS;
    Package {
        kind: Kind::Npm,
        name: name.into(),
        versions: versions
            .iter()
            .map(|version| Version {
                version: (*version).into(),
                published,
                prerelease: false,
                deprecated: false,
                digest: String::new(),
            })
            .collect(),
    }
}

/// An image or action package with these `(version, digest)` pairs, all
/// published a day before [`START`].
fn pinned(kind: Kind, name: &str, versions: &[(&str, &str)]) -> Package {
    let mut package = npm(name, &[]);
    package.kind = kind;
    package.versions = versions
        .iter()
        .map(|(version, digest)| Version {
            version: (*version).into(),
            published: start() - 24 * HOUR_MS,
            prerelease: false,
            deprecated: false,
            digest: (*digest).into(),
        })
        .collect();
    package
}

/// A configured repository in `installation` declaring each package of
/// `deps` (by world index) at its version, waiting `wait` hours.
fn repo(name: &str, installation: u64, wait: u32, deps: &[(usize, &str)]) -> Repo {
    Repo {
        name: format!("{OWNER}/{name}"),
        shape: Shape::Plain,
        wait,
        deps: deps.iter().map(|(i, v)| (*i, (*v).to_owned())).collect(),
        locked: BTreeMap::new(),
        pins: BTreeMap::new(),
        pushes: 0,
        installation,
        dashboard: false,
        extra: Default::default(),
    }
}

fn start() -> i64 {
    chrono::DateTime::parse_from_rfc3339(START)
        .unwrap()
        .timestamp_millis()
}

impl Harness {
    /// The server over `world` and `repos`, with `registries` as the
    /// operator settings' `registries` block.
    async fn new(world: World, repos: &[Repo], registries: &str) -> Self {
        let now = start();
        patchula_cache::clock::freeze(now);
        let installations: BTreeSet<u64> = repos.iter().map(|r| r.installation).collect();
        let github = Arc::new(FakeGitHub::new(&repos[0].name));
        github.state().installations = installations.into_iter().collect();
        for repo in &repos[1..] {
            github.add_repository(&repo.name, true);
        }
        for package in world.packages.iter().filter(|p| p.kind == Kind::Action) {
            github.add_repository(&package.name, false);
            world::publish_action(&github, package);
        }
        for repo in repos {
            github
                .state()
                .repositories
                .get_mut(&repo.name)
                .unwrap()
                .installation = Some(repo.installation);
            github.seed_files_on(
                &repo.name,
                "main",
                &repo.head(),
                &repo.files(&world),
                vec![],
            );
        }
        let world = Arc::new(Mutex::new(world));
        let hosts = Arc::new(Hosts::new(github.clone()));
        world::script(&hosts, &world);
        let recorder = Arc::new(Recorder {
            hosts,
            sent: Mutex::default(),
        });
        let pem = patchula_testkit::app_key::AppKey::generate().pkcs1_pem();
        let app = patchula_github::app::App::new(
            1,
            pem.as_bytes(),
            recorder.clone(),
            &patchula_github::Options {
                api_url: reqwest::Url::parse("https://api.github.com/").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let settings_dir = tempfile::tempdir().unwrap();
        let path = settings_dir.path().join("settings.pkl");
        std::fs::write(
            &path,
            format!(
                "amends \"PatchulaSettings.pkl\"\n{registries}\nserver {{\n  coalescingMs = 0\n  windowSpreadSecs = 0\n}}\n"
            ),
        )
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_path = cache_dir.path().join("cache.sqlite");
        let cache = Cache::open(&cache_path, Default::default()).await.unwrap();
        let server = Server::new(
            app,
            recorder.clone(),
            cache,
            BOT,
            SECRET.to_vec(),
            settings.clone(),
        );
        Self {
            server,
            github,
            world,
            settings,
            recorder,
            cache_path,
            now,
            _dirs: (settings_dir, cache_dir),
        }
    }

    fn at(&mut self, ms: i64) {
        self.now = ms;
        patchula_cache::clock::freeze(ms);
    }

    /// Runs a timer tick, queues a replay of every settled repository (what
    /// the hourly sweep used to do, which these scenarios measure), and
    /// runs the queue dry.
    async fn sweep(&self) {
        self.server.tick(&self.settings).await.unwrap();
        self.server.replay_all(&self.settings).await.unwrap();
        for batch in self.server.drain(&self.settings).await.unwrap() {
            assert!(!batch.failed, "{batch:?}");
        }
    }

    /// Runs a timer tick and the queue dry: what the server's timer and
    /// workers do at the current clock.
    async fn tick(&self) {
        self.server.tick(&self.settings).await.unwrap();
        for batch in self.server.drain(&self.settings).await.unwrap() {
            assert!(!batch.failed, "{batch:?}");
        }
    }

    /// Moves the clock past the requeue delay and runs what is due: the
    /// repositories a run left stale run again. Returns how many batches
    /// ran.
    async fn requeued(&mut self) -> usize {
        self.at(self.now + patchula_cache::queue::RETRY_MS);
        let batches = self.server.drain(&self.settings).await.unwrap();
        for batch in &batches {
            assert!(!batch.failed, "{batch:?}");
        }
        batches.len()
    }

    async fn poll(&self) -> Tick {
        self.server.poll(&self.settings).await.unwrap()
    }

    /// Runs one probe tick; what it finds is queued for the next drain.
    async fn probe(&self) -> patchula_server::testing::ProbeTick {
        self.server.probe(&self.settings).await.unwrap()
    }

    /// The requests sent since the last call, taken.
    fn sent(&self) -> Vec<Sent> {
        std::mem::take(&mut *self.recorder.sent.lock().unwrap())
    }

    /// The watch rows of `kind` (0 catalog, 1 advisory, 2 ref, 3 tag, 4
    /// image) as
    /// `(scope, content, failures, poll_at, observed_at)`.
    fn rows(&self, kind: i64) -> Vec<Row> {
        let conn = rusqlite::Connection::open(&self.cache_path).unwrap();
        let mut query = conn
            .prepare(
                "SELECT scope,content,failures,poll_at,observed_at FROM fleet_watch \
                 WHERE kind=?1 ORDER BY scope,key",
            )
            .unwrap();
        query
            .query_map([kind], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Delivers a completed check suite on PR `number` of `repo` and runs
    /// the queue dry.
    async fn check(&self, repo: &str, number: u64) {
        use hmac::{KeyInit, Mac};
        let name = format!("{OWNER}/{repo}");
        let side = serde_json::json!({"repo": {"full_name": name}});
        let body = serde_json::to_vec(&serde_json::json!({
            "action": "completed",
            "installation": {"id": 1},
            "repository": {"full_name": name, "default_branch": "main", "private": false},
            "sender": {"login": "octo-ci"},
            "check_suite": {"pull_requests": [{"number": number, "head": side, "base": side}]},
        }))
        .unwrap();
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET).unwrap();
        mac.update(&body);
        let signature: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let request = axum::http::Request::post("/webhook")
            .header("x-hub-signature-256", format!("sha256={signature}"))
            .header("x-github-event", "check_suite")
            .header("x-github-delivery", format!("check-{repo}-{number}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let status = self.server.deliver(request).await;
        assert!(status.is_success(), "check delivery answered {status}");
        for batch in self.server.drain(&self.settings).await.unwrap() {
            assert!(!batch.failed, "{batch:?}");
        }
    }

    /// The files on branch `branch` of `repo`.
    fn branch_files(&self, repo: &str, branch: &str) -> BTreeMap<String, String> {
        let state = self.github.state();
        let repo = &state.repositories[&format!("{OWNER}/{repo}")];
        let Some(tree) = repo
            .refs
            .get(&format!("refs/heads/{branch}"))
            .and_then(|sha| repo.commits.get(sha))
            .and_then(|commit| commit["tree"]["sha"].as_str())
            .and_then(|tree| repo.trees.get(tree))
            .and_then(serde_json::Value::as_array)
        else {
            return BTreeMap::new();
        };
        tree.iter()
            .filter_map(|entry| {
                let path = entry["path"].as_str()?;
                let blob = repo.blobs.get(entry["sha"].as_str()?)?;
                Some((path.to_owned(), blob.clone()))
            })
            .collect()
    }

    /// Sets every watch row of `kind` (0 catalog, 1 advisory, 2 ref, 3 tag,
    /// 4 image) to `max_age_ms`, as if no dependent watched it.
    fn unwatch(&self, kind: i64) {
        let conn = rusqlite::Connection::open(&self.cache_path).unwrap();
        conn.execute("UPDATE fleet_watch SET max_age_ms=0 WHERE kind=?1", [kind])
            .unwrap();
    }

    /// Pushes `repo`'s files with its config active: a lockfile-shaped
    /// repository is report-only otherwise, which pins no digest.
    fn activate(&self, repo: &Repo) {
        let mut files = repo.files(&self.world.lock().unwrap());
        let config = files["patchula.pkl"].replace("\n  active = false", "");
        files.insert("patchula.pkl".into(), config);
        self.github.seed_files_on(
            &repo.name,
            "main",
            &format!("{}-active", repo.head()),
            &files,
            vec![],
        );
    }

    /// The head branches of the Count's open PRs on `repo`.
    fn open_pulls(&self, repo: &str) -> BTreeSet<String> {
        let state = self.github.state();
        state.repositories[&format!("{OWNER}/{repo}")]
            .prs
            .values()
            .filter(|pr| pr["state"] == "open" && pr["user"]["login"] == BOT)
            .filter_map(|pr| pr["head"]["ref"].as_str().map(str::to_owned))
            .collect()
    }
}

/// A watch row: `(scope, content, failures, poll_at, observed_at)`.
type Row = (String, Option<String>, i64, i64, Option<i64>);

fn transcripts() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv")
}

/// The requests a sweep sent for its repositories: all but its own
/// discovery of the installations and their repositories.
fn of_repositories(sent: Vec<Sent>) -> Vec<Sent> {
    sent.into_iter()
        .filter(|s| {
            !matches!(
                s.path.as_str(),
                "/app/installations" | "/installation/repositories"
            )
        })
        .collect()
}

fn count(sent: &[Sent], host: &str) -> usize {
    sent.iter().filter(|s| s.host == host).count()
}

/// A publish two repositories read is polled once for both, and the next
/// sweep's runs read it from the store with no registry request. They sit
/// in two installations, whose batches run one after the other, so the
/// requests do not depend on how two runs in one batch interleave.
#[tokio::test(start_paused = true)]
async fn a_publish_is_polled_once_and_runs_read_it_from_the_store() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let repos = [
        repo("a", 1, 0, &[(pad, "1.0.0")]),
        repo("b", 2, 0, &[(pad, "1.0.0")]),
    ];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    assert_eq!(count(&h.sent(), "registry.npmjs.org"), 1);
    // A prerelease nobody follows: the catalog changes, the answers don't.
    h.at(start() + HOUR_MS / 2);
    {
        let mut world = h.world.lock().unwrap();
        let mut pre = npm("x", &["1.1.0-beta.1"]).versions.remove(0);
        pre.prerelease = true;
        pre.published = h.now;
        world.packages[pad].versions.push(pre);
    }
    h.at(start() + HOUR_MS);
    let tick = h.poll().await;
    let sent = h.sent();
    assert_eq!(
        sent.iter()
            .filter(|s| s.host == "registry.npmjs.org")
            .map(|s| s.path.as_str())
            .collect::<Vec<_>>(),
        ["/left-pad"],
        "one read for both repositories"
    );
    assert_eq!(tick.polls[&patchula_cache::watch::Kind::Catalog], 1);
    assert_eq!(tick.changed, 1, "the poller saw the prerelease");
    h.sweep().await;
    let sent = h.sent();
    assert_eq!(count(&sent, "registry.npmjs.org"), 0, "{sent:?}");
    assert_eq!(count(&sent, "api.osv.dev"), 0, "{sent:?}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// With the poller stopped, a row past its bound is read through by the
/// run, which then answers with the new release.
#[tokio::test(start_paused = true)]
async fn a_row_past_its_bound_is_read_through_by_the_run() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let repos = [repo("a", 1, 0, &[(pad, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    h.sent();
    h.at(start() + 90 * 60_000);
    {
        let mut world = h.world.lock().unwrap();
        let mut release = npm("x", &["1.1.0"]).versions.remove(0);
        release.published = h.now;
        world.packages[pad].versions.push(release);
    }
    h.at(start() + 2 * HOUR_MS);
    h.sweep().await;
    let sent = h.sent();
    assert!(count(&sent, "registry.npmjs.org") >= 1, "{sent:?}");
    let pulls = h.open_pulls("a");
    assert!(
        pulls.iter().any(|branch| branch.contains("left-pad")),
        "{pulls:?}"
    );
    patchula_testkit::transcripts::check(&transcripts());
}

/// Public rows are polled with no credential and no operator entry, even
/// for an installation with entries of its own; a mirrored installation's
/// scoped row is polled through its own mirror, and only once.
#[tokio::test(start_paused = true)]
async fn public_rows_poll_anonymously_and_scoped_rows_through_their_installation() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let repos = [
        repo("a", 1, 0, &[(pad, "1.0.0")]),
        repo("b", 2, 0, &[(pad, "1.0.0")]),
    ];
    let registries = format!(
        "registries {{\n  [\"https://{}/\"] {{\n    mirrorOf = \"https://registry.npmjs.org\"\n    allowedInstallations {{ 2 }}\n  }}\n  [\"https://pypi-mirror.example/\"] {{\n    mirrorOf = \"https://pypi.org\"\n    allowedInstallations {{ 1 }}\n  }}\n}}",
        world::NPM_MIRROR
    );
    let mut h = Harness::new(world, &repos, &registries).await;
    h.sweep().await;
    h.sent();
    h.at(start() + HOUR_MS);
    h.poll().await;
    let sent = h.sent();
    let npm: Vec<&Sent> = sent
        .iter()
        .filter(|s| s.host == "registry.npmjs.org")
        .collect();
    assert_eq!(npm.len(), 1, "{sent:?}");
    assert!(!npm[0].credential);
    assert_eq!(count(&sent, world::NPM_MIRROR), 1, "{sent:?}");
    let scopes: Vec<String> = h.rows(0).into_iter().map(|row| row.0).collect();
    assert_eq!(scopes.len(), 2);
    assert_eq!(scopes[0], "", "the public row");
    assert!(scopes[1].starts_with("2:"), "{scopes:?}");
    // The sweep after reads both installations' catalogs from the store.
    h.sweep().await;
    let sent = h.sent();
    assert_eq!(count(&sent, "registry.npmjs.org"), 0, "{sent:?}");
    assert_eq!(count(&sent, world::NPM_MIRROR), 0, "{sent:?}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// An OSV query both installations' repositories ask is one public row,
/// polled in one batch; their runs inside the window ask OSV nothing.
#[tokio::test(start_paused = true)]
async fn an_advisory_listing_is_polled_once_for_both_installations() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    world.advisories.push(Advisory {
        id: "GHSA-0000-0000-0001".into(),
        package: "left-pad".into(),
        fixed: "2.0.0".into(),
        modified: start() - HOUR_MS,
    });
    let repos = [
        repo("a", 1, 0, &[(pad, "1.0.0")]),
        repo("b", 2, 0, &[(pad, "1.0.0")]),
    ];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    h.sent();
    assert_eq!(h.rows(1).len(), 1, "one public advisory row");
    h.at(start() + HOUR_MS);
    let tick = h.poll().await;
    assert_eq!(tick.polls[&patchula_cache::watch::Kind::Advisory], 1);
    let sent = h.sent();
    let osv: Vec<&str> = sent
        .iter()
        .filter(|s| s.host == "api.osv.dev")
        .map(|s| s.path.as_str())
        .collect();
    assert_eq!(osv, ["/v1/querybatch"]);
    h.sweep().await;
    let sent = h.sent();
    assert_eq!(count(&sent, "api.osv.dev"), 0, "{sent:?}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// A failing poll keeps the row's content and backs off from a minute,
/// doubling, up to the row's bound.
#[tokio::test(start_paused = true)]
async fn a_failing_poll_keeps_the_content_and_backs_off_to_the_bound() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let repos = [repo("a", 1, 0, &[(pad, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    let (_, content, ..) = h.rows(1).remove(0);
    assert!(content.is_some());
    h.world.lock().unwrap().osv_down = true;
    let mut at = start() + HOUR_MS;
    let mut gaps = Vec::new();
    for failures in 1..=8 {
        h.at(at);
        h.poll().await;
        let (_, kept, seen, poll_at, _) = h.rows(1).remove(0);
        assert_eq!(kept, content, "the old content stands");
        assert_eq!(seen, failures);
        gaps.push((poll_at - at) / 60_000);
        at = poll_at;
    }
    assert_eq!(gaps, [1, 2, 4, 8, 16, 32, 60, 60]);
    // OSV answers again: the next poll observes and resets the count.
    h.world.lock().unwrap().osv_down = false;
    h.at(at);
    h.poll().await;
    let (_, _, failures, poll_at, observed) = h.rows(1).remove(0);
    assert_eq!((failures, observed), (0, Some(at)));
    assert!(
        poll_at > at && poll_at <= at + HOUR_MS,
        "the next slot of its phase"
    );
    patchula_testkit::transcripts::check(&transcripts());
}

/// A release deprecated after the poller's last read is not written: the
/// write reads its catalog live first, finds it changed, writes and settles
/// nothing, and the repository runs again at once. The rerun reads the
/// catalog live in its lookup, so it has nothing left to re-read, settles
/// the deprecation and writes no PR.
#[tokio::test(start_paused = true)]
async fn a_release_deprecated_after_the_last_poll_is_not_written() {
    let _turn = TURN.lock().await;
    let mut h = deprecated_after_the_last_poll(false).await;
    let rechecked = patchula_engine::rechecked();
    assert_eq!(h.requeued().await, 1, "the stale repository runs again");
    assert_eq!(patchula_engine::rechecked(), rechecked, "nothing re-read");
    let sent = h.sent();
    assert_eq!(
        count(&sent, "registry.npmjs.org"),
        1,
        "the lookup's live read"
    );
    assert!(h.open_pulls("a").is_empty(), "{:?}", h.open_pulls("a"));
    // Settled: nothing is left to run again.
    assert_eq!(h.requeued().await, 0);
    patchula_testkit::transcripts::check(&transcripts());
}

/// The same, when the fresh view cannot be stored: the write still compares
/// the catalog it read.
#[tokio::test(start_paused = true)]
async fn a_failed_store_does_not_skip_the_live_check() {
    let _turn = TURN.lock().await;
    let _h = deprecated_after_the_last_poll(true).await;
    patchula_testkit::transcripts::check(&transcripts());
}

/// Polls a release, deprecates it, and sweeps; with `broken_store`, every
/// `catalog` state write fails from the sweep on. The sweep's run reads the
/// catalog live before writing and leaves the repository stale.
async fn deprecated_after_the_last_poll(broken_store: bool) -> Harness {
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let repos = [repo("a", 1, 0, &[(pad, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    h.at(start() + HOUR_MS / 2);
    {
        let mut world = h.world.lock().unwrap();
        let mut release = npm("x", &["1.1.0"]).versions.remove(0);
        release.published = h.now;
        world.packages[pad].versions.push(release);
    }
    h.at(start() + HOUR_MS);
    h.poll().await;
    h.world.lock().unwrap().packages[pad]
        .version_mut("1.1.0")
        .unwrap()
        .deprecated = true;
    if broken_store {
        let conn = rusqlite::Connection::open(&h.cache_path).unwrap();
        for event in ["INSERT", "UPDATE"] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER no_catalog_{event} BEFORE {event} ON state \
                 WHEN NEW.namespace LIKE 'catalog@%' BEGIN SELECT RAISE(ABORT, 'no catalog writes'); END;"
            ))
            .unwrap();
        }
    }
    h.sent();
    let rechecked = patchula_engine::rechecked();
    h.sweep().await;
    assert_eq!(patchula_engine::rechecked() - rechecked, 1);
    let sent = h.sent();
    assert_eq!(count(&sent, "registry.npmjs.org"), 1, "the live read alone");
    assert!(h.open_pulls("a").is_empty(), "{:?}", h.open_pulls("a"));
    assert!(
        !sent
            .iter()
            .any(|s| s.host == "api.github.com" && s.path.contains("/issues")),
        "no dashboard write: {sent:?}"
    );
    h
}

/// A newer release the re-read finds means no PR at the stale version: the
/// run proposes `pkg-1` 4.3.1 from the polled view, the live read before
/// the write lists 4.3.2, and the run writes nothing. The rerun writes the
/// PR at 4.3.2, as a cold run would.
#[tokio::test(start_paused = true)]
async fn a_release_published_after_the_last_poll_is_written_at_the_new_version() {
    assert_eq!(released_after_the_last_poll(0).await, "4.3.2");
}

/// The same with a release-age wait: the rerun holds 4.3.2 back, so its
/// row lists it held back and the PR stays at 4.3.1.
#[tokio::test(start_paused = true)]
async fn a_release_held_back_after_the_last_poll_is_settled_held_back() {
    assert_eq!(released_after_the_last_poll(24).await, "4.3.1");
}

/// Publishes `pkg-1` 4.3.1 (two days old) for a repository that waits
/// `wait` hours, polls it, publishes 4.3.2 and sweeps: the sweep's run
/// reads the catalog again before writing, finds 4.3.2 and writes nothing.
/// Returns the version the rerun's PR names.
async fn released_after_the_last_poll(wait: u32) -> &'static str {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pkg = world.add(npm("pkg-1", &["4.3.0"]));
    let repos = [repo("a", 1, wait, &[(pkg, "4.3.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    let publish = |h: &Harness, version: &str, published: i64| {
        let mut world = h.world.lock().unwrap();
        let mut release = npm("x", &[version]).versions.remove(0);
        release.published = published;
        world.packages[pkg].versions.push(release);
    };
    // Due for a poll by then, whatever the wait.
    h.at(start() + 23 * HOUR_MS);
    publish(&h, "4.3.1", start() - 48 * HOUR_MS);
    h.poll().await;
    publish(&h, "4.3.2", h.now);
    let rechecked = patchula_engine::rechecked();
    h.sweep().await;
    assert_eq!(patchula_engine::rechecked() - rechecked, 1);
    assert!(h.open_pulls("a").is_empty(), "{:?}", h.open_pulls("a"));
    assert_eq!(h.requeued().await, 1, "the stale repository runs again");
    assert_eq!(
        patchula_engine::rechecked() - rechecked,
        1,
        "nothing re-read"
    );
    let titles: Vec<String> = h.github.state().repositories[&format!("{OWNER}/a")]
        .prs
        .values()
        .filter(|pr| pr["state"] == "open")
        .filter_map(|pr| pr["title"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(titles.len(), 1, "{titles:?}");
    assert_eq!(h.requeued().await, 0, "settled");
    patchula_testkit::transcripts::check(&transcripts());
    ["4.3.1", "4.3.2"]
        .into_iter()
        .find(|version| titles[0].contains(version))
        .unwrap_or_else(|| panic!("{titles:?}"))
}

/// Updating one PR reads only its own catalog again: an unchanged PR
/// beside it sends nothing.
#[tokio::test(start_paused = true)]
async fn a_pr_update_reads_only_the_written_catalogs_again() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let x = world.add(npm("pkg-x", &["1.0.0", "1.1.0"]));
    let y = world.add(npm("pkg-y", &["1.0.0", "1.1.0"]));
    let repos = [repo("a", 1, 0, &[(x, "1.0.0"), (y, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    assert_eq!(h.open_pulls("a").len(), 2, "{:?}", h.open_pulls("a"));
    h.at(start() + HOUR_MS / 2);
    {
        let mut world = h.world.lock().unwrap();
        let mut release = npm("x", &["1.2.0"]).versions.remove(0);
        release.published = h.now;
        world.packages[x].versions.push(release);
    }
    h.at(start() + HOUR_MS);
    h.poll().await;
    h.sent();
    let rechecked = patchula_engine::rechecked();
    h.sweep().await;
    assert_eq!(patchula_engine::rechecked() - rechecked, 1);
    let sent = h.sent();
    let npm: Vec<&str> = sent
        .iter()
        .filter(|s| s.host == "registry.npmjs.org")
        .map(|s| s.path.as_str())
        .collect();
    assert_eq!(npm, ["/pkg-x"]);
    patchula_testkit::transcripts::check(&transcripts());
}

/// A batch target is read live before the batch is written: one deprecated
/// after the last poll leaves the run stale, and the rerun, which reads the
/// catalog live, holds the batch on the deprecated target. Without the
/// deprecation, the same steps write the batch.
#[tokio::test(start_paused = true)]
async fn a_batch_target_deprecated_after_the_last_poll_is_not_written() {
    let _turn = TURN.lock().await;
    let (written, _control) = batch_after_the_last_poll(false).await;
    assert!(written, "the batch is written");
    let (written, _held) = batch_after_the_last_poll(true).await;
    assert!(!written, "the batch is held");
    patchula_testkit::transcripts::check(&transcripts());
}

/// Opens a PR for `left-pad` 1.1.0, polls, ticks the PR's batch box (its
/// delivery lost) and, when `deprecate`, deprecates 1.1.0; then probes,
/// which sees the PR moved, sweeps, and runs what the sweep left stale. Whether a batch PR is open
/// after, and the harness, kept until the caller checks the transcript.
async fn batch_after_the_last_poll(deprecate: bool) -> (bool, Harness) {
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0", "1.1.0"]));
    let repos = [repo("a", 1, 0, &[(pad, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    assert_eq!(h.open_pulls("a").len(), 1, "{:?}", h.open_pulls("a"));
    h.at(start() + 7 * HOUR_MS);
    h.poll().await;
    {
        let mut state = h.github.state();
        let pr = state
            .repositories
            .get_mut(&format!("{OWNER}/a"))
            .unwrap()
            .prs
            .values_mut()
            .find(|pr| pr["state"] == "open")
            .unwrap();
        let body = pr["body"].as_str().unwrap().to_owned();
        let line = body
            .lines()
            .find(|line| line.contains("patchula-batch-add"))
            .expect("the PR offers the batch box")
            .to_owned();
        pr["body"] = serde_json::json!(body.replace(&line, &line.replacen("- [ ]", "- [x]", 1)));
        pr["updated_at"] = serde_json::json!("2027-01-04T07:00:00Z");
    }
    if deprecate {
        h.world.lock().unwrap().packages[pad]
            .version_mut("1.1.0")
            .unwrap()
            .deprecated = true;
    }
    let rechecked = patchula_engine::rechecked();
    // The run that opened the PR wrote, so the probe runs it to read what
    // it left, ticked box included.
    assert_eq!(h.probe().await.different, 1);
    for batch in h.server.drain(&h.settings).await.unwrap() {
        assert!(!batch.failed, "{batch:?}");
    }
    assert_eq!(patchula_engine::rechecked() - rechecked, 1);
    assert_eq!(h.requeued().await, usize::from(deprecate));
    assert_eq!(h.requeued().await, 0, "settled");
    let batched = h.open_pulls("a").contains("patchula/batch");
    (batched, h)
}

/// A repository that starts reading a catalog a slower reader keeps is held
/// to its own bound: the row's covers only dependents already settled.
/// A 24-hour-wait repository settles `left-pad` first; a zero-wait one in
/// another installation, served nothing before, reads it through once the
/// row is older than `pollSecs`, and proposes the release.
#[tokio::test(start_paused = true)]
async fn a_new_reader_is_held_to_its_own_bound() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let repos = [
        repo("slow", 1, 24, &[(pad, "1.0.0")]),
        repo("fast", 2, 0, &[(pad, "1.0.0")]),
    ];
    let mut h = Harness::new(world, &repos, "").await;
    // Only the slow repository's installation runs at first.
    h.settings.server.allowed_installations = vec![1];
    h.sweep().await;
    h.settings.server.allowed_installations = Vec::new();
    h.at(start() + HOUR_MS);
    {
        let mut world = h.world.lock().unwrap();
        let mut release = npm("x", &["1.1.0"]).versions.remove(0);
        release.published = h.now;
        world.packages[pad].versions.push(release);
    }
    h.at(start() + 2 * HOUR_MS);
    h.sent();
    h.sweep().await;
    let sent = h.sent();
    assert!(count(&sent, "registry.npmjs.org") >= 1, "{sent:?}");
    let pulls = h.open_pulls("fast");
    assert!(
        pulls.iter().any(|branch| branch.contains("left-pad")),
        "{pulls:?}"
    );
    patchula_testkit::transcripts::check(&transcripts());
}

/// The open PRs the public record published for `repo`.
async fn published(h: &Harness, repo: &str) -> Vec<serde_json::Value> {
    let row = h
        .server
        .cache()
        .repository(&format!("{OWNER}/{repo}"))
        .await
        .unwrap()
        .unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&row.snapshot.unwrap()).unwrap();
    snapshot["pullRequests"].as_array().unwrap().clone()
}

/// The public record publishes the open PRs each run left, without listing
/// or reading them again: through a run that opens, one that updates, one
/// that closes, a PR a person merged, a draft, failing checks and a
/// repository without PRs. Every run here passes the record differential,
/// which compares that view with the old listing and per-PR reads.
#[tokio::test(start_paused = true)]
async fn the_public_record_reads_no_pull_request_the_run_already_knows() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0", "1.1.0"]));
    let cat = world.add(npm("cat", &["2.0.0", "2.1.0"]));
    let dog = world.add(npm("dog", &["3.0.0", "3.1.0"]));
    let mut repos = [
        repo("a", 1, 0, &[(pad, "1.0.0"), (cat, "2.0.0"), (dog, "3.0.0")]),
        repo("b", 1, 0, &[(pad, "1.1.0")]),
    ];
    let mut h = Harness::new(world, &repos, "").await;
    let record_reads = |sent: &[Sent]| -> Vec<String> {
        sent.iter()
            .filter(|s| s.site == Some("record") && s.path.contains("/pulls"))
            .map(|s| s.path.clone())
            .collect()
    };
    // A run that opens a PR per dependency; b is up to date.
    h.sweep().await;
    assert_eq!(h.open_pulls("a").len(), 3);
    assert_eq!(record_reads(&h.sent()), Vec::<String>::new());
    assert_eq!(published(&h, "a").await.len(), 3);
    assert_eq!(published(&h, "b").await, Vec::<serde_json::Value>::new());
    // A person merges one PR, marks one a draft and fails another's checks.
    let merged = {
        let mut state = h.github.state();
        let prs = &mut state
            .repositories
            .get_mut(&format!("{OWNER}/a"))
            .unwrap()
            .prs;
        let number = |prs: &BTreeMap<u64, serde_json::Value>, dep: &str| {
            *prs.iter()
                .find(|(_, pr)| pr["head"]["ref"].as_str().unwrap().contains(dep))
                .unwrap()
                .0
        };
        let (cat, dog) = (number(prs, "cat"), number(prs, "dog"));
        let merged = prs.get_mut(&cat).unwrap();
        merged["state"] = serde_json::json!("closed");
        merged["merged_at"] = serde_json::json!(START);
        prs.get_mut(&dog).unwrap()["draft"] = serde_json::json!(true);
        let pad = number(prs, "left-pad");
        prs.get_mut(&pad).unwrap()["mergeable_state"] = serde_json::json!("unstable");
        cat
    };
    // The probe finds the merged PR gone and runs the repository.
    h.at(start() + 7 * HOUR_MS);
    h.probe().await;
    h.sweep().await;
    assert_eq!(record_reads(&h.sent()), Vec::<String>::new());
    let pulls = published(&h, "a").await;
    assert!(
        pulls.iter().all(|pr| pr["number"] != merged),
        "the merged PR is gone: {pulls:#?}"
    );
    assert!(pulls.iter().any(|pr| pr["draft"] == true));
    assert!(pulls.iter().any(|pr| pr["mergeableState"] == "unstable"));
    // A release updates the left-pad PR.
    {
        let mut world = h.world.lock().unwrap();
        let mut release = npm("x", &["1.2.0"]).versions.remove(0);
        release.published = start() + 7 * HOUR_MS;
        world.packages[pad].versions.push(release);
    }
    h.at(start() + 14 * HOUR_MS);
    h.poll().await;
    h.sweep().await;
    assert_eq!(record_reads(&h.sent()), Vec::<String>::new());
    assert!(
        published(&h, "a")
            .await
            .iter()
            .any(|pr| pr["title"].as_str().unwrap().contains("1.2.0"))
    );
    // A person's push takes dog to 3.1.0: the run closes its PR.
    repos[0].deps.insert(dog, "3.1.0".into());
    repos[0].pushes += 1;
    let files = repos[0].files(&h.world.lock().unwrap());
    h.github
        .seed_files_on(&repos[0].name, "main", &repos[0].head(), &files, vec![]);
    // Its delivery was lost: the probe sees the head move.
    h.at(start() + 21 * HOUR_MS);
    h.probe().await;
    h.sweep().await;
    assert_eq!(record_reads(&h.sent()), Vec::<String>::new());
    let pulls = published(&h, "a").await;
    assert!(
        pulls
            .iter()
            .all(|pr| !pr["branch"].as_str().unwrap().contains("dog")),
        "{pulls:#?}"
    );
    assert_eq!(pulls.len(), h.open_pulls("a").len());
    patchula_testkit::transcripts::check(&transcripts());
}

/// Through the real timer: a release a closed window holds is planned and
/// held; the window's opening is the repository's due time, the timer
/// queues it, its replay finds the plan unheld, and the run writes the PR.
#[tokio::test(start_paused = true)]
async fn the_timer_runs_a_held_plan_at_its_window_opening() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0", "1.1.0"]));
    let mut a = repo("a", 1, 0, &[(pad, "1.0.0")]);
    a.extra.1 = "\n  windows { new { cron { \"0 3 * * *\" }\n zone = \"UTC\" } }".into();
    let h = Harness::new(world, &[a], "").await;
    h.tick().await;
    assert!(h.open_pulls("a").is_empty(), "held by the window");
    let mut h = h;
    h.at(start() + HOUR_MS);
    h.poll().await;
    h.tick().await;
    assert!(h.open_pulls("a").is_empty(), "still closed");
    h.at(start() + 3 * HOUR_MS);
    h.poll().await;
    let tick = h.server.tick(&h.settings).await.unwrap();
    assert_eq!(tick.due, 1, "the opening is due");
    for batch in h.server.drain(&h.settings).await.unwrap() {
        assert!(!batch.failed, "{batch:?}");
    }
    assert_eq!(h.open_pulls("a").len(), 1, "the window's PR is written");
    patchula_testkit::transcripts::check(&transcripts());
}

/// Through the real timer: `prs.perHour` admits one of two updates; the
/// rollover an hour after its PR is the repository's due time, the timer
/// queues it, and the run writes the second PR.
#[tokio::test(start_paused = true)]
async fn the_timer_runs_a_per_hour_hold_at_its_rollover() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0", "1.1.0"]));
    let dog = world.add(npm("dog", &["3.0.0", "3.1.0"]));
    let mut a = repo("a", 1, 0, &[(pad, "1.0.0"), (dog, "3.0.0")]);
    a.extra.0 = "\n  perHour = 1".into();
    let mut h = Harness::new(world, &[a], "").await;
    h.tick().await;
    assert_eq!(h.open_pulls("a").len(), 1, "one PR an hour");
    h.at(start() + HOUR_MS + 1);
    h.poll().await;
    let tick = h.server.tick(&h.settings).await.unwrap();
    assert_eq!(tick.due, 1, "the rollover is due");
    for batch in h.server.drain(&h.settings).await.unwrap() {
        assert!(!batch.failed, "{batch:?}");
    }
    assert_eq!(h.open_pulls("a").len(), 2, "the held update is written");
    patchula_testkit::transcripts::check(&transcripts());
}

/// A push whose delivery was lost is found by the catch-up probe: a run
/// that wrote nothing leaves an observation the probe matches, and once a
/// person pushes, the probe's next look differs and runs the repository,
/// which settles the new head.
#[tokio::test(start_paused = true)]
async fn the_probe_runs_a_repository_whose_push_was_lost() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let mut repos = [repo("a", 1, 0, &[(pad, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    let name = repos[0].name.clone();
    let head = |h: &Harness| {
        let cache = h.server.cache().clone();
        let name = name.clone();
        async move { cache.settled(1, &name).await.unwrap().unwrap().head }
    };
    assert_eq!(head(&h).await, Some(repos[0].head()));
    // Branches that only contain the prefix are not his: the probe asks
    // for the prefix's directory, so they never read as new branches.
    {
        let mut state = h.github.state();
        let repo = state.repositories.get_mut(&name).unwrap();
        let tip = repos[0].head();
        for branch in ["fix/patchula/a", "fix/patchula/b"] {
            repo.refs
                .insert(format!("refs/heads/{branch}"), tip.clone());
        }
    }
    h.at(start() + HOUR_MS);
    let tick = h.probe().await;
    assert_eq!((tick.same, tick.different), (1, 0), "{tick:?}");
    // A person pushes; GitHub never delivers it.
    repos[0].pushes += 1;
    let files = repos[0].files(&h.world.lock().unwrap());
    h.github
        .seed_files_on(&repos[0].name, "main", &repos[0].head(), &files, vec![]);
    // Not due yet: the probe looks again an interval after it matched.
    h.at(start() + HOUR_MS + HOUR_MS / 2);
    assert_eq!(h.probe().await.queries, 0);
    h.at(start() + 2 * HOUR_MS + 1);
    let tick = h.probe().await;
    assert_eq!((tick.same, tick.different), (0, 1), "{tick:?}");
    for batch in h.server.drain(&h.settings).await.unwrap() {
        assert!(!batch.failed, "{batch:?}");
    }
    assert_eq!(head(&h).await, Some(repos[0].head()));
    patchula_testkit::transcripts::check(&transcripts());
}

/// A repository with an open pull request of his probes the same once a
/// run has observed it: the probe reads that pull request on its branch
/// as the run's inventory did, so it never queues another run.
#[tokio::test(start_paused = true)]
async fn the_probe_matches_a_repository_with_an_open_pull_request() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let x = world.add(npm("pkg-x", &["1.0.0", "1.1.0"]));
    let repos = [repo("a", 1, 0, &[(x, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    // The run that opened the pull request left no observation, so the
    // first probe runs it once more to read what it left.
    h.at(start() + HOUR_MS);
    h.probe().await;
    for batch in h.server.drain(&h.settings).await.unwrap() {
        assert!(!batch.failed, "{batch:?}");
    }
    let open = h.github.state().repositories[&format!("{OWNER}/a")]
        .prs
        .values()
        .filter(|pr| pr["state"] == "open")
        .count();
    assert_eq!(open, 1);
    h.at(start() + 3 * HOUR_MS);
    let tick = h.probe().await;
    assert_eq!((tick.same, tick.different), (1, 0), "{tick:?}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// A full run with nothing to change sends the inventory and the public
/// record's visibility read: the scan takes its head from the inventory and
/// every plan restores from its receipt. A check event is answered from the
/// receipts too, so a check on someone else's PR runs nothing and reads no
/// PR.
#[tokio::test(start_paused = true)]
async fn an_unchanged_full_run_sends_only_the_inventory_and_the_visibility_read() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let x = world.add(npm("pkg-x", &["1.0.0", "1.1.0"]));
    let repos = [repo("a", 1, 0, &[(x, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    let ours: Vec<u64> = h.github.state().repositories[&format!("{OWNER}/a")]
        .prs
        .values()
        .filter(|pr| pr["state"] == "open" && pr["user"]["login"] == BOT)
        .filter_map(|pr| pr["number"].as_u64())
        .collect();
    assert_eq!(ours.len(), 1, "{ours:?}");
    h.at(start() + HOUR_MS / 4);
    h.sent();
    h.check("a", ours[0]).await;
    let sent = h.sent();
    let github: Vec<(Option<&str>, &str)> = sent
        .iter()
        .filter(|s| s.host == "api.github.com")
        .map(|s| (s.site, s.path.as_str()))
        .collect();
    assert_eq!(
        github,
        [
            (Some("inventory"), "/graphql"),
            (Some("record"), "/repos/fleet/a"),
        ]
    );
    h.check("a", ours[0] + 100).await;
    let sent = h.sent();
    assert!(!sent.iter().any(|s| s.host == "api.github.com"), "{sent:?}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// A real-shaped repository: an npm dependency, an action pinned by
/// commit, an image tag pinned by digest and a lockfile whose package has
/// an open advisory. Index order: npm, lockfile package, action, image.
fn real_shaped(world: &mut World, name: &str, installation: u64) -> Repo {
    let pad = world
        .index
        .get("left-pad")
        .copied()
        .unwrap_or_else(|| world.add(npm("left-pad", &["1.0.0"])));
    let lock = world.index.get("lock-pkg").copied().unwrap_or_else(|| {
        // No fixed release yet: the advisory stands, and no lockfile
        // change, which needs a lockfile tool, is proposed.
        let mut package = npm("lock-pkg", &["1.0.0"]);
        package.kind = Kind::Lock;
        world.add(package)
    });
    if !world.advisories.iter().any(|a| a.package == "lock-pkg") {
        world.advisories.push(Advisory {
            id: "GHSA-0000-0000-0002".into(),
            package: "lock-pkg".into(),
            fixed: "2.0.0".into(),
            modified: start() - HOUR_MS,
        });
    }
    let commit = world::digest("act-org/checkout@v1.0.0", 40);
    let action = world
        .index
        .get("act-org/checkout")
        .copied()
        .unwrap_or_else(|| {
            world.add(pinned(
                Kind::Action,
                "act-org/checkout",
                &[("1.0.0", &commit)],
            ))
        });
    let image_digest = format!("sha256:{}", world::digest("base/node:20", 64));
    let image =
        world.index.get("base/node").copied().unwrap_or_else(|| {
            world.add(pinned(Kind::Image, "base/node", &[("20", &image_digest)]))
        });
    let mut repo = repo(
        name,
        installation,
        0,
        &[(pad, "1.0.0"), (action, "1.0.0"), (image, "20")],
    );
    repo.shape = Shape::Lockfile;
    repo.locked.insert(lock, "1.0.0".into());
    repo.pins.insert(action, commit);
    repo.pins.insert(image, image_digest);
    repo
}

/// A quiet repository makes no request at all: after a complete run, a
/// replay of a real-shaped repository whose rows are all fresh takes its
/// catalogs, OSV listings, advisory records and digests from the store,
/// and the sweep finishes it without a request of its own.
#[tokio::test(start_paused = true)]
async fn a_quiet_repository_replays_without_a_request() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let repos = [real_shaped(&mut world, "a", 1)];
    let mut h = Harness::new(world, &repos, "").await;
    h.activate(&repos[0]);
    h.sweep().await;
    // The run settled its digests: the action's commit and the image tag.
    assert_eq!(h.rows(2).len() + h.rows(3).len(), 1, "one git row");
    assert_eq!(h.rows(4).len(), 1, "one image row");
    h.sent();
    h.at(start() + 30 * 60_000);
    h.sweep().await;
    let sent = of_repositories(h.sent());
    assert!(
        sent.is_empty(),
        "a quiet repository sends nothing: {sent:?}"
    );
    patchula_testkit::transcripts::check(&transcripts());
}

/// A moved image tag the poller finds makes the next replay not quiet; the
/// full run reads the digest live and writes the live pin. The store's
/// digest only decides that the repository runs: the tag moves again after
/// the poll, and the PR pins the digest the run read, not the stored one.
#[tokio::test(start_paused = true)]
async fn a_moved_digest_runs_the_repository_and_pins_what_the_run_read() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let mut repo = real_shaped(&mut world, "a", 1);
    repo.shape = Shape::Plain;
    repo.locked.clear();
    let image = world.index["base/node"];
    let repos = [repo];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    assert!(h.open_pulls("a").is_empty(), "{:?}", h.open_pulls("a"));
    let mv = |h: &Harness, moves: u32| {
        let digest = crate::fleet::moved_digest(Kind::Image, "base/node", "20", moves);
        h.world.lock().unwrap().packages[image]
            .version_mut("20")
            .unwrap()
            .digest = digest.clone();
        digest
    };
    let polled = mv(&h, 1);
    h.at(start() + HOUR_MS);
    let tick = h.poll().await;
    assert!(tick.changed >= 1, "{tick:?}");
    let live = mv(&h, 2);
    h.sent();
    h.at(start() + HOUR_MS + 5 * 60_000);
    h.sweep().await;
    let sent = h.sent();
    assert!(
        sent.iter().all(|s| !s.replay),
        "the replay reads nothing: {sent:?}"
    );
    assert!(
        sent.iter().any(|s| s.host == world::REGISTRY && !s.replay),
        "the full run reads the digest live: {sent:?}"
    );
    let branch = h
        .open_pulls("a")
        .into_iter()
        .find(|branch| branch.contains("node"))
        .expect("a pin PR");
    let dockerfile = h.branch_files("a", &branch)["Dockerfile"].clone();
    assert!(dockerfile.contains(&live), "{dockerfile}");
    assert!(!dockerfile.contains(&polled), "{dockerfile}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// A row past its bound, or one no dependent watches, makes the replay
/// miss: the repository is not quiet and runs in full, and nothing reads
/// through during the replay.
#[tokio::test(start_paused = true)]
async fn a_stale_or_unwatched_row_runs_the_repository_in_full() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let repos = [real_shaped(&mut world, "a", 1)];
    let mut h = Harness::new(world, &repos, "").await;
    h.activate(&repos[0]);
    h.sweep().await;
    h.sent();
    // No poll: at two hours every row is past its bound.
    h.at(start() + 2 * HOUR_MS);
    h.sweep().await;
    let sent = h.sent();
    assert!(sent.iter().all(|s| !s.replay), "{sent:?}");
    assert!(
        sent.iter().any(|s| s.site == Some("inventory")),
        "the repository ran in full: {sent:?}"
    );
    // Fresh again after that run, then the image row loses its watch.
    h.at(start() + 2 * HOUR_MS + 10 * 60_000);
    h.sweep().await;
    let sent = of_repositories(h.sent());
    assert!(sent.is_empty(), "fresh rows replay quietly: {sent:?}");
    h.unwatch(4);
    h.at(start() + 2 * HOUR_MS + 20 * 60_000);
    h.sweep().await;
    let sent = h.sent();
    assert!(sent.iter().all(|s| !s.replay), "{sent:?}");
    assert!(sent.iter().any(|s| s.site == Some("inventory")), "{sent:?}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// A vulnerable dependency's catalog is settled with the vulnerable bound,
/// `advisoryFreshnessSecs` here since it is shorter than `pollSecs`, and
/// served from the store within it: an advisory and its fix appear, the
/// poller reads both, and the next run serves the catalog from the store,
/// proposes the fix, and reads that catalog live before writing the PR.
#[tokio::test(start_paused = true)]
async fn a_vulnerable_catalog_is_bounded_and_its_fix_pr_reads_live() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let repos = [repo("a", 1, 24, &[(pad, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "http { advisoryFreshnessSecs = 1800 }").await;
    h.sweep().await;
    h.at(start() + 50 * 60_000);
    {
        let mut world = h.world.lock().unwrap();
        let mut fix = npm("x", &["1.0.1"]).versions.remove(0);
        fix.published = h.now - 48 * HOUR_MS;
        world.packages[pad].versions.push(fix);
        world.advisories.push(Advisory {
            id: "GHSA-0000-0000-0003".into(),
            package: "left-pad".into(),
            fixed: "1.0.1".into(),
            modified: h.now,
        });
    }
    h.at(start() + HOUR_MS);
    h.poll().await;
    h.sent();
    h.at(start() + HOUR_MS + 5 * 60_000);
    h.sweep().await;
    let sent = h.sent();
    let npm: Vec<&Sent> = sent
        .iter()
        .filter(|s| s.host == "registry.npmjs.org")
        .collect();
    assert_eq!(npm.len(), 1, "{sent:?}");
    assert_eq!(
        npm[0].site,
        Some("recheck"),
        "the live read before the write"
    );
    let pulls = h.open_pulls("a");
    assert!(pulls.iter().any(|b| b.contains("left-pad")), "{pulls:?}");
    let bound = {
        let conn = rusqlite::Connection::open(&h.cache_path).unwrap();
        conn.query_row("SELECT max_age_ms FROM fleet_watch WHERE kind=0", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(bound, 1_800_000, "the vulnerable bound");
    patchula_testkit::transcripts::check(&transcripts());
}

/// Digest rows read with the installation token stay scoped, one per
/// installation; a public image digest is one row for both, polled once.
#[tokio::test(start_paused = true)]
async fn git_digests_stay_scoped_and_a_public_image_digest_is_shared() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let a = real_shaped(&mut world, "a", 1);
    let b = real_shaped(&mut world, "b", 2);
    let repos = [a, b];
    let mut h = Harness::new(world, &repos, "").await;
    h.activate(&repos[0]);
    h.activate(&repos[1]);
    h.sweep().await;
    let git: Vec<String> = h
        .rows(2)
        .into_iter()
        .chain(h.rows(3))
        .map(|row| row.0)
        .collect();
    assert_eq!(git.len(), 2, "{git:?}");
    assert!(git.iter().any(|scope| scope.starts_with("1:")), "{git:?}");
    assert!(git.iter().any(|scope| scope.starts_with("2:")), "{git:?}");
    let images: Vec<String> = h.rows(4).into_iter().map(|row| row.0).collect();
    assert_eq!(images, [String::new()], "one public image row");
    h.sent();
    h.at(start() + HOUR_MS);
    let tick = h.poll().await;
    assert_eq!(
        tick.polls[&patchula_cache::watch::Kind::Image],
        1,
        "{tick:?}"
    );
    let sent = h.sent();
    assert!(
        sent.iter()
            .filter(|s| s.host == world::REGISTRY)
            .all(|s| !s.credential),
        "{sent:?}"
    );
    patchula_testkit::transcripts::check(&transcripts());
}

/// The replay check fails a replay that reads what no input lists: straight
/// after a complete run, a replay that also reads an unlisted image tag
/// misses the store with every settled row inside its bound.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the replay check")]
async fn the_replay_check_fails_an_unlisted_read() {
    let _turn = TURN.lock().await;
    let mut world = World::default();
    let repos = [real_shaped(&mut world, "a", 1)];
    let h = Harness::new(world, &repos, "").await;
    h.activate(&repos[0]);
    patchula_engine::with_unlisted_replay_read(
        (format!("{}/base/unlisted", world::REGISTRY), "1".into()),
        h.sweep(),
    )
    .await;
}
