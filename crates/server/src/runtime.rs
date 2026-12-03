use crate::{
    reload::Reload,
    webhook::{BODY_LIMIT, Webhook},
};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::StatusCode,
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use patchula_cache::{
    Cache,
    queue::{Attribution, Cause, Claim, Entry, Finish, MAX_REQUEUES, Work},
    settled::{Settle, Update},
};
use patchula_config::settings::Settings;
use patchula_engine::Engine;
use patchula_github::{Client, app::App};
use patchula_http::Transport;
use patchula_report::{Report, SCHEMA_VERSION, Status};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, watch},
    task::JoinSet,
};

/// A server failure: what failed and, when another error caused it, that
/// error.
#[derive(Debug)]
pub struct Error {
    message: &'static str,
    cause: Option<Box<dyn std::error::Error + Send + Sync>>,
}
impl Error {
    fn new(message: &'static str) -> Self {
        Self {
            message,
            cause: None,
        }
    }
    /// A `map_err` adapter: `message`, caused by the error it maps.
    pub(crate) fn cause<E: Into<Box<dyn std::error::Error + Send + Sync>>>(
        message: &'static str,
    ) -> impl FnOnce(E) -> Self {
        move |cause| Self {
            message,
            cause: Some(cause.into()),
        }
    }
    /// What failed, without the cause: the text a remote user sees.
    fn message(&self) -> &'static str {
        self.message
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.cause {
            Some(cause) => write!(f, "{}: {cause}", self.message),
            None => f.write_str(self.message),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|cause| cause as &(dyn std::error::Error + 'static))
    }
}
pub struct Options {
    pub settings: PathBuf,
    pub cache: PathBuf,
    pub listen: std::net::SocketAddr,
    pub app_id: u64,
    pub private_key: Vec<u8>,
    pub webhook_secret: Vec<u8>,
    pub recheck: Option<patchula_words::Recheck>,
    pub shutdown_timeout: Duration,
}

pub async fn serve(options: Options) -> miette::Result<()> {
    let settings = patchula_engine::settings::checked(
        Settings::load(&options.settings)?,
        Some(&options.settings),
    )?;
    let settings = Reload::new(settings);
    serve_with_settings(options, settings)
        .await
        .map_err(miette::Report::msg)
}

async fn serve_with_settings(options: Options, settings: Reload) -> Result<(), Error> {
    if options.webhook_secret.is_empty() {
        return Err(Error::new("webhook secret must be nonempty"));
    }
    std::fs::create_dir_all(&options.cache)
        .map_err(Error::cause("cannot create cache directory"))?;
    // One queue owner per cache directory. The OS releases this advisory lock on crash.
    let lock_path = options.cache.join("server.lock");
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .map_err(Error::cause("cannot open server lock"))?;
    lock.try_lock()
        .map_err(Error::cause("another server owns this cache"))?;
    let cache = Cache::open_dir(&options.cache, Default::default())
        .await
        .map_err(Error::cause("cannot open server cache"))?;
    tracing::info!(cold = cache.opened().cold(), "cache {}", cache.opened());
    cache
        .recover_work(now().timestamp_millis())
        .await
        .map_err(Error::cause("cannot recover pending work"))?;
    let transport: Arc<dyn Transport> = Arc::new(
        patchula_http::Network::new().map_err(Error::cause("cannot create HTTP transport"))?,
    );
    let app = App::new(
        options.app_id,
        &options.private_key,
        transport.clone(),
        &patchula_engine::settings::github_options(&settings.current()),
    )
    .map_err(Error::cause("invalid GitHub App credentials"))?;
    // The image has no mise of its own: the first start installs the pinned
    // one into the tool store, and later starts find it there.
    if let Some(workspace) = cache.workspace_dir() {
        let tools = patchula_tools::tools_dir(workspace);
        match patchula_tools::bootstrap_mise(&tools).await {
            Ok(Some(mise)) => {
                tracing::info!(target: "patchula_server", mise = %mise.display(), "lockfile tools run with this mise");
            }
            Ok(None) => {
                tracing::warn!(target: "patchula_server", "no mise on PATH and no packslip to install it; mise tools and lockfiles will fail");
            }
            Err(error) => {
                tracing::error!(target: "patchula_server", %error, "cannot install mise; mise tools and lockfiles will fail until the next start");
            }
        }
    }
    // The canonical slug is fetched, never guessed from repository names or senders.
    let bot = app
        .bot_login()
        .await
        .map_err(Error::cause("GitHub App authentication failed"))?;
    // Without a client ID the CLI cannot sign in, but webhooks still work.
    let client_id = app.client_id().await.ok();
    if client_id.is_none() {
        tracing::warn!(target: "patchula_server", "cannot read the App's client ID; remote runs are unavailable");
    }
    // Advertising a server the CLI cannot sign in to would only send users to an error.
    let derived_url = match &client_id {
        Some(_) => app
            .webhook_url()
            .await
            .ok()
            .and_then(|url| patchula_config::settings::from_webhook(&url)),
        None => None,
    };
    let current = settings.current();
    if client_id.is_some()
        && current.server.advertise
        && current.advertised(derived_url.as_deref()).is_none()
    {
        tracing::warn!(target: "patchula_server", "the App's webhook URL does not end in /webhook; set publicUrl to advertise this server");
    }
    let runner = Arc::new(Engines {
        app: app.clone(),
        transport: transport.clone(),
        cache: cache.clone(),
        engines: Mutex::new(BTreeMap::new()),
        writers: Default::default(),
        repositories: Default::default(),
        pulls: Default::default(),
        records: Arc::new(tokio::sync::Semaphore::new(RECORD_PERMITS as usize)),
        record_tasks: Mutex::new(JoinSet::new()),
        recheck: options.recheck,
        bot_login: bot.clone(),
        derived_url,
        signs_in: client_id.is_some(),
    });
    let webhook = Webhook::new(
        cache.clone(),
        settings.clone(),
        bot.clone(),
        options.webhook_secret,
    )
    .with_app(app.clone());
    let api = crate::remote::Api::new(crate::remote::Parts {
        app: app.clone(),
        client_id,
        bot: bot.clone(),
        transport: transport.clone(),
        cache: cache.clone(),
        settings: settings.clone(),
        accepting: webhook.accepting.clone(),
        runner: runner.clone(),
    });
    let webhook = webhook
        .with_api(api)
        .with_acknowledger(runner.clone())
        .with_visibility(runner.clone());
    let poller = Arc::new(crate::poller::Poller::new(
        app.clone(),
        transport.clone(),
        cache.clone(),
    ));
    let prober = Arc::new(crate::probe::Prober::new(
        app.clone(),
        transport.clone(),
        cache.clone(),
        bot.clone(),
    ));
    let timer = Arc::new(Timer::new(app.clone(), cache.clone()));
    let ready = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind(options.listen)
        .await
        .map_err(Error::cause("cannot bind server listener"))?;
    tracing::info!(target: "patchula_server", address = %listener.local_addr().map_err(Error::cause("cannot inspect listener"))?, "server listening");
    let (stop, stopped) = watch::channel(false);
    let reload_settings = settings.clone();
    let settings_path = options.settings;
    let mut reload_stop = stopped.clone();
    let reload = tokio::spawn(async move {
        loop {
            if *reload_stop.borrow() {
                break;
            }
            let settings = reload_settings.clone();
            let path = settings_path.clone();
            let _ = tokio::task::spawn_blocking(move || settings.refresh(&path)).await;
            tokio::select! { _ = tokio::time::sleep(Duration::from_secs(1)) => {}, _ = reload_stop.changed() => {} }
        }
    });
    let redelivery = tokio::spawn(crate::redelivery::run(
        crate::redelivery::Redelivery::new(app.clone(), cache.clone()),
        stopped.clone(),
    ));
    let maintenance = tokio::spawn(maintenance(
        app,
        cache,
        settings,
        ready.clone(),
        stopped.clone(),
    ));
    let result = run_until(
        listener,
        webhook,
        ready,
        runner,
        (poller, prober, timer),
        signal(),
        options.shutdown_timeout,
        stop,
        stopped,
    )
    .await;
    maintenance.abort();
    redelivery.abort();
    reload.abort();
    let _ = maintenance.await;
    let _ = redelivery.await;
    let _ = reload.await;
    // Closing the file would release it too; this says so.
    let _ = lock.unlock();
    result
}

fn router(webhook: Webhook, ready: Arc<AtomicBool>) -> Router {
    let api = webhook.api.clone();
    let settings = webhook.settings.clone();
    let accepting = webhook.accepting.clone();
    let cache = webhook.cache.clone();
    let (public_cache, public_settings) = (webhook.cache.clone(), webhook.settings.clone());
    let router = Router::new()
        .route("/webhook", post(crate::webhook::receive))
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route(
            "/readyz",
            get(move || {
                let (settings, accepting, cache, ready) = (
                    settings.clone(),
                    accepting.clone(),
                    cache.clone(),
                    ready.clone(),
                );
                // Ready is every condition at once. Webhooks and remote runs
                // check only `accepting`: while unready they are still queued,
                // since a rejected delivery would be lost.
                async move {
                    if accepting.load(Ordering::Acquire)
                        && settings.valid()
                        && ready.load(Ordering::Acquire)
                        && cache.queue_len().await.is_ok()
                    {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }
            }),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(axum::middleware::from_fn(crate::webhook::observe))
        .with_state(webhook);
    // The APIs answer in their own JSON, outside the webhook observer.
    let router = router.merge(crate::public::routes(crate::public::Public {
        cache: public_cache,
        settings: public_settings,
    }));
    match api {
        Some(api) => router.merge(crate::remote::routes(api)),
        None => router,
    }
}

#[derive(Default, Debug)]
struct BatchOutcome {
    error_kinds: BTreeMap<&'static str, usize>,
    /// Repositories, lowercased, whose run failed and retries after a backoff.
    failed: BTreeSet<String>,
    /// Repositories, lowercased, to run again because the repository changed
    /// under the run.
    requeued: BTreeSet<String>,
    /// The batch failed before its repositories had results; every claim retries.
    whole: bool,
    /// The batch's public record, spawned by the worker once the claims
    /// finish so a record can never hold one.
    record: Option<RecordJob>,
    /// What each repository's run or replay settles, by repository,
    /// lowercased; settled with its claim.
    settled: BTreeMap<String, Settle>,
    /// The instant the batch's run evaluated at, for the replay check.
    #[cfg_attr(not(feature = "testing"), allow(dead_code))]
    ran_at: Option<DateTime<Utc>>,
}

/// A batch's public record as a task not yet spawned: the report clone,
/// the installation client and the membership check, owned and `Send`.
struct RecordJob(BoxFuture<'static, ()>);
impl std::fmt::Debug for RecordJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordJob(..)")
    }
}
impl BatchOutcome {
    fn report(report: &Report) -> Self {
        use patchula_report::BranchStatus;
        let mut outcome = Self::default();
        for repo in &report.repositories {
            match repo.status {
                Status::Error => outcome.fail("repository-error", &repo.repository),
                Status::Stale => {
                    outcome
                        .requeued
                        .insert(repo.repository.to_ascii_lowercase());
                }
                _ => {}
            }
        }
        if let Some(actions) = &report.actions {
            for branch in &actions.branches {
                let kind = match branch.status {
                    BranchStatus::Error => "branch-error",
                    BranchStatus::Protected => "branch-protected",
                    _ => continue,
                };
                outcome.fail(kind, &branch.repository);
            }
            for pr in &actions.pull_requests {
                let kind = match pr.status {
                    patchula_report::PullRequestStatus::Error => "pull-request-error",
                    patchula_report::PullRequestStatus::Protected => "pull-request-protected",
                    _ => continue,
                };
                outcome.fail(kind, &pr.repository);
            }
        }
        outcome
    }
    /// Every claim of the batch retries.
    fn whole(kind: &'static str) -> Self {
        Self {
            error_kinds: BTreeMap::from([(kind, 1)]),
            whole: true,
            ..Self::default()
        }
    }
    fn fail(&mut self, kind: &'static str, repo: &str) {
        *self.error_kinds.entry(kind).or_default() += 1;
        self.failed.insert(repo.to_ascii_lowercase());
    }
    fn failed(&self) -> bool {
        !self.error_kinds.is_empty()
    }
    /// How a claimed repository's run ended. Discovery and repositories the
    /// batch skipped are done. A requeue beyond the cap is a failure, so a
    /// cause that never resolves backs off instead of retrying every minute.
    fn finish(&mut self, claim: &Claim) -> Finish {
        let repo = claim.work.repo.to_ascii_lowercase();
        if self.whole || self.failed.contains(&repo) {
            Finish::Failed
        } else if self.requeued.contains(&repo) {
            if claim.requeues >= MAX_REQUEUES {
                self.fail("requeue-limit", &claim.work.repo);
                Finish::Failed
            } else {
                Finish::Requeue
            }
        } else {
            Finish::Done
        }
    }
}

trait Batch: Send + Sync + 'static {
    fn run<'a>(
        &'a self,
        claims: &'a [Claim],
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<BatchOutcome, Error>>;
    /// Spawns the batch's public record. Called only after the batch's
    /// claims finish, so a bound may wait for a slot here without holding
    /// queue rows; the default runs the record in place.
    fn record<'a>(&'a self, job: RecordJob) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            job.0.await;
        })
    }
    /// Waits out every record [`Batch::record`] spawned. The default
    /// spawned none.
    fn drain_records(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    /// Told what the batch's finished claims settled.
    fn settled(&self, _settled: &[patchula_cache::watch::Settled]) {}
    /// Test builds: replays installation `id`'s repositories `settled` just
    /// settled, for the replay's assertion. The default checks nothing.
    #[cfg(feature = "testing")]
    fn replay_settled<'a>(
        &'a self,
        _id: u64,
        _settled: Vec<String>,
        _at: DateTime<Utc>,
        _settings: &'a Settings,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}
/// What an installation engine was built from: the `http` settings and its
/// registry credentials.
pub(crate) type EngineKey = (
    patchula_config::settings::Http,
    Vec<patchula_http::Credential>,
);
/// An installation's engine and the settings it was built from, once built.
type Slot = Arc<Mutex<Option<(EngineKey, Engine)>>>;
/// The per-(installation, repository) run locks.
type RepositoryLocks = std::sync::Mutex<BTreeMap<(u64, String), Arc<tokio::sync::RwLock<()>>>>;
/// The per-(installation, repository, pull request) acknowledgement locks.
type PullLocks = std::sync::Mutex<BTreeMap<(u64, String, u64), Arc<Mutex<()>>>>;
/// Each installation's engine client, by installation, with its key.
type Writers = Arc<std::sync::Mutex<BTreeMap<u64, (EngineKey, Client)>>>;

/// Public records running at once. A record reads GitHub and writes the
/// cache but holds no queue claim, so it waits here instead of in the batch.
const RECORD_PERMITS: u32 = 4;

struct Engines {
    app: Arc<App>,
    transport: Arc<dyn Transport>,
    cache: Cache,
    /// Each installation's engine, behind its own lock: batches of different
    /// installations run at once, and a remote run waits only for its own.
    engines: Mutex<BTreeMap<u64, Slot>>,
    /// A clone of each built engine's GitHub client and the key it was
    /// built from, outside the slot's lock: an acknowledgement writes
    /// through it while a batch holds the engine, paced by the same write
    /// budget. A discarded slot drops its entry, and a key that no longer
    /// matches the settings is not used.
    writers: Writers,
    /// One lock per (installation, repository): a batch or remote run holds
    /// it exclusively for each repository it runs, and an acknowledgement
    /// shares it across its read and write, so an acknowledgement's read
    /// can never be older than a run's last write to the same PR, while
    /// acknowledgements of different PRs run side by side.
    repositories: RepositoryLocks,
    /// One lock per pull request an acknowledgement is writing to, so two
    /// ticks on the same PR take turns and the second finds the banner up.
    /// An entry nobody holds is dropped.
    pulls: PullLocks,
    /// Bounds the public records the worker does not await; a batch's
    /// claims finish while its record is still running.
    records: Arc<tokio::sync::Semaphore>,
    /// The spawned record tasks, so shutdown can drain them.
    record_tasks: Mutex<JoinSet<()>>,
    recheck: Option<patchula_words::Recheck>,
    bot_login: String,
    /// The server URL from the App's webhook URL, for `advertise`.
    derived_url: Option<String>,
    /// Whether the CLI can sign in here; nothing is advertised otherwise.
    signs_in: bool,
}
impl Batch for Engines {
    fn record<'a>(&'a self, job: RecordJob) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // The permit comes before the spawn, so at most RECORD_PERMITS
            // records exist and the next batch waits here — past
            // `finish_work` — for a slot instead of queueing report clones.
            let Ok(permit) = self.records.clone().acquire_owned().await else {
                return;
            };
            let mut tasks = self.record_tasks.lock().await;
            // Finished records stay in the set until joined; reap them here
            // so a long-running server does not keep one entry per record.
            while let Some(joined) = tasks.try_join_next() {
                if let Err(error) = joined {
                    tracing::warn!(target: "patchula_server", %error, "a public record task failed");
                }
            }
            tasks.spawn(async move {
                let _permit = permit;
                job.0.await;
            });
        })
    }
    #[cfg(feature = "testing")]
    fn replay_settled<'a>(
        &'a self,
        id: u64,
        settled: Vec<String>,
        at: DateTime<Utc>,
        settings: &'a Settings,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.replay_check(id, settled, at, settings))
    }
    fn drain_records(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut tasks = self.record_tasks.lock().await;
            while let Some(joined) = tasks.join_next().await {
                if let Err(error) = joined {
                    tracing::warn!(target: "patchula_server", %error, "a public record task failed");
                }
            }
        })
    }
    fn run<'a>(
        &'a self,
        claims: &'a [Claim],
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<BatchOutcome, Error>> {
        Box::pin(async move {
            let id = claims
                .first()
                .ok_or(Error::new("empty batch"))?
                .work
                .installation;
            if !settings.installation_allowed(id) {
                skip_report("installation not allowlisted", false);
                return Ok(BatchOutcome::default());
            }
            // One client serves discovery, check candidates and the public
            // record: every batch past the allowlist check needs it anyway.
            let client =
                installation_client(&self.app, id, &self.cache, settings, &self.transport)?;
            let discovery_only = claims.iter().all(|c| c.work.repo.is_empty());
            if claims.iter().any(|c| c.work.repo.is_empty()) {
                // The repositories discovery lists are queued for its causes.
                let mut attribution = Attribution::default();
                for claim in claims.iter().filter(|c| c.work.repo.is_empty()) {
                    attribution.merge(&claim.attribution);
                }
                let mut repos = Vec::new();
                let mut listed = Vec::new();
                // Public entries apply only over private evidence older
                // than the walk.
                let observed_at = patchula_cache::repositories::now_ms();
                let entries = patchula_engine::installation_repositories(&client)
                    .await
                    .map_err(Error::cause("installation discovery failed"))?;
                // Only a repository new to the installation runs now: a
                // known one has its settled row, which its own due time,
                // changes and the probe wake.
                let known: BTreeSet<String> = self
                    .cache
                    .repositories()
                    .await
                    .map_err(Error::cause("cannot read recorded repositories"))?
                    .into_iter()
                    .filter(|row| row.installation == id)
                    .map(|row| row.repo)
                    .collect();
                for entry in &entries {
                    let repo = entry.full_name.as_str();
                    if settings.allows(id, repo) {
                        let repo = repo.to_ascii_lowercase();
                        // Unknown visibility counts as private, which the public API hides.
                        let private = entry.private.unwrap_or(true);
                        listed.push((repo.clone(), private));
                        if !known.contains(&repo) {
                            repos.push(Work::new(id, repo));
                        }
                    }
                }
                self.cache
                    .enqueue_attributed(
                        None,
                        repos,
                        now().timestamp_millis(),
                        settings.server.coalescing_ms as i64,
                        attribution,
                    )
                    .await
                    .map_err(Error::cause("cannot persist discovered repositories"))?;
                self.cache
                    .repositories_listed(id, listed, observed_at)
                    .await
                    .map_err(Error::cause("cannot record discovered repositories"))?;
                tracing::info!(target: "patchula_server", installation = id,
                    "discovery completed; repository work queued for a separate batch");
            }
            let mut repositories = Vec::new();
            let mut replay = Vec::new();
            let mut fired = BTreeMap::new();
            for claim in claims
                .iter()
                .filter(|c| !c.work.repo.is_empty() && settings.allows(id, &c.work.repo))
            {
                if patchula_http::site::scope(
                    "check-candidate",
                    check_candidate(&self.cache, &client, claim, &self.bot_login),
                )
                .await?
                {
                    // A claim only the sweep or a due time queued is
                    // re-evaluated from the store first.
                    if claim.entry() == Entry::Replay {
                        replay.push(claim.work.repo.clone());
                        // The replay is told which due time fired, since
                        // the timer moved the row's on.
                        if let Some(reason) =
                            claim
                                .attribution
                                .causes
                                .iter()
                                .find_map(|cause| match cause {
                                    Cause::Due(reason) => Some(*reason),
                                    _ => None,
                                })
                        {
                            fired.insert(claim.work.repo.clone(), reason);
                        }
                    } else {
                        repositories.push(claim.work.repo.clone());
                    }
                }
            }
            let mut settles = BTreeMap::new();
            if !replay.is_empty() {
                let verdicts = {
                    let mut slot = self.engine(id, settings).await?;
                    slot.engine().set_watch(Some(watch(id, settings)));
                    let verdicts = slot
                        .engine()
                        .reevaluate(&replay, &fired, now(), &fingerprint(settings))
                        .await;
                    slot.finish();
                    verdicts
                };
                match verdicts {
                    Ok(verdicts) => {
                        let mut quiet = 0;
                        for (repo, verdict) in verdicts {
                            match verdict {
                                patchula_engine::Verdict::Run(_) => repositories.push(repo),
                                patchula_engine::Verdict::Settled(update) => {
                                    quiet += 1;
                                    if let Some((evaluated, due)) = update {
                                        settles.insert(
                                            repo.to_ascii_lowercase(),
                                            Settle {
                                                inputs: None,
                                                update: Some(Update::Replayed { evaluated, due }),
                                                follow: Vec::new(),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        if quiet > 0 {
                            tracing::info!(target: "patchula_server", quiet, repositories = replay.len(), "repositories settled from the replay");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(target: "patchula_server", %error, "replay failed; repositories run in full");
                        repositories.extend(replay);
                    }
                }
            }
            // Empty repositories would mean discovery to the engine. Never pass that
            // through after filtering a queue batch: it could escape the allowlist.
            if repositories.is_empty() {
                skip_report(
                    if discovery_only {
                        "discovery-only batch; no repository runs"
                    } else {
                        "no eligible repository runs"
                    },
                    discovery_only,
                );
                return Ok(BatchOutcome {
                    settled: settles,
                    ..BatchOutcome::default()
                });
            }
            let started = now();
            // The instant the run evaluates at, taken once it holds its
            // repositories and the engine slot.
            let ran_at;
            let result = {
                // Held before the engine, so an acknowledgement never waits
                // on the slot while holding a repository a run wants.
                let _held = self.hold(id, &repositories).await;
                let mut slot = self.engine(id, settings).await?;
                slot.engine().set_watch(Some(watch(id, settings)));
                let at = now();
                ran_at = at;
                let run = slot.engine().run_settled_at(
                    patchula_engine::Options {
                        repositories: repositories.clone(),
                        ..patchula_engine::Options::default()
                    },
                    false,
                    false,
                    at,
                );
                #[cfg(not(feature = "testing"))]
                let result = run.await;
                // Test builds check every settled repository is a fixpoint
                // before anything else can change it, the slot still held.
                #[cfg(feature = "testing")]
                let result = {
                    let result = Box::pin(run).await;
                    if let Ok(ran) = &result {
                        self.differential(id, settings, &ran.report, &ran.settled, at)
                            .await;
                        self.record_check(id, settings, &ran.report, &ran.open)
                            .await;
                    }
                    result
                };
                slot.finish();
                result
            };
            let (result, settled, seen) = match result {
                Ok(ran) => (Ok(ran.report), ran.settled, (ran.open, ran.visibility)),
                Err(error) => (Err(error), Default::default(), Default::default()),
            };
            // The record runs past the batch's end so its reads never hold
            // the batch's claims; the worker spawns it after the claims
            // finish, bounded by the record permits.
            let record = result
                .as_ref()
                .ok()
                .map(|report| self.record_job(id, client.clone(), report.clone(), seen, started));
            let report = match &result {
                Ok(report) => report.clone(),
                Err(error) => {
                    tracing::error!(target: "patchula_server", installation = id, %error,
                        "batch engine failed; work will be retried");
                    Report {
                        schema_version: SCHEMA_VERSION,
                        repositories: repositories
                            .iter()
                            .map(|repo| {
                                patchula_engine::repo_report(
                                    repo,
                                    Status::Error,
                                    Some("batch engine failed; work will be retried".into()),
                                )
                            })
                            .collect(),
                        stats: None,
                        actions: None,
                    }
                }
            };
            output_report(&report, &settings.server).await?;
            let mut outcome = BatchOutcome::report(&report);
            outcome.record = record;
            outcome.ran_at = Some(ran_at);
            let fingerprint = fingerprint(settings);
            outcome.settled = settles;
            for (repo, settle) in settled {
                let mut answer = settle.answer;
                answer.fingerprint = fingerprint.clone();
                outcome.settled.insert(
                    repo.to_ascii_lowercase(),
                    Settle {
                        inputs: settle.inputs,
                        update: Some(Update::Ran(answer)),
                        // A merge of his moved the default branch: what it
                        // frees is read at once, whatever its delivery.
                        follow: if settle.merged {
                            vec![Cause::OwnWrite]
                        } else {
                            Vec::new()
                        },
                    },
                );
            }
            if result.is_err() {
                outcome.error_kinds.insert("engine-error", 1);
            }
            Ok(outcome)
        })
    }
}
impl Engines {
    /// Records a writing run's report for the public API, with each
    /// repository's visibility as the run read it.
    fn record_job(
        &self,
        id: u64,
        client: Client,
        report: Report,
        (open, visibility): (patchula_engine::OpenPulls, BTreeMap<String, bool>),
        started: DateTime<Utc>,
    ) -> RecordJob {
        let (cache, bot, member) = (self.cache.clone(), self.bot_login.clone(), self.member(id));
        RecordJob(Box::pin(async move {
            patchula_http::site::scope(
                "record",
                crate::public::record(
                    &cache,
                    &client,
                    &bot,
                    id,
                    &report,
                    &open,
                    &visibility,
                    started,
                    &member,
                ),
            )
            .await;
        }))
    }
    /// Asks GitHub whether a repository is in this App's installation `id`.
    fn member(&self, id: u64) -> impl Fn(String) -> BoxFuture<'static, bool> + Send + Sync + use<> {
        let app = self.app.clone();
        move |repo| {
            let app = app.clone();
            Box::pin(
                async move { app.repository_installation(&repo).await.ok().flatten() == Some(id) },
            )
        }
    }
    /// The installation's engine, created on first use and set to the current
    /// settings. Registry secrets are read again for every batch, so a rotated
    /// secret applies without a restart. A change to the `http` settings or to
    /// the installation's credentials replaces the engine, since its clients
    /// are built from them.
    async fn engine(&self, id: u64, settings: &Settings) -> Result<SlotGuard, Error> {
        let key = engine_key(id, settings);
        let slot = self.engines.lock().await.entry(id).or_default().clone();
        let mut slot = slot.lock_owned().await;
        if slot.as_ref().is_none_or(|(built, _)| *built != key) {
            let engine = Engine::from_settings(
                settings,
                key.1.clone(),
                patchula_engine::Auth::Credentials(self.app.installation(id)),
                settings.concurrency,
                settings.recheck(self.recheck),
                self.cache.clone(),
                self.transport.clone(),
            )
            .await
            .map_err(Error::cause("cannot create batch engine"))?;
            *slot = Some((key, engine));
        }
        let (_, engine) = slot.as_mut().expect("the engine was built above");
        engine
            .set_batch_options(settings.concurrency, settings.recheck(self.recheck))
            .map_err(Error::cause("invalid batch options"))?;
        engine.set_lockfile_cache_limit(settings.lockfiles.cache_gib);
        engine.set_advertised_server(
            settings
                .advertised(self.derived_url.as_deref())
                .filter(|_| self.signs_in),
        );
        let client = engine.github().clone();
        let built = slot.as_ref().expect("the engine was built above").0.clone();
        self.writers
            .lock()
            .expect("writers lock")
            .insert(id, (built, client));
        Ok(SlotGuard::new(slot, self.writers.clone(), id))
    }
    /// The installation's engine client, when its engine is built from the
    /// current settings; otherwise the engine is built, or rebuilt, first.
    async fn writer(&self, id: u64, settings: &Settings) -> Result<Client, Error> {
        let key = engine_key(id, settings);
        if let Some((built, client)) = self.writers.lock().expect("writers lock").get(&id)
            && *built == key
        {
            return Ok(client.clone());
        }
        let mut slot = self.engine(id, settings).await?;
        let client = slot.engine().github().clone();
        slot.finish();
        Ok(client)
    }
    /// The lock of `repo` in installation `id`.
    fn repository(&self, id: u64, repo: &str) -> Arc<tokio::sync::RwLock<()>> {
        self.repositories
            .lock()
            .expect("repository locks")
            .entry((id, repo.to_owned()))
            .or_default()
            .clone()
    }
    /// The locks of every repository a run writes, taken exclusively in
    /// sorted order; held until the run ends.
    async fn hold(&self, id: u64, repos: &[String]) -> Vec<tokio::sync::OwnedRwLockWriteGuard<()>> {
        let mut sorted: Vec<_> = repos.to_vec();
        sorted.sort();
        sorted.dedup();
        let mut held = Vec::with_capacity(sorted.len());
        for repo in sorted {
            held.push(self.repository(id, &repo).write_owned().await);
        }
        held
    }
    /// The server's acknowledgement of a ticked re-check box. A second tick
    /// on the same PR waits for the first, then finds the banner up.
    /// Skipped while a batch or remote run holds the repository or waits
    /// for it: that run, or the follow-up batch the tick queued, shows the
    /// banner itself. Otherwise the repository stays shared across the
    /// fresh read and the write, so no run's write can land between them;
    /// acknowledgements of other PRs in the repository go ahead meanwhile.
    async fn acknowledge_tick(
        &self,
        installation: u64,
        repo: &str,
        number: u64,
        settings: &Settings,
    ) -> Result<Option<bool>, Error> {
        let key = (installation, repo.to_owned(), number);
        let pull = self
            .pulls
            .lock()
            .expect("pull locks")
            .entry(key)
            .or_default()
            .clone();
        let result = {
            let _turn = pull.lock().await;
            match self.repository(installation, repo).try_read_owned() {
                Err(_) => Ok(None),
                Ok(_shared) => match self.writer(installation, settings).await {
                    Ok(client) => patchula_update::pull_requests::acknowledge_tick(
                        &client,
                        repo,
                        number,
                        &self.bot_login,
                    )
                    .await
                    .map(Some)
                    .map_err(Error::cause("re-check acknowledgement failed")),
                    Err(error) => Err(error),
                },
            }
        };
        drop(pull);
        self.pulls
            .lock()
            .expect("pull locks")
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        result
    }
}
/// How installation `id`'s queued batches read the poller's watch rows.
fn watch(id: u64, settings: &Settings) -> patchula_engine::Watch {
    patchula_engine::Watch {
        installation: id,
        fresh_ms: settings.server.freshness_secs as i64 * 1000,
        spread_ms: settings.server.window_spread_secs as i64 * 1000,
        coalesce_ms: settings.server.coalescing_ms as i64,
    }
}
/// The engine key for installation `id` under `settings`: the `http`
/// settings and the registry credentials read now.
pub(crate) fn engine_key(id: u64, settings: &Settings) -> EngineKey {
    let (credentials, failed) = patchula_engine::settings::credentials(settings, Some(id));
    for (prefix, reason) in &failed {
        tracing::error!(target: "patchula_server", installation = id, registry = %prefix, reason = %reason,
            "registry credentials unavailable; its lookups run without them");
    }
    (settings.http.clone(), credentials)
}
impl crate::webhook::ReadVisibility for Engines {
    fn private<'a>(
        &'a self,
        installation: u64,
        repo: &'a str,
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<bool, Error>> {
        Box::pin(async move {
            let client = installation_client(
                &self.app,
                installation,
                &self.cache,
                settings,
                &self.transport,
            )?;
            let repository = client
                .get_fresh::<patchula_github::model::Repository>(&format!("repos/{repo}"))
                .await
                .map_err(Error::cause("repository visibility read failed"))?;
            // Unknown visibility counts as private, which the public API hides.
            Ok(repository.private.unwrap_or(true))
        })
    }
}
impl crate::webhook::Acknowledge for Engines {
    fn acknowledge<'a>(
        &'a self,
        installation: u64,
        repo: &'a str,
        number: u64,
        settings: &'a Settings,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match self
                .acknowledge_tick(installation, repo, number, settings)
                .await
            {
                Ok(Some(shown)) => {
                    tracing::info!(target: "patchula_server", installation, repository = repo, pr = number, shown,
                        "re-check tick acknowledged")
                }
                Ok(None) => {
                    tracing::info!(target: "patchula_server", installation, repository = repo, pr = number,
                        "re-check tick left to the run holding the repository")
                }
                Err(error) => {
                    tracing::warn!(target: "patchula_server", installation, repository = repo, pr = number, %error,
                        "re-check acknowledgement failed")
                }
            }
        })
    }
}
/// The installation's engine slot while a batch or a remote run holds it.
/// A run ends three ways: it returns, it panics, or its future is dropped —
/// the remote time limit cancels a hung run mid-await. Only a returned run
/// leaves the engine in place: a panic or a dropped run may have left
/// half-done state, so the slot is emptied however the guard drops and the
/// next run builds a fresh engine.
struct SlotGuard {
    slot: tokio::sync::OwnedMutexGuard<Option<(EngineKey, Engine)>>,
    armed: bool,
    /// Where the engine's client is published, and its installation: a
    /// discarded engine's client goes with it.
    writers: Writers,
    id: u64,
}
impl SlotGuard {
    fn new(
        slot: tokio::sync::OwnedMutexGuard<Option<(EngineKey, Engine)>>,
        writers: Writers,
        id: u64,
    ) -> Self {
        Self {
            slot,
            armed: true,
            writers,
            id,
        }
    }
    /// Only [`Engines::engine`] builds a guard, and only over a built engine.
    fn engine(&mut self) -> &mut Engine {
        let (_, engine) = self.slot.as_mut().expect("a guarded slot holds an engine");
        engine
    }
    /// The run returned; the engine it used is whole, so keep it.
    fn finish(mut self) {
        self.armed = false;
    }
}
impl Drop for SlotGuard {
    fn drop(&mut self) {
        if self.armed {
            *self.slot = None;
            if let Ok(mut writers) = self.writers.lock() {
                writers.remove(&self.id);
            }
        }
    }
}
impl crate::remote::Runner for Engines {
    fn run<'a>(
        &'a self,
        installation: u64,
        repositories: Vec<String>,
        mode: crate::remote::Mode,
        login: &'a str,
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<Report, &'static str>> {
        use crate::remote::Mode;
        Box::pin(async move {
            let started = now();
            let (report, seen) = {
                let _held = self.hold(installation, &repositories).await;
                // The installation's own lock, so a remote run never races its
                // queued batches.
                let mut slot = self.engine(installation, settings).await.map_err(|error| {
                    tracing::error!(target: "patchula_server", installation, %error,
                        "remote run cannot start");
                    error.message()
                })?;
                let options = patchula_engine::Options {
                    repositories,
                    ..patchula_engine::Options::default()
                };
                // A remote run reads as the CLI does, never from the store.
                slot.engine().set_watch(None);
                // A real run also hands back the open PRs it left, which
                // its public record publishes.
                let result = match mode {
                    Mode::Lookup => slot
                        .engine()
                        .lookup_at(options, now())
                        .await
                        .map(|report| (report, Default::default())),
                    Mode::DryRun => slot
                        .engine()
                        .run_at(options, true, false, now())
                        .await
                        .map(|report| (report, Default::default())),
                    Mode::Run => slot
                        .engine()
                        .run_settled_at(options, false, false, now())
                        .await
                        .map(|ran| (ran.report, (ran.open, ran.visibility))),
                }
                .map_err(|error| {
                    tracing::error!(target: "patchula_server", installation, %error,
                        "remote run failed");
                    "the run failed on the server"
                });
                slot.finish();
                result?
            };
            if mode == Mode::Run {
                match installation_client(
                    &self.app,
                    installation,
                    &self.cache,
                    settings,
                    &self.transport,
                ) {
                    Err(error) => {
                        tracing::warn!(target: "patchula_server", installation, %error,
                            "remote run not recorded for the public API");
                    }
                    Ok(client) => {
                        self.record_job(installation, client, report.clone(), seen, started)
                            .0
                            .await
                    }
                }
                tracing::info!(target: "patchula_server", installation, user = login, "remote run report");
                output_report(&report, &settings.server)
                    .await
                    .map_err(|error| {
                        tracing::error!(target: "patchula_server", installation, %error,
                            "remote run report not written");
                        error.message()
                    })?;
            }
            Ok(report)
        })
    }
}
/// The client acting as installation `id` under the server's `settings`.
pub(crate) fn installation_client(
    app: &Arc<App>,
    id: u64,
    cache: &Cache,
    settings: &Settings,
    transport: &Arc<dyn Transport>,
) -> Result<Client, Error> {
    Client::with_credentials(
        app.installation(id),
        cache.clone(),
        patchula_engine::settings::github_options(settings),
        transport.clone(),
    )
    .map_err(Error::cause("cannot create installation client"))
}
/// The batch report file grammar, `batch-<ts>-<pid>-<counter>.json`, in one
/// place: `name` builds it for a write and `report` recognises it for
/// pruning. Anything else in the directory belongs to someone else and is
/// never counted or deleted.
mod report_name {
    use chrono::{DateTime, Utc};

    /// `batch-YYYYMMDDTHHMMSS.NNNNNNNNNZ-<pid>-<counter>.json`.
    pub fn name(at: DateTime<Utc>, pid: u32, counter: u64) -> String {
        format!(
            "batch-{}-{}-{}.json",
            at.format("%Y%m%dT%H%M%S%.9fZ"),
            pid,
            counter
        )
    }

    /// Whether `name` is a batch report exactly as [`name`] writes one.
    pub fn report(name: &str) -> bool {
        let digits = |text: &str, len: Option<usize>| {
            !text.is_empty()
                && len.is_none_or(|len| text.len() == len)
                && text.bytes().all(|b| b.is_ascii_digit())
        };
        let Some(rest) = name
            .strip_prefix("batch-")
            .and_then(|rest| rest.strip_suffix(".json"))
        else {
            return false;
        };
        let Some((time, rest)) = rest.split_once("Z-") else {
            return false;
        };
        let (Some((date, clock)), Some((pid, counter))) =
            (time.split_once('T'), rest.split_once('-'))
        else {
            return false;
        };
        let Some((seconds, fraction)) = clock.split_once('.') else {
            return false;
        };
        digits(date, Some(8))
            && digits(seconds, Some(6))
            && digits(fraction, Some(9))
            && digits(pid, None)
            && digits(counter, None)
    }
}
/// How old a report's temporary file must be before it counts as abandoned by
/// a writer that crashed, rather than one still being written.
const ABANDONED_REPORT: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Deletes the oldest batch reports beyond `kept`, and temporary files that
/// crashed writers left behind. Names start with a fixed-width UTC time, so
/// their order is their age, as long as the clock does not step backwards.
fn prune_reports(directory: &std::path::Path, kept: usize) {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(target: "patchula_server", directory = %directory.display(), %error, "cannot list the report directory; old reports are not deleted");
            return;
        }
    };
    let mut reports = Vec::new();
    let mut abandoned = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if report_name::report(&name) {
            reports.push(name);
        } else if name
            .strip_prefix('.')
            .and_then(|name| name.strip_suffix(".tmp"))
            .is_some_and(report_name::report)
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > ABANDONED_REPORT)
        {
            abandoned.push(name);
        }
    }
    reports.sort_unstable();
    let excess = reports.len().saturating_sub(kept);
    let mut removed = 0;
    for name in reports[..excess].iter().chain(&abandoned) {
        match std::fs::remove_file(directory.join(name)) {
            Ok(()) => removed += 1,
            // Another worker deleted it first.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(target: "patchula_server", report = %name, %error, "cannot delete an old batch report");
            }
        }
    }
    if removed > 0 {
        tracing::info!(target: "patchula_server", removed, kept, "old batch reports deleted");
    }
}
fn skip_report(reason: &str, discovery_only: bool) {
    tracing::info!(target: "patchula_server", reason, discovery_only, repository_runs = 0, "batch report skipped");
}
async fn output_report(
    report: &Report,
    server: &patchula_config::settings::Server,
) -> Result<(), Error> {
    if let Some(directory) = &server.report_directory {
        let report = report.clone();
        let directory = directory.to_owned();
        let kept = server.reports_kept;
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&directory)
                .map_err(Error::cause("cannot create report directory"))?;
            // Batches finish side by side, so the counter keeps two in the
            // same instant apart.
            static REPORTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let name = report_name::name(
                now(),
                std::process::id(),
                REPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            );
            let temporary = directory.join(format!(".{name}.tmp"));
            let file = std::fs::File::options()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(Error::cause("cannot create batch report"))?;
            serde_json::to_writer(&file, &report)
                .map_err(Error::cause("cannot write batch report"))?;
            file.sync_all()
                .map_err(Error::cause("cannot sync batch report"))?;
            let path = directory.join(name);
            std::fs::rename(temporary, &path)
                .map_err(Error::cause("cannot publish batch report"))?;
            tracing::info!(target: "patchula_server", path = %path.display(), repository_runs = report.repositories.len(), "batch report written");
            prune_reports(&directory, kept);
            Ok::<(), Error>(())
        })
        .await
        .map_err(Error::cause("report writer failed"))??;
    } else {
        let json =
            serde_json::to_string(report).map_err(Error::cause("cannot encode batch report"))?;
        tracing::info!(target: "patchula_server", report = %json, "batch report");
    }
    Ok(())
}

