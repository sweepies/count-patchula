//! Batch-shared SQLite cache with bounded parallel readers and one writer.
#![forbid(unsafe_code)]

#[cfg(test)]
#[path = "../build_support.rs"]
mod build_support;
pub mod clock;
mod codec;
pub mod installations;
pub mod queue;
pub mod repositories;
mod store;
pub mod watch;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use store::Store;
use tokio::sync::{mpsc, oneshot};

/// The newest database schema this build reads and writes. A database at a
/// higher schema is rejected with [`Error::FutureSchema`].
pub const SCHEMA: usize = store::MIGRATIONS.len();

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cache database operation failed")]
    Database(#[from] rusqlite::Error),
    #[error("cache I/O failed")]
    Io(#[from] std::io::Error),
    #[error("cache serialization failed")]
    Serialization(#[from] serde_json::Error),
    #[error("cache binary serialization failed")]
    Binary(#[from] postcard::Error),
    #[error("cache worker is unavailable")]
    Worker,
    #[error("cache URL must be absolute HTTP(S) without credentials")]
    Url,
    #[error("cache schema {0} is newer than supported schema {SCHEMA}")]
    FutureSchema(i64),
    #[error("cache integrity check failed")]
    Corrupt,
    #[error("release page anchor is not in cached history")]
    ReleaseAnchor,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Stable diagnostics without SQLite messages, paths or serialized contents.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Database(error) => match error.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    "cache-busy"
                }
                _ => "cache-database",
            },
            Self::Io(_) => "cache-io",
            Self::Serialization(_) => "cache-serialization",
            Self::Binary(_) => "cache-binary-serialization",
            Self::Worker => "cache-worker-unavailable",
            Self::Url => "cache-url",
            Self::FutureSchema(_) => "cache-future-schema",
            Self::Corrupt => "cache-corrupt",
            Self::ReleaseAnchor => "cache-release-anchor",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Budget for compressed HTTP bodies, not release/extraction data or SQLite pages.
    pub http_body_budget: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            http_body_budget: 256 * 1024 * 1024,
        }
    }
}

/// Canonical method, URL and vary-relevant request headers. Credentials must be
/// represented by a one-way namespace digest, never raw Authorization values.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct HttpKey {
    method: String,
    url: String,
    headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    representation: Option<String>,
    /// The operator registry entry whose credentials fetched this response,
    /// by name. Responses read with credentials are never shared with reads
    /// without them, or with another entry's.
    #[serde(skip_serializing_if = "Option::is_none")]
    credential: Option<String>,
}

impl HttpKey {
    pub fn new(method: &str, url: &str, headers: BTreeMap<String, String>) -> Result<Self> {
        let mut url = url::Url::parse(url).map_err(|_| Error::Url)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(Error::Url);
        }
        url.set_fragment(None);
        Ok(Self {
            representation: None,
            credential: None,
            method: method.to_ascii_uppercase(),
            url: url.into(),
            headers: headers
                .into_iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
                .collect(),
        })
    }

    fn encoded(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    /// Local derived format/version, never sent as an upstream request header.
    pub fn representation(mut self, format: &str) -> Self {
        self.representation = Some(format.into());
        self
    }

    /// Scope the key to an operator registry entry, by its name, never its secret.
    pub fn credential(mut self, id: &str) -> Self {
        self.credential = Some(id.into());
        self
    }
}

/// Timestamps are UTC Unix seconds; expiry is a hint, validators remain useful
/// after expiry. Evicted bodies are misses and never generate conditional GETs.
/// The body is a shared buffer, so the response it was read into and the
/// entry it is stored from hold one copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpEntry {
    pub status: u16,
    pub body: bytes::Bytes,
    pub meta: HttpMeta,
}

/// What a `304 Not Modified` refreshes: an entry's validators, replay
/// headers and freshness, never its status or body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpMeta {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub fetched_at: i64,
    pub expires_at: Option<i64>,
    pub cache_control: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// Stable upstream identity (tag, release ID, or version); not semver-sorted.
    pub version: String,
    pub published_at: Option<String>,
    pub digest: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseList {
    pub newest: Option<String>,
    pub releases: Vec<Release>,
}

/// The scope of state kept per repository: one entry per `owner/name`.
#[derive(serde::Serialize)]
pub struct RepositoryScope {
    /// The repository the state is about.
    pub repository: String,
}

/// A value the Count keeps between runs, under its own namespace.
pub trait State: serde::Serialize + serde::de::DeserializeOwned {
    /// Names the stored shape. Never reused for a different shape.
    const NAMESPACE: &'static str;
    /// Bump when the stored shape or its meaning changes. For a
    /// code-versioned value, this names the code that derives it instead.
    const VERSION: u32;
    /// Whether the value is derived from an immutable input by this
    /// build's code (decoding, validation, extraction semantics), so
    /// `VERSION` names that code: the row in `tests/state-versions.tsv`
    /// hashes the sources the derivation reads, and the owning crate's
    /// parity test fails on a change until the version is bumped. The
    /// locked versions of the crates the row lists key the entry too, so a
    /// bump of one misses it with no version bump. Entries survive
    /// releases whose derivation code and dependencies did not change.
    const CODE_VERSIONED: bool = false;
    /// Whether the value is kept zstd-compressed: serialized through the
    /// encoder, so a write never holds the whole serialized document, and
    /// decompressed whole on read, where parsing a slice is much faster
    /// than parsing through the decoder. For values that can be
    /// large, such as the catalog view of an image with hundreds of
    /// thousands of tags.
    const COMPRESSED: bool = false;
    /// Whether the value is kept as postcard instead of JSON: much faster
    /// to read and write for a large value. Postcard is not
    /// self-describing, so a binary state is code-versioned and its row in
    /// `tests/state-versions.tsv` lists `crates/cache/src/codec.rs` and
    /// `postcard`: a change to its shape or encoding misses instead of
    /// decoding wrong.
    const BINARY: bool = false;
    /// What one entry is about: a small serializable struct with named fields.
    type Scope: serde::Serialize;
}

/// Whether a name — a `State::NAMESPACE` or a derived representation's name —
/// is nonempty and leaves `@` and `~` to the key: `@v` starts the version and
/// `~` the dependency fingerprint.
pub const fn plain(name: &str) -> bool {
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' || bytes[i] == b'~' {
            return false;
        }
        i += 1;
    }
    !bytes.is_empty()
}

// `STATE_ROWS` and `DERIVED_ROWS`: each row of `tests/state-versions.tsv`
// and `tests/derived-versions.tsv` as `(name, version, fingerprint)`, from
// the build script. The fingerprint covers the locked versions the row
// lists (`None` when it lists none); the version is the row's, which the
// parity guard holds equal to the code's.
include!(concat!(env!("OUT_DIR"), "/fingerprints.rs"));

