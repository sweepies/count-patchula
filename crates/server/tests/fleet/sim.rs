//! The simulation: a fleet, its scripted upstreams and today's server
//! runtime, walked through simulated days on a frozen wall clock and
//! Tokio's paused clock. Every simulated hour, and after every event, an
//! oracle runs a dry run with an empty cache against the upstreams and
//! compares its answer with what the server settled on.
use crate::fleet::{self, Repo, Size};
use crate::rng::{Rng, Zipf};
use crate::world::{self, Advisory, Kind, Version, World};
use patchula_cache::Cache;
use patchula_config::settings::Settings;
use patchula_engine::{Auth, Engine, Options};
use patchula_http::{Exchange, Transport};
use patchula_report::BranchStatus;
use patchula_server::testing::{self, Server};
use patchula_testkit::github::{FakeGitHub, Hosts};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
const BOT: &str = "patchula[bot]";
const SECRET: &[u8] = b"fleet-simulation-secret";
/// Simulated time starts here, a Monday at midnight UTC.
const START: &str = "2027-01-04T00:00:00Z";
/// `FULL_RUN` in `crates/engine/src/sweep.rs`: every repository runs in
/// full at least this often, whatever the quiet check says.
const FULL_RUN_MS: i64 = 6 * HOUR_MS;
/// Time a settle may take after its trigger: batches run on a frozen wall
/// clock, so this only absorbs the minute rounding of event times.
const SLACK_MS: i64 = 5 * 60_000;
/// `prs.concurrent`'s default, which the fleet's configs keep.
const CONCURRENT: usize = 10;

/// The simulation's knobs.
#[derive(Clone, Debug)]
pub struct Config {
    pub size: Size,
    pub days: u32,
    pub seed: u64,
    /// Latency every request is charged on Tokio's paused clock.
    pub latency: Duration,
    /// Installations, counted from the last, that read npm through an
    /// operator mirror; always one fewer than the installations at most,
    /// so a single installation reads npm itself.
    pub mirrors: usize,
}

/// An input change the event schedule makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Event {
    /// A stable release of a package a repository reads.
    Publish,
    /// A prerelease, which no repository follows.
    Prerelease,
    /// A held-back release reaching its repository's `waitHours`.
    Eligible,
    /// The repository's current npm version deprecated.
    Deprecation,
    /// An advisory over a direct npm dependency.
    Advisory,
    /// An advisory over a package only a lockfile names.
    LockAdvisory,
    /// A push the server hears about through its webhook.
    Push,
    /// A push whose webhook never arrived.
    DroppedPush,
    /// An action's version tag moved to another commit.
    ActionTagMove,
    /// An image tag moved to another digest.
    ImageTagMove,
}

impl Event {
    pub const ALL: [Event; 10] = [
        Event::Publish,
        Event::Prerelease,
        Event::Eligible,
        Event::Deprecation,
        Event::Advisory,
        Event::LockAdvisory,
        Event::Push,
        Event::DroppedPush,
        Event::ActionTagMove,
        Event::ImageTagMove,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Event::Publish => "publish",
            Event::Prerelease => "prerelease",
            Event::Eligible => "eligible",
            Event::Deprecation => "deprecation",
            Event::Advisory => "advisory",
            Event::LockAdvisory => "lockfile-advisory",
            Event::Push => "push",
            Event::DroppedPush => "dropped-push",
            Event::ActionTagMove => "action-tag-move",
            Event::ImageTagMove => "image-tag-move",
        }
    }
}

/// The bounds, read from the code and the operator settings: how long a
/// repository's settled answer may differ from the oracle after each kind
/// of input changed.
pub struct Bounds {
    /// The sweep interval `sweepCron` gives.
    pub sweep: i64,
    /// `advisoryFreshnessSecs`.
    pub advisory: i64,
    /// `server.pollSecs`.
    pub poll: i64,
}

impl Bounds {
    fn new(settings: &Settings, start: chrono::DateTime<chrono::Utc>) -> Self {
        let first = testing::sweep_after(settings, start).expect("a sweep schedule");
        let second = testing::sweep_after(settings, first).expect("a sweep schedule");
        Self {
            sweep: (second - first).num_milliseconds(),
            advisory: settings.http.advisory_freshness_secs as i64 * 1000,
            poll: settings.server.poll_secs as i64 * 1000,
        }
    }
    /// How long a catalog every dependent waits `wait` hours on may be
    /// served from the store: `reuse_hours` in
    /// `crates/engine/src/catalogs.rs`, or one poll interval with no wait.
    /// The poll interval is interim: until a changed row wakes its
    /// repositories, what the poller finds waits for the next sweep.
    pub fn catalog_reuse(&self, wait: u32) -> i64 {
        if wait == 0 {
            self.poll
        } else {
            i64::from(wait.saturating_sub(1).clamp(1, 24)) * HOUR_MS
        }
    }
    /// The bound for `event` on a repository waiting `wait` hours.
    pub fn of(&self, event: Event, wait: u32) -> i64 {
        SLACK_MS
            + match event {
                // A catalog is re-read once its reuse window ends, at the
                // next sweep.
                Event::Publish | Event::Prerelease | Event::Deprecation => {
                    self.catalog_reuse(wait) + self.sweep
                }
                // `next_due` makes the repository due; the next sweep runs it.
                Event::Eligible => self.sweep,
                // The OSV listing expires, then the next sweep reads it.
                Event::Advisory | Event::LockAdvisory => self.advisory + self.sweep,
                Event::Push => 0,
                // The quiet check makes no head check: the six-hour full
                // run, at the sweep after it, is what sees the push.
                Event::DroppedPush => FULL_RUN_MS + self.sweep,
                // The poller re-reads a digest within one poll interval,
                // and the next sweep's replay sees the changed answer. Like
                // a no-wait catalog's, the bound is interim: until a changed
                // row wakes its repositories, the change waits for a sweep.
                Event::ActionTagMove | Event::ImageTagMove => self.poll + self.sweep,
            }
    }
    /// The bound table as TSV rows: kind, formula, minutes at each wait.
    pub fn table(&self) -> Vec<[String; 5]> {
        let formula = |event: Event| match event {
            Event::Publish | Event::Prerelease | Event::Deprecation => {
                "reuse_hours(waitHours), or pollSecs with no wait, + sweep + slack"
            }
            Event::Eligible => "sweep + slack",
            Event::Advisory | Event::LockAdvisory => "advisoryFreshnessSecs + sweep + slack",
            Event::Push => "slack",
            Event::DroppedPush => "FULL_RUN (6 h) + sweep + slack",
            Event::ActionTagMove | Event::ImageTagMove => "pollSecs + sweep + slack",
        };
        Event::ALL
            .iter()
            .map(|event| {
                [
                    event.name().to_owned(),
                    formula(*event).to_owned(),
                    minutes(self.of(*event, 0)),
                    minutes(self.of(*event, 2)),
                    minutes(self.of(*event, 24)),
                ]
            })
            .collect()
    }
}

