//! The quiet sweep: a batch the schedule alone enqueued may finish a
//! repository whose stored answer still stands without a full run. The
//! batch's repositories are first probed in one batched GraphQL query for
//! what their last run left on GitHub (`probe`): a difference runs the
//! repository in full, as the webhook that was lost would have. The rest
//! run their lookup from the extraction the last complete run cached — no
//! head check, no inventory — and the row it produces is hashed the way the
//! stored one was. A match means nothing changed; anything unknown, due or
//! stale fails toward running in full.
//!
//! On the server, a repository whose every input is watched skips even that
//! lookup when its settled input rows still hold what the watch rows hold,
//! each confirmed within its bound, under the operator context the stored
//! answer was computed in ([`Engine::inputs_stand`]). Anything it cannot
//! vouch for falls back to the lookup, never to skipping.
use super::lookup::Scanned;
use super::probe::{Ask, Probed, Row};
use super::*;
use chrono::{DateTime, Utc};
use patchula_cache::watch::Kind;
use patchula_update::observe::{Observation, Wrote};

/// Probe reads in a row that may fail before the repository runs in full:
/// a repository the probe cannot read still heals a lost webhook.
const PROBE_FAILURES: u32 = 2;

/// How long a stored answer may be skipped with from its input rows before
/// the sweep looks it up again: what bounds an answer that depends on
/// something neither its input rows, its context nor its `next_due` name.
const REEVALUATE_MS: i64 = 24 * 3_600_000;

// A simulation's measure of the quiet check: whether the current task is
// inside one. Test builds only.
#[cfg(feature = "testing")]
tokio::task_local! {
    static REPLAYING: ();
}

/// Whether the current task is inside [`Engine::sweep_quiet`]. Test builds
/// only: a simulation's transport attributes requests with it.
#[cfg(feature = "testing")]
pub fn replaying() -> bool {
    REPLAYING.try_with(|_| ()).is_ok()
}

/// Tokio time quiet checks took, in microseconds, since the process started.
#[cfg(feature = "testing")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayTime {
    /// Every quiet check's time.
    pub all: u64,
    /// Each check's time shared out over the batch's repositories, summed
    /// for those that came out quiet.
    pub quiet: u64,
    /// Every quiet check's wall-clock time: the CPU a simulation's paused
    /// clock does not charge.
    pub wall: u64,
}

#[cfg(feature = "testing")]
static REPLAY_TIME: std::sync::Mutex<ReplayTime> = std::sync::Mutex::new(ReplayTime {
    all: 0,
    quiet: 0,
    wall: 0,
});

/// The quiet checks' time so far. Test builds only.
#[cfg(feature = "testing")]
pub fn replay_time() -> ReplayTime {
    *REPLAY_TIME.lock().expect("replay time")
}

/// The state namespace of the stored answers the sweep skips with. Test
/// builds only: the server's differential drops them from its cache copy.
#[cfg(feature = "testing")]
pub const QUIET_RUN: &str = <QuietRun as State>::NAMESPACE;

/// [`hash`] of a report row, as the sweep compares it. Test builds only.
#[cfg(feature = "testing")]
pub fn report_hash(repo: &Repository) -> String {
    hash(&mut repo.clone()).expect("a report row serializes")
}

/// Why the quiet check ran a repository in full, or that it skipped it, at
/// debug level: a simulation counts full runs by cause from it.
fn verdict(repo: &str, verdict: &'static str) {
    tracing::debug!(target: "patchula_engine::sweep", repo, verdict, "quiet check");
}

/// The answer a complete run, or a run that found no config, stored for
/// the sweep to reproduce.
#[derive(Serialize, Deserialize)]
struct QuietRun {
    /// The default-branch head the stored answer belongs to.
    commit: String,
    /// The default branch the rebuilt report row names.
    branch: String,
    /// What the run found at `commit`.
    answer: Answer,
    /// What the probe compares a configured repository with; `None` when
    /// the run's inventory did not read it whole, and for a repository
    /// without a config, which the probe asks only whether one appeared.
    observed: Option<Observed>,
    /// Probe reads of this repository that failed in a row.
    probe_failures: u32,
    /// The operator context the answer was computed in
    /// ([`Engine::quiet_context`]).
    context: String,
    /// When the answer was last computed, by a run or the sweep's lookup,
    /// in Unix milliseconds.
    evaluated_at: i64,
}
impl State for QuietRun {
    const NAMESPACE: &'static str = "quiet-run";
    const VERSION: u32 = 4;
    type Scope = CredentialScope;
}

