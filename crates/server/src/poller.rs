//! The poller: re-reads each watched catalog, OSV query and digest once
//! for the whole fleet, at the bound its dependents' runs promise, so runs
//! and quiet checks serve them from the store. Public rows are read by an engine
//! with no registry entries and no GitHub token; a scoped row by an engine
//! of its own installation, built from the same key as that installation's
//! batch engine but never the batch's slot. See `internals/scheduler.md`.
use crate::reload::Reload;
use crate::runtime::{EngineKey, Error, engine_key};
use chrono::{DateTime, Utc};
use patchula_cache::{
    Cache,
    watch::{Due, Kind, Poll, parse_scope},
};
use patchula_config::settings::Settings;
use patchula_engine::Engine;
use patchula_github::app::App;
use patchula_http::Transport;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, watch};

/// How often the poller looks for due rows when the last look found
/// fewer than a batch.
pub(crate) const TICK: Duration = Duration::from_secs(10);
/// Due rows read and polled at once.
pub(crate) const BATCH: usize = 1000;

/// What one tick polled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tick {
    /// Rows polled, by kind.
    pub polls: BTreeMap<Kind, usize>,
    /// Rows polled, by kind and source.
    pub sources: BTreeMap<(Kind, String), usize>,
    /// Rows whose content changed.
    pub changed: usize,
    /// Repositories those changes queued.
    pub woken: usize,
    /// Rows whose read failed.
    pub failed: usize,
    /// Rows left to the runs that list them.
    pub deferred: usize,
    /// Due rows the tick read; a full batch means more may be due.
    pub due: usize,
}
impl Tick {
    pub(crate) fn add(&mut self, other: &Tick) {
        for (kind, count) in &other.polls {
            *self.polls.entry(*kind).or_default() += count;
        }
        for (key, count) in &other.sources {
            *self.sources.entry(key.clone()).or_default() += count;
        }
        self.changed += other.changed;
        self.woken += other.woken;
        self.failed += other.failed;
        self.deferred += other.deferred;
        self.due += other.due;
    }
}

/// The poller's engines, built on first use and rebuilt when the settings
/// they came from change.
pub(crate) struct Poller {
    app: Arc<App>,
    transport: Arc<dyn Transport>,
    cache: Cache,
    /// The public engine and the `http` settings it was built from.
    public: Mutex<Option<(patchula_config::settings::Http, Arc<Engine>)>>,
    /// Each installation's polling engine, with its key.
    installations: Mutex<BTreeMap<u64, (EngineKey, Arc<Engine>)>>,
}

impl Poller {
    pub(crate) fn new(app: Arc<App>, transport: Arc<dyn Transport>, cache: Cache) -> Self {
        Self {
            app,
            transport,
            cache,
            public: Mutex::new(None),
            installations: Mutex::new(BTreeMap::new()),
        }
    }

