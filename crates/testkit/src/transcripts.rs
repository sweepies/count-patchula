//! Request transcripts for the stateful GitHub fakes in the engine and
//! update test suites. A fake reports every request it answers to a log on
//! the calling thread; `check` hashes that log and compares it with a
//! checked-in snapshot, so moving a fake cannot silently change the
//! requests a test sees. Regenerate the snapshots with
//! `mise run transcripts:snapshot`.
//!
//! Requests are recorded in arrival order, but the snapshot hashes the
//! sorted lines: `apply_all` and the lookup fan-outs run requests through
//! `buffer_unordered`, so the interleaving of concurrent requests is
//! scheduler-dependent even when every request is identical. What the
//! snapshot pins is the multiset of requests and each request's content;
//! order is only meaningful where the code under test issues requests
//! sequentially, and there the multiset still pins the sequence's members.
//!
//! [`depth`] pins a different axis of the same fakes: when a test charges
//! every request a fixed latency on Tokio's paused clock, a run's virtual
//! elapsed time divided by the latency is its depth — the round trips on
//! its critical path. The transcript pins which requests a run makes;
//! the depth pin pins when they are sent, so a read that becomes
//! sequential is a reviewed diff of a small number rather than a silent
//! slowdown no request count can see.

use serde_json::Value;
use sha2::Digest as _;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io::Write,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

/// Set to `1` to rewrite the transcript snapshots instead of checking them.
pub const UPDATE_VAR: &str = "PATCHULA_UPDATE_TRANSCRIPTS";

#[derive(Default)]
struct Log {
    requests: Vec<String>,
    documents: BTreeMap<String, String>,
}

thread_local! {
    /// Requests recorded on this thread, one normalized line each, in the
    /// order the fake answered them. Tests run one per thread, so the log
    /// is the test's transcript.
    static TRANSCRIPT: RefCell<Log> = const { RefCell::new(Log { requests: Vec::new(), documents: BTreeMap::new() }) };
    /// The check flags of every `FakeGitHub` created on this thread, marked
    /// by [`check`]. A fake's `Drop` panics on a flag never marked, so a
    /// test cannot drop its fake without its requests entering a checked
    /// transcript.
    static WATCHED: RefCell<Vec<Weak<AtomicBool>>> = const { RefCell::new(Vec::new()) };
}

/// A `FakeGitHub` registers its check flag on the thread that made it.
pub(crate) fn watch(flag: &Arc<AtomicBool>) {
    WATCHED.with(|watched| watched.borrow_mut().push(Arc::downgrade(flag)));
}

/// Record one request a fake is about to answer. Called from the fake's
/// `Transport::send` on the test's own thread; current-thread runtimes keep
/// every request on it.
pub(crate) fn record(request: &reqwest::Request, body: &Value, operation: Option<&str>) {
    let url = request.url();
    let mut target = url.host_str().unwrap_or_default().to_owned();
    if let Some(port) = url.port() {
        target.push(':');
        target.push_str(&port.to_string());
    }
    target.push_str(url.path());
    if let Some(query) = url.query() {
        target.push('?');
        target.push_str(query);
    }
    let graphql = if url.path() == "/graphql" {
        body.get("query").and_then(Value::as_str).unwrap_or("-")
    } else {
        "-"
    };
    TRANSCRIPT.with(|log| {
        let mut log = log.borrow_mut();
        // Only a fixed document has a one-to-one relationship with its
        // operation name. Generated queries (Probe, ClosedPulls, etc.)
        // must keep their exact selection in the individual test.
        let line = match operation {
            Some(
                name @ ("InventoryQuery" | "ChecksQuery" | "RepositoryHeadQuery" | "ReleasesQuery"),
            ) => {
                let hash = crate::hex(&sha2::Sha256::digest(graphql.as_bytes()));
                if let Some(previous) = log.documents.insert(name.to_owned(), hash.clone()) {
                    assert_eq!(previous, hash, "multiple documents for {name}");
                }
                let mut envelope = body.clone();
                envelope
                    .as_object_mut()
                    .expect("GraphQL request")
                    .remove("query");
                format!("{}\t{target}\t{name}\t{envelope}", request.method())
            }
            _ => format!("{}\t{target}\t{graphql}\t{body}", request.method()),
        };
        log.requests.push(normalize(&line));
    });
}