fn minutes(ms: i64) -> String {
    format!("{}", ms / 60_000)
}

/// Counts requests by host while the server, not the oracle, sends them.
struct Counting {
    hosts: Arc<Hosts>,
    on: AtomicBool,
    counts: Mutex<BTreeMap<String, u64>>,
    /// GitHub requests by API, phase and endpoint class.
    github: Mutex<BTreeMap<String, u64>>,
    /// Requests quiet checks sent, by host.
    replay: Mutex<BTreeMap<String, u64>>,
    /// The poller is running, so what is sent is its.
    polling: AtomicBool,
}

/// The endpoint class of a GitHub request, for the breakdown by cause.
fn github_class(request: &reqwest::Request) -> &'static str {
    let path = request.url().path();
    let method = request.method().as_str();
    if path == "/graphql" {
        let body = request
            .body()
            .and_then(|b| b.as_bytes())
            .unwrap_or_default();
        let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let query = value["query"].as_str().unwrap_or_default();
        return if query.contains("FreshTagDigests") {
            "digest:tags"
        } else if query.contains("InventoryQuery") {
            "inventory"
        } else if query.contains("RepositoryHeadQuery") {
            "head"
        } else if query.contains("ClosedPulls") {
            "pr-reads"
        } else if query.starts_with("mutation") {
            "writes"
        } else if query.contains("releases(") {
            "tag-catalogs"
        } else if query.contains("GitObjectID") {
            "files"
        } else {
            "graphql-other"
        };
    }
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        (_, ["app", ..]) => "tokens",
        (_, ["installation", "repositories"]) => "discovery",
        ("GET", ["repos", world::ACTIONS_OWNER, _, "git", "matching-refs", ..])
        | ("GET", ["repos", world::ACTIONS_OWNER, _, "releases" | "tags", ..]) => "tag-catalogs",
        ("GET", ["repos", world::ACTIONS_OWNER, _, "commits" | "git", ..]) => "digest:refs",
        ("GET", ["repos", _, _]) | ("GET", ["repos", _, _, "branches", "main"]) => "head",
        ("GET", ["repos", _, _, "branches"]) => "inventory",
        ("GET", ["repos", _, _, "pulls" | "issues", ..]) => "pr-reads",
        ("GET", ["repos", _, _, "git" | "commits" | "contents", ..]) => "git-reads",
        ("GET", _) => "rest-other",
        _ => "writes",
    }
}

impl Transport for Counting {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        if self.on.load(Ordering::SeqCst) {
            let label = match (
                request.url().host_str().unwrap_or_default(),
                request.url().path(),
            ) {
                ("api.github.com", "/graphql") => "github-graphql".to_owned(),
                ("api.github.com", _) => "github-rest".to_owned(),
                ("registry.npmjs.org", _) => "npm".to_owned(),
                (world::NPM_MIRROR, _) => "npm-mirror".to_owned(),
                (world::REGISTRY, _) => "oci".to_owned(),
                ("api.osv.dev", _) => "osv".to_owned(),
                (host, _) => host.to_owned(),
            };
            if label.starts_with("github") {
                let phase = if self.polling.load(Ordering::SeqCst) {
                    "poller"
                } else if patchula_engine::replaying() {
                    "replay"
                } else {
                    "run"
                };
                let api = if label == "github-graphql" {
                    "graphql"
                } else {
                    "rest"
                };
                let key = format!("{api}\t{phase}\t{}", github_class(&request));
                *self.github.lock().unwrap().entry(key).or_default() += 1;
            }
            if patchula_engine::replaying() {
                *self
                    .replay
                    .lock()
                    .unwrap()
                    .entry(label.clone())
                    .or_default() += 1;
            }
            *self.counts.lock().unwrap().entry(label).or_default() += 1;
        }
        self.hosts.send(request)
    }
}

/// One simulated day's counters.
#[derive(Clone, Debug, Default)]
pub struct Day {
    pub sweeps: usize,
    pub batches: usize,
    /// Repositories the server ran in full, by report row status.
    pub runs: BTreeMap<String, usize>,
    /// Repositories a sweep batch claimed and the quiet check skipped.
    pub quiet: usize,
    pub requests: BTreeMap<String, u64>,
    /// Virtual seconds the batches took at the configured latency.
    pub worker_ms: u128,
    pub events: BTreeMap<&'static str, usize>,
    /// Watch rows the poller re-read, by kind.
    pub polls: BTreeMap<&'static str, usize>,
    /// Polls that found the content changed.
    pub poll_changes: usize,
    /// Catalogs read live again before a write.
    pub rechecked: u64,
    /// Watch rows the poller re-read, by kind and source.
    pub poll_sources: BTreeMap<String, usize>,
    /// Branches the server created, updated or rebased.
    pub branch_writes: usize,
    /// GitHub requests by API, phase (poller, replay, run) and endpoint
    /// class.
    pub github: BTreeMap<String, u64>,
    /// Requests quiet checks sent, by host.
    pub replay_requests: BTreeMap<String, u64>,
    /// Virtual milliseconds quiet checks took, and the share of it spent on
    /// repositories that came out quiet.
    pub replay_ms: u64,
    pub quiet_replay_ms: u64,
    /// Repositories quiet checks replayed.
    pub replayed: u64,
    /// Requests the replays' refusing transport refused.
    pub refused: u64,
}

/// A difference from the oracle that outlived its bound.
#[derive(Clone, Debug)]
pub struct Violation {
    pub repo: String,
    pub at: String,
    pub events: Vec<&'static str>,
    pub age_minutes: i64,
    pub detail: String,
}

pub struct Outcome {
    pub days: Vec<Day>,
    /// Milliseconds from each event to the server's matching answer.
    pub staleness: BTreeMap<&'static str, Vec<i64>>,
    pub violations: Vec<Violation>,
    pub bounds: Vec<[String; 5]>,
    /// Oracle comparisons made, and how many matched.
    pub checks: (usize, usize),
    /// `catalog` state rows in the server's cache at the end.
    pub catalog_rows: u64,
    /// The watch and input tables at the end.
    pub watch: patchula_cache::watch::Summary,
    /// Microseconds each repository's settle took.
    pub settle_micros: Vec<u64>,
}

#[derive(Clone, Debug)]
struct Pending {
    event: Event,
    at: i64,
    /// [`Bounds::of`].
    bound: i64,
    /// What the event changed.
    reach: Reach,
}

/// What an event changed in a repository, and so which differences it
/// can explain.
#[derive(Clone, Debug)]
enum Reach {
    /// A delivered push, which may change anything in the repository.
    Repository,
    /// A dropped push: the commit, so the row, and the package it moved to
    /// its newest release, if it moved one.
    Push(Option<String>),
    /// One package's releases or tags.
    Package(String),
}