/// The fingerprint `rows` give `name`: `None` for a name with no row or a
/// row listing no crates.
fn fingerprint(rows: &[(&str, u32, Option<&'static str>)], name: &str) -> Option<&'static str> {
    rows.iter()
        .find(|(row, _, _)| *row == name)
        .and_then(|(_, _, fingerprint)| *fingerprint)
}

/// Each tabled name and the one key this build reads it under, as the JSON
/// array of `[name, key]` pairs the open-time prune joins against.
fn current_keys(rows: &[(&str, u32, Option<&str>)]) -> String {
    let keys: Vec<(&str, String)> = rows
        .iter()
        .map(|(name, version, fingerprint)| (*name, versioned(name, *version, *fingerprint)))
        .collect();
    serde_json::to_string(&keys).expect("names and keys serialize")
}

/// `name@v{version}`, then `~{fingerprint}` when the name's row lists
/// locked crates: a bump of one misses the key with no version bump. `~`
/// rather than `+`, which migration 014 deletes on sight.
fn versioned(name: &str, version: u32, fingerprint: Option<&str>) -> String {
    match fingerprint {
        Some(fingerprint) => format!("{name}@v{version}~{fingerprint}"),
        None => format!("{name}@v{version}"),
    }
}

/// The `namespace` column of a state row: the shape's name and version —
/// the deriving code's version for a code-versioned state, with its
/// dependency fingerprint.
fn state_namespace<T: State>() -> String {
    const {
        assert!(
            plain(T::NAMESPACE),
            "a state namespace is nonempty and has no @ or ~"
        );
        assert!(
            !T::BINARY || T::CODE_VERSIONED,
            "a binary state is code-versioned, so its row versions its shape"
        );
    };
    let fingerprint = if T::CODE_VERSIONED {
        fingerprint(STATE_ROWS, T::NAMESPACE)
    } else {
        None
    };
    versioned(T::NAMESPACE, T::VERSION, fingerprint)
}

/// The cache `representation` for a locally derived body:
/// `"{name}@v{version}"`, with `~{fingerprint}` when its row in
/// `tests/derived-versions.tsv` lists locked crates.
pub fn representation(name: &str, version: u32) -> String {
    debug_assert!(plain(name), "a representation name has no @ or ~");
    versioned(name, version, fingerprint(DERIVED_ROWS, name))
}

type Job = Box<dyn FnOnce(&mut Store) + Send>;

/// Clone once per caller/task; a bounded queue prevents unlimited pending work.
#[derive(Clone)]
pub struct Cache {
    workspace_dir: Option<std::path::PathBuf>,
    jobs: mpsc::Sender<Job>,
    readers: Arc<Vec<mpsc::Sender<Job>>>,
    next_reader: Arc<AtomicUsize>,
    /// Whether reads may use the reader connections. Cleared for good once the
    /// store is found corrupt or falls back to memory: a rebuild moves the old
    /// file aside, and the readers still hold it open, so after that only the
    /// writer's connection sees the live database.
    readers_valid: Arc<AtomicBool>,
    touches: Arc<Mutex<HashSet<String>>>,
    opened: Arc<Opened>,
}

/// What opening the cache found: where the cache came from, what opening it
/// dropped, and what is left. Its `Display` is the one-line summary a run
/// starts with, so an operator knows early whether to expect a cold run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    pub origin: Origin,
    /// Each tabled name this build keys differently from the build that
    /// wrote its entries — a new version or locked dependency — with the
    /// number of entries dropped under it.
    pub superseded: BTreeMap<String, u64>,
    /// HTTP responses evicted to fit the budget, such as after it was lowered.
    pub evicted: u64,
    /// HTTP responses kept.
    pub responses: u64,
    /// Compressed bytes of the kept HTTP bodies.
    pub bytes: u64,
    /// State values and release lists kept.
    pub values: u64,
    /// Seconds since the cache was last opened; `None` when it never was
    /// by a build that records it.
    pub idle: Option<u64>,
}

/// Where an opened cache came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A database file a previous run left.
    Existing,
    /// No database file yet: a first run, or a CI cache that was not restored.
    Created,
    /// The database was corrupt, moved aside, and started again empty.
    Rebuilt,
    /// In memory only: asked for, or the file could not be used at all.
    Memory,
}

impl Opened {
    /// Whether nothing useful was kept: every lookup goes to the network.
    pub fn cold(&self) -> bool {
        self.origin != Origin::Existing || self.responses + self.values == 0
    }
}

impl std::fmt::Display for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dropped: u64 = self.superseded.values().sum();
        let kinds = self
            .superseded
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        match self.origin {
            Origin::Created => {
                return f.write_str("cold: there is no cache yet");
            }
            Origin::Rebuilt => {
                return f.write_str("cold: the cache was corrupt, starting fresh");
            }
            Origin::Memory => {
                return f.write_str("cold: the cache is in memory only and is not kept");
            }
            Origin::Existing => {}
        }
        if self.cold() {
            if dropped > 0 {
                write!(
                    f,
                    "cold: {} dropped ({kinds})",
                    plural(dropped, "outdated entry", "outdated entries"),
                )?;
            } else {
                f.write_str("cold: the cache is empty")?;
            }
        } else {
            write!(
                f,
                "{}: {} ({}) and {}",
                if dropped > 0 { "partly cold" } else { "warm" },
                plural(self.responses, "response", "responses"),
                size(self.bytes),
                plural(self.values, "stored value", "stored values"),
            )?;
            if let Some(idle) = self.idle {
                write!(f, ", last opened {}", ago(idle))?;
            }
            if dropped > 0 {
                write!(
                    f,
                    "; {} dropped ({kinds})",
                    plural(dropped, "outdated entry", "outdated entries"),
                )?;
            }
        }
        if self.evicted > 0 {
            write!(
                f,
                "; {} evicted to fit the size budget",
                plural(self.evicted, "response", "responses"),
            )?;
        }
        Ok(())
    }
}

fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Bytes in the largest binary unit that keeps one or more of them.
fn size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    match bytes {
        GIB.. => format!("{:.1} GiB", bytes as f64 / GIB as f64),
        MIB.. => format!("{:.1} MiB", bytes as f64 / MIB as f64),
        KIB.. => format!("{} KiB", bytes / KIB),
        _ => plural(bytes, "byte", "bytes"),
    }
}

/// Seconds as the largest whole unit ago: "just now" under a minute.
fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{} ago", plural(seconds / 60, "minute", "minutes")),
        3_600..86_400 => format!("{} ago", plural(seconds / 3_600, "hour", "hours")),
        _ => format!("{} ago", plural(seconds / 86_400, "day", "days")),
    }
}