/// What the sweep's probe compares a configured repository with: what its
/// last run's inventory saw, the login that inventory read as (his issues
/// are the ones it created), and what the run wrote after.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Observed {
    pub(super) actor: String,
    pub(super) observation: Observation,
    pub(super) wrote: Option<Wrote>,
    /// The open pull requests the Count merges himself once their checks
    /// pass: the probe reads their check rollup, which no webhook-free
    /// change of theirs otherwise shows. Empty, the probe reads none.
    pub(super) awaiting: BTreeSet<i64>,
    /// Each awaiting pull request whose checks the probe found passing
    /// and ran the repository for, with the head it found them passing on:
    /// a run that still does not merge it is not run again for them.
    pub(super) passed: BTreeMap<i64, String>,
}
impl Observed {
    /// What a run's inventory saw under branch prefix `prefix`, before any
    /// write; `None` when it did not read everything the probe compares.
    pub(super) fn of(inventory: &patchula_update::Inventory, prefix: &str) -> Option<Self> {
        Some(Self {
            actor: inventory.actor.clone(),
            observation: Observation::of(inventory, prefix)?,
            wrote: None,
            awaiting: BTreeSet::new(),
            passed: BTreeMap::new(),
        })
    }

    /// Records which pull requests the run's write `done` left waiting for
    /// their checks, and what it changed on GitHub, its writes having ended
    /// at `at` (Unix milliseconds); a run that wrote nothing records no
    /// change, so the probe accepts no difference at all.
    pub(super) fn wrote(&mut self, done: &write::Written, at: i64) {
        self.awaiting = done
            .pull_requests
            .iter()
            .filter(|action| {
                done.merging.contains(&action.branch)
                    && !matches!(
                        action.status,
                        PullRequestStatus::Closed
                            | PullRequestStatus::Merged
                            | PullRequestStatus::Error
                    )
            })
            .filter_map(|action| action.number.and_then(|number| i64::try_from(number).ok()))
            .collect();
        let mut wrote = Wrote {
            at,
            ..Wrote::default()
        };
        if let Some(issue) = done
            .dashboard_written
            .and_then(|issue| i64::try_from(issue).ok())
        {
            wrote.issues.insert(issue);
        }
        for action in &done.branches {
            match action.status {
                BranchStatus::Created | BranchStatus::Updated | BranchStatus::Rebased => {
                    wrote
                        .refs
                        .insert(action.branch.clone(), action.commit.clone());
                }
                // A merged branch is deleted after its merge; one GitHub or
                // the Count kept still has the tip it had.
                BranchStatus::Deleted | BranchStatus::Merged => {
                    wrote.refs.insert(action.branch.clone(), None);
                }
                _ => {}
            }
        }
        for action in &done.pull_requests {
            let Some(number) = action.number.and_then(|number| i64::try_from(number).ok()) else {
                continue;
            };
            match action.status {
                PullRequestStatus::Created => {
                    wrote.opened.insert(number);
                }
                PullRequestStatus::Closed | PullRequestStatus::Merged => {
                    wrote.removed.insert(number);
                }
                _ => {}
            }
        }
        let updated = done
            .pull_requests
            .iter()
            .any(|action| action.status == PullRequestStatus::Updated);
        if !wrote.issues.is_empty()
            || updated
            || !wrote.refs.is_empty()
            || !wrote.opened.is_empty()
            || !wrote.removed.is_empty()
        {
            self.wrote = Some(wrote);
        }
    }

    /// The most branches under the prefix the probe may find: those the
    /// run saw, and those it pushed after.
    pub(super) fn expected_refs(&self) -> usize {
        self.observation.refs.len()
            + self.wrote.as_ref().map_or(0, |wrote| {
                wrote.refs.values().filter(|tip| tip.is_some()).count()
            })
    }
}