impl Pending {
    fn new(bounds: &Bounds, event: Event, wait: u32, at: i64, reach: Reach) -> Self {
        Self {
            event,
            at,
            bound: bounds.of(event, wait),
            reach,
        }
    }
    /// Whether this event can explain a difference in `group`.
    fn covers(&self, group: &Group) -> bool {
        match &self.reach {
            Reach::Repository => true,
            Reach::Push(package) => {
                *group == Group::Row || package.as_ref().is_some_and(|p| names(p, group))
            }
            Reach::Package(package) => names(package, group),
        }
    }
    /// When a difference this event explains is past its bound.
    fn deadline(&self) -> i64 {
        self.at + self.bound
    }
}

/// Whether `group` is a difference in `package`'s entry or PR.
fn names(package: &str, group: &Group) -> bool {
    match group {
        Group::Dependency(dep) => dep == package || dep.ends_with(&format!("/{package}")),
        Group::Branch(branch) => {
            let slug = package.replace(['/', '.'], "-");
            branch.contains(&format!("/{slug}-")) || branch.contains(&format!("-{slug}-"))
        }
        Group::Row => false,
    }
}

/// Where the server's settled answer differs from the oracle's.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    /// A dependency's report entry, by package.
    Dependency(String),
    /// A PR the Count should have open and has not, or the reverse.
    Branch(String),
    /// Anything else in the report row: the commit, warnings, failures.
    Row,
}

impl std::fmt::Display for Group {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Group::Dependency(dep) => write!(f, "dependency {dep}"),
            Group::Branch(branch) => write!(f, "PR {branch}"),
            Group::Row => f.write_str("row"),
        }
    }
}

/// What one observation of a repository books.
struct Booked {
    /// Each event it absorbed, with its staleness.
    absorbed: Vec<(Event, i64)>,
    /// Each difference newly past its bound.
    findings: Vec<Violation>,
}

/// The oracle's bookkeeping for one repository.
#[derive(Default)]
struct Track {
    pending: Vec<Pending>,
    /// Each current difference: when it was first seen, and its last diff.
    seen: BTreeMap<Group, (i64, String)>,
    /// Each current difference already reported past its bound.
    reported: BTreeSet<Group>,
    /// The previous observation's instant.
    last: i64,
}

impl Track {
    /// Books one comparison at `now` and returns the staleness of each
    /// event it absorbs and each difference newly past a bound.
    ///
    /// An event is absorbed once no difference it could explain remains,
    /// and its staleness runs from the event's own instant. A difference
    /// is judged against the latest deadline among the events that could
    /// explain it, or, when none can, one sweep after it was first seen:
    /// while it is still present, and once more when it heals. A
    /// difference that healed since the previous observation is judged at
    /// `now`, the first instant the oracle saw it gone, so one that heals
    /// after its deadline between two observations is a violation too.
    fn observe(
        &mut self,
        repo: &str,
        now: i64,
        sweep: i64,
        groups: BTreeMap<Group, String>,
    ) -> Booked {
        let last = std::mem::replace(&mut self.last, now);
        let mut findings = Vec::new();
        let healed: Vec<Group> = self
            .seen
            .keys()
            .filter(|g| !groups.contains_key(*g))
            .cloned()
            .collect();
        for group in healed {
            let (since, diff) = self.seen.remove(&group).unwrap();
            let reported = self.reported.remove(&group);
            // Only events from before it was last seen can explain it.
            let covering: Vec<&Pending> = self
                .pending
                .iter()
                .filter(|p| p.at <= last && p.covers(&group))
                .collect();
            let diff = format!("healed by {}, last {diff}", world::iso(now));
            findings.extend(judge(
                repo, &group, since, &diff, &covering, now, sweep, reported,
            ));
        }
        let (active, later): (Vec<_>, Vec<_>) = self.pending.drain(..).partition(|p| p.at <= now);
        let mut kept = later;
        let mut absorbed = Vec::new();
        for p in active {
            // A delivered push is absorbed once the row names its commit;
            // it may still explain any difference, so it covers every group.
            let open = if matches!(p.reach, Reach::Repository) {
                groups.contains_key(&Group::Row)
            } else {
                groups.keys().any(|g| p.covers(g))
            };
            if open {
                kept.push(p);
            } else {
                absorbed.push((p.event, now - p.at));
            }
        }
        self.pending = kept;
        for (group, diff) in groups {
            let seen = self
                .seen
                .entry(group.clone())
                .or_insert_with(|| (now, String::new()));
            seen.1 = diff;
            let since = seen.0;
            let covering: Vec<&Pending> = self
                .pending
                .iter()
                .filter(|p| p.at <= now && p.covers(&group))
                .collect();
            let reported = self.reported.contains(&group);
            if let Some(violation) = judge(
                repo,
                &group,
                since,
                &self.seen[&group].1,
                &covering,
                now,
                sweep,
                reported,
            ) {
                self.reported.insert(group);
                findings.push(violation);
            }
        }
        Booked { absorbed, findings }
    }
}

/// The violation a difference in `group` is at `now`, when it is past its
/// deadline and not yet `reported`.
#[allow(clippy::too_many_arguments)]
fn judge(
    repo: &str,
    group: &Group,
    since: i64,
    diff: &str,
    covering: &[&Pending],
    now: i64,
    sweep: i64,
    reported: bool,
) -> Option<Violation> {
    let deadline = covering
        .iter()
        .map(|p| p.deadline())
        .max()
        .unwrap_or(since + sweep + SLACK_MS);
    if reported || now <= deadline {
        return None;
    }
    let oldest = covering.iter().map(|p| p.at).min().unwrap_or(since);
    let mut events: Vec<&'static str> = covering.iter().map(|p| p.event.name()).collect();
    events.sort();
    events.dedup();
    Some(Violation {
        repo: repo.to_owned(),
        at: world::iso(now),
        events,
        age_minutes: (now - oldest) / 60_000,
        detail: format!("{group}: {diff}"),
    })
}

struct Sim {
    config: Config,
    settings: Settings,
    bounds: Bounds,
    start: i64,
    now: i64,
    rng: Rng,
    world: Arc<Mutex<World>>,
    repos: Vec<Repo>,
    github: Arc<FakeGitHub>,
    hosts: Arc<Hosts>,
    transport: Arc<Counting>,
    app: Arc<patchula_github::app::App>,
    server: Server,
    reports: tempfile::TempDir,
    installations: Vec<u64>,
    days: Vec<Day>,
    tracks: BTreeMap<String, Track>,
    staleness: BTreeMap<&'static str, Vec<i64>>,
    violations: Vec<Violation>,
    checks: (usize, usize),
    /// Each repository's report row from its last full run.
    rows: BTreeMap<String, patchula_report::Repository>,
    moves: u32,
    advisories: u32,
    /// `patchula_engine::rechecked` at the last drain.
    rechecked: u64,
    /// `patchula_engine::replay_time` at the last drain.
    replay: patchula_engine::ReplayStats,
    /// `patchula_http::refused` at the last drain.
    refused: u64,
}

