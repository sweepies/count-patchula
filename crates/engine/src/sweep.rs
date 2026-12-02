//! The quiet sweep: a batch the schedule alone enqueued may finish a
//! repository whose stored answer still stands without a GitHub request of
//! its own. The repository's lookup runs from the extraction the last
//! complete run cached — no head check, no inventory — and the row it
//! produces is hashed the way the stored one was. A match means nothing
//! changed; anything unknown, due or stale fails toward running in full.
use super::lookup::Scanned;
use super::*;
use chrono::{DateTime, Utc};

/// Every repository still runs in full at least this often: a webhook that
/// never arrived or a change no subscribed event reports heals within the
/// bound rather than at an unknown later run.
const FULL_RUN: chrono::Duration = chrono::Duration::hours(6);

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
    hash(repo).expect("a report row serializes")
}

/// Why the quiet check ran a repository in full, or that it skipped it, at
/// debug level: a simulation counts full runs by cause from it.
fn verdict(repo: &str, verdict: &'static str) {
    tracing::debug!(target: "patchula_engine::sweep", repo, verdict, "quiet check");
}

/// The answer a complete run stored for the sweep to reproduce.
#[derive(Serialize, Deserialize)]
struct QuietRun {
    /// The default-branch head the stored extraction and answer belong to.
    commit: String,
    /// The default branch the rebuilt report row names.
    branch: String,
    /// [`hash`] of the run's report row.
    report_hash: String,
    /// The earliest millisecond instant time alone can change the answer —
    /// `None` when the run saw nothing time-dependent, `Some` of the run's
    /// own time when one could not be computed so the repository always
    /// runs.
    next_due: Option<i64>,
    /// When the storing run ran, in milliseconds.
    ran_at: i64,
}
impl State for QuietRun {
    const NAMESPACE: &'static str = "quiet-run";
    const VERSION: u32 = 1;
    type Scope = CredentialScope;
}

/// The report row as the sweep compares it: a hash without the fields time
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
    /// Each candidate ran its lookup from the extraction the last complete
    /// run cached — no head check, no inventory — and a repository whose
    /// new row hashes to the stored hash is quiet. Missing or stale state,
    /// a due time that has passed, the six-hour bound or a changed hash all
    /// keep the repository running in full.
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
        let mut candidates = Vec::new();
        for repo in repositories {
            let scope = self.credential_scope(repo);
            let Some(state) = self.cache.state::<QuietRun>(&scope).await? else {
                verdict(repo, "no-stored-answer");
                continue;
            };
            if now_ms - state.ran_at >= FULL_RUN.num_milliseconds() {
                verdict(repo, "full-run-bound");
                continue;
            }
            if state.next_due.is_some_and(|due| now_ms >= due) {
                verdict(repo, "next-due");
                continue;
            }
            candidates.push((repo.clone(), state));
        }
        if candidates.is_empty() {
            return Ok(BTreeSet::new());
        }
        let options = Options {
            repositories: candidates.iter().map(|(repo, _)| repo.clone()).collect(),
            ..Options::default()
        };
        let discovery = self.discover(&options).await?;
        // The scan stage's answer from state alone: the stored commit's
        // cached config and extraction. A repository missing either is left
        // out of the check and runs in full.
        let mut work = Vec::new();
        for (repo, state) in &candidates {
            if let Some(scanned) = self.quiet_work(repo, state).await? {
                work.push(scanned);
            }
        }
        if work.is_empty() {
            return Ok(BTreeSet::new());
        }
        let sent = std::sync::Mutex::new(BTreeSet::<Sent>::new());
        let scanned = Scanned {
            work,
            extraction: 0,
            prefetch: self.prefetch(&discovery, &sent),
        };
        let tail = self
            .lookup_tail(&discovery, scanned, now, &sent, false)
            .await?;
        let mut quiet = BTreeSet::new();
        for work in tail.work {
            let name = &work.report.repository;
            if let Some((_, state)) = candidates.iter().find(|(repo, _)| repo == name)
                && work.lookup_hash == state.report_hash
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
    async fn quiet_work(&self, repo: &str, state: &QuietRun) -> Result<Option<Work>> {
        let scope = RepoConfigScope::new(repo, &state.commit);
        let Some(config) = self
            .cache
            .state::<RepoConfig>(&scope)
            .await?
            .and_then(|saved| saved.0)
        else {
            verdict(repo, "no-stored-config");
            return Ok(None);
        };
        let scope = ExtractionScope {
            repository: repo.into(),
            commit: state.commit.clone(),
            config_hash: patchula_manager::hash(&serde_json::to_vec(&config)?),
        };
        let Some(cached) = self.cache.state::<CachedExtraction>(&scope).await? else {
            verdict(repo, "no-stored-extraction");
            return Ok(None);
        };
        self.extraction_hits.fetch_add(1, Ordering::Relaxed);
        let mut report = repo_report(repo, Status::Complete, None);
        report.default_branch = Some(state.branch.clone());
        report.commit = Some(state.commit.clone());
        Ok(Some(Work::from_extraction(report, config, cached)))
    }

    /// Forgets the repository's stored answer for the sweep, after a run
    /// that did not complete: nothing it left behind may be skipped over.
    pub(crate) async fn clear_quiet(&self, repo: &str) -> Result<()> {
        self.cache
            .clear_state::<QuietRun>(&self.credential_scope(repo))
            .await?;
        Ok(())
    }

    /// A complete run's stored answer for the sweep: the row's lookup hash,
    /// the head and branch it belongs to, its next due instant and when it
    /// ran. A repository missing any piece stores nothing and always runs.
    pub(crate) async fn record_quiet(&self, work: &Work, now: DateTime<Utc>) -> Result<()> {
        let (Some(commit), Some(branch), Some(config)) = (
            &work.report.commit,
            &work.report.default_branch,
            &work.config,
        ) else {
            return Ok(());
        };
        if work.lookup_hash.is_empty() {
            return Ok(());
        }
        let maintenance_success = if config.lockfiles.refresh {
            self.cache
                .state::<patchula_update::maintenance::MaintenanceSuccess>(
                    &patchula_update::maintenance::refresh_scope(&work.report.repository),
                )
                .await?
                .map(|success| success.0)
        } else {
            None
        };
        let scope = self.credential_scope(&work.report.repository);
        self.cache
            .set_state(
                &scope,
                &QuietRun {
                    commit: commit.clone(),
                    branch: branch.clone(),
                    report_hash: work.lookup_hash.clone(),
                    next_due: next_due(
                        &work.report,
                        config,
                        maintenance_success,
                        work.per_hour_due,
                        now,
                    )
                    .map(|instant| instant.timestamp_millis()),
                    ran_at: now.timestamp_millis(),
                },
            )
            .await?;
        Ok(())
    }
}
