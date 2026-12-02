//! The quiet sweep: a batch the schedule alone enqueued may finish a
//! repository whose stored answer still stands without a request of its
//! own. The repository's lookup is replayed from the extraction the last
//! complete run cached — no head check, no inventory — on an engine whose
//! transport refuses every request, reading only what the server's store
//! holds fresh, and the row it produces is hashed the way the stored one
//! was. A match, with every input still the one the last run settled,
//! means nothing changed; anything unknown, due or stale fails toward
//! running in full.
use super::lookup::Scanned;
use super::*;
use chrono::{DateTime, Utc};
use patchula_cache::watch::{Input, Kind, Listed, scope_column};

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

/// What quiet checks did since the process started. Test builds only.
#[cfg(feature = "testing")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayStats {
    /// Tokio time every quiet check took, in microseconds.
    pub micros: u64,
    /// Each check's time shared out over its candidates, summed for those
    /// that came out quiet.
    pub quiet_micros: u64,
    /// Repositories replayed, and how many of them came out quiet.
    pub replayed: u64,
    pub quiet: u64,
}

#[cfg(feature = "testing")]
static REPLAY_STATS: std::sync::Mutex<ReplayStats> = std::sync::Mutex::new(ReplayStats {
    micros: 0,
    quiet_micros: 0,
    replayed: 0,
    quiet: 0,
});

/// What quiet checks did so far. Test builds only.
#[cfg(feature = "testing")]
pub fn replay_stats() -> ReplayStats {
    *REPLAY_STATS.lock().expect("replay stats")
}

#[cfg(feature = "testing")]
tokio::task_local! {
    static UNLISTED: DigestKey;
}

/// Runs `work` with every replay in it reading `key` as well, a read no
/// input lists: the completeness guard must fail it. Test builds only.
#[cfg(feature = "testing")]
pub async fn with_unlisted_replay_read<F: std::future::Future>(
    key: (String, String),
    work: F,
) -> F::Output {
    UNLISTED.scope(key, work).await
}

/// A repository a quiet check replays: its stored answer and the input
/// rows its last settle wrote.
struct Candidate {
    repo: String,
    state: QuietRun,
    listed: Vec<Listed>,
}

/// The failure of a read a replay could not serve from the store.
pub(crate) fn not_in_store() -> Failure {
    Failure {
        kind: LookupErrorKind::Network,
        message: "not fresh in the store; a replay reads nothing live".into(),
    }
}

/// What a quiet check's replay may read besides catalog views and OSV
/// listings: the digests its candidates' last settles listed, confirmed
/// within their bound. A key two candidates list with different contents
/// is left out.
pub(crate) struct ReplayStore {
    /// Git ref and mutable tag commits.
    git: BTreeMap<DigestKey, Option<String>>,
    /// Image tag digests, each with whether its row is scoped.
    images: BTreeMap<DigestKey, Option<(String, bool)>>,
}
impl ReplayStore {
    /// The store `candidates` list at `now`. A public image row stands in
    /// for a read only where no operator entry `covers` the URL the read
    /// would ask for, as a public catalog view does.
    fn new(candidates: &[Candidate], now: i64, covers: impl Fn(&str) -> bool) -> Self {
        let mut store = Self {
            git: BTreeMap::new(),
            images: BTreeMap::new(),
        };
        for listed in candidates.iter().flat_map(|c| &c.listed) {
            let Some(content) = listed
                .row
                .content
                .clone()
                .filter(|_| listed.row.fresh(now, listed.max_age_ms))
            else {
                continue;
            };
            let Ok(key) = serde_json::from_str::<DigestKey>(&listed.key) else {
                continue;
            };
            fn merge<V: PartialEq>(
                map: &mut BTreeMap<DigestKey, Option<V>>,
                key: DigestKey,
                value: V,
            ) {
                map.entry(key)
                    .and_modify(|known| {
                        if known.as_ref() != Some(&value) {
                            *known = None;
                        }
                    })
                    .or_insert(Some(value));
            }
            match listed.kind {
                Kind::Ref | Kind::Tag => merge(&mut store.git, key, content),
                Kind::Image => {
                    let scoped = !listed.scope.is_empty();
                    if !scoped
                        && patchula_datasource::manifest_url(&key.0, &key.1)
                            .is_none_or(|url| covers(&url))
                    {
                        continue;
                    }
                    merge(&mut store.images, key, (content, scoped));
                }
                Kind::Catalog | Kind::Advisory => {}
            }
        }
        store
    }
    /// The commits of `keys`, from the store.
    pub(crate) fn git(
        &self,
        keys: impl Iterator<Item = DigestKey>,
    ) -> BTreeMap<DigestKey, std::result::Result<String, Failure>> {
        keys.map(|key| {
            let found = self
                .git
                .get(&key)
                .cloned()
                .flatten()
                .ok_or_else(not_in_store);
            (key, found)
        })
        .collect()
    }
    /// The digests of image tags `keys`, from the store; a scoped row's
    /// image is marked as a read that was not public, so its input stays
    /// scoped.
    pub(crate) fn images(
        &self,
        keys: impl Iterator<Item = DigestKey>,
        sent: &std::sync::Mutex<BTreeSet<Sent>>,
    ) -> BTreeMap<DigestKey, std::result::Result<String, Failure>> {
        keys.map(|key| {
            let found = match self.images.get(&key).cloned().flatten() {
                Some((digest, scoped)) => {
                    if scoped {
                        sent.lock()
                            .expect("sent packages")
                            .insert(Sent::Covered(key.0.clone()));
                    }
                    Ok(digest)
                }
                None => Err(not_in_store()),
            };
            (key, found)
        })
        .collect()
    }
}

