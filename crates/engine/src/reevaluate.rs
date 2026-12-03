//! Re-evaluation: a repository queued only for reasons a stored answer can
//! settle (the sweep, a due time) is replayed from the store, without a
//! request of its own. Its lookup runs from the extraction the last
//! complete run cached, reading only what the server's store holds inside
//! its bounds (see [`crate::replay`]), and its row is hashed the way the
//! stored one was. The same hash settles the turn; a new one is planned,
//! and the repository runs only when its plans ask for something its last
//! run did not leave done. A miss, or anything unknown, runs it.
use super::lookup::Scanned;
use super::*;
use chrono::{DateTime, Utc};
use patchula_cache::settled::{Due, DueReason};
use patchula_cache::watch::Listed;

/// Whether the current task is inside a replay. Test builds only: a
/// simulation's transport attributes requests with it.
#[cfg(feature = "testing")]
pub fn replaying() -> bool {
    crate::replay::current().is_some()
}

/// One candidate's store read: whether it missed, whether every row its
/// last settle listed was inside its bound, and what it missed.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
struct Replayed {
    missed: bool,
    bounded: bool,
    why: String,
}

/// What replays took since the process started: tokio time and wall
/// time in microseconds, and the repositories they re-evaluated. A replay
/// reads only the store, so under a paused clock its tokio time is what
/// its few store waits took and its wall time is its CPU.
#[cfg(feature = "testing")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayTime {
    /// Every replay's tokio time.
    pub all: u64,
    /// Each replay's tokio time shared out over the batch's repositories,
    /// summed for those that settled without a run.
    pub quiet: u64,
    /// Every replay's wall time.
    pub wall: u64,
    /// Repositories re-evaluated, and those that settled without a run.
    pub repositories: u64,
    pub settled: u64,
}

#[cfg(feature = "testing")]
static REPLAY_TIME: std::sync::Mutex<ReplayTime> = std::sync::Mutex::new(ReplayTime {
    all: 0,
    quiet: 0,
    wall: 0,
    repositories: 0,
    settled: 0,
});

/// The report row each replay settled a new answer with, by repository,
/// since the last [`take_replayed_rows`]: the answer the server now holds
/// for it, which no run wrote. Test builds only.
#[cfg(feature = "testing")]
static REPLAYED_ROWS: std::sync::Mutex<BTreeMap<String, patchula_report::Repository>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Takes the report rows replays settled since the last call: the fleet
/// oracle compares a repository settled without a run against the answer
/// its replay settled, not its last run's. Test builds only.
#[cfg(feature = "testing")]
pub fn take_replayed_rows() -> BTreeMap<String, patchula_report::Repository> {
    std::mem::take(&mut *REPLAYED_ROWS.lock().expect("replayed rows"))
}

/// The replays' time so far. Test builds only.
#[cfg(feature = "testing")]
pub fn replay_time() -> ReplayTime {
    *REPLAY_TIME.lock().expect("replay time")
}

/// The state namespace of the hint that a repository's last run found no
/// config. Test builds only: the server's differential drops it from its
/// cache copy.
#[cfg(feature = "testing")]
pub const CONFIG_ABSENT: &str = <ConfigAbsent as State>::NAMESPACE;

/// [`hash`] of a report row, as the replay compares it. Test builds only.
#[cfg(feature = "testing")]
pub fn report_hash(repo: &Repository) -> String {
    hash(repo).expect("a report row serializes")
}

/// Why the replay ran a repository, or how it settled it, at debug level:
/// a simulation counts runs by cause from it.
fn verdict(repo: &str, verdict: &'static str) {
    tracing::debug!(target: "patchula_engine::replay", repo, verdict, "replay");
}

/// That the repository's last run found no `patchula.pkl`: the next run
/// reads no inventory, and its scan reads the head itself.
#[derive(Serialize, Deserialize)]
struct ConfigAbsent;
impl State for ConfigAbsent {
    const NAMESPACE: &'static str = "config-absent";
    const VERSION: u32 = 1;
    type Scope = CredentialScope;
}

