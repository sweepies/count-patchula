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
const INSTALLATION: u64 = 1;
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
    /// Keep the request transcript for `transcripts::check`; a benchmark
    /// discards it hour by hour instead.
    pub transcript: bool,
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

/// Today's bounds, read from the code and the operator settings: how long
/// a repository's settled answer may differ from the oracle after each
/// kind of input changed.
pub struct Bounds {
    /// The sweep interval `sweepCron` gives.
    pub sweep: i64,
    /// `advisoryFreshnessSecs`.
    pub advisory: i64,
}

impl Bounds {
    fn new(settings: &Settings, start: chrono::DateTime<chrono::Utc>) -> Self {
        let first = testing::sweep_after(settings, start).expect("a sweep schedule");
        let second = testing::sweep_after(settings, first).expect("a sweep schedule");
        Self {
            sweep: (second - first).num_milliseconds(),
            advisory: settings.http.advisory_freshness_secs as i64 * 1000,
        }
    }
    /// `reuse_hours` in `crates/engine/src/catalogs.rs`: how long a catalog
    /// every dependent waits `wait` hours on is served from the cache.
    pub fn catalog_reuse(wait: u32) -> i64 {
        if wait == 0 {
            0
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
                    Self::catalog_reuse(wait) + self.sweep
                }
                // `next_due` makes the repository due; the next sweep runs it.
                Event::Eligible => self.sweep,
                // The OSV listing expires, then the next sweep reads it.
                Event::Advisory | Event::LockAdvisory => self.advisory + self.sweep,
                Event::Push => 0,
                // The quiet check makes no head check: the six-hour full
                // run, at the sweep after it, is what sees the push.
                Event::DroppedPush => FULL_RUN_MS + self.sweep,
                // Hinted digests are read again on every sweep.
                Event::ActionTagMove | Event::ImageTagMove => self.sweep,
            }
    }
    /// The bound for `event`'s difference in a dependency's
    /// `metadata.tagDigests` alone, on a repository waiting `wait` hours:
    /// longer than [`Bounds::of`] only after an action's tag moved, for a
    /// known staleness of today's server.
    ///
    /// The server proposes the moved tag's new digest at the next sweep,
    /// but `metadata.tagDigests` (the tag's observed commit) comes from the
    /// tag catalog, which a waiting repository reuses for `reuse_hours`.
    /// The settled row keeps the old commit beside the new proposal until
    /// the catalog is read again, at the sweep after the window ends. A
    /// difference past this bound, or a `tagDigests` difference no tag move
    /// explains, still fails the run.
    pub fn tag_digests(&self, event: Event, wait: u32) -> i64 {
        match event {
            Event::ActionTagMove => SLACK_MS + Self::catalog_reuse(wait) + self.sweep,
            _ => self.of(event, wait),
        }
    }
    /// The bound table as TSV rows: kind, formula, minutes at each wait.
    pub fn table(&self) -> Vec<[String; 5]> {
        let formula = |event: Event| match event {
            Event::Publish | Event::Prerelease | Event::Deprecation => {
                "reuse_hours(waitHours) + sweep + slack"
            }
            Event::Eligible => "sweep + slack",
            Event::Advisory | Event::LockAdvisory => "advisoryFreshnessSecs + sweep + slack",
            Event::Push => "slack",
            Event::DroppedPush => "FULL_RUN (6 h) + sweep + slack",
            Event::ActionTagMove | Event::ImageTagMove => "sweep + slack",
        };
        let mut rows: Vec<[String; 5]> = Event::ALL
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
            .collect();
        let tag = Event::ActionTagMove;
        rows.push([
            format!("{} (tagDigests only, known)", tag.name()),
            "reuse_hours(waitHours) + sweep + slack".to_owned(),
            minutes(self.tag_digests(tag, 0)),
            minutes(self.tag_digests(tag, 2)),
            minutes(self.tag_digests(tag, 24)),
        ]);
        rows.push([
            "rejected releases, report-only dependency (known)".to_owned(),
            "none: depends on the run, not on time".to_owned(),
            "-".to_owned(),
            "-".to_owned(),
            "-".to_owned(),
        ]);
        rows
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
                (world::REGISTRY, _) => "oci".to_owned(),
                ("api.osv.dev", _) => "osv".to_owned(),
                (host, _) => host.to_owned(),
            };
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
    /// Differences past their normal bound but within the longer bound of
    /// a known fault of today's server, see [`Bounds::tag_digests`] and
    /// [`Group::Rejected`].
    pub known: Vec<Violation>,
    pub bounds: Vec<[String; 5]>,
    /// Oracle comparisons made, and how many matched.
    pub checks: (usize, usize),
    /// The fake, kept alive until the test checks its transcript.
    pub _github: Arc<FakeGitHub>,
}

