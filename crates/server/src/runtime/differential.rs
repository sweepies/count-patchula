//! The fixpoint differential, in test builds only: after every server run,
//! a cold full run of the repositories it settled, at the same instant,
//! must reach the same answer and attempt no write. See
//! `docs/src/content/docs/internals/http-testing.md`.
//!
//! The cold run reads a copy of the server's cache with the stored answers
//! the sweep skips with dropped, so nothing it does can heal what it is
//! looking for, and it sends every request through [`Shadow`]: reads go on
//! to the test's transport marked uncounted, and a write is refused and
//! fails the test.
use super::*;
use patchula_http::{Exchange, Response, site};
use std::sync::atomic::AtomicU64;
use tracing::Instrument;

static DIFFERENTIALS: AtomicU64 = AtomicU64::new(0);
/// Whether server runs pass the differential; on unless a benchmark turns
/// it off for speed.
static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turns the differential on or off for the process, returning what it
/// was. Test builds run it after every server run; the fleet benchmark
/// turns it off unless asked, since its requests are uncounted and only
/// cost time.
pub fn enable(on: bool) -> bool {
    ENABLED.swap(on, std::sync::atomic::Ordering::SeqCst)
}
static REPOSITORIES: AtomicU64 = AtomicU64::new(0);

/// What a thread does with findings instead of failing at the first.
struct Collector {
    seen: Vec<String>,
}

thread_local! {
    /// The collector a [`Collect`] on this thread set.
    static KNOWN: std::cell::RefCell<Option<Collector>> = const { std::cell::RefCell::new(None) };
}

/// Collects the differential's findings on this thread instead of failing,
/// for a simulation that reports them with its other numbers rather than
/// stopping at the first. The findings come back from [`Collect::take`].
pub struct Collect;

impl Collect {
    pub fn start() -> Self {
        KNOWN.with(|known| *known.borrow_mut() = Some(Collector { seen: Vec::new() }));
        Self
    }
    /// The findings so far, each a first line naming the repository, what
    /// failed and the proposals that differ, then the detail.
    pub fn take(&self) -> Vec<String> {
        KNOWN
            .with(|known| {
                known
                    .borrow_mut()
                    .as_mut()
                    .map(|collector| std::mem::take(&mut collector.seen))
            })
            .unwrap_or_default()
    }
}

impl Drop for Collect {
    fn drop(&mut self) {
        KNOWN.with(|known| known.borrow_mut().take());
    }
}

/// Cold runs the differential made so far in this process, and the settled
/// repositories they checked.
pub fn checked() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (DIFFERENTIALS.load(Relaxed), REPOSITORIES.load(Relaxed))
}

/// Forwards reads marked [`site::UNCOUNTED`] and refuses every GitHub
/// write, noting it.
struct Shadow {
    inner: Arc<dyn Transport>,
    writes: std::sync::Mutex<Vec<Write>>,
}

/// A refused write: what it was, and the text that names its repository
/// (the REST path, or the GraphQL body's variables).
struct Write {
    what: String,
    names: String,
}

impl Write {
    /// Whether the write is to `repo`.
    fn to(&self, repo: &str) -> bool {
        let names = self.names.to_ascii_lowercase();
        let repo = repo.to_ascii_lowercase();
        names.starts_with(&format!("/repos/{repo}/")) || names.contains(&format!("\"{repo}"))
    }
}

/// The write `request` would make on GitHub, if it is one. Token mints are
/// not repository writes; other hosts' POSTs (OSV's batch query) are reads.
fn write(request: &reqwest::Request) -> Option<Write> {
    if request.url().host_str() != Some("api.github.com") {
        return None;
    }
    let path = request.url().path();
    if path == "/graphql" {
        let body = request
            .body()
            .and_then(|b| b.as_bytes())
            .unwrap_or_default();
        let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let query = value["query"].as_str().unwrap_or_default().trim_start();
        return query.starts_with("mutation").then(|| Write {
            what: format!("GraphQL {}", query.lines().next().unwrap_or_default()),
            names: value["variables"].to_string(),
        });
    }
    let method = request.method();
    (method != reqwest::Method::GET
        && method != reqwest::Method::HEAD
        && !path.starts_with("/app/"))
    .then(|| Write {
        what: format!("{method} {path}"),
        names: path.to_owned(),
    })
}