/// A stored answer: no config, or a configured repository's report row.
#[derive(Serialize, Deserialize)]
enum Answer {
    /// No `patchula.pkl` at the commit. Nothing else feeds the answer, so
    /// it stands until one appears, which the probe asks.
    Unconfigured,
    /// A complete run's report row.
    Configured {
        /// [`hash`] of the run's report row.
        report_hash: String,
        /// The earliest millisecond instant time alone can change the
        /// answer — `None` when the run saw nothing time-dependent, `Some`
        /// of the run's own time when one could not be computed so the
        /// repository always runs.
        next_due: Option<i64>,
        /// [`fingerprint`] of the inputs the row was computed from, as
        /// the server settles them: what the sweep compares the settled
        /// input rows with to skip the lookup. `None` when the answer
        /// depends on anything the watch rows cannot vouch for
        /// ([`Engine::standing_inputs`]): the sweep then always looks up.
        inputs: Option<String>,
    },
}

/// One input as [`fingerprint`] reads it: its kind (`None` for one this
/// build does not know), scope digest, key, content and bound.
type Listed<'a> = (Option<Kind>, Option<&'a str>, &'a str, Option<&'a str>, i64);

/// What an input set holds for one watch row: content and bound.
type Read<'a> = (Option<&'a str>, i64);

/// One digest of an input set as the settle stores it: one entry per watch
/// row (kind, scope digest and key) with the first content listed for it
/// and the shortest bound. A run's inputs and the rows its settle wrote
/// give the same digest.
fn fingerprint<'a>(rows: impl Iterator<Item = Listed<'a>>) -> String {
    // Per watch row (kind, scope, key): the first content and the
    // shortest bound.
    let mut set: BTreeMap<(&str, Option<&str>, &str), Read<'_>> = BTreeMap::new();
    for (kind, scope, key, content, bound) in rows {
        set.entry((kind.map_or("?", Kind::name), scope, key))
            .and_modify(|(_, shortest)| *shortest = (*shortest).min(bound))
            .or_insert((content, bound));
    }
    let set: Vec<_> = set.into_iter().collect();
    patchula_manager::hash(&serde_json::to_vec(&set).expect("an input set serializes"))
}

/// Whether the report row reads something live on every run, whatever its
/// watch rows say: a vulnerable dependency, whose catalog the second pass
/// reads live so a fix release is seen at the next sweep (its fix
/// proposals carry the advisories and any committed cooldown they sit
/// inside, which time alone ends), and a catalog a registry's quota
/// fallback served, which the next read may replace.
fn reads_live(repo: &Repository) -> bool {
    repo.package_files
        .iter()
        .flat_map(|file| &file.dependencies)
        .any(|dep| {
            dep.metadata.as_ref().is_some_and(|metadata| {
                !metadata.advisories.is_empty() || !metadata.stale.is_empty()
            }) || dep
                .updates
                .iter()
                .any(|update| !update.fixes.is_empty() || update.cooldown.is_some())
        })
}

/// The report row as the sweep compares it: a hash without the fields time
/// alone fills — evaluation and fetch clocks — and the tooling the write
/// path alone computes. Those fields are taken out of the row while it is
/// serialised and put back after, so the row is never copied.
pub(super) fn hash(repo: &mut Repository) -> Result<String> {
    let tooling = std::mem::take(&mut repo.tooling);
    let mut clocks = Vec::new();
    let mut catalogs = Vec::new();
    for dep in repo
        .package_files
        .iter_mut()
        .flat_map(|file| &mut file.dependencies)
    {
        for update in &mut dep.updates {
            if let Some(age) = &mut update.release_age {
                clocks.push(std::mem::take(&mut age.evaluated_at));
            }
        }
        if let Some(lookup) = dep
            .metadata
            .as_mut()
            .and_then(|metadata| metadata.lookup.as_mut())
        {
            clocks.push(std::mem::take(&mut lookup.evaluated_at));
            catalogs.push(lookup.catalog.take());
        }
    }
    let row = serde_json::to_vec(&*repo);
    repo.tooling = tooling;
    let (mut clocks, mut catalogs) = (clocks.into_iter(), catalogs.into_iter());
    for dep in repo
        .package_files
        .iter_mut()
        .flat_map(|file| &mut file.dependencies)
    {
        for update in &mut dep.updates {
            if let Some(age) = &mut update.release_age {
                age.evaluated_at = clocks.next().expect("a clock taken from this update");
            }
        }
        if let Some(lookup) = dep
            .metadata
            .as_mut()
            .and_then(|metadata| metadata.lookup.as_mut())
        {
            lookup.evaluated_at = clocks.next().expect("a clock taken from this lookup");
            lookup.catalog = catalogs.next().expect("a catalog taken from this lookup");
        }
    }
    Ok(patchula_manager::hash(&row?))
}

