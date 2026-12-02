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
    /// A quiet check's replay sent it, which it never may.
    replay: bool,
}

/// Notes every request, then routes it to the scripted hosts.
struct Recorder {
    hosts: Arc<Hosts>,
    sent: Mutex<Vec<Sent>>,
}
impl Transport for Recorder {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        self.sent.lock().unwrap().push(Sent {
            host: request.url().host_str().unwrap_or_default().to_owned(),
            path: request.url().path().to_owned(),
            credential: request.headers().contains_key("authorization"),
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
    /// Each repository, by installation.
    repos: BTreeMap<u64, Vec<String>>,
    /// Repositories whose replay is not quiet after a complete run, each
    /// for a reason its scenario gives: a known vulnerability, whose
    /// catalog only a live read may answer, or a store the scenario broke.
    unquiet: BTreeSet<String>,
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

/// A package of `kind` (an image or an action) with these versions, all
/// published a day before [`START`], each tag at its first digest.
fn tagged(kind: Kind, name: &str, versions: &[&str]) -> Package {
    let mut package = npm(name, versions);
    package.kind = kind;
    for version in &mut package.versions {
        version.digest = crate::fleet::initial_digest(kind, name, &version.version);
    }
    package
}

/// `repo` pinning each image and action package of `world` it declares at
/// its tag's current digest.
fn pinned(mut repo: Repo, world: &World) -> Repo {
    for (index, version) in &repo.deps {
        let package = &world.packages[*index];
        if matches!(package.kind, Kind::Image | Kind::Action) {
            let digest = package
                .version(version)
                .expect("a declared tag")
                .digest
                .clone();
            repo.pins.insert(*index, digest);
        }
    }
    repo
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
        for package in world.packages.iter().filter(|p| p.kind == Kind::Action) {
            github.add_repository(&package.name, false);
            world::publish_action(&github, package);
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
                "amends \"PatchulaSettings.pkl\"\n{registries}\nserver {{\n  coalescingMs = 0\n}}\n"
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
            b"scenario-secret".to_vec(),
            settings.clone(),
        );
        let mut by_installation: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for repo in repos {
            by_installation
                .entry(repo.installation)
                .or_default()
                .push(repo.name.clone());
        }
        Self {
            server,
            github,
            world,
            settings,
            recorder,
            cache_path,
            now,
            repos: by_installation,
            unquiet: BTreeSet::new(),
            _dirs: (settings_dir, cache_dir),
        }
    }

    fn at(&mut self, ms: i64) {
        self.now = ms;
        patchula_cache::clock::freeze(ms);
    }

    /// Queues the sweep, runs the queue dry, and replays what it settled.
    async fn sweep(&self) {
        self.server.sweep(&self.settings).await.unwrap();
        for batch in self.server.drain(&self.settings).await.unwrap() {
            assert!(!batch.failed, "{batch:?}");
        }
        self.replays_are_quiet().await;
    }

    /// Every repository's complete run is followed by a replay under the
    /// refusing transport, which must come out quiet without a request or
    /// a refused read: the run's inputs list everything its answer needs.
    /// The engine's completeness guard fails a replay that reads anything
    /// its inputs miss.
    async fn replays_are_quiet(&self) {
        let sent = self.recorder.sent.lock().unwrap().len();
        let refused = patchula_http::refused();
        for (installation, repos) in &self.repos {
            if !self.settings.installation_allowed(*installation) {
                continue;
            }
            let quiet = self
                .server
                .replay(*installation, repos, &self.settings)
                .await
                .unwrap();
            let expected: BTreeSet<String> = repos
                .iter()
                .filter(|repo| !self.unquiet.contains(*repo))
                .cloned()
                .collect();
            assert_eq!(quiet, expected, "installation {installation}");
        }
        assert_eq!(
            self.recorder.sent.lock().unwrap().len(),
            sent,
            "a replay sends nothing"
        );
        assert_eq!(
            patchula_http::refused(),
            refused,
            "a replay asks for nothing"
        );
    }

    async fn poll(&self) -> Tick {
        self.server.poll(&self.settings).await.unwrap()
    }

    /// The requests sent since the last call, taken.
    fn sent(&self) -> Vec<Sent> {
        std::mem::take(&mut *self.recorder.sent.lock().unwrap())
    }

    /// The watch rows of `kind` (0 catalog, 1 advisory) as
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
    // Vulnerable with no fix yet: the second pass reads the catalog live,
    // which a replay never does, so both run in full on every sweep.
    h.unquiet
        .extend(["a", "b"].map(|name| format!("{OWNER}/{name}")));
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
    assert!(poll_at > at + HOUR_MS * 9 / 10 - 1 && poll_at <= at + HOUR_MS);
    patchula_testkit::transcripts::check(&transcripts());
}

/// A release deprecated after the poller's last read is not written: the
/// write reads its catalog live first and holds the PR.
#[tokio::test(start_paused = true)]
async fn a_release_deprecated_after_the_last_poll_is_not_written() {
    deprecated_after_the_last_poll(false).await;
}

/// The same, when the fresh view cannot be stored: the write still checks
/// the catalog it read.
#[tokio::test(start_paused = true)]
async fn a_failed_store_does_not_skip_the_live_check() {
    deprecated_after_the_last_poll(true).await;
}

/// Polls a release, deprecates it, and sweeps; with `broken_store`, every
/// `catalog` state write fails from the sweep on.
async fn deprecated_after_the_last_poll(broken_store: bool) {
    let _turn = TURN.lock().await;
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
    // The live read stores the deprecated catalog: the replay sees it, and
    // the next sweep runs in full. A store that refuses the view keeps the
    // one the run evaluated, and the replay stays quiet.
    if !broken_store {
        h.unquiet.insert(format!("{OWNER}/a"));
    }
    h.sent();
    let rechecked = patchula_engine::rechecked();
    h.sweep().await;
    assert_eq!(patchula_engine::rechecked() - rechecked, 1);
    let sent = h.sent();
    assert_eq!(count(&sent, "registry.npmjs.org"), 1, "the live read alone");
    assert!(h.open_pulls("a").is_empty(), "{:?}", h.open_pulls("a"));
    patchula_testkit::transcripts::check(&transcripts());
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

/// An approved batch target the run no longer proposes is still read live
/// before the batch is written: one deprecated after the last poll keeps
/// the batch from being written. Without the deprecation, the same steps
/// write the batch.
#[tokio::test(start_paused = true)]
async fn a_batch_target_deprecated_after_the_last_poll_is_not_written() {
    let _turn = TURN.lock().await;
    let (written, _control) = batch_after_the_last_poll(false).await;
    assert!(written, "the batch is written");
    let (written, _held) = batch_after_the_last_poll(true).await;
    assert!(!written, "the batch is held");
    patchula_testkit::transcripts::check(&transcripts());
}

/// Opens a PR for `left-pad` 1.1.0, publishes 1.2.0, polls, ticks the PR's
/// batch box and, when `deprecate`, deprecates 1.1.0; then sweeps. Whether
/// a batch PR is open after, and the harness, kept until the caller checks
/// the transcript.
async fn batch_after_the_last_poll(deprecate: bool) -> (bool, Harness) {
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0", "1.1.0"]));
    let repos = [repo("a", 1, 0, &[(pad, "1.0.0")])];
    let mut h = Harness::new(world, &repos, "").await;
    h.sweep().await;
    assert_eq!(h.open_pulls("a").len(), 1, "{:?}", h.open_pulls("a"));
    h.at(start() + HOUR_MS / 2);
    {
        let mut world = h.world.lock().unwrap();
        let mut release = npm("x", &["1.2.0"]).versions.remove(0);
        release.published = h.now;
        world.packages[pad].versions.push(release);
    }
    h.at(start() + HOUR_MS);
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
    }
    if deprecate {
        h.world.lock().unwrap().packages[pad]
            .version_mut("1.1.0")
            .unwrap()
            .deprecated = true;
        // The write's live read stores the deprecated catalog: the replay
        // sees it, and the next sweep runs in full.
        h.unquiet.insert(format!("{OWNER}/a"));
    }
    h.sweep().await;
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
    // The new reader's run, after the slow one's in the same sweep, stores
    // the catalog with the new release: the slow repository's replay sees
    // it, and it runs in full at the next sweep.
    h.unquiet.insert(format!("{OWNER}/slow"));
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

/// The world and repository the digest scenarios share: npm, an image and
/// an action, each pinned by digest, all current, so nothing is proposed.
/// Returns the world, the repository and the image and action indexes.
fn pinned_world(installation: u64) -> (World, Repo, usize, usize) {
    let mut world = World::default();
    let pad = world.add(npm("left-pad", &["1.0.0"]));
    let image = world.add(tagged(Kind::Image, "img/base", &["1.0.0"]));
    let action = world.add(tagged(
        Kind::Action,
        &format!("{}/setup", world::ACTIONS_OWNER),
        &["1.0.0"],
    ));
    let repo = pinned(
        repo(
            "a",
            installation,
            0,
            &[(pad, "1.0.0"), (image, "1.0.0"), (action, "1.0.0")],
        ),
        &world,
    );
    (world, repo, image, action)
}

/// Moves `index`'s `version` tag to a new digest (the `moves`-th) and
/// returns it.
fn move_tag(h: &Harness, index: usize, version: &str, moves: u32) -> String {
    let mut world = h.world.lock().unwrap();
    let package = &mut world.packages[index];
    let (kind, name) = (package.kind, package.name.clone());
    let digest = crate::fleet::moved_digest(kind, &name, version, moves);
    package.version_mut(version).unwrap().digest = digest.clone();
    if kind == Kind::Action {
        world::publish_action(&h.github, &world.packages[index]);
    }
    digest
}

/// Whether any blob the Count wrote to `repo` holds `text`.
fn written(h: &Harness, repo: &str, text: &str) -> bool {
    let state = h.github.state();
    state.repositories[&format!("{OWNER}/{repo}")]
        .blobs
        .values()
        .any(|blob| blob.contains(text))
}

/// A repository with actions pinned by digest, an image tag pinned by
/// digest and npm dependencies, whose inputs are all fresh, replays with no
/// request at all: the sweep after a poll sends only its discovery, and the
/// replay none.
#[tokio::test(start_paused = true)]
async fn a_quiet_repository_makes_no_request() {
    let _turn = TURN.lock().await;
    let (world, repo, _, _) = pinned_world(1);
    let mut h = Harness::new(world, &[repo], "").await;
    h.sweep().await;
    let watched: usize = [2, 3, 4].iter().map(|kind| h.rows(*kind).len()).sum();
    assert!(watched >= 2, "the image and action digests are watched");
    h.at(start() + HOUR_MS);
    let tick = h.poll().await;
    assert_eq!(tick.polls[&patchula_cache::watch::Kind::Image], 1);
    h.sent();
    let refused = patchula_http::refused();
    h.server.sweep(&h.settings).await.unwrap();
    let batches = h.server.drain(&h.settings).await.unwrap();
    assert!(batches.iter().all(|batch| !batch.failed));
    assert_eq!(
        patchula_http::refused(),
        refused,
        "the replay asked for nothing"
    );
    let sent = h.sent();
    let repository: Vec<&Sent> = sent
        .iter()
        .filter(|s| s.path != "/installation/repositories" && !s.path.starts_with("/app/"))
        .collect();
    assert!(repository.is_empty(), "{repository:?}");
    patchula_testkit::transcripts::check(&transcripts());
}

/// Sweeps `pinned_world`, moves the image tag and polls, so the store holds
/// the moved digest. Returns the harness and the moved digest.
async fn moved_image() -> (Harness, String) {
    let (world, repo, image, _) = pinned_world(1);
    let mut h = Harness::new(world, &[repo], "").await;
    h.sweep().await;
    h.at(start() + HOUR_MS / 2);
    let moved = move_tag(&h, image, "1.0.0", 1);
    h.at(start() + HOUR_MS);
    let tick = h.poll().await;
    assert!(tick.changed >= 1, "the poller saw the move");
    (h, moved)
}

/// An image digest the poller finds moved changes the replay's answer: the
/// next sweep runs the repository in full, which reads the digest live and
/// writes the live pin.
#[tokio::test(start_paused = true)]
async fn a_moved_image_digest_found_by_the_poller_runs_in_full_and_writes_the_live_pin() {
    let _turn = TURN.lock().await;
    let (h, moved) = moved_image().await;
    h.sent();
    h.sweep().await;
    assert!(
        count(&h.sent(), world::REGISTRY) >= 1,
        "the full run reads the digest live"
    );
    assert!(written(&h, "a", &moved), "the moved digest is written");
    patchula_testkit::transcripts::check(&transcripts());
}

/// A pin is written only from a digest the run read live: the store holds
/// the digest the poller saw when the tag moves again, the sweep's replay
/// differs from the stored answer, and the full run writes the live digest,
/// never the stored one.
#[tokio::test(start_paused = true)]
async fn a_stale_stored_digest_is_never_written() {
    let _turn = TURN.lock().await;
    let (mut h, polled) = moved_image().await;
    let image = h.world.lock().unwrap().index["img/base"];
    h.at(start() + HOUR_MS + 60_000);
    let live = move_tag(&h, image, "1.0.0", 2);
    h.sweep().await;
    assert!(written(&h, "a", &live), "the live digest is written");
    assert!(!written(&h, "a", &polled), "the stored digest is not");
    patchula_testkit::transcripts::check(&transcripts());
}

/// With the poller stopped, a digest, catalog and OSV row past their bound
/// make the repository run in full at the next sweep, and the replay reads
/// none of them through.
#[tokio::test(start_paused = true)]
async fn an_input_past_its_bound_runs_in_full_without_a_read_through() {
    let _turn = TURN.lock().await;
    let (world, repo, _, _) = pinned_world(1);
    let mut h = Harness::new(world, &[repo], "").await;
    h.sweep().await;
    h.at(start() + 2 * HOUR_MS);
    h.sent();
    h.sweep().await;
    let sent = h.sent();
    assert!(sent.iter().all(|s| !s.replay), "{sent:?}");
    assert!(
        count(&sent, world::REGISTRY) >= 1,
        "the full run reads the digest: {sent:?}"
    );
    assert!(
        count(&sent, "registry.npmjs.org") >= 1,
        "and the catalog: {sent:?}"
    );
    patchula_testkit::transcripts::check(&transcripts());
}

/// An input the poller does not watch (here OSV queries, with
/// `advisoryFreshnessSecs` at 0) never stands in a replay: the repository
/// runs in full at every sweep, and the replay reads nothing through.
#[tokio::test(start_paused = true)]
async fn an_unwatched_input_runs_in_full_without_a_read_through() {
    let _turn = TURN.lock().await;
    let (world, repo, _, _) = pinned_world(1);
    let mut h = Harness::new(world, &[repo], "http { advisoryFreshnessSecs = 0 }").await;
    h.unquiet.insert(format!("{OWNER}/a"));
    h.sweep().await;
    assert_eq!(h.rows(1)[0].3, patchula_cache::watch::NEVER, "never polled");
    h.at(start() + 10 * 60_000);
    h.sent();
    h.sweep().await;
    let sent = h.sent();
    assert!(sent.iter().all(|s| !s.replay), "{sent:?}");
    assert!(
        count(&sent, "api.osv.dev") >= 1,
        "the full run asks OSV: {sent:?}"
    );
    patchula_testkit::transcripts::check(&transcripts());
}

/// Digest rows read with an installation's token stay scoped to it: each
/// installation has its own row for the same action ref, polled through
/// its own engine, while the public image digest is one row polled once
/// with no credential and shared. Both replays are quiet afterwards.
#[tokio::test(start_paused = true)]
async fn digest_rows_read_with_a_token_stay_scoped_and_public_images_are_shared() {
    let _turn = TURN.lock().await;
    let (world, first, _, _) = pinned_world(1);
    let mut second = first.clone();
    second.name = format!("{OWNER}/b");
    second.installation = 2;
    let mut h = Harness::new(world, &[first, second], "").await;
    h.sweep().await;
    let refs = h.rows(2);
    assert_eq!(refs.len(), 2, "one action row per installation: {refs:?}");
    assert!(
        refs[0].0.starts_with("1:") && refs[1].0.starts_with("2:"),
        "{refs:?}"
    );
    let images = h.rows(4);
    assert_eq!(images.len(), 1, "one image row: {images:?}");
    assert_eq!(images[0].0, "", "public");
    h.at(start() + HOUR_MS);
    h.sent();
    let tick = h.poll().await;
    assert_eq!(tick.polls[&patchula_cache::watch::Kind::Ref], 2);
    assert_eq!(tick.polls[&patchula_cache::watch::Kind::Image], 1);
    let sent = h.sent();
    let registry: Vec<&Sent> = sent.iter().filter(|s| s.host == world::REGISTRY).collect();
    assert!(
        !registry.is_empty() && registry.iter().all(|s| !s.credential),
        "{registry:?}"
    );
    h.sweep().await;
    let sent = h.sent();
    assert_eq!(count(&sent, world::REGISTRY), 0, "{sent:?}");
    patchula_testkit::transcripts::check(&transcripts());
}