impl Transport for Shadow {
    fn send(&self, mut request: reqwest::Request) -> Exchange<'_> {
        if let Some(write) = write(&request) {
            self.writes.lock().expect("shadow writes").push(write);
            return Box::pin(async {
                Ok(Response {
                    status: reqwest::StatusCode::FORBIDDEN,
                    headers: Default::default(),
                    body: br#"{"message":"the differential refuses every write"}"#.to_vec(),
                    stale: None,
                })
            });
        }
        request.headers_mut().insert(
            site::UNCOUNTED,
            reqwest::header::HeaderValue::from_static("1"),
        );
        self.inner.send(request)
    }
}

/// Each dependency of `repo`'s row with the versions it proposes, for a
/// finding.
fn proposals(report: &Report, repo: &str) -> Vec<String> {
    report
        .repositories
        .iter()
        .filter(|row| row.repository.eq_ignore_ascii_case(repo))
        .flat_map(|row| &row.package_files)
        .flat_map(|file| &file.dependencies)
        .filter(|dep| !dep.updates.is_empty())
        .map(|dep| {
            let updates: Vec<&str> = dep
                .updates
                .iter()
                .filter_map(|update| update.new_value.as_deref())
                .collect();
            format!("{} {:?} -> {updates:?}", dep.name, dep.current.value)
        })
        .collect()
}

/// Each branch action's branch, status and reason, for a finding.
fn branches(report: &Report) -> Vec<String> {
    report
        .actions
        .iter()
        .flat_map(|actions| &actions.branches)
        .map(|branch| {
            format!(
                "{} {:?} {}",
                branch.branch,
                branch.status,
                branch.reason.as_deref().unwrap_or("")
            )
        })
        .collect()
}