/// Whether a replay's `inputs` stand: each is a row the repository's last
/// settle `listed` in `installation`, whose watch row holds the same
/// content, confirmed within the shorter of the row's bound and the
/// input's. An unwatched input (a zero bound) or a failed read never
/// stands.
fn stands(inputs: &[Input], listed: &[Listed], installation: u64, now: i64) -> bool {
    inputs.iter().all(|input| {
        let scope = scope_column(installation, input.scope.as_deref());
        input.content.is_some()
            && listed.iter().any(|row| {
                row.kind == input.kind
                    && row.scope == scope
                    && row.key == input.key
                    && row.row.content == input.content
                    && row.row.fresh(now, input.max_age_ms.min(row.max_age_ms))
            })
    })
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
    /// Each candidate's lookup is replayed from the extraction the last
    /// complete run cached — no head check, no inventory — on a replay
    /// engine, which sends no request; a repository whose new
    /// row hashes to the stored hash and whose inputs all stand is quiet.
    /// An engine without a [`Watch`] has no store to replay from, and finds
    /// nothing quiet. Missing or stale state, a stale or unwatched input, a
    /// due time that has passed, the six-hour bound or a changed hash all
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
            let mut stats = REPLAY_STATS.lock().expect("replay stats");
            stats.micros += micros;
            if let Ok(quiet) = &quiet
                && !repositories.is_empty()
            {
                stats.quiet_micros += micros * quiet.len() as u64 / repositories.len() as u64;
            }
            quiet
        }
    }

    async fn check_quiet(
        &self,
        repositories: &[String],
        now: DateTime<Utc>,
    ) -> Result<BTreeSet<String>> {
        // Without the server's store there is nothing to replay from.
        let Some(watch) = self.watch else {
            return Ok(BTreeSet::new());
        };
        let now_ms = now.timestamp_millis();
        let mut candidates = Vec::new();
        for repo in repositories {
            let scope = self.credential_scope(repo);
            let Some(state) = self.cache.state::<QuietRun>(&scope).await? else {
                continue;
            };
            if now_ms - state.ran_at >= FULL_RUN.num_milliseconds()
                || state.next_due.is_some_and(|due| now_ms >= due)
            {
                continue;
            }
            let listed = self
                .cache
                .listed_inputs(watch.installation, &repo.to_ascii_lowercase())
                .await?;
            candidates.push(Candidate {
                repo: repo.clone(),
                state,
                listed,
            });
        }
        if candidates.is_empty() {
            return Ok(BTreeSet::new());
        }
        let store = ReplayStore::new(&candidates, now_ms, |url| self.http.operator_covers(url));
        self.replayer(store).replay(&candidates, now).await
    }

    /// The engine a quiet check replays on: this engine's cache, scope and
    /// settings over a transport that refuses every request, with GitHub
    /// credentials that never yield a token and no tool runner, reading
    /// digests only from `store`.
    fn replayer(&self, store: ReplayStore) -> Self {
        let github = self.github.refusing();
        let http = self.http.refusing();
        let sources = Sources::new(github.clone(), http.clone(), self.cache.clone());
        Self {
            lockfiles: None,
            lockfile_cache_gib: self.lockfile_cache_gib,
            github,
            http,
            sources,
            cache: self.cache.clone(),
            concurrency: self.concurrency,
            extraction_hits: AtomicU64::new(0),
            recheck: Recheck::default(),
            versions_host_override: self.versions_host_override,
            advisories: self.advisories,
            installation: self.installation,
            advertised_server: None,
            progress: Arc::new(()),
            registry_scope: self.registry_scope.clone(),
            watch: self.watch,
            replay: Some(Arc::new(store)),
        }
    }

    /// The replay itself, on a [`Engine::replayer`]: each candidate's lookup
    /// from its stored extraction, served only from the store. A candidate
    /// is quiet when its rebuilt row hashes as the stored one did and every
    /// input it read is one its last settle listed, holding the same
    /// content, confirmed within the bound.
    async fn replay(
        &self,
        candidates: &[Candidate],
        now: DateTime<Utc>,
    ) -> Result<BTreeSet<String>> {
        let options = Options {
            repositories: candidates.iter().map(|c| c.repo.clone()).collect(),
            ..Options::default()
        };
        let discovery = self.discover(&options).await?;
        // The scan stage's answer from state alone: the stored commit's
        // cached config and extraction. A repository missing either is left
        // out of the check and runs in full.
        let mut work = Vec::new();
        for candidate in candidates {
            if let Some(scanned) = self.quiet_work(&candidate.repo, &candidate.state).await? {
                work.push(scanned);
            }
        }
        if work.is_empty() {
            return Ok(BTreeSet::new());
        }
        #[cfg(feature = "testing")]
        let replayed = work.len() as u64;
        let sent = std::sync::Mutex::new(BTreeSet::<Sent>::new());
        let scanned = Scanned {
            work,
            extraction: 0,
            prefetch: super::lookup::prefetched(),
        };
        #[cfg(not(feature = "testing"))]
        let tail = self
            .lookup_tail(&discovery, scanned, now, &sent, true)
            .await?;
        // The completeness guard, as for a run: everything the replay took
        // from the store is one of some repository's inputs.
        #[cfg(feature = "testing")]
        let tail = {
            let (tail, mut reads) =
                crate::inputs::logged(self.lookup_tail(&discovery, scanned, now, &sent, true))
                    .await;
            let tail = tail?;
            if let Ok(key) = UNLISTED.try_with(Clone::clone) {
                reads.git.insert(key);
            }
            let missing = crate::inputs::unlisted(&reads, &tail.work);
            assert!(
                missing.is_empty(),
                "the replay read what no repository's inputs list: {missing:#?}"
            );
            tail
        };
        let installation = self.watch.map(|watch| watch.installation).unwrap_or(0);
        let now_ms = now.timestamp_millis();
        let mut quiet = BTreeSet::new();
        for work in tail.work {
            let name = &work.report.repository;
            let Some(candidate) = candidates.iter().find(|c| &c.repo == name) else {
                continue;
            };
            if work.lookup_hash == candidate.state.report_hash
                && work
                    .inputs
                    .as_ref()
                    .is_some_and(|inputs| stands(inputs, &candidate.listed, installation, now_ms))
            {
                quiet.insert(name.clone());
            }
        }
        #[cfg(feature = "testing")]
        {
            let mut stats = REPLAY_STATS.lock().expect("replay stats");
            stats.replayed += replayed;
            stats.quiet += quiet.len() as u64;
        }
        Ok(quiet)
    }

    /// Settles `settled` as the server's queue would at `now`: each
    /// repository listed in the watch's installation, claimed and finished
    /// with its inputs. Test builds only, for a test that replays without a
    /// server.
    #[cfg(feature = "testing")]
    pub async fn settle(&self, settled: Settled, now: DateTime<Utc>) -> Result<()> {
        use patchula_cache::queue::{Finish, Work as Queued};
        let installation = self.watch.expect("a server engine settles").installation;
        let now = now.timestamp_millis();
        let repos: Vec<String> = settled
            .keys()
            .map(|repo| repo.to_ascii_lowercase())
            .collect();
        self.cache
            .repositories_added(
                installation,
                repos.iter().map(|repo| (repo.clone(), false)).collect(),
                now,
            )
            .await?;
        self.cache
            .enqueue(
                None,
                repos
                    .iter()
                    .map(|repo| Queued::repository(installation, repo.clone()))
                    .collect(),
                now,
                0,
            )
            .await?;
        let claims = self.cache.claim_batch(now, repos.len().max(1)).await?;
        let settle = settled
            .into_iter()
            .map(|(repo, inputs)| (repo.to_ascii_lowercase(), inputs))
            .collect();
        self.cache
            .finish_work(
                claims
                    .into_iter()
                    .map(|claim| (claim, Finish::Done))
                    .collect(),
                settle,
                now,
                0,
            )
            .await?;
        Ok(())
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
            return Ok(None);
        };
        let scope = ExtractionScope {
            repository: repo.into(),
            commit: state.commit.clone(),
            config_hash: patchula_manager::hash(&serde_json::to_vec(&config)?),
        };
        let Some(cached) = self.cache.state::<CachedExtraction>(&scope).await? else {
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