/// What a replay decided for one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Settled without a run: the report hash it reached and the due
    /// time; `None` for a repository without a config, whose answer only
    /// a head change moves.
    Settled(Option<(String, Option<Due>)>),
    /// Run it.
    Run(&'static str),
}

/// One branch a plan wants, as the replay compares it with what the last
/// run left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Wanted {
    /// The plan's input fingerprint.
    fingerprint: String,
    /// The planner held it: a window, maintenance's schedule, a block.
    held: bool,
    /// The run left it done: written, unchanged, or held for a reason
    /// only GitHub can lift.
    done: bool,
}

/// The branches a repository's plans want, as the planner left them
/// before anything read GitHub.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Demand(BTreeMap<String, Wanted>);
impl Demand {
    pub(crate) fn of(plans: &[patchula_update::Plan]) -> Self {
        Self(
            plans
                .iter()
                .map(|plan| {
                    (
                        plan.action().branch.clone(),
                        Wanted {
                            fingerprint: plan.input_fingerprint().to_owned(),
                            held: plan.action().status == BranchStatus::Skipped,
                            done: false,
                        },
                    )
                })
                .collect(),
        )
    }
    /// Marks each branch done as the run's branch actions left it. A
    /// branch the planner held is never done: nothing was written for it,
    /// so the replay that finds its hold lifted runs it.
    pub(crate) fn settle(&mut self, actions: &[patchula_report::BranchAction]) {
        for (branch, wanted) in &mut self.0 {
            wanted.done = !wanted.held
                && actions.iter().any(|action| {
                    &action.branch == branch
                        && !matches!(
                            action.status,
                            BranchStatus::Error
                                | BranchStatus::Protected
                                | BranchStatus::Stale
                                | BranchStatus::Planned
                        )
                });
        }
    }
}

/// Whether a replayed demand asks for a run: a branch its plans no longer
/// hold that the last run did not leave done with the same inputs, or a
/// branch the last run wanted that the plans no longer name (an obsolete
/// pull request to close).
fn act_now(stored: &Demand, new: &Demand) -> Option<&'static str> {
    for (branch, wanted) in &new.0 {
        if wanted.held {
            continue;
        }
        match stored.0.get(branch) {
            Some(old) if old.done && old.fingerprint == wanted.fingerprint => {}
            Some(_) => return Some("plan-changed"),
            None => return Some("plan-new"),
        }
    }
    if stored.0.keys().any(|branch| !new.0.contains_key(branch)) {
        return Some("plan-gone");
    }
    None
}

/// The report row as the replay compares it: a hash without the fields time
/// alone fills — evaluation and fetch clocks — and the tooling the write
/// path alone computes.
pub(super) fn hash(repo: &Repository) -> Result<String> {
    let mut row = repo.clone();
    row.tooling.clear();
    for dep in row
        .package_files
        .iter_mut()
        .flat_map(|file| &mut file.dependencies)
    {
        for update in &mut dep.updates {
            if let Some(age) = &mut update.release_age {
                age.evaluated_at.clear();
            }
        }
        if let Some(lookup) = dep
            .metadata
            .as_mut()
            .and_then(|metadata| metadata.lookup.as_mut())
        {
            lookup.evaluated_at.clear();
            lookup.catalog = None;
        }
    }
    Ok(patchula_manager::hash(&serde_json::to_vec(&row)?))
}

/// When a settle's answer is next due: the settle's time, the freshness
/// interval, the repository's fixed offset past a window edge, and whether
/// it reads an input nothing polls.
pub(crate) struct Timing {
    pub(crate) now: DateTime<Utc>,
    pub(crate) fresh_ms: i64,
    pub(crate) spread_ms: i64,
    pub(crate) unwatched: bool,
}