/// The earliest instant time alone can change this repository's answer: a
/// held-back release's eligibility, the next schedule-window time, an
/// update's merge-age gate, a completed lockfile refresh's defer or a
/// `prs.perHour` hold's counted PRs ageing out. `None` means the run saw
/// nothing time-dependent; an input that cannot be computed makes the
/// answer `Some(now)` — the repository always runs.
fn next_due(
    repo: &Repository,
    config: &Config,
    maintenance_success: Option<i64>,
    per_hour_due: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let parse = |value: &str| -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|parsed| parsed.with_timezone(&Utc))
    };
    let mut due: Option<DateTime<Utc>> = None;
    macro_rules! fold {
        ($instant:expr) => {
            let instant = $instant;
            if instant > now {
                due = Some(due.map_or(instant, |earlier| earlier.min(instant)));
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
                        return Some(now);
                    };
                    fold!(instant);
                }
            }
        }
        for update in &dep.updates {
            let wait = update.policy.as_ref().map_or(0, |policy| policy.wait_hours);
            if let Some(age) = &update.release_age
                && wait > 0
            {
                let Some(published) = parse(&age.published_at) else {
                    return Some(now);
                };
                let Some(eligible) =
                    published.checked_add_signed(chrono::Duration::hours(i64::from(wait)))
                else {
                    return Some(now);
                };
                fold!(eligible);
            }
        }
    }
    // Every window a plan consults opens at its next cron time: proposed
    // updates carry their effective policy's, and a refresh-enabled
    // repository's lockfile maintenance consults `maintenance_windows`.
    let maintenance_windows = config
        .lockfiles
        .refresh
        .then(|| config.maintenance_windows());
    for window in repo
        .package_files
        .iter()
        .flat_map(|file| &file.dependencies)
        .flat_map(|dep| &dep.updates)
        .flat_map(|update| update.policy.iter().flat_map(|policy| &policy.windows))
        .chain(maintenance_windows.iter().flatten())
    {
        if let Some(instant) = patchula_config::window_after(window, now) {
            fold!(instant);
        }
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
            return Some(now);
        };
        let Some(waited) = last.checked_add_signed(chrono::Duration::hours(i64::from(
            config.lockfiles.wait_hours,
        ))) else {
            return Some(now);
        };
        fold!(week_end.max(waited));
    }
    // A `prs.perHour` hold frees as the PRs its count covered leave the
    // hour window; the write path records the earliest such instant.
    if let Some(instant) = per_hour_due {
        fold!(instant);
    }
    due
}

/// A sweep batch's quiet check: the repositories whose stored answer still
/// stands, and what the server settles for them.
#[derive(Debug, Default)]
pub struct Quiet {
    /// Every repository the check found quiet.
    pub repositories: BTreeSet<String>,
    /// Those of them it found quiet without a lookup, from their input rows.
    pub skipped: BTreeSet<String>,
    /// The inputs of each repository a lookup found quiet, by repository:
    /// a complete computation of the stored answer, settled with its claim
    /// like a full run's, so its input rows hold what it read.
    pub settled: Settled,
}

/// A configured repository left for the lookup.
struct Candidate {
    repo: String,
    scope: CredentialScope,
    state: QuietRun,
    report_hash: String,
    /// Test builds: the input rows already found it quiet, and the lookup
    /// only checks that verdict.
    #[cfg(feature = "testing")]
    shadow: bool,
}

/// How test builds treat a repository whose input rows stand, from
/// `PATCHULA_QUIET_SKIP`: `shadow` (the default) skips and checks the
/// verdict against the lookup it saved, `on` only skips, which a benchmark
/// times, and `off` looks up as if the rows did not stand, its baseline.
#[cfg(feature = "testing")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SkipMode {
    Shadow,
    On,
    Off,
}
#[cfg(feature = "testing")]
fn skip_mode() -> SkipMode {
    match std::env::var("PATCHULA_QUIET_SKIP").as_deref() {
        Ok("on") => SkipMode::On,
        Ok("off") => SkipMode::Off,
        _ => SkipMode::Shadow,
    }
}