/// Wall-clock timestamps are the volatile value request bodies can carry:
/// RFC 3339 times (`merged_at` inputs, `eligible_at` fields) and the
/// "12 Nov 00:54 UTC" / "12 Nov 2026 00:54 UTC" renderings of
/// `update::text::when`/`when_unix` in dashboard and PR bodies. `Utc::now`
/// is real time even under tokio's paused clock, so these change every
/// run; every other byte is fixed by the test. Anything else time- or
/// randomness-derived would fail the stability runs, not slip through.
///
/// Object ids the update fake hands out from a counter (`commit-N`,
/// `tree-N`) are masked too: branches are written concurrently, so which
/// branch's commit takes which number depends on scheduling. Tests that
/// care which commit a branch points at assert it themselves.
///
/// The rebasing banner's image URL names the release tag of the build, so
/// it is masked to `v<version>`: a release bump must not move a snapshot.
fn normalize(line: &str) -> String {
    let line = line.replace(
        concat!("/count-patchula/v", env!("PATCHULA_VERSION"), "/assets/"),
        "/count-patchula/v<version>/assets/",
    );
    static COUNTER_ID: OnceLock<regex::Regex> = OnceLock::new();
    let line = COUNTER_ID
        .get_or_init(|| regex::Regex::new(r"\b(commit|tree)-\d+\b").expect("static id regex"))
        .replace_all(&line, "$1-<n>");
    static TIMESTAMP: OnceLock<regex::Regex> = OnceLock::new();
    TIMESTAMP
        .get_or_init(|| {
            regex::Regex::new(concat!(
                r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})",
                r"|\d{1,2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2} UTC",
                r"|\d{1,2} [A-Z][a-z]{2} \d{2}:\d{2} UTC",
            ))
            .expect("static timestamp regex")
        })
        .replace_all(&line, "<timestamp>")
        .into_owned()
}

fn digest(lines: &[String]) -> String {
    let mut lines = lines.to_vec();
    lines.sort();
    let transcript = lines.join("\n");
    crate::hex(&sha2::Sha256::digest(transcript.as_bytes()))
}

fn read_snapshot(path: &Path) -> BTreeMap<String, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(error) => panic!(
            "cannot read transcript snapshot {}: {error}",
            path.display()
        ),
    };
    text.lines()
        .map(|line| {
            line.split_once('\t')
                .map(|(test, hash)| (test.to_owned(), hash.to_owned()))
                .unwrap_or_else(|| {
                    panic!("malformed transcript snapshot line in {}", path.display())
                })
        })
        .collect()
}

fn verify(path: &Path, test: &str, what: &str, value: &str) {
    match read_snapshot(path).remove(test) {
        Some(expected) if expected == value => {}
        Some(expected) => panic!(
            "{what} for `{test}` changed\n  {} expects {expected}, got {value}\nif the change is intended run `mise run transcripts:snapshot`",
            path.display()
        ),
        None => panic!(
            "no {what} recorded for `{test}` in {}\nif the test is new run `mise run transcripts:snapshot`",
            path.display()
        ),
    }
}

fn update(path: &Path, test: &str, hash: &str) {
    // Tests in one binary run on parallel threads; the file is read,
    // merged and rewritten under one lock so the result is sorted and
    // complete regardless of completion order. Cargo runs test binaries
    // one at a time, so no two processes write the same snapshot.
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut lines = read_snapshot(path);
    lines.insert(test.to_owned(), hash.to_owned());
    let mut text = String::new();
    for (test, hash) in &lines {
        text.push_str(test);
        text.push('\t');
        text.push_str(hash);
        text.push('\n');
    }
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .unwrap_or_else(|error| panic!("cannot create {}: {error}", parent.display()));
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .unwrap_or_else(|error| panic!("cannot create transcript temporary file: {error}"));
    file.write_all(text.as_bytes()).unwrap_or_else(|error| {
        panic!(
            "cannot write transcript snapshot {}: {error}",
            path.display()
        )
    });
    file.persist(path).unwrap_or_else(|error| {
        panic!(
            "cannot persist transcript snapshot {}: {}",
            path.display(),
            error.error
        )
    });
}

/// Compare this test's request transcript with its snapshot line, or
/// rewrite the snapshot when `PATCHULA_UPDATE_TRANSCRIPTS` is set. `path`
/// is the snapshot file beside the test binary, conventionally
/// `tests/transcripts.tsv` under the crate's manifest directory.
pub fn check(path: &Path) {
    // Every fake live on this thread counts as checked, including one a
    // test's later scenario made, whose requests joined this transcript.
    WATCHED.with(|watched| {
        for flag in watched.borrow().iter().flat_map(Weak::upgrade) {
            flag.store(true, Ordering::Relaxed);
        }
    });
    let Log {
        requests,
        documents,
    } = TRANSCRIPT.take();
    let test = std::thread::current()
        .name()
        .expect("libtest runs each test on a thread named for it")
        .to_owned();
    let updating = std::env::var_os(UPDATE_VAR).is_some_and(|value| value == "1");
    if !documents.is_empty() {
        let queries = crate::versions::root().join("tests/graphql-queries.tsv");
        for (name, hash) in documents {
            if updating {
                update(&queries, &name, &hash);
            } else {
                verify(&queries, &name, "GraphQL document", &hash);
            }
        }
    }
    let hash = digest(&requests);
    if updating {
        update(path, &test, &hash);
    } else {
        verify(path, &test, "request transcript", &hash);
    }
}