#[derive(Clone, Debug)]
struct Pending {
    event: Event,
    at: i64,
    /// [`Bounds::of`].
    bound: i64,
    /// [`Bounds::tag_digests`].
    tag_digests: i64,
    /// The package the event changed; `None` for a push, which may change
    /// anything in the repository.
    package: Option<String>,
}

impl Pending {
    fn new(bounds: &Bounds, event: Event, wait: u32, at: i64, package: Option<String>) -> Self {
        Self {
            event,
            at,
            bound: bounds.of(event, wait),
            tag_digests: bounds.tag_digests(event, wait),
            package,
        }
    }
    /// Whether this event can explain a difference in `group`. Only a tag
    /// move, or a push, explains a difference in `tagDigests` alone.
    fn covers(&self, group: &Group) -> bool {
        let Some(package) = &self.package else {
            return true;
        };
        let names = |dep: &String| dep == package || dep.ends_with(&format!("/{package}"));
        match group {
            Group::Dependency(dep) | Group::Rejected(dep) => names(dep),
            Group::TagDigests(dep) => self.event == Event::ActionTagMove && names(dep),
            Group::Branch(branch) => {
                let slug = package.replace(['/', '.'], "-");
                branch.contains(&format!("/{slug}-")) || branch.contains(&format!("-{slug}-"))
            }
            Group::Row => false,
        }
    }
    /// When a difference in `group` this event explains is past its
    /// bound; `known` applies the longer bound of a known staleness.
    fn deadline(&self, group: &Group, known: bool) -> i64 {
        let bound = match group {
            Group::TagDigests(_) if known => self.tag_digests,
            _ => self.bound,
        };
        self.at + bound
    }
}

/// Where the server's settled answer differs from the oracle's.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    /// A dependency's report entry, by package.
    Dependency(String),
    /// Only a dependency's `metadata.tagDigests`, which has its own bound
    /// after a tag move, see [`Bounds::tag_digests`].
    TagDigests(String),
    /// Only `metadata.lookup.rejected` of a dependency with major, minor
    /// and patch updates disabled: a known fault of today's server, never
    /// a violation past its normal bound.
    ///
    /// Such a dependency loads no catalog of its own, so its rejected
    /// (deprecated or yanked) releases come from a catalog another
    /// dependency in the same run loaded under the same key, or are empty
    /// when none did. Its row therefore depends on which repositories share
    /// the run, not on time, and no bound ends the difference.
    Rejected(String),
    /// A PR the Count should have open and has not, or the reverse.
    Branch(String),
    /// Anything else in the report row: the commit, warnings, failures.
    Row,
}

impl std::fmt::Display for Group {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Group::Dependency(dep) => write!(f, "dependency {dep}"),
            Group::TagDigests(dep) => write!(f, "tagDigests of {dep}"),
            Group::Rejected(dep) => write!(f, "rejected releases of {dep}"),
            Group::Branch(branch) => write!(f, "PR {branch}"),
            Group::Row => f.write_str("row"),
        }
    }
}

/// How far past its bounds a difference got.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    /// Past its normal bound, within a known fault's longer bound.
    Known,
    /// Past every bound: fails the run.
    Violation,
}

/// What one observation of a repository books.
struct Booked {
    /// Each event it absorbed, with its staleness.
    absorbed: Vec<(Event, i64)>,
    /// Each difference newly past a bound.
    findings: Vec<(Verdict, Violation)>,
}