/// The earliest instant time alone can change this repository's answer,
/// and why: a held-back release's eligibility, a schedule window's next
/// opening or closing (offset by the repository's spread), an update's
/// merge-age gate, a completed lockfile refresh's defer, a `prs.perHour`
/// hold's counted PRs ageing out, or an interval on for an input nothing
/// polls. `None` means the run saw nothing time-dependent. An instant at
/// or before `now`, or one that cannot be computed, gives `now + fresh_ms`,
/// so the repository is never due in a loop.
pub(crate) fn next_due(
    repo: &Repository,
    config: &Config,
    maintenance_success: Option<i64>,
    per_hour_due: Option<DateTime<Utc>>,
    timing: &Timing,
) -> Option<Due> {
    let (now, fresh_ms) = (timing.now, timing.fresh_ms);
    let floor = (now.timestamp_millis() + fresh_ms, DueReason::Uncomputable);
    let parse = |value: &str| -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|parsed| parsed.with_timezone(&Utc))
    };
    let mut due: Option<Due> = None;
    macro_rules! fold {
        ($instant:expr, $reason:expr) => {
            let instant: DateTime<Utc> = $instant;
            if instant > now {
                let candidate = (instant.timestamp_millis(), $reason);
                due = Some(due.map_or(candidate, |earlier| earlier.min(candidate)));
            }
        };
    }
    for dep in repo
        .package_files
        .iter()
        .flat_map(|file| &file.dependencies)
    {
        if let Some(metadata) = &dep.metadata {
            for held in &metadata.held_back {
                for value in
                    std::iter::once(&held.eligible_at).chain(held.target_eligible_at.iter())
                {
                    let Some(instant) = parse(value) else {
                        return Some(floor);
                    };
                    fold!(instant, DueReason::ReleaseAge);
                }
            }
        }
        for update in &dep.updates {
            let wait = update.policy.as_ref().map_or(0, |policy| policy.wait_hours);
            if let Some(age) = &update.release_age
                && wait > 0
            {
                let Some(published) = parse(&age.published_at) else {
                    return Some(floor);
                };
                let Some(eligible) =
                    published.checked_add_signed(chrono::Duration::hours(i64::from(wait)))
                else {
                    return Some(floor);
                };
                fold!(eligible, DueReason::ReleaseAge);
            }
        }
    }
    // Every window a plan consults matters at its edges: at an opening the
    // window's times start to fall due, and a settle at the closing records
    // the turn past them, so a later release waits for the next opening.
    // Proposed updates carry their effective policy's windows, and a
    // refresh-enabled repository's lockfile maintenance consults
    // `maintenance_windows`. Both edges move by the repository's offset, so
    // repositories sharing a window start apart and in the same order.
    let maintenance_windows = config
        .lockfiles
        .refresh
        .then(|| config.maintenance_windows(&repo.repository));
    let offset = chrono::Duration::milliseconds(timing.spread_ms);
    for window in repo
        .package_files
        .iter()
        .flat_map(|file| &file.dependencies)
        .flat_map(|dep| &dep.updates)
        .flat_map(|update| update.policy.iter().flat_map(|policy| &policy.windows))
        .chain(maintenance_windows.iter().flatten())
    {
        // An edge whose offset is still ahead counts from its edge.
        let from = now - offset;
        if let Some((edge, _)) = patchula_config::next_edge(window, from) {
            fold!(edge + offset, DueReason::Window);
        }
    }
    // What nothing polls is read again by a replay an interval on.
    if timing.unwatched {
        fold!(
            now + chrono::Duration::milliseconds(fresh_ms),
            DueReason::Unwatched
        );
    }
    // A completed refresh stays deferred until both its week has ended and
    // its wait has elapsed, so it can next matter at the later of the two.
    if config.lockfiles.refresh
        && let Some(last) =
            maintenance_success.and_then(|last| chrono::DateTime::<Utc>::from_timestamp(last, 0))
    {
        let Some(week_end) = last
            .date_naive()
            .week(chrono::Weekday::Mon)
            .first_day()
            .checked_add_days(chrono::Days::new(7))
            .and_then(|monday| monday.and_hms_opt(0, 0, 0))
            .map(|start| start.and_utc())
        else {
            return Some(floor);
        };
        let Some(waited) = last.checked_add_signed(chrono::Duration::hours(i64::from(
            config.lockfiles.wait_hours,
        ))) else {
            return Some(floor);
        };
        fold!(week_end.max(waited), DueReason::Lockfile);
    }
    // A `prs.perHour` hold frees as the PRs its count covered leave the
    // hour window; the write path records the earliest such instant.
    if let Some(instant) = per_hour_due {
        if instant <= now {
            return Some(floor);
        }
        fold!(instant, DueReason::PerHour);
    }
    due
}