impl Engine {
    /// The repositories of a sweep batch whose stored answer still stands.
    /// The batch is probed first: a repository whose probe finds GitHub
    /// changed since its last run runs in full. A configured candidate
    /// left is quiet without a lookup when its input rows stand
    /// ([`Engine::inputs_stand`]); each other one runs its lookup from the
    /// extraction the last complete run cached — no head check, no
    /// inventory — and a repository whose new row hashes to the stored hash
    /// is quiet. Missing or stale state, a due time that has passed or a
    /// changed hash all keep the repository running in full.
    pub async fn sweep_quiet(&self, repositories: &[String], now: DateTime<Utc>) -> Result<Quiet> {
        #[cfg(not(feature = "testing"))]
        return self.check_quiet(repositories, now).await;
        #[cfg(feature = "testing")]
        {
            let started = tokio::time::Instant::now();
            let wall = std::time::Instant::now();
            let quiet = REPLAYING
                .scope((), self.check_quiet(repositories, now))
                .await;
            let micros = started.elapsed().as_micros() as u64;
            let mut time = REPLAY_TIME.lock().expect("replay time");
            time.all += micros;
            time.wall += wall.elapsed().as_micros() as u64;
            if let Ok(quiet) = &quiet
                && !repositories.is_empty()
            {
                time.quiet += micros * quiet.repositories.len() as u64 / repositories.len() as u64;
            }
            quiet
        }
    }