/// The oracle's bookkeeping for one repository.
#[derive(Default)]
struct Track {
    pending: Vec<Pending>,
    /// Each current difference: when it was first seen, and its last diff.
    seen: BTreeMap<Group, (i64, String)>,
    /// The verdict each current difference already got.
    reported: BTreeMap<Group, Verdict>,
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
            // A push is absorbed once the row names its commit; it may
            // still explain any difference, so it covers every group.
            let open = if p.package.is_none() {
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
            let reported = self.reported.get(&group).copied();
            if let Some((verdict, violation)) = judge(
                repo,
                &group,
                since,
                &self.seen[&group].1,
                &covering,
                now,
                sweep,
                reported,
            ) {
                self.reported.insert(group, verdict);
                findings.push((verdict, violation));
            }
        }
        Booked { absorbed, findings }
    }
}

/// The verdict on a difference in `group` at `now`, when it is worse than
/// the one it already got.
#[allow(clippy::too_many_arguments)]
fn judge(
    repo: &str,
    group: &Group,
    since: i64,
    diff: &str,
    covering: &[&Pending],
    now: i64,
    sweep: i64,
    reported: Option<Verdict>,
) -> Option<(Verdict, Violation)> {
    let deadline = |known: bool| match group {
        Group::Rejected(_) if known => i64::MAX,
        _ => covering
            .iter()
            .map(|p| p.deadline(group, known))
            .max()
            .unwrap_or(since + sweep + SLACK_MS),
    };
    let verdict = if now > deadline(true) {
        Verdict::Violation
    } else if now > deadline(false) {
        Verdict::Known
    } else {
        return None;
    };
    if reported >= Some(verdict) {
        return None;
    }
    let oldest = covering.iter().map(|p| p.at).min().unwrap_or(since);
    let mut events: Vec<&'static str> = covering.iter().map(|p| p.event.name()).collect();
    events.sort();
    events.dedup();
    Some((
        verdict,
        Violation {
            repo: repo.to_owned(),
            at: world::iso(now),
            events,
            age_minutes: (now - oldest) / 60_000,
            detail: format!("{group}: {diff}"),
        },
    ))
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
    days: Vec<Day>,
    tracks: BTreeMap<String, Track>,
    staleness: BTreeMap<&'static str, Vec<i64>>,
    violations: Vec<Violation>,
    known: Vec<Violation>,
    checks: (usize, usize),
    /// Each repository's report row from its last full run.
    rows: BTreeMap<String, patchula_report::Repository>,
    moves: u32,
    advisories: u32,
}