/// The hash of the dashboard content a repository's plans render, before
/// any pull request of his is listed: what a replay can compare without
/// reading GitHub. `None` when the repository keeps no dashboard.
pub(crate) fn dashboard_hash(
    repo: &Repository,
    config: &Config,
    plans: &[patchula_update::Plan],
    recheck: Recheck,
    server: Option<&str>,
) -> Option<String> {
    config.prs.dashboard.then(|| {
        patchula_manager::hash(
            patchula_update::dashboard::render(repo, plans, &[], &[], recheck, server).as_bytes(),
        )
    })
}

impl Engine {
    /// The freshness interval a server engine promises, or the default
    /// outside a server.
    pub(crate) fn fresh_ms(&self) -> i64 {
        self.watch.map_or(DEFAULT_FRESH_MS, |watch| watch.fresh_ms)
    }

    /// How settles of `repo` time their due instants at `now`; `unwatched`
    /// says it reads an input nothing polls.
    pub(crate) fn timing(&self, repo: &str, now: DateTime<Utc>, unwatched: bool) -> Timing {
        let spread_ms = self.watch.map_or(0, |watch| {
            if watch.spread_ms <= 0 {
                return 0;
            }
            (patchula_config::fnv(&[
                &watch.installation.to_le_bytes(),
                repo.to_ascii_lowercase().as_bytes(),
            ]) % watch.spread_ms as u64) as i64
        });
        Timing {
            now,
            fresh_ms: self.fresh_ms(),
            spread_ms,
            unwatched,
        }
    }

    /// Re-evaluates each repository from the store, as of `now`, and says
    /// whether it must run. A server engine only: it reads the settled
    /// table of its installation. A repository settled without a run has
    /// its schedule turn recorded. `fired` names, per repository, the due
    /// time that queued it, if one did: it is due whatever its row says
    /// now. `fingerprint` names the build and operator settings the server
    /// runs with: an answer settled under any other runs.
    pub async fn reevaluate(
        &self,
        repositories: &[String],
        fired: &BTreeMap<String, DueReason>,
        now: DateTime<Utc>,
        fingerprint: &str,
    ) -> Result<BTreeMap<String, Verdict>> {
        #[cfg(not(feature = "testing"))]
        return Ok(self
            .replay(repositories, fired, now, Some(fingerprint))
            .await?
            .0);
        #[cfg(feature = "testing")]
        {
            let started = tokio::time::Instant::now();
            let wall = std::time::Instant::now();
            let verdicts = self
                .replay(repositories, fired, now, Some(fingerprint))
                .await
                .map(|(verdicts, _)| verdicts);
            let micros = started.elapsed().as_micros() as u64;
            let mut time = REPLAY_TIME.lock().expect("replay time");
            time.all += micros;
            time.wall += wall.elapsed().as_micros() as u64;
            time.repositories += repositories.len() as u64;
            if let Ok(verdicts) = &verdicts
                && !repositories.is_empty()
            {
                let settled = verdicts
                    .values()
                    .filter(|v| matches!(v, Verdict::Settled(_)))
                    .count();
                time.settled += settled as u64;
                time.quiet += micros * settled as u64 / repositories.len() as u64;
            }
            verdicts
        }
    }

