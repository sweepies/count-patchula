//! The quiet sweep: a batch the schedule alone enqueued may finish a
//! repository whose stored answer still stands without a full run. The
//! batch's repositories are first probed in one batched GraphQL query for
//! what their last run left on GitHub (`probe`): a difference runs the
//! repository in full, as the webhook that was lost would have. The rest
//! run their lookup from the extraction the last complete run cached — no
//! head check, no inventory — and the row it produces is hashed the way the
//! stored one was. A match means nothing changed; anything unknown, due or
//! stale fails toward running in full.
use super::lookup::Scanned;
use super::probe::{Ask, Probed, Row};
use super::*;
use chrono::{DateTime, Utc};
use patchula_update::observe::{Observation, Wrote};

/// Probe reads in a row that may fail before the repository runs in full:
/// a repository the probe cannot read still heals a lost webhook.
const PROBE_FAILURES: u32 = 2;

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
}

#[cfg(feature = "testing")]
static REPLAY_TIME: std::sync::Mutex<ReplayTime> =
    std::sync::Mutex::new(ReplayTime { all: 0, quiet: 0 });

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
}
impl State for QuietRun {
    const NAMESPACE: &'static str = "quiet-run";
    const VERSION: u32 = 3;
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
    },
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

impl Engine {
    /// The repositories of a sweep batch whose stored answer still stands.
    /// The batch is probed first: a repository whose probe finds GitHub
    /// changed since its last run runs in full. Each configured candidate
    /// left then runs its lookup from the extraction the last complete run
    /// cached — no head check, no inventory — and a repository whose new
    /// row hashes to the stored hash is quiet. Missing or stale state, a due
    /// time that has passed or a changed hash all keep the repository
    /// running in full.
    pub async fn sweep_quiet(
        &self,
        repositories: &[String],
        now: DateTime<Utc>,
    ) -> Result<BTreeSet<String>> {
        #[cfg(not(feature = "testing"))]
        return self.check_quiet(repositories, now).await;
        #[cfg(feature = "testing")]
        {
            let started = tokio::time::Instant::now();
            let quiet = REPLAYING
                .scope((), self.check_quiet(repositories, now))
                .await;
            let micros = started.elapsed().as_micros() as u64;
            let mut time = REPLAY_TIME.lock().expect("replay time");
            time.all += micros;
            if let Ok(quiet) = &quiet
                && !repositories.is_empty()
            {
                time.quiet += micros * quiet.len() as u64 / repositories.len() as u64;
            }
            quiet
        }
    }

    async fn check_quiet(
        &self,
        repositories: &[String],
        now: DateTime<Utc>,
    ) -> Result<BTreeSet<String>> {
        let now_ms = now.timestamp_millis();
        let mut quiet = BTreeSet::new();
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
            match state.answer {
                Answer::Unconfigured => {
                    verdict(repo, "quiet");
                    quiet.insert(repo.clone());
                }
                Answer::Configured { report_hash, .. } => {
                    candidates.push((repo.clone(), state.commit, state.branch, report_hash));
                }
            }
        }
        if candidates.is_empty() {
            return Ok(quiet);
        }
        let options = Options {
            repositories: candidates.iter().map(|(repo, ..)| repo.clone()).collect(),
            ..Options::default()
        };
        let discovery = self.discover(&options).await?;
        // The scan stage's answer from state alone: the stored commit's
        // cached config and extraction. A repository missing either is left
        // out of the check and runs in full.
        let mut work = Vec::new();
        for (repo, commit, branch, _) in &candidates {
            if let Some(scanned) = self.quiet_work(repo, commit, branch).await? {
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
        let tail = self
            .lookup_tail(&discovery, scanned, now, &sent, false, false)
            .await?;
        for mut work in tail.work {
            let lookup_hash = hash(&mut work.report)?;
            let name = &work.report.repository;
            if let Some((.., report_hash)) = candidates.iter().find(|(repo, ..)| repo == name)
                && lookup_hash == *report_hash
            {
                verdict(name, "quiet");
                quiet.insert(name.clone());
            } else {
                verdict(name, "answer-changed");
            }
        }
        Ok(quiet)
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
        let Some(cached) = self.saved_extraction(repo, commit, &config_hash).await? else {
            verdict(repo, "no-stored-extraction");
            return Ok(None);
        };
        self.extraction_hits.fetch_add(1, Ordering::Relaxed);
        let mut report = repo_report(repo, Status::Complete, None);
        report.default_branch = Some(branch.to_owned());
        report.commit = Some(commit.to_owned());
        let mut work = Work::from_extraction(report, config, cached);
        // The check plans nothing: keep only the texts lookup itself reads.
        work.snapshot.keep_read_texts(&[]);
        Ok(Some(work))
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
                },
            )
            .await?;
        Ok(())
    }
}