    async fn check_quiet(&self, repositories: &[String], now: DateTime<Utc>) -> Result<Quiet> {
        let now_ms = now.timestamp_millis();
        let mut quiet = Quiet::default();
        let mut stored = Vec::new();
        for repo in repositories {
            let scope = self.credential_scope(repo);
            let Some(state) = self.cache.state::<QuietRun>(&scope).await? else {
                verdict(repo, "no-stored-answer");
                continue;
            };
            match &state.answer {
                Answer::Configured { next_due, .. }
                    if next_due.is_some_and(|due| now_ms >= due) =>
                {
                    verdict(repo, "next-due");
                }
                _ => stored.push((repo, scope, state)),
            }
        }
        let rows: Vec<Row<'_>> = stored
            .iter()
            .map(|(repo, _, state)| Row {
                repo,
                ask: match (&state.answer, &state.observed) {
                    (Answer::Unconfigured, _) => Ask::Config,
                    (Answer::Configured { .. }, Some(observed)) => Ask::Observed(observed),
                    (Answer::Configured { .. }, None) => Ask::Head {
                        branch: &state.branch,
                        commit: &state.commit,
                    },
                },
            })
            .collect();
        let probed = self.probe(&rows, now_ms).await;
        drop(rows);
        let context = self.quiet_context();
        let mut candidates = Vec::new();
        for ((repo, scope, mut state), probed) in stored.into_iter().zip(probed) {
            let failures = state.probe_failures;
            match probed {
                Probed::Different(why) => {
                    verdict(repo, why);
                    continue;
                }
                Probed::Passed(heads) => {
                    // Remembered before the run, which keeps them while it
                    // leaves the pull request open at the same head.
                    if let Some(observed) = &mut state.observed {
                        observed.passed.extend(heads);
                    }
                    self.cache.set_state(&scope, &state).await?;
                    verdict(repo, "probe-checks");
                    continue;
                }
                Probed::Failed if failures + 1 >= PROBE_FAILURES => {
                    verdict(repo, "probe-failed");
                    continue;
                }
                Probed::Failed => {
                    state.probe_failures = failures + 1;
                    self.cache.set_state(&scope, &state).await?;
                }
                Probed::Adopt(observation) => {
                    if let Some(observed) = &mut state.observed {
                        observed.observation = observation;
                        observed.wrote = None;
                    }
                    state.probe_failures = 0;
                    self.cache.set_state(&scope, &state).await?;
                }
                Probed::Same if failures > 0 => {
                    state.probe_failures = 0;
                    self.cache.set_state(&scope, &state).await?;
                }
                Probed::Same | Probed::Unprobed => {}
            }
            let report_hash = match &state.answer {
                Answer::Unconfigured => {
                    verdict(repo, "quiet");
                    quiet.repositories.insert(repo.clone());
                    continue;
                }
                Answer::Configured {
                    report_hash,
                    inputs,
                    ..
                } => {
                    #[cfg(feature = "testing")]
                    let inputs = inputs.as_ref().filter(|_| skip_mode() != SkipMode::Off);
                    let stands = match inputs {
                        Some(inputs)
                            if state.context == context
                                && now_ms - state.evaluated_at < REEVALUATE_MS =>
                        {
                            self.inputs_stand(repo, inputs, now_ms).await?
                        }
                        _ => false,
                    };
                    if stands {
                        verdict(repo, "inputs-stand");
                        quiet.repositories.insert(repo.clone());
                        quiet.skipped.insert(repo.clone());
                        #[cfg(not(feature = "testing"))]
                        continue;
                        #[cfg(feature = "testing")]
                        if skip_mode() == SkipMode::On {
                            continue;
                        }
                    }
                    report_hash.clone()
                }
            };
            candidates.push(Candidate {
                #[cfg(feature = "testing")]
                shadow: quiet.skipped.contains(repo),
                repo: repo.clone(),
                scope,
                state,
                report_hash,
            });
        }
        if candidates.is_empty() {
            return Ok(quiet);
        }
        let options = Options {
            repositories: candidates.iter().map(|c| c.repo.clone()).collect(),
            ..Options::default()
        };
        let discovery = self.discover(&options).await?;
        // The scan stage's answer from state alone: the stored commit's
        // cached config and extraction. A repository missing either is left
        // out of the check and runs in full.
        let mut work = Vec::new();
        for candidate in &candidates {
            if let Some(scanned) = self
                .quiet_work(
                    &candidate.repo,
                    &candidate.state.commit,
                    &candidate.state.branch,
                )
                .await?
            {
                work.push(scanned);
            }
        }
        if work.is_empty() {
            return Ok(quiet);
        }
        let sent = std::sync::Mutex::new(BTreeSet::<Sent>::new());
        let scanned = Scanned {
            work,
            extraction: 0,
            prefetch: self.prefetch(&discovery, &sent),
        };
        // Recorded on the server: a repository the lookup finds quiet
        // settles what it read.
        let tail = self
            .lookup_tail(&discovery, scanned, now, &sent, self.watch.is_some(), false)
            .await?;
        let mut candidates: BTreeMap<String, Candidate> = candidates
            .into_iter()
            .map(|candidate| (candidate.repo.clone(), candidate))
            .collect();
        for mut work in tail.work {
            let lookup_hash = hash(&mut work.report)?;
            let name = work.report.repository.clone();
            let Some(mut candidate) = candidates.remove(&name) else {
                verdict(&name, "answer-changed");
                continue;
            };
            let same = lookup_hash == candidate.report_hash;
            // The lookup may read a stored view newer than its watch row,
            // which the skip waits for the poller to confirm; what it may
            // never do is answer differently from the same inputs.
            #[cfg(feature = "testing")]
            if candidate.shadow {
                let stored = match &candidate.state.answer {
                    Answer::Configured { inputs, .. } => inputs.clone(),
                    Answer::Unconfigured => None,
                };
                assert!(
                    same || self.standing_inputs(&work) != stored,
                    "the quiet sweep skipped {name}'s lookup from its input rows, but the lookup answers differently from the same inputs"
                );
                continue;
            }
            if !same {
                verdict(&name, "answer-changed");
                continue;
            }
            verdict(&name, "quiet");
            quiet.repositories.insert(name.clone());
            // The lookup is a complete computation of the stored answer:
            // its inputs, under this context, are what the next sweep
            // compares the input rows with.
            if let Answer::Configured { inputs, .. } = &mut candidate.state.answer {
                *inputs = self.standing_inputs(&work);
            }
            candidate.state.context = context.clone();
            candidate.state.evaluated_at = now_ms;
            self.cache
                .set_state(&candidate.scope, &candidate.state)
                .await?;
            if let Some(inputs) = work.inputs.take() {
                quiet.settled.insert(name, inputs);
            }
        }
        Ok(quiet)
    }