/// `server.workers` queue workers, each claiming one installation's batch at
/// a time. A stop, or the first worker to fail, halts the others once their
/// current batches finish, and the first failure is returned.
async fn workers(
    cache: Cache,
    settings: Reload,
    runner: Arc<dyn Batch>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), Error> {
    let (halt, halted) = watch::channel(*stop.borrow());
    let mut running = tokio::task::JoinSet::new();
    for _ in 0..settings.current().server.workers {
        running.spawn(worker(
            cache.clone(),
            settings.clone(),
            runner.clone(),
            halted.clone(),
        ));
    }
    let mut failure = None;
    let mut listening = true;
    loop {
        tokio::select! {
            joined = running.join_next() => {
                let Some(joined) = joined else { break };
                let result = joined
                    .map_err(Error::cause("queue worker stopped unexpectedly"))
                    .and_then(|result| result);
                if let Err(error) = result
                    && failure.is_none()
                {
                    failure = Some(error);
                    let _ = halt.send(true);
                }
            }
            changed = stop.changed(), if listening => {
                if changed.is_err() || *stop.borrow() {
                    let _ = halt.send(true);
                    listening = false;
                }
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Repository names a batch log line lists at most.
const LOGGED_REPOSITORIES: usize = 20;

/// The bound on waiting out in-flight public records at shutdown.
const RECORD_DRAIN: Duration = Duration::from_secs(30);
/// The bound on waiting out in-flight re-check acknowledgements at
/// shutdown: one read and one write each.
const ACKNOWLEDGEMENT_DRAIN: Duration = Duration::from_secs(10);

async fn worker(
    cache: Cache,
    settings: Reload,
    runner: Arc<dyn Batch>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), Error> {
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        if !work_once(&cache, &settings.current(), runner.as_ref()).await? {
            tokio::select! { _ = tokio::time::sleep(Duration::from_millis(100)) => {}, _ = stop.changed() => {} }
        }
    }
}

/// One worker turn: claims the next batch, runs it, finishes its claims and
/// spawns its public record. `false` when nothing was available to claim.
async fn work_once(cache: &Cache, settings: &Settings, runner: &dyn Batch) -> Result<bool, Error> {
    let claims = cache
        .claim_batch(now().timestamp_millis(), settings.server.batch_size)
        .await
        .map_err(Error::cause("queue claim failed"))?;
    if claims.is_empty() {
        return Ok(false);
    }
    let work: Vec<_> = claims.iter().map(|c| c.work.clone()).collect();
    let mut attribution = Attribution::default();
    for claim in &claims {
        attribution.merge(&claim.attribution);
    }
    tracing::info!(target: "patchula_server", installation = work[0].installation, entries = work.len(), causes = ?attribution.causes, delivery_ids = ?attribution.deliveries, "batch started");
    let result = runner.run(&claims, settings).await;
    let (mut outcome, error) = match result {
        Ok(outcome) => (outcome, None),
        Err(error) => (BatchOutcome::whole("batch-operation"), Some(error)),
    };
    let finished: Vec<_> = claims
        .into_iter()
        .map(|claim| {
            let finish = outcome.finish(&claim);
            (claim, finish)
        })
        .collect();
    let named = |wanted: Finish| -> Vec<&str> {
        finished
            .iter()
            .filter(|(claim, finish)| *finish == wanted && !claim.work.repo.is_empty())
            .map(|(claim, _)| claim.work.repo.as_str())
            .collect()
    };
    let (retried, requeued) = (named(Finish::Failed), named(Finish::Requeue));
    // Names of a large batch are capped; `batch finished` has the counts.
    let listed = |names: &[&str]| -> Vec<String> {
        let mut listed: Vec<_> = names
            .iter()
            .take(LOGGED_REPOSITORIES)
            .map(|n| (*n).to_owned())
            .collect();
        if names.len() > LOGGED_REPOSITORIES {
            listed.push(format!("… {} more", names.len() - LOGGED_REPOSITORIES));
        }
        listed
    };
    if outcome.failed() {
        tracing::error!(target: "patchula_server", error = error.as_ref().map(|e| e.to_string()),
            error_kinds = ?outcome.error_kinds, error_count = outcome.error_kinds.values().sum::<usize>(),
            retried = ?listed(&retried), "batch failed; failed repositories will be retried with backoff");
    }
    if !requeued.is_empty() {
        tracing::warn!(target: "patchula_server", reason = "repository changed during the run; requeued",
            installation = work[0].installation, requeued = ?listed(&requeued), "batch requeued");
    }
    tracing::info!(target: "patchula_server", installation = work[0].installation, entries = work.len(),
        success = !outcome.failed(), retried = retried.len(), requeued = requeued.len(), "batch finished");
    #[cfg(feature = "testing")]
    let ran_at = outcome.ran_at;
    // Only a claim that finishes done settles what its run read.
    let settle = finished
        .iter()
        .filter(|(_, finish)| *finish == Finish::Done)
        .filter_map(|(claim, _)| {
            let settle = outcome
                .settled
                .remove(&claim.work.repo.to_ascii_lowercase())?;
            Some((claim.work.repo.clone(), settle))
        })
        .collect();
    let settled = cache
        .finish_work(
            finished,
            settle,
            now().timestamp_millis(),
            settings.server.coalescing_ms as i64,
        )
        .await
        .map_err(Error::cause("queue completion failed"))?;
    for settle in &settled {
        let kinds: BTreeMap<&str, usize> = settle
            .inputs
            .iter()
            .map(|(kind, count)| (kind.name(), *count))
            .collect();
        tracing::debug!(target: "patchula_server", installation = settle.installation,
            repository = %settle.repo, inputs = ?kinds, written = settle.written,
            micros = settle.micros, "inputs settled");
    }
    runner.settled(&settled);
    // Test builds replay what just settled: straight after a complete run,
    // a replay finds every input inside its bound in the store.
    #[cfg(feature = "testing")]
    if let (Some(first), Some(at)) = (settled.first(), ran_at) {
        let repos = settled.iter().map(|settle| settle.repo.clone()).collect();
        runner
            .replay_settled(first.installation, repos, at, settings)
            .await;
    }
    // The batch's public record spawns only now that its claims are
    // finished: waiting for a record slot can never hold queue rows.
    if let Some(job) = outcome.record {
        runner.record(job).await;
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn run_until(
    listener: TcpListener,
    webhook: Webhook,
    ready: Arc<AtomicBool>,
    runner: Arc<dyn Batch>,
    (poller, prober, timer): (
        Arc<crate::poller::Poller>,
        Arc<crate::probe::Prober>,
        Arc<Timer>,
    ),
    shutdown: impl Future<Output = ()>,
    timeout: Duration,
    stop: watch::Sender<bool>,
    stopped: watch::Receiver<bool>,
) -> Result<(), Error> {
    let cache = webhook.cache.clone();
    // Supervised like the workers: a poller that fails or panics stops the
    // server, so no run is left reading a store nothing keeps fresh. Runs
    // read through past a row's bound meanwhile, so a late poller costs
    // requests, never freshness.
    let mut polling = tokio::spawn(poller.run(webhook.settings.clone(), stopped.clone()));
    // The probe is supervised the same way: without it a lost webhook
    // would go unseen.
    let mut probing = tokio::spawn(prober.run(webhook.settings.clone(), stopped.clone()));
    // And the timer: without it nothing due would run.
    let mut timing = tokio::spawn(timer.run(webhook.settings.clone(), stopped.clone()));
    let mut worker = tokio::spawn(workers(
        cache.clone(),
        webhook.settings.clone(),
        runner.clone(),
        stopped,
    ));
    let accepting = webhook.accepting.clone();
    let api = webhook.api.clone();
    let acknowledgements = webhook.acknowledgements.clone();
    let (http_stop, http_stopped) = tokio::sync::oneshot::channel();
    let mut server = tokio::spawn(async move {
        axum::serve(listener, router(webhook, ready))
            .with_graceful_shutdown(async {
                let _ = http_stopped.await;
            })
            .await
    });
    let mut failure = None;
    tokio::select! {
        _ = shutdown => {},
        result = &mut worker => { failure = Some(result.ok().and_then(Result::err).unwrap_or(Error::new("queue worker stopped unexpectedly"))); },
        result = &mut polling => { failure = Some(result.ok().and_then(Result::err).unwrap_or(Error::new("poller stopped unexpectedly"))); },
        result = &mut probing => { failure = Some(result.ok().and_then(Result::err).unwrap_or(Error::new("prober stopped unexpectedly"))); },
        result = &mut timing => { failure = Some(result.ok().and_then(Result::err).unwrap_or(Error::new("timer stopped unexpectedly"))); },
        _ = &mut server => { failure = Some(Error::new("HTTP server stopped unexpectedly")); },
    }
    accepting.store(false, Ordering::Release);
    let _ = stop.send(true);
    let _ = http_stop.send(());
    tracing::info!(target: "patchula_server", "shutdown started; finishing current batch");
    let drained = tokio::time::timeout(timeout, async {
        // Once the listener stops, no delivery starts another
        // acknowledgement: the ones in flight finish or are aborted within
        // their own bound, beside the worker, so one stuck on GitHub never
        // keeps a batch waiting on its repository.
        tokio::join!(
            async {
                if !worker.is_finished() {
                    let _ = (&mut worker).await;
                }
            },
            async {
                if !server.is_finished() {
                    let _ = (&mut server).await;
                }
                acknowledgements.drain(ACKNOWLEDGEMENT_DRAIN).await;
            },
        );
        // Remote runs write branches too; let them finish like a batch.
        if let Some(api) = &api {
            api.drain().await;
        }
        // Public records hold no claims but still read GitHub; they get a
        // bound of their own inside the shutdown deadline.
        if tokio::time::timeout(RECORD_DRAIN, runner.drain_records())
            .await
            .is_err()
        {
            tracing::warn!(target: "patchula_server", "shutdown deadline left public records running; abandoning them");
        }
    })
    .await
    .is_ok();
    worker.abort();
    server.abort();
    polling.abort();
    probing.abort();
    timing.abort();
    // The `select!` above may already have taken a failed task's result.
    if !polling.is_finished() {
        let _ = (&mut polling).await;
    }
    if !probing.is_finished() {
        let _ = (&mut probing).await;
    }
    if !timing.is_finished() {
        let _ = (&mut timing).await;
    }
    // Whatever the deadline cut short, no acknowledgement outlives the
    // work it could race.
    acknowledgements.drain(Duration::ZERO).await;
    if !drained {
        tracing::warn!(target: "patchula_server", "shutdown deadline reached; unfinished work remains queued");
    }
    // Aborting is cancellation-safe: claimed rows are never removed on claim.
    // Wait for the worker to release engine/DB handles before resetting claims.
    if !worker.is_finished() {
        let _ = worker.await;
    }
    // A clean shutdown releases its runs; one on a failure, such as a
    // panicking batch, counts them as failed so a run that takes the server
    // down backs off instead of looping at restart rate.
    if failure.is_some() {
        cache.recover_work(now().timestamp_millis()).await
    } else {
        cache.release_work().await
    }
    .map_err(Error::cause("cannot requeue interrupted batch"))?;
    failure.map_or(Ok(()), Err)
}

async fn maintenance(
    app: Arc<App>,
    cache: Cache,
    settings: Reload,
    ready: Arc<AtomicBool>,
    mut stop: watch::Receiver<bool>,
) {
    let mut probe_at = tokio::time::Instant::now();
    let mut watch_at = tokio::time::Instant::now() + WATCH_PASS;
    loop {
        if *stop.borrow() {
            break;
        }
        let current = settings.current();
        if tokio::time::Instant::now() >= probe_at {
            let result = async {
                app.bot_login()
                    .await
                    .map_err(Error::cause("App authentication probe failed"))?;
                let installations = app
                    .installations()
                    .await
                    .map_err(Error::cause("installation listing failed"))?;
                let ids: Vec<_> = installations
                    .into_iter()
                    .filter(|id| current.installation_allowed(*id))
                    .collect();
                // Repositories of removed or disallowed installations leave the public API.
                cache
                    .repositories_retain(ids.clone())
                    .await
                    .map_err(Error::cause("cannot prune recorded repositories"))?;
                if ids.is_empty() {
                    return Err(Error::new(
                        "no allowed App installations available for token probe",
                    ));
                }
                for id in &ids {
                    app.installation(*id)
                        .token()
                        .await
                        .map_err(Error::cause("installation token probe failed"))?;
                }
                Ok(())
            }
            .await;
            ready.store(result.is_ok(), Ordering::Release);
            if let Err(error) = result {
                tracing::error!(target: "patchula_server", %error, "readiness probe failed");
            }
            probe_at = tokio::time::Instant::now() + Duration::from_secs(30);
        }
        if tokio::time::Instant::now() >= watch_at {
            watch_at = tokio::time::Instant::now() + WATCH_PASS;
            watch_pass(&cache).await;
        }
        tokio::select! { _ = tokio::time::sleep(Duration::from_secs(1)) => {}, _ = stop.changed() => {} }
    }
}

/// What one timer tick queued.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimerTick {
    /// Repositories whose due time passed.
    pub due: usize,
    /// Installations whose discovery started.
    pub discovered: usize,
    /// Repositories a poller fallen behind left without fresh inputs.
    pub stale: usize,
}

/// The timer: queues settled repositories whose due time passed, starts
/// each installation's discovery once per freshness interval at an offset
/// of its own (at once for an installation nothing is settled for), and,
/// when the poller has fallen more than an interval behind on a watch row
/// without a failure to explain it, queues that row's dependents once per
/// interval. It makes no request but the App's installation listing, at
/// most once per interval.
pub(crate) struct Timer {
    app: Arc<App>,
    cache: Cache,
    state: Mutex<TimerState>,
}
#[derive(Default)]
struct TimerState {
    /// The allowed installations and when they were listed.
    installations: Option<(Vec<u64>, i64)>,
    /// Each installation's next discovery.
    discovery: BTreeMap<u64, i64>,
    /// When each overdue watch row last woke its dependents.
    stale: BTreeMap<i64, i64>,
    /// The settings and build fingerprint last applied to the settled rows.
    fingerprint: Option<String>,
}
impl Timer {
    /// Ticks every second until `stop`; a tick that fails is logged and the
    /// next one tries again. Supervised: a timer that panics stops the
    /// server.
    pub(crate) async fn run(
        self: Arc<Self>,
        settings: Reload,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), Error> {
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            if let Err(error) = self.tick(&settings.current(), now()).await {
                tracing::error!(target: "patchula_server", %error, "timer tick failed");
            }
            tokio::select! { _ = tokio::time::sleep(Duration::from_secs(1)) => {}, _ = stop.changed() => {} }
        }
    }
    pub(crate) fn new(app: Arc<App>, cache: Cache) -> Self {
        Self {
            app,
            cache,
            state: Mutex::default(),
        }
    }
    pub(crate) async fn tick(
        &self,
        settings: &Settings,
        now: DateTime<Utc>,
    ) -> Result<TimerTick, Error> {
        let now_ms = now.timestamp_millis();
        let fresh_ms = settings.server.freshness_secs as i64 * 1000;
        let coalesce = settings.server.coalescing_ms as i64;
        let mut state = self.state.lock().await;
        // A settings change or a new build runs every answer computed
        // with something else, spread over the interval.
        let current = fingerprint(settings);
        if state.fingerprint.as_deref() != Some(current.as_str()) {
            let moved = self
                .cache
                .reschedule_fingerprint(current.clone(), now_ms, fresh_ms)
                .await
                .map_err(Error::cause("cannot reschedule changed answers"))?;
            if moved > 0 {
                tracing::info!(target: "patchula_server", repositories = moved,
                    "operator settings or the build changed; repositories run spread over the interval");
            }
            state.fingerprint = Some(current);
        }
        // What nothing has settled yet starts spread over the interval.
        self.cache
            .spread_unsettled(now_ms, fresh_ms)
            .await
            .map_err(Error::cause("cannot spread unsettled repositories"))?;
        let mut tick = TimerTick {
            due: self
                .cache
                .enqueue_due(now_ms, coalesce, fresh_ms)
                .await
                .map_err(Error::cause("cannot queue due repositories"))?,
            ..TimerTick::default()
        };
        let listed = state
            .installations
            .as_ref()
            .is_some_and(|(_, at)| now_ms - at < fresh_ms);
        if !listed {
            let ids: Vec<u64> = self
                .app
                .installations()
                .await
                .map_err(Error::cause("installation listing failed"))?
                .into_iter()
                .filter(|id| settings.installation_allowed(*id))
                .collect();
            state.installations = Some((ids, now_ms));
        }
        let ids = state
            .installations
            .as_ref()
            .map(|(ids, _)| ids.clone())
            .unwrap_or_default();
        let mut discover = Vec::new();
        for id in ids {
            let next = match state.discovery.get(&id) {
                Some(next) => *next,
                None => {
                    let settled = self
                        .cache
                        .settled_count(id)
                        .await
                        .map_err(Error::cause("cannot count settled repositories"))?;
                    if settled == 0 {
                        now_ms
                    } else {
                        let offset =
                            patchula_config::fnv(&[&id.to_le_bytes()]) % fresh_ms.max(1) as u64;
                        now_ms + offset as i64
                    }
                }
            };
            if next <= now_ms {
                discover.push(Work::new(id, String::new()));
                state.discovery.insert(id, now_ms + fresh_ms);
            } else {
                state.discovery.insert(id, next);
            }
        }
        if !discover.is_empty() {
            tick.discovered = discover.len();
            self.cache
                .enqueue(None, discover, [Cause::Discovery], now_ms, coalesce)
                .await
                .map_err(Error::cause("cannot queue discovery"))?;
        }
        let overdue = self
            .cache
            .overdue_watches(now_ms, fresh_ms)
            .await
            .map_err(Error::cause("cannot read overdue watch rows"))?;
        let mut stale = Vec::new();
        for (watch, readers) in overdue {
            if state
                .stale
                .get(&watch)
                .is_some_and(|at| now_ms - at < fresh_ms)
            {
                continue;
            }
            state.stale.insert(watch, now_ms);
            stale.extend(readers);
        }
        stale.sort();
        stale.dedup();
        tick.stale = stale.len();
        for (installation, repo) in stale {
            self.cache
                .enqueue(
                    None,
                    vec![Work::new(installation, repo)],
                    [Cause::StaleStore],
                    now_ms,
                    coalesce,
                )
                .await
                .map_err(Error::cause("cannot queue stale repositories"))?;
        }
        if tick.stale > 0 {
            tracing::warn!(target: "patchula_server", repositories = tick.stale,
                "the poller is an interval behind; repositories that read its rows run in full");
        }
        Ok(tick)
    }
}
/// How often the maintenance task prunes watch rows without dependents and
/// logs the watch and input tables' size.
const WATCH_PASS: Duration = Duration::from_secs(3600);
/// Prunes the watch rows that have had no dependents for a week, then logs
/// the unique watch rows by kind, the input rows and the dependents per
/// watch row.
async fn watch_pass(cache: &Cache) {
    match cache.prune_watch(now().timestamp_millis()).await {
        Ok(pruned) => {
            tracing::debug!(target: "patchula_server", pruned, "watch rows without dependents pruned");
        }
        Err(error) => {
            tracing::warn!(target: "patchula_server", error_kind = error.kind(), "cannot prune watch rows");
        }
    }
    match cache.watch_summary().await {
        Ok(summary) => {
            let watched: BTreeMap<&str, u64> = summary
                .watched
                .iter()
                .map(|(kind, count)| (kind.name(), *count))
                .collect();
            tracing::info!(target: "patchula_server", watched = ?watched, inputs = summary.inputs,
                dependents_max = summary.dependents_max, dependents_p50 = summary.dependents_p50,
                dependents_p90 = summary.dependents_p90, "watch and input rows");
        }
        Err(error) => {
            tracing::warn!(target: "patchula_server", error_kind = error.kind(), "cannot summarize watch rows");
        }
    }
}
/// Whether a queued item runs: anything but a check event does, and a
/// check event does when the repository's settled answer reads checks
/// (auto-merge, a batch's green proofs) and one of its PRs is the Count's.
/// A repository whose write receipts hold a PR of his answers from their
/// PR numbers; any other reads each PR.
async fn check_candidate(
    cache: &Cache,
    client: &Client,
    claim: &Claim,
    bot: &str,
) -> Result<bool, Error> {
    let Some(numbers) = claim.check_prs() else {
        return Ok(true);
    };
    let work = &claim.work;
    let settled = cache
        .settled(work.installation, &work.repo)
        .await
        .map_err(Error::cause("check-event settled row unreadable"))?;
    if settled.is_some_and(|row| row.configured.is_some() && !row.reads_checks) {
        return Ok(false);
    }
    let numbers = &numbers;
    let receipted = patchula_update::receipted_pulls(cache, &work.repo, bot)
        .await
        .map_err(Error::cause("check-event receipts unreadable"))?;
    if let Some(receipted) = receipted {
        return Ok(numbers.iter().any(|number| receipted.contains(number)));
    }
    for number in numbers {
        let pr = match client
            .get_fresh::<patchula_github::model::PullRequest>(&format!(
                "repos/{}/pulls/{number}",
                work.repo
            ))
            .await
        {
            Ok(pr) => pr,
            Err(patchula_github::Error::Status(404)) => continue,
            Err(_) => return Err(Error::new("check-event PR ownership lookup failed")),
        };
        if patchula_update::pull_requests::owned_pr(&pr, bot, &work.repo) {
            return Ok(true);
        }
    }
    Ok(false)
}
/// What a settled answer was computed with besides the repository: the
/// build and the operator settings, less the queue's own mechanics.
fn fingerprint(settings: &Settings) -> String {
    use sha2::Digest;
    let mut value = serde_json::to_value(settings).unwrap_or_default();
    if let Some(server) = value.get_mut("server").and_then(|s| s.as_object_mut()) {
        for key in [
            "freshnessSecs",
            "windowSpreadSecs",
            "coalescingMs",
            "batchSize",
            "workers",
            "triggers",
        ] {
            server.remove(key);
        }
    }
    let digest = sha2::Sha256::digest(format!("{}\n{value}", env!("CARGO_PKG_VERSION")).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}
/// The server's wall clock.
fn now() -> DateTime<Utc> {
    patchula_cache::clock::now().into()
}
async fn signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(feature = "testing")]
mod differential;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(test)]
mod tests;