fn settings(reports: &std::path::Path) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.pkl");
    std::fs::write(
        &path,
        format!(
            "amends \"PatchulaSettings.pkl\"\nserver {{\n  coalescingMs = 0\n  reportDirectory = {:?}\n  reportsKept = 100000\n}}\n",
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
    let github = Arc::new(FakeGitHub::new(&repos[0].name));
    {
        let mut state = github.state();
        state.installations = vec![INSTALLATION];
    }
    for repo in &repos[1..] {
        github.add_repository(&repo.name, true);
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
    });
    let pem = patchula_testkit::app_key::AppKey::generate().pkcs1_pem();
    let app = patchula_github::app::App::new(
        INSTALLATION,
        pem.as_bytes(),
        transport.clone(),
        &patchula_github::Options {
            api_url: reqwest::Url::parse("https://api.github.com/").unwrap(),
            ..Default::default()
        },
    )
    .unwrap();
    let reports = tempfile::tempdir().unwrap();
    let settings = settings(reports.path());
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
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
        days: Vec::new(),
        tracks,
        staleness: BTreeMap::new(),
        violations: Vec::new(),
        known: Vec::new(),
        checks: (0, 0),
        rows: BTreeMap::new(),
        moves: 0,
        advisories: 0,
    };
    sim.walk().await;
    patchula_cache::clock::thaw();
    Outcome {
        bounds: sim.bounds.table(),
        days: sim.days,
        staleness: sim.staleness,
        violations: sim.violations,
        known: sim.known,
        checks: sim.checks,
        _github: sim.github,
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
                self.sweep().await;
                next_sweep = testing::sweep_after(&self.settings, self.clock())
                    .unwrap()
                    .timestamp_millis();
            } else {
                let (at, event) = events.next().unwrap();
                self.set_clock(at);
                self.fire(event).await;
            }
        }
    }

    async fn sweep(&mut self) {
        self.server.sweep(&self.settings).await.unwrap();
        self.day().sweeps += 1;
        self.drain().await;
        let all: Vec<String> = self.tracks.keys().cloned().collect();
        self.check(&all).await;
        if !self.config.transcript {
            patchula_testkit::transcripts::discard();
            self.github.state().log.clear();
            self.github.state().traffic.clear();
            self.hosts.clear();
        }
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
        for entry in std::fs::read_dir(self.reports.path()).unwrap() {
            let path = entry.unwrap().path();
            let report: patchula_report::Report =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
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
        let day = self.day();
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

    fn pend(&mut self, repo: usize, event: Event, at: i64, package: Option<usize>) {
        let wait = self.repos[repo].wait;
        let package = package.map(|index| self.world.lock().unwrap().packages[index].name.clone());
        let pending = Pending::new(&self.bounds, event, wait, at, package);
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
                    self.pend(*r, event, now, Some(index));
                    let wait = self.repos[*r].wait;
                    if event == Event::Publish && wait > 0 {
                        self.pend(
                            *r,
                            Event::Eligible,
                            now + i64::from(wait) * HOUR_MS,
                            Some(index),
                        );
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
                    self.pend(*r, event, now, Some(index));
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
                    self.pend(*r, event, now, Some(index));
                }
                readers
            }
            Event::Push | Event::DroppedPush => {
                let r = self.rng.below(self.repos.len());
                self.push(r);
                if event == Event::Push {
                    self.deliver(r).await;
                }
                self.pend(r, event, now, None);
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
                    self.pend(*r, event, now, Some(index));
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
    /// then they move a dependency to its newest release themselves.
    fn push(&mut self, r: usize) {
        let world = self.world.lock().unwrap();
        let repo = &mut self.repos[r];
        repo.pushes += 1;
        let npm: Vec<usize> = repo
            .deps
            .keys()
            .copied()
            .filter(|i| world.packages[*i].kind == Kind::Npm)
            .collect();
        if !npm.is_empty() && self.rng.chance(0.3) {
            let index = npm[self.rng.below(npm.len())];
            repo.deps
                .insert(index, world.packages[index].latest().version.clone());
        }
        let files = repo.files(&world);
        self.github
            .seed_files_on(&repo.name, "main", &repo.head(), &files, vec![]);
    }

    async fn deliver(&mut self, r: usize) {
        use hmac::{KeyInit, Mac};
        let repo = &self.repos[r];
        let body = serde_json::to_vec(&serde_json::json!({
            "ref": "refs/heads/main", "after": repo.head(),
            "installation": {"id": INSTALLATION}, "sender": {"login": "octo-dev"},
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

    /// Compares each of `repos` with the oracle's fresh answer.
    async fn check(&mut self, repos: &[String]) {
        self.transport.on.store(false, Ordering::SeqCst);
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let (credentials, _) =
            patchula_engine::settings::credentials(&self.settings, Some(INSTALLATION));
        let engine = Engine::from_settings(
            &self.settings,
            credentials,
            Auth::Credentials(self.app.installation(INSTALLATION)),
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
                    repositories: repos.to_vec(),
                    ..Options::default()
                },
                true,
                false,
                self.clock(),
            )
            .await
            .unwrap();
        let mut verdicts = Vec::new();
        for repo in repos {
            // The settled answer is the row of the repository's last full
            // run: a quiet sweep finishes a repository only when its replay
            // hashes the same.
            let oracle = report.repositories.iter().find(|r| &r.repository == repo);
            let mut groups = match (self.rows.get(repo), oracle) {
                (Some(old), Some(new)) => differences(old, new),
                _ => BTreeMap::from([(Group::Row, "no settled or oracle row".to_owned())]),
            };
            // A dry run reads no PR inventory, so every branch it would
            // keep open reads `planned`: compare that set with the PRs the
            // Count really has open.
            let planned: BTreeSet<String> = report
                .actions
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
        for (verdict, violation) in booked.findings {
            match verdict {
                Verdict::Known => self.known.push(violation),
                Verdict::Violation => self.violations.push(violation),
            }
        }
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
            let group = if without(old, &["tagDigests"]) == without(new, &["tagDigests"]) {
                Group::TagDigests(package)
            } else if [old, new]
                .iter()
                .all(|d| d.is_some_and(|d| report_only(&d.1)))
                && without(old, &["tagDigests", "lookup.rejected"])
                    == without(new, &["tagDigests", "lookup.rejected"])
            {
                Group::Rejected(package)
            } else {
                Group::Dependency(package)
            };
            (
                group,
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

/// A dependency's report entry without the `metadata` fields `paths`
/// names (`lookup.rejected` is `rejected` inside `lookup`).
fn without(dep: Option<&(String, serde_json::Value)>, paths: &[&str]) -> Option<serde_json::Value> {
    dep.map(|d| {
        let mut value = d.1.clone();
        for path in paths {
            let mut node = value.get_mut("metadata");
            let mut keys = path.split('.').peekable();
            while let (Some(key), Some(parent)) = (keys.next(), node) {
                if keys.peek().is_none() {
                    parent.as_object_mut().map(|m| m.remove(key));
                    node = None;
                } else {
                    node = parent.get_mut(key);
                }
            }
        }
        value
    })
}

/// Whether a dependency's report entry has major, minor and patch
/// updates disabled, so it loads no catalog of its own.
fn report_only(dep: &serde_json::Value) -> bool {
    let disabled = &dep["metadata"]["lookup"]["disabledUpdates"];
    ["major", "minor", "patch"].iter().all(|kind| {
        disabled
            .as_array()
            .is_some_and(|d| d.iter().any(|v| v == kind))
    })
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
    out.push_str("\treq:total\n");
    for (index, day) in outcome.days.iter().enumerate() {
        out.push_str(&format!("{index}\t{}\t{}", day.sweeps, day.batches));
        for status in &statuses {
            out.push_str(&format!("\t{}", day.runs.get(*status).unwrap_or(&0)));
        }
        out.push_str(&format!("\t{}\t{}", day.quiet, day.worker_ms / 1000));
        for host in &hosts {
            out.push_str(&format!("\t{}", day.requests.get(*host).unwrap_or(&0)));
        }
        out.push_str(&format!("\t{}\n", day.requests.values().sum::<u64>()));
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
    out.push_str(&format!(
        "\nchecks\t{}\tmatched\t{}\tviolations\t{}\tknown\t{}\n",
        outcome.checks.0,
        outcome.checks.1,
        outcome.violations.len(),
        outcome.known.len()
    ));
    for (label, list) in [
        ("violation", &outcome.violations),
        ("known", &outcome.known),
    ] {
        for v in list {
            out.push_str(&format!(
                "{label}\t{}\t{}\t{}\t{} min\t{}\n",
                v.repo,
                v.at,
                v.events.join(","),
                v.age_minutes,
                v.detail
            ));
        }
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
    };

    fn pending(event: Event, wait: u32, at: i64) -> Pending {
        Pending::new(&BOUNDS, event, wait, at, Some("acme/setup".to_owned()))
    }

    fn observe(track: &mut Track, now: i64, groups: &[Group]) -> Booked {
        let groups = groups.iter().map(|g| (g.clone(), "diff".to_owned()));
        track.observe("o/r", now, HOUR_MS, groups.collect())
    }

    fn verdicts(findings: &[(Verdict, Violation)]) -> Vec<Verdict> {
        findings.iter().map(|f| f.0).collect()
    }

    #[test]
    fn a_difference_that_heals_after_its_deadline_between_checks_is_a_violation() {
        let dep = Group::Dependency("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::ImageTagMove, 0, 0));
        let findings = observe(&mut track, 60 * MIN, std::slice::from_ref(&dep)).findings;
        assert!(findings.is_empty(), "within the 65 min bound");
        let Booked { absorbed, findings } = observe(&mut track, 120 * MIN, &[]);
        assert_eq!(absorbed, vec![(Event::ImageTagMove, 120 * MIN)]);
        assert_eq!(verdicts(&findings), vec![Verdict::Violation]);
        assert_eq!(findings[0].1.age_minutes, 120);
    }

    #[test]
    fn a_difference_that_heals_within_its_deadline_passes() {
        let dep = Group::Dependency("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::ImageTagMove, 0, 0));
        observe(&mut track, 30 * MIN, std::slice::from_ref(&dep));
        let Booked { absorbed, findings } = observe(&mut track, 60 * MIN, &[]);
        assert_eq!(absorbed, vec![(Event::ImageTagMove, 60 * MIN)]);
        assert!(findings.is_empty());
    }

    #[test]
    fn a_tag_digests_difference_with_no_tag_move_behind_it_is_a_violation() {
        let digests = Group::TagDigests("acme/setup".to_owned());
        let mut track = Track::default();
        // A held-back release explains a dependency difference for a day,
        // not one in `tagDigests` alone.
        track.pending.push(pending(Event::Publish, 24, 0));
        observe(&mut track, 0, std::slice::from_ref(&digests));
        let findings = observe(&mut track, 2 * HOUR_MS, std::slice::from_ref(&digests)).findings;
        assert_eq!(verdicts(&findings), vec![Verdict::Violation]);
    }

    #[test]
    fn a_tag_digests_difference_after_a_tag_move_is_known_until_the_catalog_window_ends() {
        let digests = Group::TagDigests("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::ActionTagMove, 24, 0));
        let findings = observe(&mut track, 2 * HOUR_MS, std::slice::from_ref(&digests)).findings;
        assert_eq!(verdicts(&findings), vec![Verdict::Known]);
        let findings = observe(&mut track, 24 * HOUR_MS, std::slice::from_ref(&digests)).findings;
        assert!(findings.is_empty(), "23 h + sweep + slack not yet past");
        let findings = observe(&mut track, 25 * HOUR_MS, std::slice::from_ref(&digests)).findings;
        assert_eq!(verdicts(&findings), vec![Verdict::Violation]);
    }

    #[test]
    fn rejected_releases_of_a_report_only_dependency_stay_known() {
        let rejected = Group::Rejected("acme/setup".to_owned());
        let mut track = Track::default();
        observe(&mut track, 0, std::slice::from_ref(&rejected));
        let findings = observe(&mut track, 2 * HOUR_MS, std::slice::from_ref(&rejected)).findings;
        assert_eq!(verdicts(&findings), vec![Verdict::Known]);
        let findings = observe(&mut track, 48 * HOUR_MS, &[]).findings;
        assert!(findings.is_empty(), "already reported as known");
    }

    #[test]
    fn only_a_dependency_with_every_version_update_disabled_is_report_only() {
        let entry = |disabled: &[&str]| serde_json::json!({"metadata": {"lookup": {"disabledUpdates": disabled, "rejected": []}}});
        assert!(report_only(&entry(&[
            "major", "minor", "patch", "pin", "digest"
        ])));
        assert!(!report_only(&entry(&["major", "minor"])));
        let stripped = without(
            Some(&(String::new(), entry(&["major"]))),
            &["lookup.rejected"],
        )
        .unwrap();
        assert_eq!(
            stripped["metadata"]["lookup"],
            serde_json::json!({"disabledUpdates": ["major"]})
        );
    }

    #[test]
    fn a_dependency_difference_after_a_tag_move_keeps_the_sweep_bound() {
        let dep = Group::Dependency("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::ActionTagMove, 24, 0));
        let findings = observe(&mut track, 2 * HOUR_MS, std::slice::from_ref(&dep)).findings;
        assert_eq!(verdicts(&findings), vec![Verdict::Violation]);
    }
}