    /// The replay's test-build assertion, in its weaker correct form: a
    /// replay straight after a complete run of `repositories` settled, at
    /// the run's instant `now`, finds every input it reads in the store,
    /// for each repository whose settled rows are all inside their bound.
    /// Returns a finding per repository whose replay missed anyway. Test
    /// builds only.
    #[cfg(feature = "testing")]
    pub async fn replay_findings(
        &self,
        repositories: &[String],
        now: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let (_, replayed) = self
            .replay(repositories, &BTreeMap::new(), now, None)
            .await?;
        Ok(replayed
            .into_iter()
            .filter(|(_, replayed)| replayed.bounded && replayed.missed)
            .map(|(repo, replayed)| {
                format!(
                    "{repo}: its replay missed the store with every settled row inside its bound ({})",
                    replayed.why
                )
            })
            .collect())
    }

    /// Each repository's verdict, and each candidate's store read. With no
    /// `fingerprint`, any settled fingerprint stands.
    async fn replay(
        &self,
        repositories: &[String],
        fired: &BTreeMap<String, DueReason>,
        now: DateTime<Utc>,
        fingerprint: Option<&str>,
    ) -> Result<(BTreeMap<String, Verdict>, BTreeMap<String, Replayed>)> {
        let mut replayed = BTreeMap::new();
        let Some(watch) = self.watch else {
            return Err(Error::Configuration(
                "a replay needs a server engine".into(),
            ));
        };
        let now_ms = now.timestamp_millis();
        let scope = self.github.credential_scope().to_owned();
        let mut verdicts = BTreeMap::new();
        let run = |verdicts: &mut BTreeMap<String, Verdict>, repo: &str, why: &'static str| {
            verdict(repo, why);
            verdicts.insert(repo.to_owned(), Verdict::Run(why));
        };
        let mut candidates = Vec::new();
        for repo in repositories {
            let Some(row) = self.cache.settled(watch.installation, repo).await? else {
                run(&mut verdicts, repo, "no-stored-answer");
                continue;
            };
            if row.scope.as_deref() != Some(scope.as_str()) {
                run(&mut verdicts, repo, "no-stored-answer");
                continue;
            }
            if row.configured.is_some()
                && fingerprint
                    .is_some_and(|fingerprint| row.fingerprint.as_deref() != Some(fingerprint))
            {
                run(&mut verdicts, repo, "settings-changed");
                continue;
            }
            // What fired the claim counts, whatever the row says now: the
            // timer moved the row's due time on when it queued it.
            let fired = fired.get(repo.as_str()).copied();
            let due = fired.is_some() || row.due_at.is_some_and(|due| now_ms >= due);
            let due_reason = fired.or(row.due_reason);
            match row.configured {
                None => run(&mut verdicts, repo, "no-stored-answer"),
                // The head is not read here, so a config a push added
                // waits for that push's webhook or the probe.
                Some(false) => {
                    verdict(repo, "quiet");
                    verdicts.insert(repo.clone(), Verdict::Settled(None));
                }
                Some(true) => match (&row.evaluated, &row.head, &row.branch) {
                    (Some(_), Some(_), Some(_))
                        if due && matches!(due_reason, Some(DueReason::PerHour)) =>
                    {
                        run(&mut verdicts, repo, "next-due");
                    }
                    (Some(_), Some(_), Some(_)) => candidates.push((repo.clone(), row, due)),
                    _ => run(&mut verdicts, repo, "no-stored-answer"),
                },
            }
        }
        if candidates.is_empty() {
            return Ok((verdicts, replayed));
        }
        let options = Options {
            repositories: candidates.iter().map(|(repo, ..)| repo.clone()).collect(),
            ..Options::default()
        };
        let discovery = self.discover(&options).await?;
        // The scan stage's answer from state alone: the stored commit's
        // cached config and extraction. A repository missing either runs.
        let mut work = Vec::new();
        let mut listed: BTreeMap<String, Vec<Listed>> = BTreeMap::new();
        for (repo, row, _) in &candidates {
            let (Some(commit), Some(branch)) = (&row.head, &row.branch) else {
                continue;
            };
            match self.quiet_work(repo, commit, branch).await? {
                Some(scanned) => {
                    work.push(scanned);
                    listed.insert(
                        repo.clone(),
                        self.cache.listed_inputs(watch.installation, repo).await?,
                    );
                }
                None => run(&mut verdicts, repo, "no-stored-extraction"),
            }
        }
        if work.is_empty() {
            return Ok((verdicts, replayed));
        }
        // The lookup reads only the store: what it cannot answer is a miss.
        let store = Arc::new(crate::replay::Replay::new(
            listed.values().flatten(),
            now_ms,
            |url| self.http.operator_covers(url),
        ));
        let sent = std::sync::Mutex::new(BTreeSet::<Sent>::new());
        let scanned = Scanned {
            work,
            extraction: 0,
            prefetch: super::lookup::prefetched(),
        };
        crate::replay::unlisted_read(&store, &sent);
        let tail = crate::replay::scope(
            store.clone(),
            self.lookup_tail(&discovery, scanned, now, &sent, true),
        )
        .await?;
        let misses = store.take_misses();
        let packages: BTreeSet<&str> = tail
            .work
            .iter()
            .flat_map(|work| work.dependencies.iter().map(|dep| dep.package.as_str()))
            .collect();
        let unattributed = crate::replay::unattributed(
            &misses,
            tail.work
                .iter()
                .flat_map(|work| work.inputs.iter().flatten()),
            &packages,
        );
        for work in &tail.work {
            let name = &work.report.repository;
            let rows = listed.get(name).map(Vec::as_slice).unwrap_or_default();
            let inputs = work.inputs.as_deref().unwrap_or_default();
            let touched = crate::replay::touches(
                &misses,
                inputs.iter(),
                work.dependencies.iter().map(|dep| dep.package.as_str()),
            );
            let not_standing =
                crate::replay::not_standing(inputs, rows, watch.installation, now_ms);
            let missed = unattributed || touched || !not_standing.is_empty();
            let bounded = rows.iter().all(|row| row.row.fresh(now_ms, row.max_age_ms));
            let why = if missed && cfg!(feature = "testing") {
                format!(
                    "unattributed: {unattributed}, missed: {misses:?}, not standing: {not_standing:?}"
                )
            } else {
                String::new()
            };
            replayed.insert(
                name.clone(),
                Replayed {
                    missed,
                    bounded,
                    why,
                },
            );
        }
        let write = write::Write::new(self, now, true, false);
        for work in tail.work {
            let name = work.report.repository.clone();
            let Some((_, row, due)) = candidates.iter().find(|(repo, ..)| *repo == name) else {
                continue;
            };
            if replayed.get(&name).is_some_and(|replayed| replayed.missed) {
                run(&mut verdicts, &name, "store-miss");
                continue;
            }
            if work.report.status != Status::Complete || work.lookup_hash.is_empty() {
                run(&mut verdicts, &name, "answer-incomplete");
                continue;
            }
            let evaluated = work.lookup_hash.clone();
            if !due && row.evaluated.as_deref() == Some(evaluated.as_str()) {
                verdict(&name, "quiet");
                self.record_turn(&name, now).await;
                verdicts.insert(
                    name,
                    Verdict::Settled(Some((evaluated, row.due_at.zip(row.due_reason)))),
                );
                continue;
            }
            // A new answer, or a due time passed: plan it as a run would,
            // and run only if the plans ask for something.
            let Some(config) = work.config.as_ref() else {
                run(&mut verdicts, &name, "no-stored-config");
                continue;
            };
            let Some(plans) = write.planned(&work).await? else {
                run(&mut verdicts, &name, "plan-failed");
                continue;
            };
            let stored = row
                .demand
                .as_deref()
                .and_then(|demand| serde_json::from_str::<Demand>(demand).ok());
            let Some(stored) = stored else {
                run(&mut verdicts, &name, "no-stored-demand");
                continue;
            };
            if let Some(why) = act_now(&stored, &Demand::of(&plans)) {
                run(&mut verdicts, &name, why);
                continue;
            }
            // A dashboard whose content moved since the last run runs now:
            // the poll that woke the repository noticed the change within
            // the freshness interval, so the dashboard shows it within F.
            let dashboard = dashboard_hash(
                &work.report,
                config,
                &plans,
                self.recheck,
                self.advertised_server.as_deref(),
            );
            if dashboard.is_some() && dashboard != row.dashboard {
                run(&mut verdicts, &name, "dashboard-changed");
                continue;
            }
            let maintenance_success = self.maintenance_success(&name, config).await?;
            let per_hour = row
                .per_hour_due
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .filter(|instant| *instant > now);
            let unwatched = self
                .cache
                .reads_unwatched(watch.installation, &name)
                .await?;
            let next = next_due(
                &work.report,
                config,
                maintenance_success,
                per_hour,
                &self.timing(&name, now, unwatched),
            );
            verdict(&name, "idle");
            #[cfg(feature = "testing")]
            if fingerprint.is_some() {
                REPLAYED_ROWS
                    .lock()
                    .expect("replayed rows")
                    .insert(name.clone(), work.report.clone());
            }
            self.record_turn(&name, now).await;
            verdicts.insert(name, Verdict::Settled(Some((evaluated, next))));
        }
        // A repository the lookup dropped runs.
        for (repo, ..) in &candidates {
            if !verdicts.contains_key(repo) {
                run(&mut verdicts, repo, "answer-incomplete");
            }
        }
        Ok((verdicts, replayed))
    }

    /// Records the schedule turn a settle without a run took; a failure
    /// only leaves the turn where it was, which a later settle or run
    /// moves.
    async fn record_turn(&self, repo: &str, now: DateTime<Utc>) {
        if let Err(error) = self.record_run(repo, now).await {
            tracing::warn!(target: "patchula_engine::replay", repo, %error, "cannot record the schedule turn");
        }
    }

    /// When the repository's lockfile refresh last succeeded, if it
    /// refreshes lockfiles.
    pub(crate) async fn maintenance_success(
        &self,
        repo: &str,
        config: &Config,
    ) -> Result<Option<i64>> {
        if !config.lockfiles.refresh {
            return Ok(None);
        }
        Ok(self
            .cache
            .state::<patchula_update::maintenance::MaintenanceSuccess>(
                &patchula_update::maintenance::refresh_scope(repo),
            )
            .await?
            .map(|success| success.0))
    }

    /// `scan`'s cached answer for a stored commit: its saved config and
    /// extraction rebuilt into a `Work` without a head check. `None` when a
    /// piece is missing — the repository runs.
    async fn quiet_work(&self, repo: &str, commit: &str, branch: &str) -> Result<Option<Work>> {
        let scope = RepoConfigScope::new(repo, commit);
        let Some(config) = self
            .cache
            .state::<RepoConfig>(&scope)
            .await?
            .and_then(|saved| saved.0)
        else {
            return Ok(None);
        };
        let scope = ExtractionScope {
            repository: repo.into(),
            commit: commit.to_owned(),
            config_hash: patchula_manager::hash(&serde_json::to_vec(&config)?),
        };
        let Some(cached) = self.cache.state::<CachedExtraction>(&scope).await? else {
            return Ok(None);
        };
        self.extraction_hits.fetch_add(1, Ordering::Relaxed);
        let mut report = repo_report(repo, Status::Complete, None);
        report.default_branch = Some(branch.to_owned());
        report.commit = Some(commit.to_owned());
        Ok(Some(Work::from_extraction(report, config, cached)))
    }

    /// Whether the repository's last run found no config. The run then
    /// reads no inventory and the scan reads the head itself: a scan that
    /// finds a config after all reads the inventory once the scan ends.
    pub(crate) async fn settled_unconfigured(&self, repo: &str) -> Result<bool> {
        Ok(self
            .cache
            .state::<ConfigAbsent>(&self.credential_scope(repo))
            .await?
            .is_some())
    }

    /// Remembers whether the run found no config, for the next run's
    /// inventory read.
    pub(crate) async fn record_config(&self, work: &Work) -> Result<()> {
        let scope = self.credential_scope(&work.report.repository);
        if unconfigured(work) {
            self.cache.set_state(&scope, &ConfigAbsent).await?;
        } else if work.config.is_some() {
            self.cache.clear_state::<ConfigAbsent>(&scope).await?;
        }
        Ok(())
    }

    /// What the run settles for the repository: its answer, its demand
    /// and dashboard content, what it left on GitHub, and when it is due.
    pub(crate) async fn answer(
        &self,
        work: &Work,
        wrote: bool,
        now: DateTime<Utc>,
    ) -> Result<patchula_cache::settled::Answer> {
        let fresh_ms = self.fresh_ms();
        let mut answer = patchula_cache::settled::Answer {
            scope: self.github.credential_scope().to_owned(),
            head: work.report.commit.clone(),
            branch: work.report.default_branch.clone(),
            ..Default::default()
        };
        if unconfigured(work) {
            answer.observation = Some(UNCONFIGURED.to_owned());
            answer.probe_after_ms = patchula_cache::settled::PROBE_AFTER_RUN_MS;
            return Ok(answer);
        }
        answer.configured = true;
        answer.due = Some((now.timestamp_millis() + fresh_ms, DueReason::NoAnswer));
        answer.probe_after_ms = fresh_ms;
        let Some(config) = &work.config else {
            return Ok(answer);
        };
        answer.reads_checks = config.may_merge();
        if work.report.status != Status::Complete
            || work.lookup_hash.is_empty()
            || answer.head.is_none()
            || answer.branch.is_none()
        {
            return Ok(answer);
        }
        let maintenance_success = self
            .maintenance_success(&work.report.repository, config)
            .await?;
        answer.evaluated = Some(work.lookup_hash.clone());
        answer.demand = work
            .demand
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        answer.dashboard = work.dashboard.clone();
        // A run that wrote reads what it left with the probe's own
        // selection; one whose read failed is probed at once, which runs it
        // again to read it.
        let observation = if wrote {
            match (&work.observation, &work.actor) {
                (Some(before), Some(actor)) => {
                    patchula_update::observe::after_write(
                        &self.github,
                        &work.report.repository,
                        &before.prefix,
                        actor,
                    )
                    .await
                }
                _ => None,
            }
        } else {
            work.observation.clone()
        };
        answer.observation = observation
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        // One that could not observe everything waits an interval, so it
        // never runs in a loop.
        answer.probe_after_ms = if wrote && answer.observation.is_none() {
            0
        } else if answer.observation.is_some() {
            patchula_cache::settled::PROBE_AFTER_RUN_MS
        } else {
            fresh_ms
        };
        answer.per_hour_due = work.per_hour_due.map(|due| due.timestamp_millis());
        let unwatched = work
            .inputs
            .iter()
            .flatten()
            .any(|input| input.max_age_ms == 0);
        answer.due = next_due(
            &work.report,
            config,
            maintenance_success,
            work.per_hour_due,
            &self.timing(&work.report.repository, now, unwatched),
        );
        Ok(answer)
    }
}

/// The observation a repository without a config settles: the probe then
/// only asks whether one appeared.
pub const UNCONFIGURED: &str = "unconfigured";

/// Whether the run found no config at the head of a GitHub repository.
fn unconfigured(work: &Work) -> bool {
    work.config.is_none()
        && work.report.status == Status::Skipped
        && !work.local
        && work.report.reason.as_deref() == Some(NO_CONFIG)
}