/// Drop this thread's transcript so far and count every live fake as
/// checked. Only for a benchmark that reports request counters instead of
/// pinning requests: a transcript of a whole simulated fleet would be
/// huge, so it discards it as it goes.
pub fn discard() {
    WATCHED.with(|watched| {
        for flag in watched.borrow().iter().flat_map(Weak::upgrade) {
            flag.store(true, Ordering::Relaxed);
        }
    });
    TRANSCRIPT.take();
}

/// Compare this test's run depths with its snapshot line, or record the
/// depth when `PATCHULA_UPDATE_TRANSCRIPTS` is set. Each `elapsed` is one
/// repetition's virtual time on Tokio's paused clock divided by the fixed
/// per-request `latency` the fake charged — the round trips on that run's
/// critical path. Every wait on the run's path is either a timer the
/// paused clock resolves on the latency grid or a real wait the blocking
/// pool holds the clock for (the cache's worker threads under
/// `paused-clock`), so a repetition ends the same whole number of waves
/// after it began: the pin is exact. A repetition at any other depth, or
/// one whose elapsed does not divide by `latency`, fails with the whole
/// distribution — wobble means a wait reached the run unseen by the
/// clock again, not noise to tolerate. `path` is the depth snapshot
/// beside the transcripts, conventionally `tests/depth.tsv`.
pub fn depth(
    path: &Path,
    latency: std::time::Duration,
    samples: impl IntoIterator<Item = std::time::Duration>,
) {
    let test = std::thread::current()
        .name()
        .expect("libtest runs each test on a thread named for it")
        .to_owned();
    let mut depths = Vec::new();
    let mut ragged = Vec::new();
    for elapsed in samples {
        if elapsed.as_nanos() % latency.as_nanos() == 0 {
            depths.push((elapsed.as_nanos() / latency.as_nanos()) as u64);
        } else {
            ragged.push(elapsed);
        }
    }
    let Some(&depth) = depths.first() else {
        panic!("no repetition of `{test}` landed on the {latency:?} grid: {ragged:?}")
    };
    assert!(
        ragged.is_empty() && depths.iter().all(|d| *d == depth),
        "run depth for `{test}` did not stay on one wave\n  a repetition reads {depths:?} waves, with {ragged:?} off the {latency:?} grid\n  every wait on the run's path must be a virtual timer or a blocking-pool hold — find the real wait that is neither"
    );
    if std::env::var_os(UPDATE_VAR).is_some_and(|value| value == "1") {
        update(path, &test, &depth.to_string());
        return;
    }
    let Some(expected) = read_snapshot(path).remove(&test) else {
        panic!(
            "no run depth recorded for `{test}` in {}\nif the test is new run `mise run transcripts:snapshot`",
            path.display()
        );
    };
    let expected: u64 = expected
        .parse()
        .unwrap_or_else(|_| panic!("malformed run depth {expected:?} in {}", path.display()));
    assert_eq!(
        depth,
        expected,
        "run depth for `{test}` changed\n  {} expects {expected}, got {depth}\nif the change is intended run `mise run transcripts:snapshot`",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_queries_separate_the_document_from_variables_and_call_count() {
        fn snapshot(
            name: &str,
            fields: &str,
            owner: &str,
            count: usize,
        ) -> (String, BTreeMap<String, String>) {
            let request = reqwest::Request::new(
                reqwest::Method::POST,
                "https://api.github.com/graphql".parse().unwrap(),
            );
            let body = serde_json::json!({
                "query": format!("query {name} {{ viewer {{ {fields} }} }}"),
                "variables": {"owner": owner},
            });
            for _ in 0..count {
                record(&request, &body, Some(name));
            }
            let log = TRANSCRIPT.take();
            (digest(&log.requests), log.documents)
        }
        let (calls, docs) = snapshot("InventoryQuery", "id", "a", 1);
        let (expanded, changed) = snapshot("InventoryQuery", "id login", "a", 1);
        assert_eq!(calls, expanded);
        assert_ne!(docs, changed);
        assert_ne!(calls, snapshot("InventoryQuery", "id", "b", 1).0);
        assert_ne!(calls, snapshot("InventoryQuery", "id", "a", 2).0);
        assert_ne!(calls, snapshot("ChecksQuery", "id", "a", 1).0);
        assert_ne!(
            snapshot("Probe", "id", "a", 1).0,
            snapshot("Probe", "login", "a", 1).0
        );
    }
}