impl Cache {
    pub async fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let path = path.as_ref().to_owned();
        let workspace_dir = (path != Path::new(":memory:")).then(|| {
            let absolute = if path.is_absolute() {
                path.clone()
            } else {
                std::env::current_dir().unwrap_or_default().join(&path)
            };
            absolute.with_file_name("worktrees")
        });
        let reader_path = path.clone();
        let touches = Arc::new(Mutex::new(HashSet::new()));
        let writer_touches = touches.clone();
        let readers_valid = Arc::new(AtomicBool::new(true));
        let (jobs, mut receiver) = mpsc::channel::<Job>(128);
        let (ready, initialized) = oneshot::channel();
        std::thread::Builder::new()
            .name("patchula-cache".into())
            .spawn(move || match Store::open(path, options) {
                Ok((mut store, opened)) => {
                    let persistent = store.conn.path().is_some_and(|path| !path.is_empty());
                    if ready.send(Ok((persistent, opened))).is_err() {
                        return;
                    }
                    while let Some(job) = receiver.blocking_recv() {
                        let touched =
                            std::mem::take(&mut *writer_touches.lock().expect("cache touches"));
                        if let Err(error) = store.touch(&touched) {
                            tracing::warn!(%error, "cache access accounting failed");
                        }
                        job(&mut store);
                    }
                    let touched =
                        std::mem::take(&mut *writer_touches.lock().expect("cache touches"));
                    let _ = store.touch(&touched);
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            })?;
        let (persistent, opened) = initialized.await.map_err(|_| Error::Worker)??;
        let mut readers = Vec::new();
        // Read-only WAL connections neither migrate nor quarantine. Errors are
        // retried on the writer, which remains the sole recovery coordinator.
        // In-memory/fallback databases use the writer's connection instead.
        if persistent && reader_path != Path::new(":memory:") && reader_path.exists() {
            for index in 0..4 {
                let path = reader_path.clone();
                let (sender, mut receiver) = mpsc::channel::<Job>(32);
                let (ready, initialized) = oneshot::channel();
                std::thread::Builder::new()
                    .name(format!("patchula-cache-read-{index}"))
                    .spawn(move || {
                        let mut store = match Store::reader(&path) {
                            Ok(store) => store,
                            Err(_) => {
                                let _ = ready.send(false);
                                return;
                            }
                        };
                        if ready.send(true).is_err() {
                            return;
                        }
                        while let Some(job) = receiver.blocking_recv() {
                            job(&mut store);
                        }
                    })?;
                if !initialized.await.map_err(|_| Error::Worker)? {
                    readers.clear();
                    break;
                }
                readers.push(sender);
            }
        }
        Ok(Self {
            workspace_dir,
            jobs,
            readers: Arc::new(readers),
            next_reader: Arc::new(AtomicUsize::new(0)),
            readers_valid,
            touches,
            opened: Arc::new(opened),
        })
    }

    /// What opening the cache found, for the summary a run starts with.
    pub fn opened(&self) -> &Opened {
        &self.opened
    }