    /// Polls until `stop`, a tick at a time. A cache failure ends it with
    /// an error, which stops the server as a worker's does.
    pub(crate) async fn run(
        self: Arc<Self>,
        settings: Reload,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), Error> {
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            let tick = self.tick(&settings.current(), now()).await?;
            if tick.due < BATCH {
                tokio::select! { _ = tokio::time::sleep(TICK) => {}, _ = stop.changed() => {} }
            }
        }
    }

    /// Polls one batch of the rows due at `now`, oldest due first.
    pub(crate) async fn tick(
        &self,
        settings: &Settings,
        now: DateTime<Utc>,
    ) -> Result<Tick, Error> {
        let due = self
            .cache
            .due_watches(now.timestamp_millis(), BATCH)
            .await
            .map_err(Error::cause("cannot read due watch rows"))?;
        let mut tick = Tick {
            due: due.len(),
            ..Tick::default()
        };
        if due.is_empty() {
            return Ok(tick);
        }
        let mut groups: BTreeMap<(Kind, String), Vec<Due>> = BTreeMap::new();
        for row in due {
            groups
                .entry((row.kind, row.scope.clone()))
                .or_default()
                .push(row);
        }
        let mut results = Vec::new();
        for ((kind, scope), rows) in groups {
            let keys: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
            let polls = self.poll(settings, kind, &scope, &rows, &keys, now).await;
            for (row, poll) in rows.iter().zip(polls) {
                match poll {
                    Poll::Deferred => tick.deferred += 1,
                    _ => {
                        *tick.polls.entry(kind).or_default() += 1;
                        *tick.sources.entry((kind, row.source.clone())).or_default() += 1;
                    }
                }
                results.push((row.id, poll));
            }
        }
        let polled = self
            .cache
            .polled(
                results,
                now.timestamp_millis(),
                settings.server.coalescing_ms as i64,
            )
            .await
            .map_err(Error::cause("cannot record polls"))?;
        tick.changed = polled.changed;
        tick.woken = polled.woken;
        tick.failed = polled.failed;
        let polls: BTreeMap<&str, usize> = tick
            .polls
            .iter()
            .map(|(kind, count)| (kind.name(), *count))
            .collect();
        tracing::debug!(target: "patchula_server", polls = ?polls, changed = tick.changed,
            failed = tick.failed, deferred = tick.deferred, "watch rows polled");
        Ok(tick)
    }

    /// Polls `keys`, rows of `kind` under `scope`, through the engine that
    /// may read them; every row is deferred when none may.
    async fn poll(
        &self,
        settings: &Settings,
        kind: Kind,
        scope: &str,
        rows: &[Due],
        keys: &[String],
        now: DateTime<Utc>,
    ) -> Vec<Poll> {
        let deferred = || vec![Poll::Deferred; keys.len()];
        let public = scope.is_empty();
        let engine = if public {
            self.public_engine(settings).await
        } else {
            // A scoped row is read only by its own installation's engine,
            // and only while that engine still reads under the row's scope:
            // rotated or removed registry entries leave it to the runs.
            match parse_scope(scope) {
                Some((installation, digest)) if settings.installation_allowed(installation) => self
                    .installation_engine(settings, installation)
                    .await
                    .filter(|engine| engine.input_scope() == digest),
                _ => None,
            }
        };
        let Some(engine) = engine else {
            return deferred();
        };
        let polled = match kind {
            Kind::Catalog => {
                // A mise listing is made for a repository that reads it.
                // Only a mise row can need one, so no other row reads them.
                let installation = parse_scope(scope).map(|(installation, _)| installation);
                let mut dependents = Vec::with_capacity(rows.len());
                for row in rows {
                    let found = match installation {
                        Some(installation) if row.source == "mise" => self
                            .cache
                            .watch_dependents(row.id, installation)
                            .await
                            .unwrap_or_else(|error| {
                                tracing::warn!(target: "patchula_server", %error,
                                    "cannot read a mise row's dependents; it is left to the runs");
                                Vec::new()
                            }),
                        _ => Vec::new(),
                    };
                    dependents.push(found);
                }
                engine.poll_catalogs(keys, &dependents, public, now).await
            }
            Kind::Advisory => engine.poll_advisories(keys, public).await,
            Kind::Ref | Kind::Tag | Kind::Image => engine.poll_digests(kind, keys, public).await,
        };
        polled.unwrap_or_else(|error| {
            tracing::warn!(target: "patchula_server", kind = kind.name(), %error, "a poll failed");
            vec![Poll::Failed; keys.len()]
        })
    }

    /// The public engine for `settings`, built or rebuilt as needed.
    async fn public_engine(&self, settings: &Settings) -> Option<Arc<Engine>> {
        let mut public = self.public.lock().await;
        if let Some((http, engine)) = public.as_ref()
            && *http == settings.http
        {
            return Some(engine.clone());
        }
        match Engine::public_poller(settings, self.cache.clone(), self.transport.clone()).await {
            Ok(engine) => {
                let engine = Arc::new(engine);
                *public = Some((settings.http.clone(), engine.clone()));
                Some(engine)
            }
            Err(error) => {
                tracing::error!(target: "patchula_server", %error, "cannot create the public poller");
                None
            }
        }
    }

    /// Installation `id`'s polling engine for `settings`: built from the
    /// same key as its batch engine, so it reads under the same scope.
    async fn installation_engine(&self, settings: &Settings, id: u64) -> Option<Arc<Engine>> {
        let key = engine_key(id, settings);
        let mut installations = self.installations.lock().await;
        if let Some((built, engine)) = installations.get(&id)
            && *built == key
        {
            return Some(engine.clone());
        }
        match Engine::from_settings(
            settings,
            key.1.clone(),
            patchula_engine::Auth::Credentials(self.app.installation(id)),
            1,
            Default::default(),
            self.cache.clone(),
            self.transport.clone(),
        )
        .await
        {
            Ok(engine) => {
                let engine = Arc::new(engine);
                installations.insert(id, (key, engine.clone()));
                Some(engine)
            }
            Err(error) => {
                tracing::error!(target: "patchula_server", installation = id, %error,
                    "cannot create an installation's poller");
                None
            }
        }
    }
}

/// The server's wall clock.
fn now() -> DateTime<Utc> {
    patchula_cache::clock::now().into()
}
