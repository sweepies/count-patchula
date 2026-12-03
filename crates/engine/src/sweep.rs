//! The quiet sweep: a batch the schedule alone enqueued may finish a
//! repository whose stored answer still stands without a request of its
//! own. The repository's lookup is replayed from the extraction the last
//! complete run cached — no head check, no inventory — reading only what
//! the server's store holds inside its bounds (see [`crate::replay`]), and
//! the row it produces is hashed the way the stored one was. A match, with
//! nothing missed and every input still one the last run settled, means
//! nothing changed; anything unknown, missed, due or stale fails toward
//! running in full.
use super::lookup::Scanned;
use super::*;
use chrono::{DateTime, Utc};
use patchula_cache::watch::Listed;

/// Every repository still runs in full at least this often: a webhook that
/// never arrived or a change no subscribed event reports heals within the
/// bound rather than at an unknown later run.
const FULL_RUN: chrono::Duration = chrono::Duration::hours(6);

/// Whether the current task is inside a quiet check's replay. Test builds
/// only: a simulation's transport attributes requests with it.
#[cfg(feature = "testing")]
pub fn replaying() -> bool {
    crate::replay::current().is_some()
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
    /// When the storing run ran, in milliseconds.
    ran_at: i64,
}
impl State for QuietRun {
    const NAMESPACE: &'static str = "quiet-run";
    const VERSION: u32 = 2;
    type Scope = CredentialScope;
}

/// A stored answer: no config, or a configured repository's report row.
#[derive(Serialize, Deserialize)]
enum Answer {
    /// No `patchula.pkl` at the commit. Nothing else feeds the answer, so
    /// it stands until the head changes, which only a full run sees.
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

/// What a quiet check found: the repositories whose stored answer stands,
/// and each replayed candidate with whether its replay missed the store and
/// whether every row its last settle listed was inside its bound.
#[derive(Default)]
struct Checked {
    quiet: BTreeSet<String>,
    replayed: BTreeMap<String, Replayed>,
}

/// One candidate's replay.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
struct Replayed {
    /// Something it read was not in the store, or an input it read is not
    /// one its last settle listed fresh.
    missed: bool,
    /// Every row its last settle listed was inside its bound; a row with no
    /// bound or a failed read counts as outside it.
    bounded: bool,
    /// What it missed, for the replay check's finding.
    why: String,
}

impl Engine {
    /// The repositories of a sweep batch whose stored answer still stands.
    /// Each candidate's lookup is replayed from the extraction the last
    /// complete run cached — no head check, no inventory — reading only
    /// the store, and a repository whose new row hashes to the stored hash,
    /// that missed nothing and whose inputs all stand is quiet. An engine
    /// without a [`Watch`] has no settled rows, so only a repository that
    /// reads nothing can be quiet there. Missing or stale state, a miss, a due
    /// time that has passed, the six-hour bound or a changed hash all keep
    /// the repository running in full.
    pub async fn sweep_quiet(
        &self,
        repositories: &[String],
        now: DateTime<Utc>,
    ) -> Result<BTreeSet<String>> {
        #[cfg(not(feature = "testing"))]
        return Ok(self.check_quiet(repositories, now).await?.quiet);
        #[cfg(feature = "testing")]
        {
            let started = tokio::time::Instant::now();
            let quiet = self
                .check_quiet(repositories, now)
                .await
                .map(|checked| checked.quiet);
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

    /// The replay's test-build assertion, in its weaker correct form: a
    /// replay straight after a complete run of `repositories`, at `now`,
    /// finds every input it reads in the store, for each repository whose
    /// settled rows are all inside their bound. Returns a finding per
    /// repository whose replay missed anyway. Test builds only.
    #[cfg(feature = "testing")]
    pub async fn replay_findings(
        &self,
        repositories: &[String],
        now: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let checked = self.check_quiet(repositories, now).await?;
        Ok(checked
            .replayed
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

    async fn check_quiet(&self, repositories: &[String], now: DateTime<Utc>) -> Result<Checked> {
        let now_ms = now.timestamp_millis();
        let mut checked = Checked::default();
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
            match state.answer {
                // The head is not read here, so a config a push added
                // waits for that push's webhook or the six-hour bound.
                Answer::Unconfigured => {
                    verdict(repo, "quiet");
                    checked.quiet.insert(repo.clone());
                }
                Answer::Configured { next_due, .. }
                    if next_due.is_some_and(|due| now_ms >= due) =>
                {
                    verdict(repo, "next-due");
                }
                Answer::Configured { report_hash, .. } => {
                    candidates.push((repo.clone(), state.commit, state.branch, report_hash));
                }
            }
        }
        // Without the server's store there are no listed rows: only a
        // repository that reads nothing can stand.
        let installation = self.watch.map_or(0, |watch| watch.installation);
        if candidates.is_empty() {
            return Ok(checked);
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
        let mut listed: BTreeMap<String, Vec<Listed>> = BTreeMap::new();
        for (repo, commit, branch, _) in &candidates {
            if let Some(scanned) = self.quiet_work(repo, commit, branch).await? {
                work.push(scanned);
                let rows = match self.watch {
                    Some(watch) => self.cache.listed_inputs(watch.installation, repo).await?,
                    None => Vec::new(),
                };
                listed.insert(repo.clone(), rows);
            }
        }
        if work.is_empty() {
            return Ok(checked);
        }
        let replay = Arc::new(crate::replay::Replay::new(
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
        crate::replay::unlisted_read(&replay, &sent);
        let tail = crate::replay::scope(
            replay.clone(),
            self.lookup_tail(&discovery, scanned, now, &sent, true),
        )
        .await?;
        let misses = replay.take_misses();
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
            let not_standing = crate::replay::not_standing(inputs, rows, installation, now_ms);
            let missed = unattributed || touched || !not_standing.is_empty();
            let bounded = rows.iter().all(|row| row.row.fresh(now_ms, row.max_age_ms));
            let why = if missed && cfg!(feature = "testing") {
                format!(
                    "unattributed: {unattributed}, missed: {misses:?}, not standing: {not_standing:?}"
                )
            } else {
                String::new()
            };
            checked.replayed.insert(
                name.clone(),
                Replayed {
                    missed,
                    bounded,
                    why,
                },
            );
            if missed {
                verdict(name, "store-miss");
            } else if let Some((.., report_hash)) =
                candidates.iter().find(|(repo, ..)| repo == name)
                && work.lookup_hash == *report_hash
            {
                verdict(name, "quiet");
                checked.quiet.insert(name.clone());
            } else {
                verdict(name, "answer-changed");
            }
        }
        Ok(checked)
    }

    /// `scan`'s cached answer for a stored commit: its saved config and
    /// extraction rebuilt into a `Work` without a head check. `None` when a
    /// piece is missing — the repository runs in full.
    async fn quiet_work(&self, repo: &str, commit: &str, branch: &str) -> Result<Option<Work>> {
        let scope = RepoConfigScope::new(repo, commit);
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
            commit: commit.to_owned(),
            config_hash: patchula_manager::hash(&serde_json::to_vec(&config)?),
        };
        let Some(cached) = self.cache.state::<CachedExtraction>(&scope).await? else {
            verdict(repo, "no-stored-extraction");
            return Ok(None);
        };
        self.extraction_hits.fetch_add(1, Ordering::Relaxed);
        let mut report = repo_report(repo, Status::Complete, None);
        report.default_branch = Some(branch.to_owned());
        report.commit = Some(commit.to_owned());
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
                    answer,
                    ran_at: now.timestamp_millis(),
                },
            )
            .await?;
        Ok(())
    }
}
