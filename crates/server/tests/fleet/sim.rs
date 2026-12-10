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
    /// Pushes a person makes straight to a repository's default branch,
    /// per repository and day, delivered or not.
    pub pushes: f64,
    /// Threads the oracle's dry runs share; the summary is the same at any
    /// count.
    pub threads: usize,
    /// The rate of the other GitHub-side events (PR merges and closes,
    /// dashboard ticks, check events, dropped PR webhooks), as a share of
    /// [`GITHUB_RATES`]: 1.0 is the busy fleet those rates describe, 0.0
    /// turns them off.
    pub github: f64,
}

/// Each GitHub-side event's rate per repository and day at
/// `Config::github = 1.0`, a busy fleet: most default-branch moves are
/// merged PRs, busy repositories see several completed check suites a day
/// (drawn as events of their own, apart from pushes and PR updates), and a
/// person merges or closes one of the Count's open PRs every few days.
/// Dashboard ticks count over the repositories with a dashboard.
pub const GITHUB_RATES: [(Event, f64); 6] = [
    (Event::PersonMerge, 1.5),
    (Event::CountMerge, 0.3),
    (Event::CountClose, 0.05),
    (Event::DashboardTick, 0.4),
    (Event::CheckCompleted, 4.0),
    (Event::DroppedPrWebhook, 0.03),
];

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
    /// A person merged someone's PR: a push to the default branch, and a
    /// `pull_request` delivery the server ignores.
    PersonMerge,
    /// A person merged one of the Count's PRs.
    CountMerge,
    /// A person closed one of the Count's PRs unmerged.
    CountClose,
    /// A person ticked the dashboard's re-check box.
    DashboardTick,
    /// A check suite completed on a PR: the Count's or someone else's.
    CheckCompleted,
    /// A merge or close of one of the Count's PRs whose deliveries were
    /// all lost, its push's included.
    DroppedPrWebhook,
    /// A push adding `patchula.pkl` to a repository without one, which the
    /// server hears about through its webhook.
    ConfigAdded,
    /// A push adding `patchula.pkl` whose webhook never arrived.
    DroppedConfigAdded,
}