impl Engines {
    /// Runs the differential over the repositories `settled` names, which
    /// the run that produced `report` at `at` completed. Panics with what
    /// differs.
    pub(super) async fn differential(
        &self,
        id: u64,
        settings: &Settings,
        report: &Report,
        settled: &patchula_engine::Settled,
        at: DateTime<Utc>,
    ) {
        // Only a complete answer is a fixpoint to check.
        let repositories: Vec<String> = settled
            .iter()
            .filter(|(_, settle)| settle.inputs.is_some())
            .map(|(repo, _)| repo.clone())
            .collect();
        if repositories.is_empty() || !ENABLED.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // Removed after the cold run, with the engine and its cache gone.
        let dir = tempfile::tempdir().expect("the differential's cache directory");
        let cache = self
            .cache
            .copy_without(
                &dir.path().join("cache.sqlite"),
                &[patchula_engine::CONFIG_ABSENT],
            )
            .await
            .expect("the differential copies the cache");
        let shadow = Arc::new(Shadow {
            inner: self.transport.clone(),
            writes: Default::default(),
        });
        let key = engine_key(id, settings);
        let mut engine = Engine::from_settings(
            settings,
            key.1,
            patchula_engine::Auth::Credentials(self.app.installation(id)),
            settings.concurrency,
            settings.recheck(self.recheck),
            cache,
            shadow.clone(),
        )
        .await
        .expect("the differential builds its engine");
        engine.set_lockfile_cache_limit(settings.lockfiles.cache_gib);
        engine.set_advertised_server(
            settings
                .advertised(self.derived_url.as_deref())
                .filter(|_| self.signs_in),
        );
        engine.set_watch(Some(watch(id, settings)));
        let cold = site::shadow(engine.run_settled_at(
            patchula_engine::Options {
                repositories: repositories.clone(),
                ..patchula_engine::Options::default()
            },
            false,
            false,
            at,
        ))
        // Its debug events are the shadow's, not the server's: a
        // simulation leaves out what this span holds.
        .instrument(tracing::debug_span!(
            target: "patchula_server::differential",
            "differential"
        ))
        .await;
        DIFFERENTIALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        REPOSITORIES.fetch_add(
            repositories.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        let writes = std::mem::take(&mut *shadow.writes.lock().expect("shadow writes"));
        let cold = cold.expect("the differential's cold run").report;
        let row = |report: &Report, repo: &str| {
            report
                .repositories
                .iter()
                .find(|row| row.repository.eq_ignore_ascii_case(repo))
                .cloned()
        };
        // One finding per repository: a first line that names what failed
        // and the proposals that differ, then the detail.
        let mut findings = Vec::new();
        for repo in &repositories {
            let (Some(settled), Some(cold_row)) = (row(report, repo), row(&cold, repo)) else {
                panic!("the differential: {repo} is missing from a report");
            };
            let mut failed = Vec::new();
            // A write that names none of the run's repositories counts
            // against each of them.
            let mine: Vec<&str> = writes
                .iter()
                .filter(|write| write.to(repo) || !repositories.iter().any(|r| write.to(r)))
                .map(|write| write.what.as_str())
                .collect();
            if !mine.is_empty() {
                failed.push("would write");
            }
            if cold_row.status != Status::Complete {
                failed.push("did not complete");
            } else if patchula_engine::report_hash(&settled)
                != patchula_engine::report_hash(&cold_row)
            {
                failed.push("reaches another answer");
            }
            if failed.is_empty() {
                continue;
            }
            let (before, after) = (proposals(report, repo), proposals(&cold, repo));
            let differ: Vec<String> = before
                .iter()
                .filter(|p| !after.contains(p))
                .map(|p| format!("settled {p}"))
                .chain(
                    after
                        .iter()
                        .filter(|p| !before.contains(p))
                        .map(|p| format!("cold {p}")),
                )
                .collect();
            findings.push(format!(
                "{repo}: {}; proposals that differ: {differ:?}\nwrites: {mine:#?}\nthe server's branches: {:#?}\nthe cold run's branches: {:#?}\nsettled: {settled:#?}\ncold: {cold_row:#?}",
                failed.join(", "),
                branches(report),
                branches(&cold),
            ));
        }
        if findings.is_empty() {
            return;
        }
        let collected = KNOWN.with(|known| match known.borrow_mut().as_mut() {
            None => false,
            Some(collector) => {
                collector.seen.append(&mut findings);
                true
            }
        });
        assert!(collected, "the differential: {}", findings.join("\n"));
    }

    /// The replay's assertion: straight after installation `id`'s claims
    /// settled `repositories`, a replay of them at `at`, the instant the run
    /// evaluated at, sends
    /// no request and misses nothing for a repository whose settled rows are
    /// all inside their bound. Panics with what missed, or collects it.
    pub(super) async fn replay_check(
        &self,
        id: u64,
        repositories: Vec<String>,
        at: DateTime<Utc>,
        settings: &Settings,
    ) {
        if repositories.is_empty() || !ENABLED.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut slot = self
            .engine(id, settings)
            .await
            .expect("the replay check builds its engine");
        slot.engine().set_watch(Some(watch(id, settings)));
        let engine = slot.engine();
        let before = engine.request_count().await;
        let findings = engine
            .replay_findings(&repositories, at)
            // Its debug events are the check's, not the server's quiet
            // sweep's: a simulation leaves out what this span holds.
            .instrument(tracing::debug_span!(
                target: "patchula_server::differential",
                "replay"
            ))
            .await
            .expect("the replay check");
        let sent = engine.request_count().await - before;
        slot.finish();
        let mut findings: Vec<String> = findings
            .into_iter()
            .map(|finding| format!("the replay check: {finding}"))
            .collect();
        if sent > 0 {
            findings.push(format!(
                "the replay check: a replay of {repositories:?} sent {sent} requests"
            ));
        }
        if findings.is_empty() {
            return;
        }
        let collected = KNOWN.with(|known| match known.borrow_mut().as_mut() {
            None => false,
            Some(collector) => {
                collector.seen.append(&mut findings);
                true
            }
        });
        assert!(collected, "{}", findings.join("\n"));
    }

    /// The public record's differential: the open PRs the run left must
    /// equal what the old record's listing and per-PR reads show at the
    /// same instant, the run's locks still held. Reads go through
    /// [`Shadow`] on an empty cache, so no conditional read the server
    /// makes later answers differently.
    pub(super) async fn record_check(
        &self,
        id: u64,
        settings: &Settings,
        report: &Report,
        open: &patchula_engine::OpenPulls,
    ) {
        if open.is_empty() || !ENABLED.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let dir = tempfile::tempdir().expect("the record check's cache directory");
        let cache = Cache::open(
            dir.path().join("cache.sqlite"),
            patchula_cache::Options::default(),
        )
        .await
        .expect("the record check opens its cache");
        let shadow: Arc<dyn Transport> = Arc::new(Shadow {
            inner: self.transport.clone(),
            writes: Default::default(),
        });
        let client = installation_client(&self.app, id, &cache, settings, &shadow)
            .expect("the record check builds its client");
        let mut findings = site::shadow(crate::public::differences(
            &client,
            &self.bot_login,
            report,
            open,
        ))
        .await;
        if findings.is_empty() {
            return;
        }
        let collected = KNOWN.with(|known| match known.borrow_mut().as_mut() {
            None => false,
            Some(collector) => {
                collector.seen.append(&mut findings);
                true
            }
        });
        assert!(
            collected,
            "the record differential: {}",
            findings.join("\n")
        );
    }
}
