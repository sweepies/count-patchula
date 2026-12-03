//! The server runtime as a simulation drives it: the same engines, queue,
//! webhook router, sweep and worker turn `serve` runs, minus the listener,
//! the timers and the readiness probe, so a test decides when the sweep
//! fires and when the queue drains. Only the `testing` feature builds it,
//! and only the crate's own dev-dependency enables that.
use super::*;

/// One batch a worker turn ran: what it claimed, why, and the virtual time
/// it took on Tokio's clock.
#[derive(Clone, Debug)]
pub struct BatchRun {
    /// The claimed work; a discovery row has an empty `repo`.
    pub work: Vec<Work>,
    /// The claims, with their causes and classes.
    pub claims: Vec<Claim>,
    /// The merged attribution of the claims.
    pub attribution: Attribution,
    /// Tokio time the batch took, which a paused clock advances only by
    /// the latency a fake charges.
    pub elapsed: Duration,
    /// Whether the batch returned an error, or a repository failed in it.
    pub failed: bool,
}

/// Wraps the server's own [`Engines`] and notes every batch it runs.
struct Recording {
    inner: Arc<Engines>,
    batches: std::sync::Mutex<Vec<BatchRun>>,
    settled: std::sync::Mutex<Vec<patchula_cache::watch::Settled>>,
}
impl Batch for Recording {
    fn run<'a>(
        &'a self,
        claims: &'a [Claim],
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<BatchOutcome, Error>> {
        Box::pin(async move {
            let started = tokio::time::Instant::now();
            let result = self.inner.run(claims, settings).await;
            let failed = result.as_ref().map_or(true, BatchOutcome::failed);
            let mut attribution = Attribution::default();
            for claim in claims {
                attribution.merge(&claim.attribution);
            }
            self.batches.lock().expect("batch log").push(BatchRun {
                work: claims.iter().map(|c| c.work.clone()).collect(),
                claims: claims.to_vec(),
                attribution,
                elapsed: started.elapsed(),
                failed,
            });
            result
        })
    }
    fn record<'a>(&'a self, job: RecordJob) -> BoxFuture<'a, ()> {
        self.inner.record(job)
    }
    fn drain_records(&self) -> BoxFuture<'_, ()> {
        self.inner.drain_records()
    }
    fn settled(&self, settled: &[patchula_cache::watch::Settled]) {
        self.settled
            .lock()
            .expect("settle log")
            .extend_from_slice(settled);
    }
    fn replay_settled<'a>(
        &'a self,
        id: u64,
        settled: Vec<String>,
        at: DateTime<Utc>,
        settings: &'a Settings,
    ) -> BoxFuture<'a, ()> {
        self.inner.replay_settled(id, settled, at, settings)
    }
}

pub use super::differential::{Collect, checked as differentials, enable as enable_differential};
pub use crate::poller::Tick;
pub use crate::probe::ProbeTick;

/// A server over `transport` and `cache`, acting as `app`.
pub struct Server {
    runner: Arc<Recording>,
    router: Router,
    cache: Cache,
    app: Arc<App>,
    poller: crate::poller::Poller,
    prober: crate::probe::Prober,
}

impl Server {
    /// Wires the server as `serve` does: the batch engines, and the webhook
    /// router with the App's installation resolver, the re-check
    /// acknowledger and the visibility reader.
    pub fn new(
        app: Arc<App>,
        transport: Arc<dyn Transport>,
        cache: Cache,
        bot_login: &str,
        webhook_secret: Vec<u8>,
        settings: Settings,
    ) -> Self {
        let poller = crate::poller::Poller::new(app.clone(), transport.clone(), cache.clone());
        let prober = crate::probe::Prober::new(
            app.clone(),
            transport.clone(),
            cache.clone(),
            bot_login.into(),
        );
        let engines = Arc::new(Engines {
            app: app.clone(),
            transport,
            cache: cache.clone(),
            engines: Mutex::new(BTreeMap::new()),
            writers: Default::default(),
            repositories: Default::default(),
            pulls: Default::default(),
            records: Arc::new(tokio::sync::Semaphore::new(RECORD_PERMITS as usize)),
            record_tasks: Mutex::new(JoinSet::new()),
            recheck: None,
            bot_login: bot_login.into(),
            derived_url: None,
            signs_in: false,
        });
        let webhook = Webhook::new(
            cache.clone(),
            Reload::new(settings),
            bot_login.into(),
            webhook_secret,
        )
        .with_app(app.clone())
        .with_acknowledger(engines.clone())
        .with_visibility(engines.clone());
        Self {
            runner: Arc::new(Recording {
                inner: engines,
                batches: Default::default(),
                settled: Default::default(),
            }),
            router: router(webhook, Arc::new(AtomicBool::new(true))),
            cache,
            app,
            poller,
            prober,
        }
    }

    /// Runs one probe tick at the current clock, as the prober's task
    /// would, and returns what it did.
    pub async fn probe(&self, settings: &Settings) -> Result<ProbeTick, Error> {
        self.prober.tick(settings, now()).await
    }

    /// Runs the poller's ticks until no watch row is due at the current
    /// clock, and returns what they polled.
    pub async fn poll(&self, settings: &Settings) -> Result<Tick, Error> {
        let mut total = Tick::default();
        loop {
            let tick = self.poller.tick(settings, now()).await?;
            total.add(&tick);
            if tick.due < crate::poller::BATCH {
                return Ok(total);
            }
        }
    }

    /// The server's cache.
    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    /// What every claim finished so far settled, oldest first, taken.
    pub fn take_settled(&self) -> Vec<patchula_cache::watch::Settled> {
        std::mem::take(&mut *self.runner.settled.lock().expect("settle log"))
    }

    /// Queues the sweep the way the maintenance task does when `sweepCron`
    /// comes due: one discovery row per allowed installation the App lists.
    pub async fn sweep(&self, settings: &Settings) -> Result<(), Error> {
        let ids: Vec<u64> = self
            .app
            .installations()
            .await
            .map_err(Error::cause("installation listing failed"))?
            .into_iter()
            .filter(|id| settings.installation_allowed(*id))
            .collect();
        enqueue_sweep(&self.cache, &ids, settings).await
    }

    /// Posts a webhook delivery through the real router and returns its
    /// status. The request must carry a valid `X-Hub-Signature-256`.
    pub async fn deliver(&self, request: axum::http::Request<axum::body::Body>) -> StatusCode {
        use tower::ServiceExt;
        self.router
            .clone()
            .oneshot(request)
            .await
            .map_or(StatusCode::INTERNAL_SERVER_ERROR, |response| {
                response.status()
            })
    }

    /// Runs worker turns until nothing is available to claim at the
    /// current clock, then waits out the public records they spawned, and
    /// returns the batches that ran.
    pub async fn drain(&self, settings: &Settings) -> Result<Vec<BatchRun>, Error> {
        while work_once(&self.cache, settings, self.runner.as_ref()).await? {}
        self.runner.drain_records().await;
        Ok(std::mem::take(
            &mut *self.runner.batches.lock().expect("batch log"),
        ))
    }
}

/// When `sweepCron` next fires after `now`; `None` when it never does.
pub fn sweep_after(settings: &Settings, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    super::sweep_after(settings, now)
}