/// The operator settings; `mirrored` installations read npm through
/// [`world::NPM_MIRROR`].
fn settings(reports: &std::path::Path, mirrored: &[u64]) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.pkl");
    let registries = if mirrored.is_empty() {
        String::new()
    } else {
        let ids: Vec<String> = mirrored.iter().map(u64::to_string).collect();
        format!(
            "registries {{\n  [\"https://{}/\"] {{\n    mirrorOf = \"https://registry.npmjs.org\"\n    allowedInstallations {{ {} }}\n  }}\n}}\n",
            world::NPM_MIRROR,
            ids.join(" ")
        )
    };
    std::fs::write(
        &path,
        format!(
            "amends \"PatchulaSettings.pkl\"\n{registries}server {{\n  coalescingMs = 0\n  reportDirectory = {:?}\n  reportsKept = 100000\n}}\n",
            reports.display().to_string()
        ),
    )
    .unwrap();
    Settings::load(&path).unwrap()
}

pub async fn run(config: Config) -> Outcome {
    let start = chrono::DateTime::parse_from_rfc3339(START)
        .unwrap()
        .with_timezone(&chrono::Utc);
    let start_ms = start.timestamp_millis();
    patchula_cache::clock::freeze(start_ms);
    let mut rng = Rng::new(config.seed);
    let (world, repos) = fleet::generate(&mut rng, &config.size, start_ms);
    let installations: Vec<u64> = (1..=config.size.installations as u64).collect();
    let github = Arc::new(FakeGitHub::new(&repos[0].name));
    github.state().installations = installations.clone();
    for repo in &repos[1..] {
        github.add_repository(&repo.name, true);
    }
    for repo in &repos {
        github
            .state()
            .repositories
            .get_mut(&repo.name)
            .unwrap()
            .installation = Some(repo.installation);
    }
    for package in world.packages.iter().filter(|p| p.kind == Kind::Action) {
        github.add_repository(&package.name, false);
        world::publish_action(&github, package);
    }
    for repo in &repos {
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
    hosts.set_latency(config.latency);
    let transport = Arc::new(Counting {
        hosts: hosts.clone(),
        on: AtomicBool::new(true),
        counts: Mutex::default(),
        github: Mutex::default(),
        replay: Mutex::default(),
        polling: AtomicBool::new(false),
    });
    let pem = patchula_testkit::app_key::AppKey::generate().pkcs1_pem();
    let app = patchula_github::app::App::new(
        1,
        pem.as_bytes(),
        transport.clone(),
        &patchula_github::Options {
            api_url: reqwest::Url::parse("https://api.github.com/").unwrap(),
            ..Default::default()
        },
    )
    .unwrap();
    let reports = tempfile::tempdir().unwrap();
    let mirrors = config.mirrors.min(installations.len() - 1);
    let settings = settings(
        reports.path(),
        &installations[installations.len() - mirrors..],
    );
    // On disk, so the end can count the `catalog` rows it holds.
    let cache_dir = tempfile::tempdir().unwrap();
    let cache_path = cache_dir.path().join("cache.sqlite");
    let cache = Cache::open(&cache_path, Default::default()).await.unwrap();
    let server = Server::new(
        app.clone(),
        transport.clone(),
        cache,
        BOT,
        SECRET.to_vec(),
        settings.clone(),
    );
    let tracks = repos
        .iter()
        .filter(|r| r.configured())
        .map(|r| (r.name.clone(), Track::default()))
        .collect();
    let mut sim = Sim {
        bounds: Bounds::new(&settings, start),
        config,
        settings,
        start: start_ms,
        now: start_ms,
        rng,
        world,
        repos,
        github,
        hosts,
        transport,
        app,
        server,
        reports,
        installations,
        days: Vec::new(),
        tracks,
        staleness: BTreeMap::new(),
        violations: Vec::new(),
        checks: (0, 0),
        rows: BTreeMap::new(),
        moves: 0,
        advisories: 0,
        rechecked: patchula_engine::rechecked(),
        replay: patchula_engine::replay_stats(),
        refused: patchula_http::refused(),
    };
    sim.walk().await;
    patchula_cache::clock::thaw();

    let watch = sim.server.cache().watch_summary().await.unwrap();
    let settle_micros = sim
        .server
        .take_settled()
        .into_iter()
        .map(|settled| settled.micros)
        .collect();
    let catalog_rows = rusqlite::Connection::open(&cache_path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM state WHERE namespace LIKE 'catalog@%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap() as u64;
    Outcome {
        catalog_rows,
        watch,
        settle_micros,
        bounds: sim.bounds.table(),
        days: sim.days,
        staleness: sim.staleness,
        violations: sim.violations,
        checks: sim.checks,
    }
}

impl Sim {
    fn day(&mut self) -> &mut Day {
        let index = ((self.now - self.start) / DAY_MS) as usize;
        while self.days.len() <= index {
            self.days.push(Day::default());
        }
        &mut self.days[index]
    }

    fn set_clock(&mut self, at: i64) {
        self.now = at;
        patchula_cache::clock::freeze(at);
    }

    fn clock(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp_millis(self.now).unwrap()
    }

    /// The event schedule: each kind's count per day, at minute-rounded
    /// instants that never land on a sweep's hour.
    fn schedule(&mut self) -> Vec<(i64, Event)> {
        let n = self.config.size.repos as f64;
        let p = self.world.lock().unwrap().packages.len() as f64;
        let rates = [
            (Event::Publish, p * 0.06),
            (Event::Prerelease, p * 0.01),
            (Event::Deprecation, 0.5),
            (Event::Advisory, 1.0),
            (Event::LockAdvisory, 0.5),
            (Event::Push, n * 0.3),
            (Event::DroppedPush, n * 0.04),
            (Event::ActionTagMove, 0.5),
            (Event::ImageTagMove, 0.5),
        ];
        let mut events = Vec::new();
        for day in 0..self.config.days {
            for (event, rate) in rates {
                // Every kind fires at least once on the first day, so even
                // the smallest configuration exercises each bound.
                let count = self.rng.poisson(rate).max(usize::from(day == 0));
                for _ in 0..count {
                    let minute = 60 * self.rng.below(24) + 1 + self.rng.below(58);
                    let at = self.start + i64::from(day) * DAY_MS + minute as i64 * 60_000;
                    events.push((at, event));
                }
            }
        }
        events.sort();
        events
    }

    async fn walk(&mut self) {
        let end = self.start + i64::from(self.config.days) * DAY_MS;
        let mut events = self.schedule().into_iter().peekable();
        // The server starts with an empty cache; the first sweep runs the
        // whole fleet in full.
        self.sweep().await;
        let mut next_sweep = testing::sweep_after(&self.settings, self.clock())
            .unwrap()
            .timestamp_millis();
        loop {
            let next_event = events.peek().map(|(at, _)| *at);
            if next_event.is_none_or(|at| at >= next_sweep) {
                if next_sweep >= end {
                    break;
                }
                self.set_clock(next_sweep);
                self.poll().await;
                self.sweep().await;
                next_sweep = testing::sweep_after(&self.settings, self.clock())
                    .unwrap()
                    .timestamp_millis();
            } else {
                let (at, event) = events.next().unwrap();
                self.set_clock(at);
                self.poll().await;
                self.fire(event).await;
            }
        }
    }

    /// Runs the poller over every row due now, as its task would have
    /// between the walk's steps. Its requests are booked with the next
    /// drain's.
    async fn poll(&mut self) {
        self.transport.polling.store(true, Ordering::SeqCst);
        let tick = self.server.poll(&self.settings).await.unwrap();
        self.transport.polling.store(false, Ordering::SeqCst);
        let day = self.day();
        for (kind, count) in tick.polls {
            *day.polls.entry(kind.name()).or_default() += count;
        }
        for ((kind, source), count) in tick.sources {
            *day.poll_sources
                .entry(format!("{}:{source}", kind.name()))
                .or_default() += count;
        }
        day.poll_changes += tick.changed;
    }

    async fn sweep(&mut self) {
        self.server.sweep(&self.settings).await.unwrap();
        self.day().sweeps += 1;
        self.drain().await;
        let all: Vec<String> = self.tracks.keys().cloned().collect();
        self.check(&all).await;
        // Nothing checks the transcript, so it is dropped hour by hour.
        patchula_testkit::transcripts::discard();
        self.github.state().log.clear();
        self.github.state().traffic.clear();
        self.hosts.clear();
    }

    /// Runs the queue dry and books what the batches did.
    async fn drain(&mut self) {
        let batches = self.server.drain(&self.settings).await.unwrap();
        let mut claimed = 0;
        let mut worker = 0;
        for batch in &batches {
            claimed += batch.work.iter().filter(|w| !w.repo.is_empty()).count();
            worker += batch.elapsed.as_millis();
        }
        let mut runs: BTreeMap<String, usize> = BTreeMap::new();
        let mut rows = 0;
        let mut writes = 0;
        for entry in std::fs::read_dir(self.reports.path()).unwrap() {
            let path = entry.unwrap().path();
            let report: patchula_report::Report =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
            writes += report
                .actions
                .iter()
                .flat_map(|actions| &actions.branches)
                .filter(|branch| {
                    matches!(
                        branch.status,
                        BranchStatus::Created | BranchStatus::Updated | BranchStatus::Rebased
                    )
                })
                .count();
            for row in report.repositories {
                rows += 1;
                let status = serde_json::to_value(row.status).unwrap();
                *runs
                    .entry(status.as_str().unwrap_or("?").to_owned())
                    .or_default() += 1;
                self.rows.insert(row.repository.clone(), row);
            }
        }
        let counts = std::mem::take(&mut *self.transport.counts.lock().unwrap());
        let github = std::mem::take(&mut *self.transport.github.lock().unwrap());
        let replayed = std::mem::take(&mut *self.transport.replay.lock().unwrap());
        let replay = patchula_engine::replay_stats();
        let since_replay = std::mem::replace(&mut self.replay, replay);
        let refused = patchula_http::refused();
        let since_refused = std::mem::replace(&mut self.refused, refused);
        let rechecked = patchula_engine::rechecked();
        let since = std::mem::replace(&mut self.rechecked, rechecked);
        let day = self.day();
        day.rechecked += rechecked - since;
        day.replay_ms += (replay.micros - since_replay.micros) / 1000;
        day.quiet_replay_ms += (replay.quiet_micros - since_replay.quiet_micros) / 1000;
        day.replayed += replay.replayed - since_replay.replayed;
        day.refused += refused - since_refused;
        for (key, count) in github {
            *day.github.entry(key).or_default() += count;
        }
        for (host, count) in replayed {
            *day.replay_requests.entry(host).or_default() += count;
        }
        day.branch_writes += writes;
        day.batches += batches.len();
        day.worker_ms += worker;
        day.quiet += claimed.saturating_sub(rows);
        for (status, count) in runs {
            *day.runs.entry(status).or_default() += count;
        }
        for (host, count) in counts {
            *day.requests.entry(host).or_default() += count;
        }
    }

    /// Repositories (configured ones, which the oracle tracks) that read
    /// package `index`.
    fn readers(&self, index: usize) -> Vec<usize> {
        (0..self.repos.len())
            .filter(|r| self.repos[*r].configured() && self.repos[*r].reads(index))
            .collect()
    }

    fn pend(&mut self, repo: usize, event: Event, at: i64, package: usize) {
        let reach = Reach::Package(self.name(package));
        self.pend_reach(repo, event, at, reach);
    }

    fn name(&self, package: usize) -> String {
        self.world.lock().unwrap().packages[package].name.clone()
    }

    fn pend_reach(&mut self, repo: usize, event: Event, at: i64, reach: Reach) {
        let wait = self.repos[repo].wait;
        let pending = Pending::new(&self.bounds, event, wait, at, reach);
        if let Some(track) = self.tracks.get_mut(&self.repos[repo].name) {
            track.pending.push(pending);
        }
    }

    /// A package of `kind` drawn by popularity, among those some
    /// configured repository reads.
    fn read_package(&mut self, kinds: &[Kind]) -> Option<usize> {
        let read: Vec<usize> = {
            let world = self.world.lock().unwrap();
            (0..world.packages.len())
                .filter(|i| kinds.contains(&world.packages[*i].kind))
                .filter(|i| self.repos.iter().any(|r| r.configured() && r.reads(*i)))
                .collect()
        };
        if read.is_empty() {
            return None;
        }
        Some(read[Zipf::new(read.len(), 1.1).sample(&mut self.rng)])
    }

    async fn fire(&mut self, event: Event) {
        *self.day().events.entry(event.name()).or_default() += 1;
        let now = self.now;
        let affected: Vec<usize> = match event {
            Event::Publish | Event::Prerelease => {
                let kinds = [Kind::Npm, Kind::Image, Kind::Action, Kind::Lock];
                let Some(index) = self.read_package(&kinds) else {
                    return;
                };
                self.publish(index, event == Event::Prerelease);
                let readers = self.readers(index);
                for r in &readers {
                    self.pend(*r, event, now, index);
                    let wait = self.repos[*r].wait;
                    if event == Event::Publish && wait > 0 {
                        self.pend(*r, Event::Eligible, now + i64::from(wait) * HOUR_MS, index);
                    }
                }
                readers
            }
            Event::Deprecation => {
                let Some(index) = self.read_package(&[Kind::Npm]) else {
                    return;
                };
                let readers = self.readers(index);
                let pick = readers[self.rng.below(readers.len())];
                let version = self.repos[pick].deps[&index].clone();
                if let Some(v) = self.world.lock().unwrap().packages[index].version_mut(&version) {
                    v.deprecated = true;
                }
                for r in &readers {
                    self.pend(*r, event, now, index);
                }
                readers
            }
            Event::Advisory | Event::LockAdvisory => {
                let kind = if event == Event::Advisory {
                    Kind::Npm
                } else {
                    Kind::Lock
                };
                let Some(index) = self.read_package(&[kind]) else {
                    return;
                };
                // The fix is a new patch release above every version in use.
                let fixed = self.publish(index, false);
                self.advisories += 1;
                let mut world = self.world.lock().unwrap();
                let package = world.packages[index].name.clone();
                world.advisories.push(Advisory {
                    id: format!("GHSA-fleet-{:04}", self.advisories),
                    package,
                    fixed,
                    modified: now,
                });
                drop(world);
                let readers = self.readers(index);
                for r in &readers {
                    self.pend(*r, event, now, index);
                }
                readers
            }
            Event::Push | Event::DroppedPush => {
                let r = self.rng.below(self.repos.len());
                let moved = self.push(r).map(|index| self.name(index));
                let reach = if event == Event::Push {
                    self.deliver(r).await;
                    Reach::Repository
                } else {
                    Reach::Push(moved)
                };
                self.pend_reach(r, event, now, reach);
                vec![r]
            }
            Event::ActionTagMove | Event::ImageTagMove => {
                let kind = if event == Event::ActionTagMove {
                    Kind::Action
                } else {
                    Kind::Image
                };
                let Some(index) = self.read_package(&[kind]) else {
                    return;
                };
                let readers = self.readers(index);
                let pick = readers[self.rng.below(readers.len())];
                let version = self.repos[pick].deps[&index].clone();
                self.moves += 1;
                let mut world = self.world.lock().unwrap();
                let package = &mut world.packages[index];
                let name = package.name.clone();
                let v = package.version_mut(&version).unwrap();
                v.digest = fleet::moved_digest(kind, &name, &version, self.moves);
                if kind == Kind::Action {
                    world::publish_action(&self.github, &world.packages[index]);
                }
                drop(world);
                for r in &readers {
                    self.pend(*r, event, now, index);
                }
                readers
            }
            Event::Eligible => unreachable!("eligibility follows from a publish"),
        };
        let names: Vec<String> = affected
            .iter()
            .map(|r| self.repos[*r].name.clone())
            .filter(|name| self.tracks.contains_key(name))
            .collect();
        if !names.is_empty() {
            self.check(&names).await;
        }
    }

    /// Publishes the next version of package `index` and returns it.
    fn publish(&mut self, index: usize, prerelease: bool) -> String {
        let mut world = self.world.lock().unwrap();
        let package = &mut world.packages[index];
        let (major, minor, patch, _, _) = world::semver(&package.latest().version);
        let roll = self.rng.unit();
        let version = if prerelease {
            format!("{}.0.0-beta.{}", major + 1, package.versions.len())
        } else if roll < 0.7 {
            format!("{major}.{minor}.{}", patch + 1)
        } else if roll < 0.95 {
            format!("{major}.{}.0", minor + 1)
        } else {
            format!("{}.0.0", major + 1)
        };
        if package.version(&version).is_some() {
            return version;
        }
        package.versions.push(Version {
            digest: fleet::initial_digest(package.kind, &package.name, &version),
            version: version.clone(),
            published: self.now,
            prerelease,
            deprecated: false,
        });
        if package.kind == Kind::Action {
            world::publish_action(&self.github, &world.packages[index]);
        }
        version
    }

    /// A person's push to repository `r`: the README changes, and now and
    /// then they move a dependency to its newest release themselves. Returns
    /// the package whose version they changed, if any.
    fn push(&mut self, r: usize) -> Option<usize> {
        let world = self.world.lock().unwrap();
        let repo = &mut self.repos[r];
        repo.pushes += 1;
        let npm: Vec<usize> = repo
            .deps
            .keys()
            .copied()
            .filter(|i| world.packages[*i].kind == Kind::Npm)
            .collect();
        let moved = (!npm.is_empty() && self.rng.chance(0.3))
            .then(|| {
                let index = npm[self.rng.below(npm.len())];
                let latest = world.packages[index].latest().version.clone();
                let previous = repo.deps.insert(index, latest.clone());
                // Already at its newest release: the push changes no version.
                (previous.as_ref() != Some(&latest)).then_some(index)
            })
            .flatten();
        let files = repo.files(&world);
        self.github
            .seed_files_on(&repo.name, "main", &repo.head(), &files, vec![]);
        moved
    }

    async fn deliver(&mut self, r: usize) {
        use hmac::{KeyInit, Mac};
        let repo = &self.repos[r];
        let body = serde_json::to_vec(&serde_json::json!({
            "ref": "refs/heads/main", "after": repo.head(),
            "installation": {"id": repo.installation}, "sender": {"login": "octo-dev"},
            "repository": {"id": r + 100, "full_name": repo.name, "default_branch": "main", "private": false},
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
            .header("x-github-event", "push")
            .header(
                "x-github-delivery",
                world::digest(&format!("{}@{}", repo.name, repo.pushes), 32),
            )
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let status = self.server.deliver(request).await;
        assert!(status.is_success(), "push delivery answered {status}");
        self.drain().await;
    }

    /// Compares each of `repos` with the oracle's fresh answer: a dry run
    /// per installation, each under that installation's credentials.
    async fn check(&mut self, repos: &[String]) {
        self.transport.on.store(false, Ordering::SeqCst);
        let mut rows = Vec::new();
        let mut actions = Vec::new();
        for installation in self.installations.clone() {
            let mine: Vec<String> = repos
                .iter()
                .filter(|name| {
                    self.repos
                        .iter()
                        .any(|r| &r.name == *name && r.installation == installation)
                })
                .cloned()
                .collect();
            if mine.is_empty() {
                continue;
            }
            let cache = Cache::open(":memory:", Default::default()).await.unwrap();
            let (credentials, _) =
                patchula_engine::settings::credentials(&self.settings, Some(installation));
            let engine = Engine::from_settings(
                &self.settings,
                credentials,
                Auth::Credentials(self.app.installation(installation)),
                self.settings.concurrency,
                self.settings.recheck(None),
                cache,
                self.transport.clone(),
            )
            .await
            .unwrap();
            let report = engine
                .run_at(
                    Options {
                        repositories: mine,
                        ..Options::default()
                    },
                    true,
                    false,
                    self.clock(),
                )
                .await
                .unwrap();
            rows.extend(report.repositories);
            actions.extend(report.actions);
        }
        let mut verdicts = Vec::new();
        for repo in repos {
            // The settled answer is the row of the repository's last full
            // run: a quiet sweep finishes a repository only when its replay
            // hashes the same.
            let oracle = rows.iter().find(|r| &r.repository == repo);
            let mut groups = match (self.rows.get(repo), oracle) {
                (Some(old), Some(new)) => differences(old, new),
                _ => BTreeMap::from([(Group::Row, "no settled or oracle row".to_owned())]),
            };
            // A dry run reads no PR inventory, so every branch it would
            // keep open reads `planned`: compare that set with the PRs the
            // Count really has open.
            let planned: BTreeSet<String> = actions
                .iter()
                .flat_map(|actions| &actions.branches)
                .filter(|b| &b.repository == repo && b.status == BranchStatus::Planned)
                .map(|b| b.branch.clone())
                .collect();
            let open = self.open_pulls(repo);
            // Without an inventory the dry run cannot hold plans back for
            // `prs.concurrent` either: every open PR must be planned, and
            // as many planned PRs must be open as the limit allows.
            for branch in open.difference(&planned) {
                groups.insert(Group::Branch(branch.clone()), "open, not planned".into());
            }
            if open.len() < planned.len().min(CONCURRENT) {
                for branch in planned.difference(&open) {
                    groups.insert(
                        Group::Branch(branch.clone()),
                        format!(
                            "planned, not open, with {} of {CONCURRENT} PRs open",
                            open.len()
                        ),
                    );
                }
            }
            verdicts.push((repo.clone(), groups));
        }
        self.transport.on.store(true, Ordering::SeqCst);
        for (repo, groups) in verdicts {
            self.observe(&repo, groups);
        }
    }

    /// The head branches of the Count's open PRs on `repo`.
    fn open_pulls(&self, repo: &str) -> BTreeSet<String> {
        let state = self.github.state();
        state.repositories[repo]
            .prs
            .values()
            .filter(|pr| pr["state"] == "open" && pr["user"]["login"] == BOT)
            .filter_map(|pr| pr["head"]["ref"].as_str().map(str::to_owned))
            .collect()
    }

    /// Books one comparison, see [`Track::observe`].
    fn observe(&mut self, repo: &str, groups: BTreeMap<Group, String>) {
        self.checks.0 += 1;
        if groups.is_empty() {
            self.checks.1 += 1;
        }
        let track = self.tracks.get_mut(repo).expect("a tracked repository");
        let booked = track.observe(repo, self.now, self.bounds.sweep, groups);
        for (event, age) in booked.absorbed {
            self.staleness.entry(event.name()).or_default().push(age);
        }
        self.violations.extend(booked.findings);
    }
}

/// The report entries two rows of one repository differ in: each
/// dependency by package, and the rest of the row as a whole, with the
/// fields time alone fills cleared the way the quiet sweep's hash clears
/// them.
fn differences(
    old: &patchula_report::Repository,
    new: &patchula_report::Repository,
) -> BTreeMap<Group, String> {
    fn deps(
        row: &patchula_report::Repository,
    ) -> BTreeMap<(String, String), (String, serde_json::Value)> {
        row.package_files
            .iter()
            .flat_map(|file| file.dependencies.iter().map(move |dep| (file, dep)))
            .map(|(file, dep)| {
                let mut value = serde_json::to_value(dep).unwrap();
                timeless(&mut value);
                (
                    (file.path.clone(), dep.name.clone()),
                    (dep.package.clone(), value),
                )
            })
            .collect()
    }
    fn rest(row: &patchula_report::Repository) -> serde_json::Value {
        let mut row = row.clone();
        row.tooling.clear();
        for file in &mut row.package_files {
            file.dependencies.clear();
        }
        let mut value = serde_json::to_value(row).unwrap();
        timeless(&mut value);
        value
    }
    let (old_deps, new_deps) = (deps(old), deps(new));
    let mut groups: BTreeMap<Group, String> = old_deps
        .keys()
        .chain(new_deps.keys())
        .filter(|key| old_deps.get(*key).map(|d| &d.1) != new_deps.get(*key).map(|d| &d.1))
        .map(|key| {
            let (old, new) = (old_deps.get(key), new_deps.get(key));
            let package = old.or(new).unwrap().0.clone();
            (
                Group::Dependency(package),
                format!(
                    "settled {} / oracle {}",
                    old.map_or("-".into(), |d| d.1.to_string()),
                    new.map_or("-".into(), |d| d.1.to_string())
                ),
            )
        })
        .collect();
    let (old_rest, new_rest) = (rest(old), rest(new));
    if old_rest != new_rest {
        groups.insert(
            Group::Row,
            format!("settled {old_rest} / oracle {new_rest}"),
        );
    }
    groups
}

/// Drops evaluation and fetch clocks, which change on every run.
fn timeless(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.remove("evaluatedAt");
            map.remove("catalog");
            map.values_mut().for_each(timeless);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(timeless),
        _ => {}
    }
}

/// Median and maximum, in minutes.
pub fn spread(values: &[i64]) -> (i64, i64) {
    let mut sorted = values.to_vec();
    sorted.sort();
    if sorted.is_empty() {
        return (0, 0);
    }
    (
        sorted[sorted.len() / 2] / 60_000,
        sorted[sorted.len() - 1] / 60_000,
    )
}

/// The summary tables as TSV.
pub fn summary(outcome: &Outcome) -> String {
    let mut out = String::new();
    let hosts: BTreeSet<&String> = outcome
        .days
        .iter()
        .flat_map(|d| d.requests.keys())
        .collect();
    let statuses: BTreeSet<&String> = outcome.days.iter().flat_map(|d| d.runs.keys()).collect();
    out.push_str("day\tsweeps\tbatches");
    for status in &statuses {
        out.push_str(&format!("\truns:{status}"));
    }
    out.push_str("\tquiet\tworker_s");
    for host in &hosts {
        out.push_str(&format!("\treq:{host}"));
    }
    out.push_str("\treq:total\tpolls:catalog\tpolls:advisory\tpoll_changes\trechecked\n");
    for (index, day) in outcome.days.iter().enumerate() {
        out.push_str(&format!("{index}\t{}\t{}", day.sweeps, day.batches));
        for status in &statuses {
            out.push_str(&format!("\t{}", day.runs.get(*status).unwrap_or(&0)));
        }
        out.push_str(&format!("\t{}\t{}", day.quiet, day.worker_ms / 1000));
        for host in &hosts {
            out.push_str(&format!("\t{}", day.requests.get(*host).unwrap_or(&0)));
        }
        out.push_str(&format!(
            "\t{}\t{}\t{}\t{}\t{}\n",
            day.requests.values().sum::<u64>(),
            day.polls.get("catalog").unwrap_or(&0),
            day.polls.get("advisory").unwrap_or(&0),
            day.poll_changes,
            day.rechecked,
        ));
    }
    let sources: BTreeSet<&String> = outcome
        .days
        .iter()
        .flat_map(|d| d.poll_sources.keys())
        .collect();
    out.push_str("\nday\tbranch_writes\trechecked");
    for source in &sources {
        out.push_str(&format!("\tpolls:{source}"));
    }
    out.push('\n');
    for (index, day) in outcome.days.iter().enumerate() {
        out.push_str(&format!(
            "{index}\t{}\t{}",
            day.branch_writes, day.rechecked
        ));
        for source in &sources {
            out.push_str(&format!(
                "\t{}",
                day.poll_sources.get(*source).unwrap_or(&0)
            ));
        }
        out.push('\n');
    }
    out.push_str("\nday\treplayed\tquiet\trefused\treplay_s\tquiet_replay_s\tfull_run_s");
    let replay_hosts: BTreeSet<&String> = outcome
        .days
        .iter()
        .flat_map(|d| d.replay_requests.keys())
        .collect();
    for host in &replay_hosts {
        out.push_str(&format!("\treplay_req:{host}"));
    }
    out.push('\n');
    for (index, day) in outcome.days.iter().enumerate() {
        out.push_str(&format!(
            "{index}\t{}\t{}\t{}\t{}\t{}\t{}",
            day.replayed,
            day.quiet,
            day.refused,
            day.replay_ms / 1000,
            day.quiet_replay_ms / 1000,
            (day.worker_ms as u64).saturating_sub(day.replay_ms) / 1000
        ));
        for host in &replay_hosts {
            out.push_str(&format!(
                "\t{}",
                day.replay_requests.get(*host).unwrap_or(&0)
            ));
        }
        out.push('\n');
    }
    let classes: BTreeSet<&String> = outcome.days.iter().flat_map(|d| d.github.keys()).collect();
    out.push_str("\napi\tphase\tclass");
    for index in 0..outcome.days.len() {
        out.push_str(&format!("\tday{index}"));
    }
    out.push('\n');
    for class in classes {
        out.push_str(class);
        for day in &outcome.days {
            out.push_str(&format!("\t{}", day.github.get(class).unwrap_or(&0)));
        }
        out.push('\n');
    }
    out.push_str("\nevent\tcount\tmedian_min\tmax_min\n");
    for event in Event::ALL {
        let values = outcome
            .staleness
            .get(event.name())
            .cloned()
            .unwrap_or_default();
        let (median, max) = spread(&values);
        out.push_str(&format!(
            "{}\t{}\t{median}\t{max}\n",
            event.name(),
            values.len()
        ));
    }
    out.push_str("\nbound\tformula\twait0_min\twait2_min\twait24_min\n");
    for row in &outcome.bounds {
        out.push_str(&row.join("\t"));
        out.push('\n');
    }
    out.push_str(&format!("\ncatalog_rows\t{}\n", outcome.catalog_rows));
    out.push_str("\nwatch_kind\trows\n");
    for (kind, rows) in &outcome.watch.watched {
        out.push_str(&format!("{}\t{rows}\n", kind.name()));
    }
    out.push_str(&format!(
        "input_rows\t{}\ndependents_p50\t{}\ndependents_p90\t{}\ndependents_max\t{}\n",
        outcome.watch.inputs,
        outcome.watch.dependents_p50,
        outcome.watch.dependents_p90,
        outcome.watch.dependents_max,
    ));
    let mut settles = outcome.settle_micros.clone();
    settles.sort_unstable();
    // By nearest rank, as the watch summary's dependents are.
    let at = |share: usize| {
        settles
            .get(patchula_cache::watch::nearest_rank(settles.len(), share))
            .copied()
            .unwrap_or(0)
    };
    out.push_str(&format!(
        "settles\t{}\tsettle_median_us\t{}\tsettle_p99_us\t{}\n",
        settles.len(),
        at(50),
        at(99),
    ));
    out.push_str(&format!(
        "\nchecks\t{}\tmatched\t{}\tviolations\t{}\n",
        outcome.checks.0,
        outcome.checks.1,
        outcome.violations.len(),
    ));
    for v in &outcome.violations {
        out.push_str(&format!(
            "violation\t{}\t{}\t{}\t{} min\t{}\n",
            v.repo,
            v.at,
            v.events.join(","),
            v.age_minutes,
            v.detail
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const BOUNDS: Bounds = Bounds {
        sweep: HOUR_MS,
        advisory: HOUR_MS,
        poll: HOUR_MS,
    };

    fn pending(event: Event, wait: u32, at: i64) -> Pending {
        Pending::new(
            &BOUNDS,
            event,
            wait,
            at,
            Reach::Package("acme/setup".to_owned()),
        )
    }

    fn observe(track: &mut Track, now: i64, groups: &[Group]) -> Booked {
        let groups = groups.iter().map(|g| (g.clone(), "diff".to_owned()));
        track.observe("o/r", now, HOUR_MS, groups.collect())
    }

    #[test]
    fn a_difference_that_heals_after_its_deadline_between_checks_is_a_violation() {
        let dep = Group::Dependency("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::Eligible, 0, 0));
        let findings = observe(&mut track, 60 * MIN, std::slice::from_ref(&dep)).findings;
        assert!(findings.is_empty(), "within the 65 min bound");
        let Booked { absorbed, findings } = observe(&mut track, 120 * MIN, &[]);
        assert_eq!(absorbed, vec![(Event::Eligible, 120 * MIN)]);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].age_minutes, 120);
    }

    #[test]
    fn a_difference_that_heals_within_its_deadline_passes() {
        let dep = Group::Dependency("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::Eligible, 0, 0));
        observe(&mut track, 30 * MIN, std::slice::from_ref(&dep));
        let Booked { absorbed, findings } = observe(&mut track, 60 * MIN, &[]);
        assert_eq!(absorbed, vec![(Event::Eligible, 60 * MIN)]);
        assert!(findings.is_empty());
    }

    #[test]
    fn a_dependency_difference_after_a_tag_move_has_the_poll_and_sweep_bound() {
        let dep = Group::Dependency("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::ActionTagMove, 24, 0));
        let findings = observe(&mut track, 2 * HOUR_MS, std::slice::from_ref(&dep)).findings;
        assert!(findings.is_empty(), "within the 125 min bound");
        let findings = observe(&mut track, 3 * HOUR_MS, std::slice::from_ref(&dep)).findings;
        assert_eq!(findings.len(), 1);
    }

    #[test]
    fn a_dropped_push_explains_only_the_row_and_the_package_it_moved() {
        let mut track = Track::default();
        let reach = Reach::Push(Some("acme/setup".to_owned()));
        track
            .pending
            .push(Pending::new(&BOUNDS, Event::DroppedPush, 0, 0, reach));
        let moved = Group::Dependency("acme/setup".to_owned());
        let other = Group::Dependency("acme/other".to_owned());
        let groups = [Group::Row, moved, other];
        observe(&mut track, 0, &groups);
        let findings = observe(&mut track, 2 * HOUR_MS, &groups).findings;
        let explained: Vec<&str> = findings.iter().map(|f| f.detail.as_str()).collect();
        assert_eq!(explained, vec!["dependency acme/other: diff"]);
    }
}