impl Event {
    pub const ALL: [Event; 18] = [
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
        Event::PersonMerge,
        Event::CountMerge,
        Event::CountClose,
        Event::DashboardTick,
        Event::CheckCompleted,
        Event::DroppedPrWebhook,
        Event::ConfigAdded,
        Event::DroppedConfigAdded,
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
            Event::PersonMerge => "person-pr-merge",
            Event::CountMerge => "count-pr-merge",
            Event::CountClose => "count-pr-close",
            Event::DashboardTick => "dashboard-tick",
            Event::CheckCompleted => "check-completed",
            Event::DroppedPrWebhook => "dropped-pr-webhook",
            Event::ConfigAdded => "config-added",
            Event::DroppedConfigAdded => "dropped-config-added",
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
                // A delivered webhook runs the repository at once.
                Event::Push
                | Event::PersonMerge
                | Event::CountMerge
                | Event::CountClose
                | Event::DashboardTick
                | Event::CheckCompleted
                | Event::ConfigAdded => 0,
                // The next sweep's probe sees the push, merge or close, or
                // a config a push added to a repository that settled
                // without one, and runs the repository.
                Event::DroppedPush | Event::DroppedPrWebhook | Event::DroppedConfigAdded => {
                    self.sweep
                }
                // Hinted digests are read again on every sweep.
                Event::ActionTagMove | Event::ImageTagMove => self.sweep,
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
            Event::Push
            | Event::PersonMerge
            | Event::CountMerge
            | Event::CountClose
            | Event::DashboardTick
            | Event::CheckCompleted
            | Event::ConfigAdded => "slack",
            Event::DroppedPush | Event::DroppedPrWebhook | Event::DroppedConfigAdded => {
                "sweep (its probe) + slack"
            }
            Event::ActionTagMove | Event::ImageTagMove => "sweep + slack",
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
/// The differential's shadow requests are forwarded uncounted.
struct Counting {
    hosts: Arc<Hosts>,
    on: AtomicBool,
    counts: Mutex<BTreeMap<String, u64>>,
    /// GitHub requests by API, phase, endpoint class, call site and answer
    /// (`2xx`, `304`, `other`).
    github: Mutex<BTreeMap<String, u64>>,
    /// Requests quiet checks sent, by host.
    replay: Mutex<BTreeMap<String, u64>>,
    /// The poller is running, so what is sent is its.
    polling: AtomicBool,
    /// Repositories a GitHub write named since the last drain.
    wrote: Mutex<BTreeSet<String>>,
}

/// The fleet repository a GitHub write names: by its REST path, or by the
/// `fleet/repo-NNN` a GraphQL mutation's variables carry.
fn written_repository(request: &reqwest::Request) -> Option<String> {
    let path = request.url().path();
    if path == "/graphql" {
        let body = request
            .body()
            .and_then(|b| b.as_bytes())
            .unwrap_or_default();
        let text = String::from_utf8_lossy(body);
        let prefix = format!("{}/repo-", fleet::OWNER);
        let at = text.find(&prefix)?;
        let digits: String = text[at + prefix.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        return Some(format!("{prefix}{digits}"));
    }
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["repos", owner, name, ..] if *owner == fleet::OWNER => Some(format!("{owner}/{name}")),
        _ => None,
    }
}

/// Whether `request` writes on GitHub.
fn github_write(request: &reqwest::Request) -> bool {
    if request.url().path() == "/graphql" {
        let body = request
            .body()
            .and_then(|b| b.as_bytes())
            .unwrap_or_default();
        let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        return value["query"]
            .as_str()
            .unwrap_or_default()
            .trim_start()
            .starts_with("mutation");
    }
    request.method() != reqwest::Method::GET && !request.url().path().starts_with("/app/")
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
        ("GET", ["repos", _, _]) => "head:repository",
        ("GET", ["repos", _, _, "branches", _]) => "head:branch",
        ("GET", ["repos", _, _, "branches"]) => "inventory:branch-list",
        ("GET", ["repos", _, _, "pulls"]) => {
            let query: BTreeMap<_, _> = request.url().query_pairs().collect();
            if query.get("state").is_some_and(|state| state == "all") {
                "pr-reads:list-all"
            } else if query.get("page").is_some_and(|page| page != "1") {
                "pr-reads:list-open-later-page"
            } else {
                "pr-reads:list-open"
            }
        }
        ("GET", ["repos", _, _, "pulls", _]) => "pr-reads:pull",
        ("GET", ["repos", _, _, "issues", ..]) => "pr-reads:issue",
        ("GET", ["repos", _, _, "pulls", ..]) => "pr-reads:other",
        ("GET", ["repos", _, _, "git", "ref" | "refs" | "matching-refs", ..]) => "git-reads:ref",
        ("GET", ["repos", _, _, "git", "commits", ..]) => "git-reads:commit",
        ("GET", ["repos", _, _, "git", "trees", ..]) => "git-reads:tree",
        ("GET", ["repos", _, _, "git", "blobs", ..]) => "git-reads:blob",
        ("GET", ["repos", _, _, "compare", ..]) => "git-reads:compare",
        ("GET", ["repos", _, _, "commits" | "contents" | "git", ..]) => "git-reads:other",
        ("GET", _) => "rest-other",
        _ => "writes",
    }
}

impl Transport for Counting {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        if patchula_http::site::uncounted(&request) {
            return self.hosts.send(request);
        }
        let mut booked = None;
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
                let site = patchula_http::site::current().unwrap_or("-");
                booked = Some(format!(
                    "{api}\t{phase}\t{}\t{site}",
                    github_class(&request)
                ));
                if phase == "run"
                    && github_write(&request)
                    && let Some(repo) = written_repository(&request)
                {
                    self.wrote.lock().unwrap().insert(repo);
                }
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
        let exchange = self.hosts.send(request);
        Box::pin(async move {
            let response = exchange.await;
            if let Some(key) = booked {
                let answer = match &response {
                    Ok(r) if r.status == reqwest::StatusCode::NOT_MODIFIED => "304",
                    Ok(r) if r.status.is_success() => "2xx",
                    _ => "other",
                };
                *self
                    .github
                    .lock()
                    .unwrap()
                    .entry(format!("{key}\t{answer}"))
                    .or_default() += 1;
            }
            response
        })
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
    /// Repository runs a changed re-read left stale, each run again.
    pub recheck_changes: u64,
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
    /// Wall-clock milliseconds quiet checks took: their CPU, which the
    /// paused clock does not charge.
    pub replay_wall_ms: u64,
    /// Repositories the quiet check found quiet from their input rows,
    /// without a lookup.
    pub inputs_stood: usize,
    /// Full runs by cause: the claim's priority, and for a sweep claim the
    /// quiet check's verdict.
    pub causes: BTreeMap<String, usize>,
    /// Full runs that wrote on GitHub, by cause.
    pub wrote: BTreeMap<String, usize>,
    /// Full runs by restore outcome and reason.
    pub restores: BTreeMap<String, usize>,
    /// Plans the receipts did not settle, by reason.
    pub fallbacks: BTreeMap<String, usize>,
    /// Scheduled events that found nothing to act on (no open Count PR to
    /// merge, no dashboard to tick).
    pub skipped: BTreeMap<&'static str, usize>,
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
    /// The differential's cold runs after the server's runs, and the
    /// settled repositories they checked.
    pub differentials: (u64, u64),
    /// The differential's findings: the simulation collects them, and
    /// reports them with its numbers, instead of stopping at the first.
    pub findings: Vec<String>,
}

#[derive(Clone, Debug)]
struct Pending {
    event: Event,
    at: i64,
    /// [`Bounds::of`].
    bound: i64,
    /// What the event changed.
    reach: Reach,
    /// Whether it happened before the repository gained its config and
    /// was inherited then, see [`inherited`]. Its absorption records no
    /// staleness: the repository had no answer to be stale in.
    inherited: bool,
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
    /// A lost merge or close of the Count's PR on this branch: the commit
    /// (a merge moves it), the open PR set, and the dependency the branch
    /// updates.
    Pull(String),
}

impl Pending {
    fn new(bounds: &Bounds, event: Event, wait: u32, at: i64, reach: Reach) -> Self {
        Self {
            event,
            at,
            bound: bounds.of(event, wait),
            reach,
            inherited: false,
        }
    }
    /// The same event, inherited by a repository that gained a config.
    fn inherited(self) -> Self {
        Self {
            inherited: true,
            ..self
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
            Reach::Pull(branch) => match group {
                Group::Row | Group::Branch(_) => true,
                Group::Dependency(dep) => names(dep, &Group::Branch(branch.clone())),
            },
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
    /// Each event it absorbed, with its staleness, but for the inherited
    /// ones, which record none.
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
    /// Every event that reached the repository, as `instant event`, for a
    /// violation's detail.
    history: Vec<String>,
}

impl Track {
    /// Books one comparison at `now` and returns the staleness of each
    /// event it absorbs and each difference newly past a bound. `settled`
    /// is whether the comparison had both the server's settled row and
    /// the oracle's.
    ///
    /// An event is absorbed once no difference it could explain remains,
    /// and its staleness runs from the event's own instant. Without a
    /// settled row, as before a repository's first settled run, the
    /// comparison says nothing about its dependencies, so it absorbs no
    /// event: one it cannot see stays pending until a settled comparison
    /// absorbs it or its own deadline passes, and one dropped at its
    /// deadline records no staleness. A difference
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
        settled: bool,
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
            if open || (!settled && now <= p.deadline()) {
                kept.push(p);
            } else if settled && !p.inherited {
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

/// An upstream event: a package's release, deprecation, advisory or moved
/// tag, at its own instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Upstream {
    event: Event,
    at: i64,
    package: usize,
}

/// The events of `upstream` a repository that gains a config at `now`
/// inherits: those of a package it `reads` whose bound, at its `wait`, has
/// not ended, with the release reaching `wait` that each publish brings.
/// The server reads stored catalogs and advisory listings for it by the
/// same reuse rules as for every other reader, so a release published
/// before its config may be missing from its first runs' answers until its
/// own bound ends, as it may be from theirs.
fn inherited(
    upstream: &[Upstream],
    reads: impl Fn(usize) -> bool,
    wait: u32,
    now: i64,
    bounds: &Bounds,
) -> Vec<Upstream> {
    let mut events = Vec::new();
    for &earlier in upstream.iter().filter(|u| reads(u.package)) {
        events.push(earlier);
        if earlier.event == Event::Publish && wait > 0 {
            events.push(Upstream {
                event: Event::Eligible,
                at: earlier.at + i64::from(wait) * HOUR_MS,
                ..earlier
            });
        }
    }
    events.retain(|u| u.at + bounds.of(u.event, wait) > now);
    events
}

struct Sim {
    config: Config,
    settings: Settings,
    bounds: Bounds,
    start: i64,
    now: i64,
    rng: Rng,
    /// Draws the config-adding events and their repositories, apart from
    /// `rng`, so adding them leaves every other event as it was.
    side: Rng,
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
    /// Every upstream event so far, by package, whichever repositories read
    /// it then: a repository that gains a config inherits those still
    /// inside their bounds.
    upstream: Vec<Upstream>,
    staleness: BTreeMap<&'static str, Vec<i64>>,
    violations: Vec<Violation>,
    checks: (usize, usize),
    /// Each repository's report row from its last full run that was not
    /// stale: a stale run settled nothing.
    rows: BTreeMap<String, patchula_report::Repository>,
    /// Repositories a run left stale, which the server runs again once the
    /// requeue delay passes, and when that is.
    requeued: (BTreeSet<String>, Option<i64>),
    moves: u32,
    advisories: u32,
    /// `patchula_engine::rechecked` at the last drain.
    rechecked: u64,
    /// `patchula_engine::recheck_changes` at the last drain.
    recheck_changes: u64,
    /// `patchula_engine::replay_time` at the last drain.
    replay: patchula_engine::ReplayTime,
    /// The debug events full runs are booked from.
    capture: crate::capture::Capture,
    /// `(repository, branch)` of every Count PR a person closed unmerged.
    closed: BTreeSet<(String, String)>,
    /// Webhook deliveries posted so far, for their ids.
    deliveries: u64,
    /// Real time the oracle's dry runs took, for the run's stderr.
    oracle_wall: std::time::Duration,
    /// Each repository's latest oracle row and planned branches, for a
    /// violation's dump.
    oracle: BTreeMap<String, (Option<patchula_report::Repository>, BTreeSet<String>)>,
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

pub async fn run(config: Config, capture: crate::capture::Capture) -> Outcome {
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
    // Conditional reads revalidate as they would on GitHub, so 304s count
    // apart from 2xx.
    github.state().settings.etags = true;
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
        wrote: Mutex::default(),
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
    let side = Rng::new(config.seed ^ 0xc0f1_9add);
    let mut sim = Sim {
        bounds: Bounds::new(&settings, start),
        config,
        settings,
        start: start_ms,
        now: start_ms,
        side,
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
        upstream: Vec::new(),
        staleness: BTreeMap::new(),
        violations: Vec::new(),
        checks: (0, 0),
        rows: BTreeMap::new(),
        requeued: (BTreeSet::new(), None),
        moves: 0,
        advisories: 0,
        rechecked: patchula_engine::rechecked(),
        recheck_changes: patchula_engine::recheck_changes(),
        replay: patchula_engine::replay_time(),
        capture,
        closed: BTreeSet::new(),
        deliveries: 0,
        oracle_wall: std::time::Duration::ZERO,
        oracle: BTreeMap::new(),
    };
    let differentials = testing::differentials();
    let collect = testing::Collect::start();
    sim.walk().await;
    patchula_cache::clock::thaw();
    let after = testing::differentials();
    // Real time is not part of the summary, which a seed reproduces.
    eprintln!(
        "oracle wall time: {:.1} s on {} threads",
        sim.oracle_wall.as_secs_f64(),
        sim.config.threads
    );
    let findings = collect.take();
    drop(collect);
    for finding in &findings {
        dump(&format!("differential finding: {finding}\n"));
    }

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
        differentials: (after.0 - differentials.0, after.1 - differentials.1),
        findings,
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

/// Repositories per oracle work unit: one cold dry run.
const ORACLE_UNIT: usize = 8;

/// Marks every request the oracle sends uncounted, so the fakes answer it
/// without logging it, charging latency or spending a rule, from whichever
/// thread sends it.
struct Uncounted(Arc<Counting>);

impl Transport for Uncounted {
    fn send(&self, mut request: reqwest::Request) -> Exchange<'_> {
        request.headers_mut().insert(
            patchula_http::site::UNCOUNTED,
            reqwest::header::HeaderValue::from_static("1"),
        );
        self.0.send(request)
    }
}

/// What the oracle's dry runs need, shared by its threads.
struct Oracle {
    settings: Settings,
    app: Arc<patchula_github::app::App>,
    transport: Arc<Uncounted>,
    now: chrono::DateTime<chrono::Utc>,
}

impl Oracle {
    /// Each unit's dry-run report, in unit order. `threads` threads take the
    /// units in turn, each on its own paused current-thread runtime; the
    /// process-wide clock stays frozen at `now` while they run, since the
    /// walk waits for them.
    fn run(&self, units: &[(u64, Vec<String>)], threads: usize) -> Vec<patchula_report::Report> {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let results: Mutex<Vec<Option<patchula_report::Report>>> =
            Mutex::new(units.iter().map(|_| None).collect());
        std::thread::scope(|scope| {
            for _ in 0..threads.clamp(1, units.len().max(1)) {
                scope.spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .start_paused(true)
                        .build()
                        .expect("an oracle runtime");
                    loop {
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        let Some((installation, repositories)) = units.get(index) else {
                            break;
                        };
                        let report =
                            runtime.block_on(self.dry_run(*installation, repositories.clone()));
                        results.lock().unwrap()[index] = Some(report);
                    }
                });
            }
        });
        results
            .into_inner()
            .unwrap()
            .into_iter()
            .map(|report| report.expect("every unit ran"))
            .collect()
    }

    /// A dry run of `repositories` with an empty cache, under
    /// `installation`'s credentials, at the walk's instant.
    async fn dry_run(
        &self,
        installation: u64,
        repositories: Vec<String>,
    ) -> patchula_report::Report {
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
        engine
            .run_at(
                Options {
                    repositories,
                    ..Options::default()
                },
                true,
                false,
                self.now,
            )
            .await
            .unwrap()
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
        let n = self.repos.len() as f64;
        let dashboards = self.repos.iter().filter(|r| r.dashboard).count() as f64;
        let p = self.world.lock().unwrap().packages.len() as f64;
        let mut rates = vec![
            (Event::Publish, p * 0.06),
            (Event::Prerelease, p * 0.01),
            (Event::Deprecation, 0.5),
            (Event::Advisory, 1.0),
            (Event::LockAdvisory, 0.5),
            (Event::Push, n * self.config.pushes),
            (Event::DroppedPush, n * 0.04),
            (Event::ActionTagMove, 0.5),
            (Event::ImageTagMove, 0.5),
        ];
        for (event, rate) in GITHUB_RATES {
            let over = if event == Event::DashboardTick {
                dashboards
            } else {
                n
            };
            rates.push((event, over * rate * self.config.github));
        }
        let mut events = Vec::new();
        for day in 0..self.config.days {
            for &(event, rate) in &rates {
                // Every kind with a rate fires at least once on the first
                // day, so even the smallest configuration exercises each
                // bound.
                let count = self
                    .rng
                    .poisson(rate)
                    .max(usize::from(day == 0 && rate > 0.0));
                for _ in 0..count {
                    let minute = 60 * self.rng.below(24) + 1 + self.rng.below(58);
                    let at = self.start + i64::from(day) * DAY_MS + minute as i64 * 60_000;
                    events.push((at, event));
                }
            }
        }
        // Config-adding pushes come from their own generator.
        let unconfigured = self.repos.iter().filter(|r| !r.configured()).count() as f64;
        let side = [
            (Event::ConfigAdded, unconfigured * 0.1),
            (Event::DroppedConfigAdded, unconfigured * 0.05),
        ];
        for day in 0..self.config.days {
            for &(event, rate) in &side {
                let count = self
                    .side
                    .poisson(rate)
                    .max(usize::from(day == 0 && rate > 0.0));
                for _ in 0..count {
                    let minute = 60 * self.side.below(24) + 1 + self.side.below(58);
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
            // The server's workers claim a requeued repository as soon as
            // its delay passes; the walk wakes for it as for an event.
            if let Some(at) = self.requeued.1
                && next_event.is_none_or(|next| at <= next)
                && at < next_sweep
            {
                self.set_clock(at);
                self.poll().await;
                let names: Vec<String> = std::mem::take(&mut self.requeued.0)
                    .into_iter()
                    .filter(|name| self.tracks.contains_key(name))
                    .collect();
                self.requeued.1 = None;
                self.drain().await;
                if !names.is_empty() {
                    self.check(&names).await;
                }
                continue;
            }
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
        // Each claimed repository's priority, the strongest when it was
        // claimed more than once.
        let mut priorities: BTreeMap<String, patchula_cache::queue::Priority> = BTreeMap::new();
        for work in batches.iter().flat_map(|batch| &batch.work) {
            if !work.repo.is_empty() {
                let entry = priorities.entry(work.repo.clone()).or_insert(work.priority);
                *entry = (*entry).min(work.priority);
            }
        }
        let mut verdicts: BTreeMap<String, String> = BTreeMap::new();
        let mut restores: BTreeMap<String, String> = BTreeMap::new();
        let mut fallbacks: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for event in self.capture.take() {
            let Some(repo) = event.field("repo").map(str::to_ascii_lowercase) else {
                continue;
            };
            match event.message.as_str() {
                "quiet check" => {
                    verdicts.insert(repo, event.field("verdict").unwrap_or("?").to_owned());
                }
                "write receipt verification fallback" => {
                    fallbacks
                        .entry(repo)
                        .or_default()
                        .push(event.field("reason").unwrap_or("?").to_owned());
                }
                "write receipts restored" => {
                    let outcome = if event.field("complete") == Some("true") {
                        "complete".to_owned()
                    } else if let Some(reason) = event.field("reason") {
                        format!("partial:{reason}")
                    } else {
                        let mut why = Vec::new();
                        for flag in ["obsolete", "bannered"] {
                            if event.field(flag) == Some("true") {
                                why.push(flag.to_owned());
                            }
                        }
                        if event.field("unsettled").is_some_and(|n| n != "0") {
                            why.push("unsettled".to_owned());
                        }
                        let mut plans = fallbacks.get(&repo).cloned().unwrap_or_default();
                        plans.sort();
                        plans.dedup();
                        why.extend(plans.into_iter().map(|reason| format!("plan:{reason}")));
                        format!("partial:{}", why.join("+"))
                    };
                    restores.insert(repo, outcome);
                }
                _ => {}
            }
        }
        let wrote = std::mem::take(&mut *self.transport.wrote.lock().unwrap());
        let mut runs: BTreeMap<String, usize> = BTreeMap::new();
        let mut causes: BTreeMap<String, usize> = BTreeMap::new();
        let mut wrote_by_cause: BTreeMap<String, usize> = BTreeMap::new();
        let mut restored: BTreeMap<String, usize> = BTreeMap::new();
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
                let repo = row.repository.to_ascii_lowercase();
                let cause = match priorities.get(&repo) {
                    Some(patchula_cache::queue::Priority::Person) => "person".to_owned(),
                    Some(patchula_cache::queue::Priority::Check) => "check".to_owned(),
                    Some(patchula_cache::queue::Priority::Sweep) => format!(
                        "sweep:{}",
                        verdicts.get(&repo).map_or("no-quiet-check", String::as_str)
                    ),
                    None => "unclaimed".to_owned(),
                };
                if wrote.contains(&repo) {
                    *wrote_by_cause.entry(cause.clone()).or_default() += 1;
                }
                *causes.entry(cause).or_default() += 1;
                *restored
                    .entry(
                        restores
                            .get(&repo)
                            .cloned()
                            .unwrap_or_else(|| "none".to_owned()),
                    )
                    .or_default() += 1;
                if row.status == patchula_report::Status::Stale {
                    self.requeued.0.insert(row.repository.clone());
                    self.requeued.1.get_or_insert(
                        self.clock().timestamp_millis() + patchula_cache::queue::RETRY_MS,
                    );
                } else {
                    self.rows.insert(row.repository.clone(), row);
                }
            }
        }
        let counts = std::mem::take(&mut *self.transport.counts.lock().unwrap());
        let github = std::mem::take(&mut *self.transport.github.lock().unwrap());
        let replayed = std::mem::take(&mut *self.transport.replay.lock().unwrap());
        let replay = patchula_engine::replay_time();
        let since_replay = std::mem::replace(&mut self.replay, replay);
        let rechecked = patchula_engine::rechecked();
        let since = std::mem::replace(&mut self.rechecked, rechecked);
        let changes = patchula_engine::recheck_changes();
        let since_changes = std::mem::replace(&mut self.recheck_changes, changes);
        let day = self.day();
        day.rechecked += rechecked - since;
        day.recheck_changes += changes - since_changes;
        day.replay_ms += (replay.all - since_replay.all) / 1000;
        day.quiet_replay_ms += (replay.quiet - since_replay.quiet) / 1000;
        day.replay_wall_ms += (replay.wall - since_replay.wall) / 1000;
        day.inputs_stood += verdicts
            .values()
            .filter(|verdict| *verdict == "inputs-stand")
            .count();
        for (key, count) in github {
            *day.github.entry(key).or_default() += count;
        }
        for (host, count) in replayed {
            *day.replay_requests.entry(host).or_default() += count;
        }
        day.branch_writes += writes;
        for (cause, count) in causes {
            *day.causes.entry(cause).or_default() += count;
        }
        for (cause, count) in wrote_by_cause {
            *day.wrote.entry(cause).or_default() += count;
        }
        for (outcome, count) in restored {
            *day.restores.entry(outcome).or_default() += count;
        }
        for reason in fallbacks.into_values().flatten() {
            *day.fallbacks.entry(reason).or_default() += 1;
        }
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
        self.track(repo, pending);
    }

    fn track(&mut self, repo: usize, pending: Pending) {
        if let Some(track) = self.tracks.get_mut(&self.repos[repo].name) {
            let inherited = if pending.inherited {
                " (inherited)"
            } else {
                ""
            };
            track.history.push(format!(
                "{} {}{inherited}",
                world::iso(pending.at),
                pending.event.name()
            ));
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
                self.upstream.push(Upstream {
                    event,
                    at: now,
                    package: index,
                });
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
                self.upstream.push(Upstream {
                    event,
                    at: now,
                    package: index,
                });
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
                self.upstream.push(Upstream {
                    event,
                    at: now,
                    package: index,
                });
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
                    self.post_push(r).await;
                    self.drain().await;
                    Reach::Repository
                } else {
                    Reach::Push(moved)
                };
                self.pend_reach(r, event, now, reach);
                vec![r]
            }
            Event::PersonMerge => {
                let r = self.rng.below(self.repos.len());
                let number = self.person_pull(r);
                self.push(r);
                let pr = self.finish_pull(r, number, true);
                self.post_pull_closed(r, pr).await;
                self.post_push(r).await;
                self.drain().await;
                self.pend_reach(r, event, now, Reach::Repository);
                vec![r]
            }
            Event::CountMerge | Event::CountClose | Event::DroppedPrWebhook => {
                let Some((r, number)) = self.count_pull(None) else {
                    *self.day().skipped.entry(event.name()).or_default() += 1;
                    return;
                };
                let merge = match event {
                    Event::CountMerge => true,
                    Event::CountClose => false,
                    _ => self.rng.chance(0.7),
                };
                if merge {
                    self.merge_count_pull(r, number);
                }
                let pr = self.finish_pull(r, number, merge);
                let reach = if event == Event::DroppedPrWebhook {
                    Reach::Pull(pr["head"]["ref"].as_str().unwrap_or_default().to_owned())
                } else {
                    Reach::Repository
                };
                if event != Event::DroppedPrWebhook {
                    self.post_pull_closed(r, pr).await;
                    if merge {
                        self.post_push(r).await;
                    }
                    self.drain().await;
                }
                self.pend_reach(r, event, now, reach);
                vec![r]
            }
            Event::DashboardTick => {
                let Some(r) = self.tick_dashboard().await else {
                    *self.day().skipped.entry(event.name()).or_default() += 1;
                    return;
                };
                self.drain().await;
                self.pend_reach(r, event, now, Reach::Repository);
                vec![r]
            }
            Event::CheckCompleted => {
                let r = self.rng.below(self.repos.len());
                // Half land on one of the Count's PRs when there is one,
                // the rest on someone else's.
                let number = match self.rng.chance(0.5) {
                    true => self.count_pull(Some(r)).map(|(_, number)| number),
                    false => None,
                }
                .unwrap_or_else(|| self.person_pull(r));
                self.post_check(r, number).await;
                self.drain().await;
                self.pend_reach(r, event, now, Reach::Repository);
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
                self.upstream.push(Upstream {
                    event,
                    at: now,
                    package: index,
                });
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
            Event::ConfigAdded | Event::DroppedConfigAdded => {
                let unconfigured: Vec<usize> = (0..self.repos.len())
                    .filter(|r| !self.repos[*r].configured())
                    .collect();
                if unconfigured.is_empty() {
                    *self.day().skipped.entry(event.name()).or_default() += 1;
                    return;
                }
                let r = unconfigured[self.side.below(unconfigured.len())];
                self.add_config(r);
                if event == Event::ConfigAdded {
                    self.post_push(r).await;
                    self.drain().await;
                }
                self.pend_reach(r, event, now, Reach::Repository);
                let wait = self.repos[r].wait;
                let repo = &self.repos[r];
                let earlier = inherited(&self.upstream, |p| repo.reads(p), wait, now, &self.bounds);
                for Upstream { event, at, package } in earlier {
                    let reach = Reach::Package(self.name(package));
                    let pending = Pending::new(&self.bounds, event, wait, at, reach);
                    self.track(r, pending.inherited());
                }
                vec![r]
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

    /// A person's push adding `patchula.pkl` to repository `r`, which had
    /// none: from now on the Count writes its PRs and the oracle tracks it.
    fn add_config(&mut self, r: usize) {
        let world = self.world.lock().unwrap();
        let repo = &mut self.repos[r];
        repo.shape = fleet::Shape::Plain;
        repo.pushes += 1;
        let files = repo.files(&world);
        self.github
            .seed_files_on(&repo.name, "main", &repo.head(), &files, vec![]);
        self.tracks.insert(repo.name.clone(), Track::default());
    }

    /// Posts one signed webhook delivery for repository `r` through the
    /// server's router; the caller drains the queue.
    async fn post(&mut self, r: usize, event: &str, mut body: serde_json::Value) {
        use hmac::{KeyInit, Mac};
        let repo = &self.repos[r];
        body["installation"] = serde_json::json!({"id": repo.installation});
        body["repository"] = serde_json::json!({
            "id": r + 100, "full_name": repo.name, "default_branch": "main", "private": false,
        });
        if body.get("sender").is_none() {
            body["sender"] = serde_json::json!({"login": "octo-dev"});
        }
        let body = serde_json::to_vec(&body).unwrap();
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET).unwrap();
        mac.update(&body);
        let signature: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        self.deliveries += 1;
        let request = axum::http::Request::post("/webhook")
            .header("x-hub-signature-256", format!("sha256={signature}"))
            .header("x-github-event", event)
            .header(
                "x-github-delivery",
                world::digest(&format!("delivery-{}", self.deliveries), 32),
            )
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let status = self.server.deliver(request).await;
        assert!(status.is_success(), "{event} delivery answered {status}");
    }

    async fn post_push(&mut self, r: usize) {
        let after = self.repos[r].head();
        self.post(
            r,
            "push",
            serde_json::json!({"ref": "refs/heads/main", "after": after}),
        )
        .await;
    }

    async fn post_pull_closed(&mut self, r: usize, pr: serde_json::Value) {
        let number = pr["number"].clone();
        self.post(
            r,
            "pull_request",
            serde_json::json!({"action": "closed", "number": number, "pull_request": pr}),
        )
        .await;
    }

    async fn post_check(&mut self, r: usize, number: u64) {
        let side = serde_json::json!({"repo": {"id": r + 100, "full_name": self.repos[r].name}});
        self.post(
            r,
            "check_suite",
            serde_json::json!({
                "action": "completed",
                "sender": {"login": "octo-ci"},
                "check_suite": {"pull_requests": [{"number": number, "head": side, "base": side}]},
            }),
        )
        .await;
    }

    /// An open PR someone other than the Count has on repository `r`,
    /// opened on its head when there is none.
    fn person_pull(&mut self, r: usize) -> u64 {
        let name = self.repos[r].name.clone();
        let head = self.repos[r].head();
        let mut state = self.github.state();
        let repo = state.repositories.get_mut(&name).unwrap();
        if let Some(number) = repo
            .prs
            .values()
            .find(|pr| pr["state"] == "open" && pr["user"]["login"] == "octo-dev")
            .and_then(|pr| pr["number"].as_u64())
        {
            return number;
        }
        let number = repo.prs.len() as u64 + 1;
        let created = world::iso(self.now);
        repo.prs.insert(
            number,
            serde_json::json!({"number": number, "node_id": format!("pr-{number}"),
                "html_url": format!("https://github.com/{name}/pull/{number}"),
                "state": "open", "title": format!("change {number}"), "body": "",
                "head": {"ref": format!("topic/change-{number}"), "sha": head, "repo": {"full_name": name}},
                "base": {"ref": "main", "repo": {"full_name": name}},
                "user": {"login": "octo-dev"}, "labels": [], "auto_merge": null,
                "merged_at": null, "created_at": created, "draft": false,
                "mergeable": true, "mergeable_state": "clean"}),
        );
        number
    }

    /// One of the Count's open PRs, on repository `r` or on any, drawn at
    /// random: its repository and number.
    fn count_pull(&mut self, r: Option<usize>) -> Option<(usize, u64)> {
        let open: Vec<(usize, u64)> = {
            let state = self.github.state();
            (0..self.repos.len())
                .filter(|index| r.is_none_or(|r| r == *index))
                .flat_map(|index| {
                    state.repositories[&self.repos[index].name]
                        .prs
                        .values()
                        .filter(|pr| pr["state"] == "open" && pr["user"]["login"] == BOT)
                        .filter_map(|pr| pr["number"].as_u64())
                        .map(move |number| (index, number))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        (!open.is_empty()).then(|| open[self.rng.below(open.len())])
    }

    /// Closes PR `number` on repository `r`, merged or not, as a person
    /// does: a merged head branch is deleted, an unmerged one stays.
    /// Returns the PR as its `pull_request` delivery carries it.
    fn finish_pull(&mut self, r: usize, number: u64, merged: bool) -> serde_json::Value {
        let name = self.repos[r].name.clone();
        let at = world::iso(self.now);
        let mut state = self.github.state();
        let repo = state.repositories.get_mut(&name).unwrap();
        let pr = repo.prs.get_mut(&number).unwrap();
        pr["state"] = serde_json::json!("closed");
        pr["closed_at"] = serde_json::json!(at);
        pr["merged"] = serde_json::json!(merged);
        let branch = pr["head"]["ref"].as_str().unwrap_or_default().to_owned();
        let bot = pr["user"]["login"] == BOT;
        if merged {
            pr["merged_at"] = serde_json::json!(at);
        }
        let pr = pr.clone();
        if merged {
            repo.refs.remove(&format!("refs/heads/{branch}"));
        }
        drop(state);
        if bot && !merged {
            self.closed.insert((name, branch));
        } else if bot {
            self.closed.remove(&(name, branch));
        }
        pr
    }

    /// Merges the Count's PR `number` on repository `r` into its default
    /// branch: what the PR's tip changed against its parent is applied to
    /// the repository's current files, as a merge commit would.
    fn merge_count_pull(&mut self, r: usize, number: u64) {
        let name = self.repos[r].name.clone();
        let (head, base) = {
            let state = self.github.state();
            let repo = &state.repositories[&name];
            let branch = repo.prs[&number]["head"]["ref"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let files = |commit: Option<&str>| -> BTreeMap<String, String> {
                let Some(tree) = commit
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
            };
            let tip = repo.refs.get(&format!("refs/heads/{branch}")).cloned();
            let parent = tip
                .as_deref()
                .and_then(|tip| repo.commits.get(tip))
                .and_then(|commit| commit["parents"][0]["sha"].as_str())
                .map(str::to_owned);
            (files(tip.as_deref()), files(parent.as_deref()))
        };
        let (new, old) = (fleet::pinned(&head), fleet::pinned(&base));
        let world = self.world.lock().unwrap();
        let repo = &mut self.repos[r];
        for (package, value) in &new {
            if old.get(package) == Some(value) {
                continue;
            }
            let Some(index) = world.packages.iter().position(|p| &p.name == package) else {
                continue;
            };
            if !repo.deps.contains_key(&index) {
                continue;
            }
            repo.deps.insert(index, value.0.clone());
            if let Some(pin) = &value.1 {
                repo.pins.insert(index, pin.clone());
            }
        }
        repo.pushes += 1;
        let files = repo.files(&world);
        self.github
            .seed_files_on(&repo.name, "main", &repo.head(), &files, vec![]);
    }

    /// Ticks the re-check box on a dashboard the Count keeps, posts the
    /// `issues` delivery and returns the repository; `None` when no
    /// repository has a dashboard yet.
    async fn tick_dashboard(&mut self) -> Option<usize> {
        let with: Vec<usize> = (0..self.repos.len())
            .filter(|r| self.repos[*r].dashboard)
            .collect();
        if with.is_empty() {
            return None;
        }
        let r = with[self.rng.below(with.len())];
        let ticked = {
            let mut state = self.github.state();
            let repo = state.repositories.get_mut(&self.repos[r].name).unwrap();
            repo.issues.values_mut().find_map(|issue| {
                let before = issue["body"].as_str()?.to_owned();
                let line = before
                    .lines()
                    .find(|line| line.starts_with("- [ ] ") && line.contains("\"recheck\""))?;
                let after = before.replacen(line, &line.replacen("- [ ]", "- [x]", 1), 1);
                issue["body"] = serde_json::json!(after);
                Some((issue["number"].clone(), before, after))
            })
        };
        let (number, before, after) = ticked?;
        self.post(
            r,
            "issues",
            serde_json::json!({
                "action": "edited",
                "issue": {"number": number, "body": after, "user": {"login": BOT}},
                "changes": {"body": {"from": before}},
            }),
        )
        .await;
        Some(r)
    }

    /// Compares each of `repos` with the oracle's fresh answer: a dry run
    /// per installation, each under that installation's credentials.
    async fn check(&mut self, repos: &[String]) {
        self.transport.on.store(false, Ordering::SeqCst);
        // The work units: each installation's repositories in chunks of a
        // fixed size, in order. They depend on neither the thread count nor
        // timing, and each runs a dry run of its own on a cold engine, so
        // the answers are the same however many threads run them.
        let mut units: Vec<(u64, Vec<String>)> = Vec::new();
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
            for chunk in mine.chunks(ORACLE_UNIT) {
                units.push((installation, chunk.to_vec()));
            }
        }
        let oracle = Oracle {
            settings: self.settings.clone(),
            app: self.app.clone(),
            transport: Arc::new(Uncounted(self.transport.clone())),
            now: self.clock(),
        };
        let started = std::time::Instant::now();
        let reports = oracle.run(&units, self.config.threads);
        self.oracle_wall += started.elapsed();
        let mut rows = Vec::new();
        let mut actions = Vec::new();
        for report in reports {
            rows.extend(report.repositories);
            actions.extend(report.actions);
        }
        let mut verdicts = Vec::new();
        for repo in repos {
            // The settled answer is the row of the repository's last full
            // run: a quiet sweep finishes a repository only when its replay
            // hashes the same.
            let oracle = rows.iter().find(|r| &r.repository == repo);
            let (mut groups, settled) = match (self.rows.get(repo), oracle) {
                (Some(old), Some(new)) => (differences(old, new), true),
                _ => (
                    BTreeMap::from([(Group::Row, "no settled or oracle row".to_owned())]),
                    false,
                ),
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
            let closed: BTreeSet<String> = self
                .closed
                .iter()
                .filter(|(r, _)| r == repo)
                .map(|(_, branch)| branch.clone())
                .collect();
            groups.extend(open_pr_differences(&open, &planned, &closed));
            self.oracle
                .insert(repo.clone(), (oracle.cloned(), planned.clone()));
            verdicts.push((repo.clone(), groups, settled));
        }
        self.transport.on.store(true, Ordering::SeqCst);
        for (repo, groups, settled) in verdicts {
            self.observe(&repo, groups, settled);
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
    fn observe(&mut self, repo: &str, groups: BTreeMap<Group, String>, settled: bool) {
        self.checks.0 += 1;
        if groups.is_empty() {
            self.checks.1 += 1;
        }
        let track = self.tracks.get_mut(repo).expect("a tracked repository");
        let booked = track.observe(repo, self.now, self.bounds.sweep, groups, settled);
        for (event, age) in booked.absorbed {
            self.staleness.entry(event.name()).or_default().push(age);
        }
        let recent = track.history[track.history.len().saturating_sub(8)..].join(", ");
        if !booked.findings.is_empty() {
            let (oracle, planned) = self.oracle.get(repo).cloned().unwrap_or_default();
            dump(&format!(
                "violation {repo} at {}: {:#?}\nrecent events: {recent}\nopen: {:?}\nplanned: {planned:?}\nsettled: {}\noracle: {}\n",
                world::iso(self.now),
                booked.findings,
                self.open_pulls(repo),
                serde_json::to_string_pretty(&self.rows.get(repo)).unwrap(),
                serde_json::to_string_pretty(&oracle).unwrap(),
            ));
        }
        self.violations
            .extend(booked.findings.into_iter().map(|mut violation| {
                violation.detail = format!("{}; recent events: {recent}", violation.detail);
                violation
            }));
    }
}

/// Where the Count's open PRs differ from the dry run's plans. Without an
/// inventory the dry run cannot hold plans back for `prs.concurrent`: every
/// open PR must be planned, and as many planned PRs must be open as the
/// limit allows. A PR a person closed (`closed`) stays closed while its
/// plan stands, and the dry run cannot tell whether it does: such a branch
/// may be open when planned and is never expected open, so the limit
/// counts only the open PRs that are expected.
fn open_pr_differences(
    open: &BTreeSet<String>,
    planned: &BTreeSet<String>,
    closed: &BTreeSet<String>,
) -> BTreeMap<Group, String> {
    let mut groups = BTreeMap::new();
    for branch in open.difference(planned) {
        groups.insert(Group::Branch(branch.clone()), "open, not planned".into());
    }
    let expected: BTreeSet<&String> = planned.difference(closed).collect();
    let open_expected = expected.iter().filter(|b| open.contains(**b)).count();
    // A closed branch the Count reopened is not expected open, but it
    // takes one of the limit's slots while it is.
    let open_planned = planned.intersection(open).count();
    if open_expected < expected.len() && open_planned < CONCURRENT {
        for branch in expected.iter().filter(|b| !open.contains(**b)) {
            groups.insert(
                Group::Branch((*branch).clone()),
                format!(
                    "planned, not open, with {open_expected} of {CONCURRENT} expected PRs open"
                ),
            );
        }
    }
    groups
}

/// Appends `text` to the file `FLEET_FINDINGS_FILE` names, when it names
/// one: the full detail of each violation and differential finding, which
/// the summary gives a line each.
fn dump(text: &str) {
    use std::io::Write;
    if let Ok(path) = std::env::var("FLEET_FINDINGS_FILE") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("the findings file");
        file.write_all(text.as_bytes()).expect("the findings file");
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
        // A file is listed when it has dependencies, which are compared
        // one by one: a lockfile whose first vulnerable package appears is
        // that package's difference, not the row's.
        row.package_files.clear();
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
    out.push_str("\nday\tbranch_writes\trechecked\trecheck_changes");
    for source in &sources {
        out.push_str(&format!("\tpolls:{source}"));
    }
    out.push('\n');
    for (index, day) in outcome.days.iter().enumerate() {
        out.push_str(&format!(
            "{index}\t{}\t{}\t{}",
            day.branch_writes, day.rechecked, day.recheck_changes
        ));
        for source in &sources {
            out.push_str(&format!(
                "\t{}",
                day.poll_sources.get(*source).unwrap_or(&0)
            ));
        }
        out.push('\n');
    }
    out.push_str("\nday\treplay_s\tquiet_replay_s\tfull_run_s\treplay_wall_ms\tinputs_stood");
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
            "{index}\t{}\t{}\t{}\t{}\t{}",
            day.replay_ms / 1000,
            day.quiet_replay_ms / 1000,
            (day.worker_ms as u64).saturating_sub(day.replay_ms) / 1000,
            day.replay_wall_ms,
            day.inputs_stood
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
    out.push_str("\napi\tphase\tclass\tsite\tanswer");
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
    // A table of `name → count per day` maps, one row per name.
    let per_day = |out: &mut String, title: &str, of: &dyn Fn(&Day) -> BTreeMap<String, usize>| {
        let maps: Vec<BTreeMap<String, usize>> = outcome.days.iter().map(of).collect();
        let names: BTreeSet<&String> = maps.iter().flat_map(|m| m.keys()).collect();
        out.push_str(&format!("\n{title}"));
        for index in 0..maps.len() {
            out.push_str(&format!("\tday{index}"));
        }
        out.push('\n');
        for name in names {
            out.push_str(name);
            for map in &maps {
                out.push_str(&format!("\t{}", map.get(name).unwrap_or(&0)));
            }
            out.push('\n');
        }
    };
    per_day(&mut out, "full_run_cause", &|d| d.causes.clone());
    per_day(&mut out, "wrote_by_cause", &|d| d.wrote.clone());
    per_day(&mut out, "restore", &|d| d.restores.clone());
    per_day(&mut out, "plan_fallback", &|d| d.fallbacks.clone());
    per_day(&mut out, "skipped_event", &|d| {
        d.skipped
            .iter()
            .map(|(k, v)| ((*k).to_owned(), *v))
            .collect()
    });
    // PR reads per run that took the full write path, by call site and
    // answer, over every day.
    let write_path: usize = outcome
        .days
        .iter()
        .flat_map(|d| &d.restores)
        .filter(|(outcome, _)| outcome.starts_with("partial"))
        .map(|(_, count)| count)
        .sum();
    let mut reads: BTreeMap<String, u64> = BTreeMap::new();
    for day in &outcome.days {
        for (key, count) in &day.github {
            let fields: Vec<&str> = key.split('\t').collect();
            if let [_, "run", class, site, answer] = fields.as_slice()
                && class.starts_with("pr-reads")
            {
                *reads
                    .entry(format!("{site}\t{class}\t{answer}"))
                    .or_default() += count;
            }
        }
    }
    out.push_str(&format!(
        "\nwrite_path_runs\t{write_path}\npr_reads_site\tclass\tanswer\treads\tper_write_path_run\n"
    ));
    for (key, count) in &reads {
        out.push_str(&format!(
            "{key}\t{count}\t{:.2}\n",
            *count as f64 / write_path.max(1) as f64
        ));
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
        "\ndifferential_runs\t{}\tdifferential_repositories\t{}\tdifferential_findings\t{}\n",
        outcome.differentials.0,
        outcome.differentials.1,
        outcome.findings.len(),
    ));
    for finding in &outcome.findings {
        out.push_str(&format!(
            "differential\t{}\n",
            finding.lines().next().unwrap_or_default()
        ));
    }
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
        track.observe("o/r", now, HOUR_MS, groups.collect(), true)
    }

    /// An observation before the repository's first settled run.
    fn observe_unsettled(track: &mut Track, now: i64) -> Booked {
        let groups = BTreeMap::from([(Group::Row, "no settled or oracle row".to_owned())]);
        track.observe("o/r", now, HOUR_MS, groups, false)
    }

    fn set(branches: &[&str]) -> BTreeSet<String> {
        branches.iter().map(|b| (*b).to_owned()).collect()
    }

    #[test]
    fn a_reopened_closed_branch_does_not_hide_a_missing_planned_pr() {
        // Planned {a, b}; a person closed b, the server reopened it, and a
        // is missing: a's absence is a difference.
        let groups = open_pr_differences(&set(&["b"]), &set(&["a", "b"]), &set(&["b"]));
        assert_eq!(
            groups.keys().cloned().collect::<Vec<_>>(),
            vec![Group::Branch("a".to_owned())]
        );
        // With a open too, nothing differs, and b stays allowed open.
        let groups = open_pr_differences(&set(&["a", "b"]), &set(&["a", "b"]), &set(&["b"]));
        assert!(groups.is_empty(), "{groups:?}");
        // A closed branch that stays closed is not expected open.
        let groups = open_pr_differences(&set(&["a"]), &set(&["a", "b"]), &set(&["b"]));
        assert!(groups.is_empty(), "{groups:?}");
    }

    #[test]
    fn a_reopened_closed_branch_takes_a_slot_of_the_limit() {
        // The limit's worth of planned PRs are open, one of them on a
        // branch a person closed: the plan left out has no slot.
        let planned: Vec<String> = (0..=CONCURRENT).map(|i| format!("p{i}")).collect();
        let planned: BTreeSet<String> = planned.into_iter().collect();
        let mut open: BTreeSet<String> = planned.iter().take(CONCURRENT).cloned().collect();
        let closed = set(&["p0"]);
        let groups = open_pr_differences(&open, &planned, &closed);
        assert!(groups.is_empty(), "{groups:?}");
        // With the reopened PR gone, the slot is free again.
        open.remove("p0");
        let groups = open_pr_differences(&open, &planned, &closed);
        assert_eq!(groups.len(), 1, "{groups:?}");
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
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].age_minutes, 120);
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
    fn a_dependency_difference_after_a_tag_move_keeps_the_sweep_bound() {
        let dep = Group::Dependency("acme/setup".to_owned());
        let mut track = Track::default();
        track.pending.push(pending(Event::ActionTagMove, 24, 0));
        let findings = observe(&mut track, 2 * HOUR_MS, std::slice::from_ref(&dep)).findings;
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
        // The other package's difference is older than the push, so its
        // own bound ends first.
        observe(&mut track, -HOUR_MS, std::slice::from_ref(&other));
        let groups = [Group::Row, moved, other];
        observe(&mut track, 0, &groups);
        let findings = observe(&mut track, HOUR_MS / 2, &groups).findings;
        let explained: Vec<&str> = findings.iter().map(|f| f.detail.as_str()).collect();
        assert_eq!(explained, vec!["dependency acme/other: diff"]);
    }

    #[test]
    fn a_repository_that_gains_a_config_inherits_earlier_events_inside_their_bounds() {
        let upstream = [
            // Read, published 25 hours before the config: past the
            // 23-hour reuse plus a sweep, but it reached the 24-hour wait
            // an hour before, inside that event's one-sweep bound.
            Upstream {
                event: Event::Publish,
                at: -25 * HOUR_MS,
                package: 1,
            },
            // Read, eight hours before: inside its bound.
            Upstream {
                event: Event::Publish,
                at: -8 * HOUR_MS,
                package: 1,
            },
            // Another package's release, which the repository does not read.
            Upstream {
                event: Event::Publish,
                at: -HOUR_MS,
                package: 2,
            },
            // A tag move two hours before: past its one-sweep bound.
            Upstream {
                event: Event::ActionTagMove,
                at: -2 * HOUR_MS,
                package: 1,
            },
        ];
        let events = inherited(&upstream, |p| p == 1, 24, 0, &BOUNDS);
        let inherited: Vec<(Event, i64)> = events.iter().map(|u| (u.event, u.at)).collect();
        assert_eq!(
            inherited,
            vec![
                (Event::Eligible, -HOUR_MS),
                (Event::Publish, -8 * HOUR_MS),
                (Event::Eligible, 16 * HOUR_MS),
            ]
        );
    }

    #[test]
    fn a_release_published_before_the_config_keeps_its_own_bound() {
        // A repository waiting 24 hours gains a config eight hours after
        // a release of a package it reads; its first runs are served the
        // catalog every reader is, read before the release, until the
        // reuse window ends.
        let dep = Group::Dependency("acme/setup".to_owned());
        let added = 8 * HOUR_MS;
        let config = || Pending::new(&BOUNDS, Event::ConfigAdded, 24, added, Reach::Repository);
        let mut bare = Track::default();
        bare.pending.push(config());
        let mut track = Track::default();
        track.pending.push(config());
        track.pending.push(pending(Event::Publish, 24, 0));
        let mut unexplained = 0;
        for now in [added, added + 2 * HOUR_MS, added + 12 * HOUR_MS] {
            let findings = observe(&mut track, now, std::slice::from_ref(&dep)).findings;
            assert!(
                findings.is_empty(),
                "inside the publish's bound: {findings:?}"
            );
            // Without the release, nothing explains it past a sweep.
            unexplained += observe(&mut bare, now, std::slice::from_ref(&dep))
                .findings
                .len();
        }
        assert_eq!(unexplained, 1);
    }

    /// A repository waiting 24 hours that gains a config with its webhook
    /// lost at `ADDED`, inheriting a release of acme/setup published at 0
    /// and a tag move of acme/other 50 minutes before the config.
    const ADDED: i64 = 8 * HOUR_MS;

    fn dropped_config_track() -> Track {
        let mut track = Track::default();
        let added = Pending::new(
            &BOUNDS,
            Event::DroppedConfigAdded,
            24,
            ADDED,
            Reach::Repository,
        );
        track.pending.push(added);
        track
            .pending
            .push(pending(Event::Publish, 24, 0).inherited());
        let moved = Pending::new(
            &BOUNDS,
            Event::ActionTagMove,
            24,
            ADDED - 50 * MIN,
            Reach::Package("acme/other".to_owned()),
        );
        track.pending.push(moved.inherited());
        track
    }

    fn events(track: &Track) -> Vec<Event> {
        track.pending.iter().map(|p| p.event).collect()
    }

    #[test]
    fn inherited_events_wait_for_the_first_settled_run() {
        // The config-time check and one more find no settled row: they
        // absorb nothing, and the tag move, whose bound ends 15 minutes
        // after the config, is dropped without a staleness.
        let mut track = dropped_config_track();
        let booked = observe_unsettled(&mut track, ADDED);
        assert!(booked.absorbed.is_empty() && booked.findings.is_empty());
        assert_eq!(events(&track).len(), 3);
        let booked = observe_unsettled(&mut track, ADDED + 20 * MIN);
        assert!(booked.absorbed.is_empty() && booked.findings.is_empty());
        assert_eq!(
            events(&track),
            vec![Event::DroppedConfigAdded, Event::Publish]
        );
        // The next sweep's probe runs it, served the catalog every reader
        // is, read before the release: the release is missing.
        let dep = Group::Dependency("acme/setup".to_owned());
        let first = ADDED + 50 * MIN;
        let booked = observe(&mut track, first, std::slice::from_ref(&dep));
        assert_eq!(booked.absorbed, vec![(Event::DroppedConfigAdded, 50 * MIN)]);
        assert!(booked.findings.is_empty(), "{:?}", booked.findings);
        // It stays explained until the release's own bound ends.
        for now in [first + 2 * HOUR_MS, 20 * HOUR_MS, 24 * HOUR_MS] {
            let findings = observe(&mut track, now, std::slice::from_ref(&dep)).findings;
            assert!(
                findings.is_empty(),
                "inside the publish's bound: {findings:?}"
            );
        }
        // Healed: the release is absorbed with no staleness, as the
        // repository had no answer when it was published.
        let booked = observe(&mut track, 24 * HOUR_MS + MIN, &[]);
        assert!(booked.absorbed.is_empty() && booked.findings.is_empty());
        assert!(track.pending.is_empty());
    }

    #[test]
    fn after_the_first_settled_run_an_inherited_event_keeps_its_bound() {
        let mut track = dropped_config_track();
        observe_unsettled(&mut track, ADDED);
        let dep = Group::Dependency("acme/setup".to_owned());
        observe(&mut track, ADDED + 50 * MIN, std::slice::from_ref(&dep));
        // Past the release's 24-hour-5-minute bound the difference is a
        // violation.
        let findings = observe(&mut track, 24 * HOUR_MS, std::slice::from_ref(&dep)).findings;
        assert!(findings.is_empty(), "{findings:?}");
        let findings = observe(&mut track, 25 * HOUR_MS, std::slice::from_ref(&dep)).findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].events, vec!["publish"]);
    }

    #[test]
    fn a_lost_pr_close_covers_its_branch_difference_until_the_probe() {
        // A close changes no commit, so the row matches at once while the
        // PR the server still thinks open differs until the probe runs the
        // repository. A difference in another package is not the close's
        // to explain.
        let mut track = Track::default();
        track.pending.push(Pending::new(
            &BOUNDS,
            Event::DroppedPrWebhook,
            0,
            0,
            Reach::Pull("patchula/acme-setup-1.x".to_owned()),
        ));
        let branch = Group::Branch("patchula/acme-other-2.x".to_owned());
        let other = Group::Dependency("acme/other-lib".to_owned());
        // The other package's difference is older than the close, so its
        // own bound ends first.
        observe(&mut track, -HOUR_MS, std::slice::from_ref(&other));
        let groups = [branch.clone(), other];
        assert!(observe(&mut track, 0, &groups).findings.is_empty());
        let findings = observe(&mut track, HOUR_MS / 2, &groups).findings;
        let explained: Vec<&str> = findings.iter().map(|f| f.detail.as_str()).collect();
        assert_eq!(explained, vec!["dependency acme/other-lib: diff"]);
        let Booked { absorbed, findings } = observe(&mut track, HOUR_MS, &[]);
        assert_eq!(absorbed, vec![(Event::DroppedPrWebhook, HOUR_MS)]);
        assert!(findings.is_empty(), "{findings:?}");
    }
}