    /// Opens a cache directory, creating it: `cache.sqlite` with `worktrees/`
    /// and the lockfile tool store, `tools/`, beside it, and `cache.lock`.
    pub async fn open_dir(dir: impl AsRef<Path>, options: Options) -> Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        // Commands in other checkouts share the directory; opening checks and
        // migrates the database, so one process opens it at a time.
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("cache.lock"))?;
        let _lock = tokio::task::spawn_blocking(move || lock.lock().map(|()| lock))
            .await
            .map_err(|_| Error::Worker)??;
        Self::open(dir.join("cache.sqlite"), options).await
    }

    /// Persistent tool checkouts: `worktrees/` beside the SQLite file.
    pub fn workspace_dir(&self) -> Option<&Path> {
        self.workspace_dir.as_deref()
    }

    async fn read<T: Send + 'static>(
        &self,
        operation: impl Fn(&mut Store) -> Result<T> + Send + Sync + 'static,
    ) -> Result<T> {
        let operation = Arc::new(operation);
        if !self.readers.is_empty() && self.readers_valid.load(Ordering::Relaxed) {
            let index = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
            let (reply, response) = oneshot::channel();
            let read = operation.clone();
            match Self::dispatch(
                &self.readers[index],
                Box::new(move |store| {
                    let _ = reply.send(read(store));
                }),
                response,
            )
            .await
            {
                Ok(value) => return Ok(value),
                Err(error) if store::is_corrupt(&error) => {
                    self.readers_valid.store(false, Ordering::Relaxed);
                }
                Err(error) => return Err(error),
            }
        }
        self.call(move |store| operation(store)).await
    }

    async fn call<T: Send + 'static>(
        &self,
        mut operation: impl FnMut(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (reply, response) = oneshot::channel();
        let readers_valid = self.readers_valid.clone();
        Self::dispatch(
            &self.jobs,
            Box::new(move |store| {
                let mut result = operation(store);
                if result.as_ref().is_err_and(store::is_corrupt) {
                    readers_valid.store(false, Ordering::Relaxed);
                    result = store.recover().and_then(|()| operation(store));
                }
                let _ = reply.send(result);
            }),
            response,
        )
        .await
    }

    /// Send `job` to a worker's channel and await its reply.
    ///
    /// Under `paused-clock` — the feature dev-dependencies of the crates
    /// whose tests pin run depth enable — the send and the reply wait run
    /// inside `tokio::task::spawn_blocking` instead. The workers are
    /// `std::thread`s the runtime does not count as work, so a plain
    /// `await` on the reply leaves Tokio's paused clock looking idle and
    /// free to auto-advance: whether a later request then lands before or
    /// after an earlier request's latency depends on real scheduling, and
    /// a measured wave slips either way. A blocking task on a
    /// current-thread runtime inhibits auto-advance, which holds the
    /// clock still until the reply arrives and keeps a run's depth exact.
    async fn dispatch<T: Send + 'static>(
        channel: &mpsc::Sender<Job>,
        job: Job,
        response: oneshot::Receiver<Result<T>>,
    ) -> Result<T> {
        #[cfg(feature = "paused-clock")]
        {
            let channel = channel.clone();
            tokio::task::spawn_blocking(move || -> Result<T> {
                channel.blocking_send(job).map_err(|_| Error::Worker)?;
                response.blocking_recv().map_err(|_| Error::Worker)?
            })
            .await
            .map_err(|_| Error::Worker)?
        }
        #[cfg(not(feature = "paused-clock"))]
        {
            channel.send(job).await.map_err(|_| Error::Worker)?;
            response.await.map_err(|_| Error::Worker)?
        }
    }

    pub async fn http_get(&self, key: &HttpKey) -> Result<Option<HttpEntry>> {
        let key = key.encoded()?;
        let read_key = key.clone();
        let result = self.read(move |store| store.http_get(&read_key)).await?;
        if result.is_some() {
            self.touches.lock().expect("cache touches").insert(key);
        }
        Ok(result)
    }

    pub async fn http_put(&self, key: &HttpKey, entry: HttpEntry) -> Result<()> {
        let key = key.encoded()?;
        self.call(move |store| store.http_put(&key, &entry)).await
    }

    /// `http_put` for every entry, in one write transaction.
    pub async fn http_put_many(&self, entries: &[(HttpKey, HttpEntry)]) -> Result<()> {
        let entries = entries
            .iter()
            .map(|(key, entry)| Ok((key.encoded()?, entry.clone())))
            .collect::<Result<Vec<_>>>()?;
        self.call(move |store| {
            let rows: Vec<(&str, &HttpEntry)> = entries
                .iter()
                .map(|(key, entry)| (key.as_str(), entry))
                .collect();
            store.http_put_many(&rows)
        })
        .await
    }

    /// A 304 changes metadata, never the compressed body. Avoid recompressing
    /// and rewriting large registry documents after conditional validation.
    pub async fn http_refresh(&self, key: &HttpKey, meta: HttpMeta) -> Result<()> {
        let key = key.encoded()?;
        self.call(move |store| store.http_refresh(&key, &meta))
            .await
    }

    pub async fn http_remove(&self, key: &HttpKey) -> Result<()> {
        let key = key.encoded()?;
        self.call(move |store| store.http_remove(&key)).await
    }

    /// Merge a newest-first page. Return true at the first item already present
    /// before this page, allowing the caller to stop pagination immediately.
    pub async fn merge_releases(
        &self,
        source: &str,
        package: &str,
        page: &[Release],
    ) -> Result<bool> {
        self.merge_release_page(source, package, page, None).await
    }

    /// `after` is the last inserted version from the preceding page of this
    /// refresh. None starts a refresh at the head, including a disjoint new page.
    pub async fn merge_release_page(
        &self,
        source: &str,
        package: &str,
        page: &[Release],
        after: Option<&str>,
    ) -> Result<bool> {
        let (source, package, page, after) = (
            source.to_owned(),
            package.to_owned(),
            page.to_vec(),
            after.map(str::to_owned),
        );
        self.call(move |store| store.merge_releases(&source, &package, &page, after.as_deref()))
            .await
    }

    pub async fn releases(&self, source: &str, package: &str) -> Result<ReleaseList> {
        let (source, package) = (source.to_owned(), package.to_owned());
        self.read(move |store| store.releases(&source, &package))
            .await
    }
    /// Read the refresh boundary without materializing the cached history.
    pub async fn release_head(&self, source: &str, package: &str) -> Result<Option<String>> {
        let (source, package) = (source.to_owned(), package.to_owned());
        self.read(move |store| store.release_head(&source, &package))
            .await
    }

    /// The value kept for `scope`, or None when there is none or it no longer
    /// decodes.
    pub async fn state<T: State + Send + 'static>(&self, scope: &T::Scope) -> Result<Option<T>> {
        let namespace = state_namespace::<T>();
        let scope = serde_json::to_string(scope)?;
        self.read(move |store| {
            let Some(bytes) = store.state(&namespace, &scope)? else {
                return Ok(None);
            };
            match codec::decode::<T>(&bytes) {
                Ok(value) => Ok(Some(value)),
                Err(_) => {
                    tracing::debug!(%namespace, "cache state does not decode; treating it as a miss");
                    Ok(None)
                }
            }
        })
        .await
    }

    /// Keep `value` for `scope`, replacing any earlier value.
    pub async fn set_state<T: State>(&self, scope: &T::Scope, value: &T) -> Result<()> {
        let namespace = state_namespace::<T>();
        let scope = serde_json::to_string(scope)?;
        let value = codec::encode(value)?;
        self.call(move |store| store.set_state(&namespace, &scope, &value))
            .await
    }

    /// Keep every `(scope, value)` pair, replacing earlier values, in one
    /// writer round trip and one transaction.
    pub async fn set_states<T: State>(&self, entries: &[(T::Scope, T)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let namespace = state_namespace::<T>();
        let rows = entries
            .iter()
            .map(|(scope, value)| Ok((serde_json::to_string(scope)?, codec::encode(value)?)))
            .collect::<Result<Vec<_>>>()?;
        self.call(move |store| store.set_states(&namespace, &rows))
            .await
    }

    /// Forget the value kept for `scope`.
    pub async fn clear_state<T: State>(&self, scope: &T::Scope) -> Result<()> {
        let namespace = state_namespace::<T>();
        let scope = serde_json::to_string(scope)?;
        self.call(move |store| store.clear_state(&namespace, &scope))
            .await
    }

    /// The scope and stored size in bytes of every state row of the state
    /// type `name`, in any version. Test builds only.
    #[cfg(feature = "testing")]
    pub async fn state_rows(&self, name: &str) -> Result<Vec<(String, i64)>> {
        let prefix = format!("{name}@");
        self.read(move |store| {
            let mut statement = store.conn.prepare(
                "SELECT scope, length(value) FROM state
                 WHERE substr(namespace, 1, length(?1)) = ?1 ORDER BY scope",
            )?;
            let rows = statement
                .query_map([&prefix], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
    }

    /// A separate cache at `path` holding a copy of this one's rows, minus
    /// every state row of the state types named in `dropped`. Writes to
    /// either never reach the other. Test builds only: the server's
    /// differential runs a shadow run against it. The caller removes the
    /// file once the copy is dropped.
    #[cfg(feature = "testing")]
    pub async fn copy_without(&self, path: &Path, dropped: &[&str]) -> Result<Cache> {
        let target = path.to_string_lossy().into_owned();
        self.call(move |store| {
            store.conn.execute("VACUUM INTO ?1", [&target])?;
            Ok(())
        })
        .await?;
        let copy = Cache::open(path, Options::default()).await?;
        // A namespace is the type's name, then `@` and its version: match
        // that prefix exactly, with no pattern characters to escape.
        let dropped: Vec<String> = dropped.iter().map(|name| format!("{name}@")).collect();
        copy.call(move |store| {
            for prefix in &dropped {
                store.conn.execute(
                    "DELETE FROM state WHERE substr(namespace, 1, length(?1)) = ?1",
                    [prefix],
                )?;
            }
            Ok(())
        })
        .await?;
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_fresh_cache_is_at_the_latest_schema() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let version = cache
            .call(|store| {
                Ok(store
                    .conn
                    .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?)
            })
            .await
            .unwrap();
        assert_eq!(version, store::MIGRATIONS.len() as i64);
    }

    /// Make a current cache look like one at schema `version`, so opening
    /// it replays the later migrations: 019's column, 018's indexes, 017's
    /// table, 016's counter and triggers and 015's column and index go
    /// first, since adding them again would fail.
    fn rewind(store: &Store, version: i64) -> Result<()> {
        if version < 20 {
            store
                .conn
                .execute_batch("DROP TABLE fleet_inputs; DROP TABLE fleet_watch;")?;
        }
        if version < 19 {
            store
                .conn
                .execute_batch("ALTER TABLE server_repositories DROP COLUMN private_at;")?;
        }
        if version < 18 {
            store.conn.execute_batch(
                "DROP INDEX server_deliveries_received_at; \
                 DROP INDEX server_installations_expires_at; DROP INDEX server_work_next;",
            )?;
        }
        if version < 17 {
            store.conn.execute_batch("DROP TABLE opened;")?;
        }
        if version < 16 {
            store.conn.execute_batch(
                "DROP TRIGGER http_bytes_insert; DROP TRIGGER http_bytes_delete; \
                 DROP TRIGGER http_bytes_update; DROP TABLE http_bytes;",
            )?;
        }
        if version < 15 {
            store.conn.execute_batch(
                "DROP INDEX http_representation; ALTER TABLE http DROP COLUMN representation;",
            )?;
        }
        store.conn.pragma_update(None, "user_version", version)?;
        Ok(())
    }

    /// Migration 019 counts a repository stored private as private from the
    /// migration on, and a public one as having no private evidence.
    #[tokio::test]
    async fn migration_019_dates_private_repositories() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        cache
            .call(|store| {
                rewind(store, 18)?;
                store.conn.execute_batch(
                    "INSERT INTO server_repositories (repo,installation,private) \
                     VALUES ('acme/hidden',1,1),('acme/shown',1,0);",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        drop(cache);
        let before = repositories::now_ms();
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        let dates = cache
            .read(|store| {
                let mut statement = store
                    .conn
                    .prepare("SELECT private_at FROM server_repositories ORDER BY repo")?;
                let rows = statement.query_map([], |row| row.get::<_, i64>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap();
        assert!(dates[0] >= before / 1000 * 1000, "{dates:?}");
        assert_eq!(dates[1], 0);
    }

    /// A compressed state type's row is zstd, much smaller than its JSON,
    /// and reads back whole; every other type's row stays plain JSON.
    #[tokio::test]
    async fn compressed_state_is_kept_through_zstd() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Tags(Vec<String>);
        #[derive(Serialize, Deserialize)]
        struct Plain(u32);
        #[derive(Serialize)]
        struct Scope {
            key: String,
        }
        impl State for Tags {
            const NAMESPACE: &'static str = "test-tags";
            const VERSION: u32 = 1;
            const COMPRESSED: bool = true;
            type Scope = Scope;
        }
        impl State for Plain {
            const NAMESPACE: &'static str = "test-plain";
            const VERSION: u32 = 1;
            type Scope = Scope;
        }
        let cache = Cache::open(":memory:", Options::default()).await.unwrap();
        let scope = Scope { key: "k".into() };
        let tags = Tags((0..100_000).map(|n| format!("commit-{n:040x}")).collect());
        cache.set_state(&scope, &tags).await.unwrap();
        cache.set_state(&scope, &Plain(7)).await.unwrap();
        let row = |namespace: &'static str| {
            let cache = cache.clone();
            async move {
                cache
                    .read(move |store| {
                        Ok(store.conn.query_row(
                            "SELECT value FROM state WHERE namespace LIKE ?1",
                            [format!("{namespace}@%")],
                            |row| row.get::<_, Vec<u8>>(0),
                        )?)
                    })
                    .await
                    .unwrap()
            }
        };
        let stored = row("test-tags").await;
        assert!(stored.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]));
        assert!(stored.len() * 4 < serde_json::to_vec(&tags).unwrap().len());
        assert_eq!(cache.state::<Tags>(&scope).await.unwrap(), Some(tags));
        assert_eq!(row("test-plain").await, b"7");
    }

    /// A binary state's row is postcard, through zstd when compressed, and
    /// reads back whole; a row that is not exactly one postcard value of
    /// its type (JSON, truncated, trailing bytes) is a miss.
    #[tokio::test]
    async fn binary_state_is_kept_as_postcard_and_fails_closed() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Tags {
            names: Vec<String>,
            newest: Option<String>,
            yanked: bool,
        }
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Packed(Tags);
        #[derive(Serialize)]
        struct Scope {
            key: String,
        }
        impl State for Tags {
            const NAMESPACE: &'static str = "test-binary";
            const VERSION: u32 = 1;
            const CODE_VERSIONED: bool = true;
            const COMPRESSED: bool = true;
            const BINARY: bool = true;
            type Scope = Scope;
        }
        impl State for Packed {
            const NAMESPACE: &'static str = "test-binary-plain";
            const VERSION: u32 = 1;
            const CODE_VERSIONED: bool = true;
            const BINARY: bool = true;
            type Scope = Scope;
        }
        let cache = Cache::open(":memory:", Options::default()).await.unwrap();
        let scope = Scope { key: "k".into() };
        let tags = || Tags {
            names: (0..10_000).map(|n| format!("commit-{n:040x}")).collect(),
            newest: Some("commit-0".into()),
            yanked: true,
        };
        let raw = |namespace: String| {
            let cache = cache.clone();
            async move {
                cache
                    .read(move |store| {
                        Ok(store.conn.query_row(
                            "SELECT value FROM state WHERE namespace = ?1",
                            [namespace.as_str()],
                            |row| row.get::<_, Vec<u8>>(0),
                        )?)
                    })
                    .await
                    .unwrap()
            }
        };
        let put = |namespace: String, bytes: Vec<u8>| {
            let cache = cache.clone();
            let scope = serde_json::to_string(&Scope { key: "k".into() }).unwrap();
            async move {
                cache
                    .call(move |store| store.set_state(&namespace, &scope, &bytes))
                    .await
                    .unwrap()
            }
        };

        cache.set_state(&scope, &tags()).await.unwrap();
        let stored = raw(state_namespace::<Tags>()).await;
        assert!(stored.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]));
        let postcard = zstd::decode_all(stored.as_slice()).unwrap();
        assert_eq!(postcard, postcard::to_stdvec(&tags()).unwrap());
        assert!(postcard.len() < serde_json::to_vec(&tags()).unwrap().len());
        assert_eq!(cache.state::<Tags>(&scope).await.unwrap(), Some(tags()));

        cache.set_state(&scope, &Packed(tags())).await.unwrap();
        let plain = raw(state_namespace::<Packed>()).await;
        assert_eq!(plain, postcard::to_stdvec(&tags()).unwrap());
        assert_eq!(
            cache.state::<Packed>(&scope).await.unwrap(),
            Some(Packed(tags()))
        );

        let compress = |bytes: &[u8]| zstd::encode_all(bytes, 3).unwrap();
        let mut trailing = postcard.clone();
        trailing.push(0);
        for bytes in [
            compress(&serde_json::to_vec(&tags()).unwrap()),
            compress(&postcard[..postcard.len() - 1]),
            compress(&trailing),
            postcard.clone(),
        ] {
            put(state_namespace::<Tags>(), bytes).await;
            assert_eq!(cache.state::<Tags>(&scope).await.unwrap(), None);
        }
        put(state_namespace::<Packed>(), trailing).await;
        assert_eq!(cache.state::<Packed>(&scope).await.unwrap(), None);
    }

    /// Migration 014 drops state rows keyed under the retired per-build
    /// scheme — a namespace ending `+<build>` — and keeps `name@v` entries.
    #[tokio::test]
    async fn migration_014_drops_per_build_state() {
        #[derive(Serialize, Deserialize)]
        struct Parsed(u32);
        #[derive(Serialize)]
        struct Scope {
            key: String,
        }
        impl State for Parsed {
            const NAMESPACE: &'static str = "test-parsed";
            const VERSION: u32 = 1;
            type Scope = Scope;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let scope = Scope { key: "k".into() };
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        cache.set_state(&scope, &Parsed(1)).await.unwrap();
        cache
            .call(|store| {
                store.conn.execute(
                    "INSERT INTO state(namespace, scope, value) VALUES ('test-parsed@v1+0.0.1', '{}', '1'), ('plain@v1', '{}', '1')",
                    [],
                )?;
                rewind(store, 13)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(cache);
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        assert_eq!(
            cache.state::<Parsed>(&scope).await.unwrap().map(|p| p.0),
            Some(1)
        );
        let namespaces = cache
            .read(|store| {
                let mut statement = store
                    .conn
                    .prepare("SELECT namespace FROM state ORDER BY namespace")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap();
        assert_eq!(
            namespaces,
            ["plain@v1".to_string(), "test-parsed@v1".to_string()]
        );
    }

    /// What release A writes under a code-versioned namespace, release B
    /// reads back: the key carries `name@v` and no build stamp. A release
    /// that bumped the version — which the `state-versions.tsv` guard
    /// forces on a derivation change — misses as it must.
    #[tokio::test]
    async fn code_versioned_state_survives_a_release() {
        #[derive(Serialize)]
        struct Scope {
            key: String,
        }
        macro_rules! release {
            ($name:ident, $version:expr) => {
                #[derive(Serialize, Deserialize)]
                struct $name(u32);
                impl State for $name {
                    const NAMESPACE: &'static str = "test-derived";
                    const VERSION: u32 = $version;
                    const CODE_VERSIONED: bool = true;
                    type Scope = Scope;
                }
            };
        }
        release!(ReleaseA, 1);
        release!(ReleaseB, 1);
        release!(ReleaseC, 2);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let scope = Scope { key: "k".into() };
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        cache.set_state(&scope, &ReleaseA(1)).await.unwrap();
        drop(cache);
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        assert_eq!(
            cache.state::<ReleaseB>(&scope).await.unwrap().map(|v| v.0),
            Some(1)
        );
        assert_eq!(
            cache.state::<ReleaseC>(&scope).await.unwrap().map(|v| v.0),
            None
        );
        let namespaces = cache
            .read(|store| {
                let mut statement = store
                    .conn
                    .prepare("SELECT namespace FROM state ORDER BY namespace")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap();
        assert_eq!(namespaces, ["test-derived@v1".to_string()]);
    }

    /// Migration 014 drops derived bodies keyed under the retired per-build
    /// scheme — a representation ending `+<build>` — and keeps `@v`-versioned
    /// entries and `+` elsewhere in a key.
    #[tokio::test]
    async fn migration_014_drops_per_build_http_representations() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        let entry = HttpEntry {
            status: 200,
            body: bytes::Bytes::from_static(b"body"),
            meta: HttpMeta {
                etag: None,
                last_modified: None,
                headers: BTreeMap::new(),
                fetched_at: 0,
                expires_at: None,
                cache_control: None,
            },
        };
        fn key(representation: Option<&str>, credential: Option<&str>) -> String {
            let mut key = HttpKey::new("GET", "https://example.org/a+b", BTreeMap::new()).unwrap();
            if let Some(representation) = representation {
                key = key.representation(representation);
            }
            if let Some(credential) = credential {
                key = key.credential(credential);
            }
            key.encoded().unwrap()
        }
        cache
            .call(move |store| {
                // The retired scheme, and the schemes in use.
                for key in [
                    key(Some("doc+0.0.1"), None),
                    key(Some("doc@v1"), None),
                    key(Some("doc@v1"), Some("a+b")),
                    key(None, None),
                ] {
                    store.http_put(&key, &entry)?;
                }
                rewind(store, 13)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(cache);
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        let keys = cache
            .read(|store| {
                let mut statement = store.conn.prepare("SELECT key FROM http ORDER BY key")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap();
        let mut expected = [
            key(Some("doc@v1"), None),
            key(Some("doc@v1"), Some("a+b")),
            key(None, None),
        ];
        expected.sort();
        assert_eq!(keys, expected);
    }

    /// A name's fingerprint follows the locked versions of the crates its
    /// row lists, in listed order, and nothing else: a bump of a listed
    /// crate changes it, a bump of an unlisted one does not, and a row
    /// listing `-` has none.
    #[test]
    fn a_fingerprint_follows_only_its_listed_crates() {
        fn lock(serde: &str, regex: &str) -> String {
            const REGISTRY: &str =
                "source = \"registry+https://github.com/rust-lang/crates.io-index\"";
            format!(
                "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"{serde}\"\n{REGISTRY}\n\n\
                 [[package]]\nname = \"regex\"\nversion = \"{regex}\"\n{REGISTRY}\n\n\
                 [[package]]\nname = \"pklr\"\nversion = \"0.1.0\"\n{REGISTRY}\n\n\
                 [[package]]\nname = \"pklr\"\nversion = \"0.0.9\"\n\
                 source = \"git+https://github.com/jdx/pklr#0123abc\"\n\n\
                 [[package]]\nname = \"patchula-words\"\nversion = \"0.9.0\"\n\n\
                 [[patch.unused]]\nname = \"unused\"\nversion = \"1.0.0\"\n"
            )
        }
        let table = "# name\tversion\tsources\tdeps\tsha256\n\
                     parsed\t1\tsrc/a.rs\tserde,pklr\tabc\n\
                     plain\t2\tsrc/b.rs\t-\tdef\n";
        let fingerprints = |lock: &str| -> BTreeMap<String, Option<String>> {
            build_support::fingerprints(lock, table)
                .unwrap()
                .into_iter()
                .map(|(name, _, fingerprint)| (name, fingerprint))
                .collect()
        };
        let base = fingerprints(&lock("1.0.0", "1.0.0"));
        let parsed = base["parsed"].clone().unwrap();
        assert_eq!(parsed.len(), 12);
        assert!(parsed.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(base["plain"], None);
        // The documented recipe: `name\0versions\0` per listed crate, a
        // crate's versions sorted and joined by `,`.
        let expected: String = {
            use sha2::{Digest, Sha256};
            Sha256::digest(b"serde\x001.0.0\x00pklr\x000.0.9,0.1.0\x00")
                .iter()
                .take(6)
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        assert_eq!(parsed, expected);
        assert_eq!(fingerprints(&lock("1.0.0", "1.1.0")), base);
        assert_ne!(
            fingerprints(&lock("1.0.1", "1.0.0"))["parsed"],
            base["parsed"]
        );
        let versions: Vec<u32> = build_support::fingerprints(&lock("1.0.0", "1.0.0"), table)
            .unwrap()
            .into_iter()
            .map(|(_, version, _)| version)
            .collect();
        assert_eq!(versions, [1, 2]);
        let missing = build_support::fingerprints(
            &lock("1.0.0", "1.0.0"),
            "parsed\t1\tsrc/a.rs\tserd\tabc\n",
        )
        .unwrap_err();
        assert!(missing.contains("serd"), "{missing}");
        // A workspace or path crate is locked at the workspace version, not
        // by its code: listing it fails, pointing at the sources column.
        let local = build_support::fingerprints(
            &lock("1.0.0", "1.0.0"),
            "parsed\t1\tsrc/a.rs\tserde,patchula-words\tabc\n",
        )
        .unwrap_err();
        assert!(
            local.contains("patchula-words") && local.contains("list its sources instead"),
            "{local}"
        );
        // An unused patch is not a locked package.
        let unused = build_support::fingerprints(
            &lock("1.0.0", "1.0.0"),
            "parsed\t1\tsrc/a.rs\tunused\tabc\n",
        )
        .unwrap_err();
        assert!(unused.contains("not in Cargo.lock"), "{unused}");
    }

    /// The rows the build emitted are the ones the generator gives for the
    /// workspace's lock and tables.
    #[test]
    fn the_build_keys_the_workspace_tables() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
        for (file, emitted) in [
            ("state-versions.tsv", STATE_ROWS),
            ("derived-versions.tsv", DERIVED_ROWS),
        ] {
            let table = std::fs::read_to_string(root.join("tests").join(file)).unwrap();
            let generated = build_support::fingerprints(&lock, &table).unwrap();
            let emitted: Vec<_> = emitted
                .iter()
                .map(|(name, version, fingerprint)| {
                    (name.to_string(), *version, fingerprint.map(str::to_owned))
                })
                .collect();
            assert_eq!(emitted, generated, "{file}");
        }
        assert_eq!(fingerprint(STATE_ROWS, "not-a-row"), None);
    }

    /// A tabled name's version in the build's rows, for test states that
    /// must key exactly as the real one does.
    const fn tabled_version(rows: &[(&str, u32, Option<&str>)], name: &str) -> u32 {
        let mut i = 0;
        while i < rows.len() {
            let (row, version, _) = rows[i];
            let (a, b) = (row.as_bytes(), name.as_bytes());
            if a.len() == b.len() {
                let mut j = 0;
                while j < a.len() && a[j] == b[j] {
                    j += 1;
                }
                if j == a.len() {
                    return version;
                }
            }
            i += 1;
        }
        panic!("no such row")
    }

    fn entry() -> HttpEntry {
        HttpEntry {
            status: 200,
            body: bytes::Bytes::from_static(b"body"),
            meta: HttpMeta {
                etag: None,
                last_modified: None,
                headers: BTreeMap::new(),
                fetched_at: 0,
                expires_at: None,
                cache_control: None,
            },
        }
    }

    fn http_key(representation: Option<&str>) -> String {
        let mut key = HttpKey::new("GET", "https://example.org/doc", BTreeMap::new()).unwrap();
        if let Some(representation) = representation {
            key = key.representation(representation);
        }
        key.encoded().unwrap()
    }

    /// Entries written together read back like entries written one by one.
    #[tokio::test]
    async fn entries_put_together_read_back() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        let key = |doc: &str| {
            HttpKey::new(
                "GET",
                &format!("https://example.org/{doc}"),
                BTreeMap::new(),
            )
            .unwrap()
        };
        let mut second = entry();
        second.body = bytes::Bytes::from_static(b"second");
        cache
            .http_put_many(&[(key("a"), entry()), (key("b"), second)])
            .await
            .unwrap();
        assert_eq!(
            cache.http_get(&key("a")).await.unwrap().unwrap().body,
            &b"body"[..]
        );
        assert_eq!(
            cache.http_get(&key("b")).await.unwrap().unwrap().body,
            &b"second"[..]
        );
        cache.http_put_many(&[]).await.unwrap();
    }

    async fn keys(cache: &Cache) -> (Vec<String>, Vec<String>) {
        cache
            .read(|store| {
                let mut statement = store
                    .conn
                    .prepare("SELECT namespace FROM state ORDER BY namespace")?;
                let namespaces = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let mut statement = store.conn.prepare("SELECT key FROM http ORDER BY key")?;
                let keys = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok((namespaces, keys))
            })
            .await
            .unwrap()
    }

    /// A code-versioned state with a row keys under `name@vN~fingerprint`
    /// and reads back after a reopen, which prunes; migration 014, which
    /// deletes `+` keys, leaves it and a fingerprinted representation alone.
    #[tokio::test]
    async fn a_fingerprinted_key_round_trips_and_survives_migration_014() {
        #[derive(Serialize, Deserialize)]
        struct Extract(u32);
        #[derive(Serialize)]
        struct Scope {
            key: String,
        }
        const VERSION: u32 = tabled_version(STATE_ROWS, "extract");
        impl State for Extract {
            const NAMESPACE: &'static str = "extract";
            const VERSION: u32 = VERSION;
            const CODE_VERSIONED: bool = true;
            type Scope = Scope;
        }
        let fingerprint = fingerprint(STATE_ROWS, "extract").expect("extract lists crates");
        let namespace = format!("extract@v{VERSION}~{fingerprint}");
        assert_eq!(state_namespace::<Extract>(), namespace);
        let npm = tabled_version(DERIVED_ROWS, "npm-catalog-v2");
        let representation = representation("npm-catalog-v2", npm);
        assert_eq!(
            representation,
            format!(
                "npm-catalog-v2@v{npm}~{}",
                super::fingerprint(DERIVED_ROWS, "npm-catalog-v2").unwrap()
            )
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let scope = Scope { key: "k".into() };
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        cache.set_state(&scope, &Extract(7)).await.unwrap();
        let http = http_key(Some(&representation));
        let stored = http.clone();
        cache
            .call(move |store| {
                store.http_put(&stored, &entry())?;
                // Replay 014 on the current schema.
                store.conn.execute_batch(store::MIGRATIONS[13])?;
                store
                    .conn
                    .pragma_update(None, "user_version", store::MIGRATIONS.len() as i64)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(cache);
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        assert_eq!(
            cache.state::<Extract>(&scope).await.unwrap().map(|v| v.0),
            Some(7)
        );
        assert_eq!(keys(&cache).await, (vec![namespace], vec![http]));
    }

    /// Opening the cache prunes a tabled name's superseded keys — an older
    /// fingerprint, an older version, the plain key from before
    /// fingerprints — for states and derived representations alike, and
    /// keeps each name's current key, untabled names (including one that
    /// shares a tabled name's prefix) and unrepresented bodies.
    #[tokio::test]
    async fn opening_prunes_superseded_keys() {
        let extract = format!(
            "extract@v{}~{}",
            tabled_version(STATE_ROWS, "extract"),
            fingerprint(STATE_ROWS, "extract").unwrap()
        );
        let npm = representation(
            "npm-catalog-v2",
            tabled_version(DERIVED_ROWS, "npm-catalog-v2"),
        );
        let old_version = format!("extract@v0~{}", fingerprint(STATE_ROWS, "extract").unwrap());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        let (state_rows, http_rows) = (
            [
                extract.clone(),
                old_version,
                format!(
                    "extract@v{}~000000000000",
                    tabled_version(STATE_ROWS, "extract")
                ),
                format!("extract@v{}", tabled_version(STATE_ROWS, "extract")),
                "extracted@v1".to_owned(),
                "branch-hint@v1".to_owned(),
            ],
            [
                http_key(Some(&npm)),
                http_key(Some("npm-catalog-v2@v1~000000000000")),
                http_key(Some("npm-catalog-v2@v0")),
                http_key(Some("doc@v1")),
                http_key(None),
            ],
        );
        cache
            .call(move |store| {
                for namespace in &state_rows {
                    store.set_state(namespace, "{}", b"1")?;
                }
                for key in &http_rows {
                    store.http_put(key, &entry())?;
                }
                Ok(())
            })
            .await
            .unwrap();
        drop(cache);
        let cache = Cache::open(&path, Options::default()).await.unwrap();
        assert_eq!(
            cache.opened().superseded,
            BTreeMap::from([("extract".to_owned(), 3), ("npm-catalog-v2".to_owned(), 2)])
        );
        let mut expected_http = [
            http_key(Some(&npm)),
            http_key(Some("doc@v1")),
            http_key(None),
        ];
        expected_http.sort();
        assert_eq!(
            keys(&cache).await,
            (
                vec![
                    "branch-hint@v1".to_owned(),
                    extract,
                    "extracted@v1".to_owned()
                ],
                expected_http.to_vec()
            )
        );
    }

    /// The summary says cold, partly cold or warm, and why.
    #[test]
    fn the_opening_summary_says_how_warm_and_why() {
        let warm = Opened {
            origin: Origin::Existing,
            superseded: BTreeMap::new(),
            evicted: 0,
            responses: 1200,
            bytes: 3 * 1024 * 1024 + 512 * 1024,
            values: 40,
            idle: Some(3 * 3_600 + 10),
        };
        assert_eq!(
            warm.to_string(),
            "warm: 1200 responses (3.5 MiB) and 40 stored values, last opened 3 hours ago"
        );
        let partly = Opened {
            superseded: BTreeMap::from([("extract".to_owned(), 30), ("tag-catalog".to_owned(), 1)]),
            evicted: 2,
            idle: None,
            ..warm.clone()
        };
        assert_eq!(
            partly.to_string(),
            "partly cold: 1200 responses (3.5 MiB) and 40 stored values; 31 outdated entries \
             dropped (extract, tag-catalog); 2 responses evicted to fit the size budget"
        );
        let emptied = Opened {
            responses: 0,
            values: 0,
            superseded: BTreeMap::from([("extract".to_owned(), 1)]),
            evicted: 0,
            ..warm.clone()
        };
        assert_eq!(
            emptied.to_string(),
            "cold: 1 outdated entry dropped (extract)"
        );
        for (origin, summary) in [
            (Origin::Created, "cold: there is no cache yet"),
            (
                Origin::Rebuilt,
                "cold: the cache was corrupt, starting fresh",
            ),
            (
                Origin::Memory,
                "cold: the cache is in memory only and is not kept",
            ),
        ] {
            let opened = Opened {
                origin,
                ..warm.clone()
            };
            assert!(opened.cold());
            assert_eq!(opened.to_string(), summary);
        }
    }

    /// The prune reads each name's keys through an index, never a scan of
    /// the state or HTTP table.
    #[tokio::test]
    async fn the_prune_searches_by_index() {
        let cache = Cache::open(":memory:", Options::default()).await.unwrap();
        let plans = cache
            .call(|store| {
                let mut plans = Vec::new();
                for (sql, rows) in [
                    (store::PRUNE_STATE, STATE_ROWS),
                    (store::PRUNE_HTTP, DERIVED_ROWS),
                ] {
                    let mut statement = store.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let plan = statement
                        .query_map([current_keys(rows)], |row| row.get::<_, String>(3))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    plans.push(plan.join("\n"));
                }
                Ok(plans)
            })
            .await
            .unwrap();
        assert!(
            plans[0].contains("SEARCH state USING"),
            "state prune plan:\n{}",
            plans[0]
        );
        assert!(
            plans[1].contains("SEARCH http USING INDEX http_representation"),
            "http prune plan:\n{}",
            plans[1]
        );
        for plan in &plans {
            assert!(
                !plan.contains("SCAN state") && !plan.contains("SCAN http"),
                "{plan}"
            );
        }
    }

    #[tokio::test]
    async fn state_that_does_not_decode_is_a_miss() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Parsed(u32);
        #[derive(Serialize)]
        struct Scope {
            key: String,
        }
        impl State for Parsed {
            const NAMESPACE: &'static str = "test-corrupt";
            const VERSION: u32 = 1;
            type Scope = Scope;
        }
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        let scope = Scope { key: "k".into() };
        cache.set_state(&scope, &Parsed(1)).await.unwrap();
        cache
            .call(|store| {
                // Bytes that are not the value's JSON, stored as a blob the
                // way set_state writes them.
                store.conn.execute(
                    "UPDATE state SET value=x'6e6f74206a736f6e' WHERE namespace=?1",
                    rusqlite::params!["test-corrupt@v1"],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(cache.state::<Parsed>(&scope).await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn commands_opening_a_new_cache_together_all_succeed() {
        for _ in 0..10 {
            let directory = tempfile::tempdir().unwrap();
            let opens: Vec<_> = (0..8)
                .map(|_| {
                    let dir = directory.path().to_owned();
                    tokio::spawn(async move { Cache::open_dir(dir, Options::default()).await })
                })
                .collect();
            for open in opens {
                open.await.unwrap().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn read_decoders_run_concurrently_while_writer_stays_available() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let cache = cache.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .read(move |store| {
                        // Each read holds its worker until all four have started.
                        barrier.wait();
                        Ok(store
                            .conn
                            .query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?)
                    })
                    .await
                    .unwrap()
            }));
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            #[derive(Serialize, Deserialize)]
            struct Probe(String);
            #[derive(Serialize)]
            struct ProbeScope {
                key: String,
            }
            impl State for Probe {
                const NAMESPACE: &'static str = "test-probe";
                const VERSION: u32 = 1;
                type Scope = ProbeScope;
            }
            cache
                .set_state(&ProbeScope { key: "data".into() }, &Probe("value".into()))
                .await
                .unwrap();
            for task in tasks {
                assert_eq!(task.await.unwrap(), 1);
            }
        })
        .await
        .expect("read workers must not serialize or block the writer");
    }
}