    /// The operator context a stored answer is computed in: the Count's
    /// version, the credential scope and operator registry entries its
    /// scoped inputs are kept under, the `http` and `github` settings, the
    /// versions-host choice, whether advisories are read and the poll
    /// interval a no-wait catalog's bound comes from. A stored answer from
    /// another context is looked up again before it is skipped with.
    fn quiet_context(&self) -> String {
        patchula_manager::hash(
            serde_json::json!([
                env!("PATCHULA_VERSION"),
                self.input_scope(),
                self.settings_digest,
                self.versions_host_override,
                self.advisories,
                self.watch.map(|watch| watch.poll_ms),
            ])
            .to_string()
            .as_bytes(),
        )
    }

    /// [`fingerprint`] of `work`'s inputs when the sweep may skip its
    /// lookup on them: on the server, with every input watched (a bound
    /// above zero) and read (a content), and nothing the row reads live
    /// ([`reads_live`]). `None` otherwise: refs, mutable tags, image tags,
    /// mise listings and flake inputs are read by every run, and a failed
    /// read may answer next time.
    fn standing_inputs(&self, work: &Work) -> Option<String> {
        self.watch?;
        let inputs = work.inputs.as_ref()?;
        // Read on every run: the second pass's live catalogs, image SBOMs
        // (which no input lists) and the catalogs an earlier re-read found
        // changed, until a run reads them all fresh.
        let live = work.second_pass
            || work.dependencies.iter().any(|dep| dep.needs.sboms)
            || (!work.forced_catalogs.is_empty() && !work.forced_read);
        if live
            || reads_live(&work.report)
            || inputs
                .iter()
                .any(|input| input.max_age_ms <= 0 || input.content.is_none())
        {
            return None;
        }
        Some(fingerprint(inputs.iter().map(|input| {
            (
                Some(input.kind),
                input.scope.as_deref(),
                input.key.as_str(),
                input.content.as_deref(),
                input.max_age_ms,
            )
        })))
    }

    /// Whether `repo`'s settled input rows are the ones its stored answer
    /// was computed from (`inputs`, its [`fingerprint`]) and each watch
    /// row still holds the content the run read, confirmed within the
    /// shorter of the row's bound and the run's — the rule by which a
    /// lookup would serve it from the store. The input rows of a run whose
    /// claim did not finish, or of none, do not match.
    async fn inputs_stand(&self, repo: &str, inputs: &str, now: i64) -> Result<bool> {
        let Some(watch) = self.watch else {
            return Ok(false);
        };
        let rows = self
            .cache
            .standing(watch.installation, repo.to_owned())
            .await?;
        let settled = fingerprint(rows.iter().map(|row| {
            (
                row.kind,
                row.scope.as_deref(),
                row.key.as_str(),
                row.read.as_deref(),
                row.max_age_ms,
            )
        }));
        Ok(settled == inputs
            && rows.iter().all(|row| {
                row.read.is_some()
                    && row.watch.content == row.read
                    && row.watch.fresh(now, row.max_age_ms)
            }))
    }

    /// `scan`'s cached answer for a stored commit: its saved config and
    /// extraction rebuilt into a `Work` without a head check. `None` when a
    /// piece is missing — the repository runs in full.
    async fn quiet_work(&self, repo: &str, commit: &str, branch: &str) -> Result<Option<Work>> {
        let Some(config) = self.saved_config(repo, commit).await?.flatten() else {
            verdict(repo, "no-stored-config");
            return Ok(None);
        };
        let config_hash = patchula_manager::hash(&serde_json::to_vec(&config)?);
        // The check plans nothing: it reads only the texts lookup reads.
        let Some(cached) = self
            .saved_extraction(repo, commit, &config_hash, false)
            .await?
        else {
            verdict(repo, "no-stored-extraction");
            return Ok(None);
        };
        self.extraction_hits.fetch_add(1, Ordering::Relaxed);
        let mut report = repo_report(repo, Status::Complete, None);
        report.default_branch = Some(branch.to_owned());
        report.commit = Some(commit.to_owned());
        Ok(Some(Work::from_extraction(report, config, cached)))
    }

    /// The run's observation, keeping the passing checks the stored one
    /// already ran the repository for on each pull request still awaiting
    /// them at the same head.
    async fn carry_passed(&self, scope: &CredentialScope, work: &Work) -> Option<Observed> {
        let mut observed = work.observed.clone()?;
        let Ok(Some(QuietRun {
            observed: Some(previous),
            ..
        })) = self.cache.state::<QuietRun>(scope).await
        else {
            return Some(observed);
        };
        // A pull request the run pushed a new head to is not on the head
        // its checks passed on.
        let rewritten = |branch: &str| {
            observed
                .wrote
                .as_ref()
                .is_some_and(|wrote| wrote.refs.contains_key(branch))
        };
        let heads: BTreeMap<i64, &str> = observed
            .observation
            .refs
            .iter()
            .filter(|r| !rewritten(&r.name))
            .flat_map(|r| &r.pulls)
            .map(|(number, head, _)| (*number, head.as_str()))
            .collect();
        let passed = previous
            .passed
            .into_iter()
            .filter(|(number, head)| {
                observed.awaiting.contains(number) && heads.get(number) == Some(&head.as_str())
            })
            .collect();
        observed.passed = passed;
        Some(observed)
    }

    /// Forgets the repository's stored answer for the sweep, after a run
    /// that did not complete: nothing it left behind may be skipped over.
    pub(crate) async fn clear_quiet(&self, repo: &str) -> Result<()> {
        self.cache
            .clear_state::<QuietRun>(&self.credential_scope(repo))
            .await?;
        Ok(())
    }

    /// Whether the repository's stored answer says its last full run found
    /// no config. The run then reads no inventory and the scan reads the
    /// head itself: a scan that finds a config after all reads the
    /// inventory once the scan ends.
    pub(crate) async fn settled_unconfigured(&self, repo: &str) -> Result<bool> {
        Ok(self
            .cache
            .state::<QuietRun>(&self.credential_scope(repo))
            .await?
            .is_some_and(|state| matches!(state.answer, Answer::Unconfigured)))
    }

    /// Stores the run's answer for the sweep, or forgets the stored one.
    /// A complete run stores its row's lookup hash, a run that found no
    /// config stores just that, each with the head and branch it belongs
    /// to and when it ran. Anything else — a run that did not complete, or
    /// one missing a piece — removes the row, so nothing it left behind
    /// may be skipped over and the next sweep runs it in full.
    pub(crate) async fn record_quiet(&self, work: &Work, now: DateTime<Utc>) -> Result<()> {
        let repo = &work.report.repository;
        let scope = self.credential_scope(repo);
        let (Some(commit), Some(branch)) = (&work.report.commit, &work.report.default_branch)
        else {
            return self.clear_quiet(repo).await;
        };
        let answer = match (&work.config, work.report.status) {
            (None, Status::Skipped)
                if !work.local && work.report.reason.as_deref() == Some(NO_CONFIG) =>
            {
                Answer::Unconfigured
            }
            (Some(config), Status::Complete) if !work.lookup_hash.is_empty() => {
                let maintenance_success = if config.lockfiles.refresh {
                    self.cache
                        .state::<patchula_update::maintenance::MaintenanceSuccess>(
                            &patchula_update::maintenance::refresh_scope(repo),
                        )
                        .await?
                        .map(|success| success.0)
                } else {
                    None
                };
                Answer::Configured {
                    report_hash: work.lookup_hash.clone(),
                    inputs: self.standing_inputs(work),
                    next_due: next_due(
                        &work.report,
                        config,
                        maintenance_success,
                        work.per_hour_due,
                        now,
                    )
                    .map(|instant| instant.timestamp_millis()),
                }
            }
            _ => return self.clear_quiet(repo).await,
        };
        self.cache
            .set_state(
                &scope,
                &QuietRun {
                    commit: commit.clone(),
                    branch: branch.clone(),
                    observed: match answer {
                        Answer::Unconfigured => None,
                        Answer::Configured { .. } => self.carry_passed(&scope, work).await,
                    },
                    answer,
                    probe_failures: 0,
                    context: self.quiet_context(),
                    evaluated_at: now.timestamp_millis(),
                },
            )
            .await?;
        Ok(())
    }
}
