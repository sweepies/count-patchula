//! What each settled repository's answer was computed from: the watch rows
//! (`fleet_watch`, one per catalog, OSV query, git ref, mutable tag or image
//! tag) and each repository's input rows (`fleet_inputs`, repository → watch
//! row, with the content hash the run read).
//!
//! Only the server writes them. The poller re-reads the rows that are due
//! ([`Cache::due_watches`], [`Cache::polled`]), runs read a row's freshness
//! before serving a catalog from the store ([`Cache::freshness`]), and a
//! quiet check's replay reads a repository's rows ([`Cache::listed_inputs`]).
//! A complete
//! run replaces its repository's input rows in the transaction that finishes
//! its queue claim ([`Cache::finish_work`]); a run that does not complete
//! leaves the old rows. Removing a repository or an installation deletes its
//! input rows with its `server_repositories` row. A watch row no input lists
//! is deleted once it has had no dependents for [`ORPHAN_MS`].
use crate::{Cache, Result};
use rusqlite::{OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

/// How long a watch row with no dependents is kept: a week.
pub const ORPHAN_MS: i64 = 7 * 24 * 3_600_000;

/// What a watch row watches.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Kind {
    /// A package's catalog.
    Catalog,
    /// An OSV query: a package version's advisories.
    Advisory,
    /// A git ref's commit.
    Ref,
    /// A mutable git tag's commit, read through the batched tag read.
    Tag,
    /// An image tag's digest.
    Image,
}
impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Catalog,
        Kind::Advisory,
        Kind::Ref,
        Kind::Tag,
        Kind::Image,
    ];
    fn stored(self) -> i64 {
        match self {
            Kind::Catalog => 0,
            Kind::Advisory => 1,
            Kind::Ref => 2,
            Kind::Tag => 3,
            Kind::Image => 4,
        }
    }
    fn from_stored(value: i64) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.stored() == value)
    }
    pub fn name(self) -> &'static str {
        match self {
            Kind::Catalog => "catalog",
            Kind::Advisory => "advisory",
            Kind::Ref => "ref",
            Kind::Tag => "tag",
            Kind::Image => "image",
        }
    }
}

/// One thing a run read.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Input {
    pub kind: Kind,
    /// `None` when it was read with no credential and may be shared by
    /// every installation; else a digest of the credential scope it was
    /// read under, which the row's scope pairs with the installation.
    pub scope: Option<String>,
    /// Canonical JSON of what was read: the catalog key, OSV query or
    /// digest key.
    pub key: String,
    /// The source or ecosystem, for matching a feed.
    pub source: String,
    /// The package name, for matching a feed.
    pub name: String,
    /// A hash of the answer the run read; `None` when the read failed.
    pub content: Option<String>,
    /// When upstream last confirmed `content`: the time the catalog view
    /// or OSV listing the run used was fetched, or the run's own time for
    /// what it read live. `None` with no content.
    pub observed_at: Option<i64>,
    /// How stale this repository may see the input, in milliseconds: the
    /// bound its run promises for it. 0 for an input the poller does not
    /// watch, which it never re-reads.
    pub max_age_ms: i64,
}

/// What one repository's settle wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    pub installation: u64,
    pub repo: String,
    /// The repository's input rows by kind, after the settle.
    pub inputs: BTreeMap<Kind, usize>,
    /// Input rows inserted, updated and deleted.
    pub written: usize,
    /// How long the settle took inside the transaction, in microseconds.
    pub micros: u64,
}

/// The tables' size and overlap.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Watch rows by kind.
    pub watched: BTreeMap<Kind, u64>,
    /// Input rows.
    pub inputs: u64,
    /// Dependents per watch row that has any: maximum, median and 90th
    /// percentile.
    pub dependents_max: u64,
    pub dependents_p50: u64,
    pub dependents_p90: u64,
}

/// `poll_at` of a row nothing polls: an input kind the poller does not
/// watch yet, a zero bound, or a row with no dependents.
pub const NEVER: i64 = i64::MAX;
/// The first retry after a failed poll; each further failure doubles it, up
/// to the row's bound.
pub const RETRY_MS: i64 = 60_000;

/// `fleet_watch`'s row for one input, as the settle reads it.
pub(crate) const WATCH_ROW: &str = "SELECT id,content,orphaned_at,observed_at,max_age_ms,\
     poll_at,failures FROM fleet_watch WHERE kind=?1 AND scope=?2 AND key=?3";
/// A repository's input rows, as the settle diff reads them.
pub(crate) const INPUT_ROWS: &str =
    "SELECT watch,read,max_age_ms FROM fleet_inputs WHERE installation=?1 AND repo=?2";
/// The repositories with input rows in one installation.
pub(crate) const INPUT_REPOS: &str = "SELECT DISTINCT repo FROM fleet_inputs WHERE installation=?1";
/// Deletes a repository's input rows in the installation that holds it,
/// before its `server_repositories` row goes. Rows a transfer left under
/// another installation go with that installation's next listing.
pub(crate) const DELETE_REPO_INPUTS: &str = "DELETE FROM fleet_inputs WHERE repo=?1 \
     AND installation=(SELECT installation FROM server_repositories WHERE repo=?1) RETURNING watch";
/// Whether a repository is still one of its installation's, as a settle
/// checks before writing its input rows.
pub(crate) const LISTED: &str =
    "SELECT 1 FROM server_repositories WHERE installation=?1 AND repo=?2";
/// The repositories reading one watch row: the reverse lookup a poller
/// takes from a changed row to the repositories to wake.
pub const DEPENDENTS: &str = "SELECT installation,repo FROM fleet_inputs WHERE watch=?1";
/// The shortest bound among one watch row's dependents.
pub(crate) const SHORTEST_BOUND: &str = "SELECT min(max_age_ms) FROM fleet_inputs WHERE watch=?1";
/// Marks the watch rows with no dependents, from `?1` on, and stops
/// polling them.
pub(crate) const MARK_ORPHANS: &str = "UPDATE fleet_watch SET orphaned_at=?1,poll_at=9223372036854775807 \
     WHERE orphaned_at IS NULL AND NOT EXISTS (SELECT 1 FROM fleet_inputs WHERE watch=fleet_watch.id)";
/// Deletes the watch rows that have had no dependents since before `?1`.
pub(crate) const PRUNE_ORPHANS: &str = "DELETE FROM fleet_watch WHERE orphaned_at<?1 \
     AND NOT EXISTS (SELECT 1 FROM fleet_inputs WHERE watch=fleet_watch.id)";
/// The rows due for a poll at `?1`, oldest first, at most `?2`.
pub(crate) const DUE: &str = "SELECT id,kind,scope,key,source,max_age_ms,failures FROM fleet_watch \
     WHERE poll_at<=?1 ORDER BY poll_at LIMIT ?2";
/// One watch row's freshness, as a run reads it.
pub(crate) const FRESHNESS: &str =
    "SELECT observed_at,max_age_ms,content FROM fleet_watch WHERE kind=?1 AND scope=?2 AND key=?3";

/// The row's scope column: '' for a public row, else the installation and
/// the credential scope digest.
pub fn scope_column(installation: u64, scope: Option<&str>) -> String {
    scope.map_or_else(String::new, |digest| format!("{installation}:{digest}"))
}

/// The installation and credential scope digest of a scope column; `None`
/// for a public row's ''.
pub fn parse_scope(column: &str) -> Option<(u64, &str)> {
    let (installation, digest) = column.split_once(':')?;
    Some((installation.parse().ok()?, digest))
}

/// When a row last observed at `observed_at` is next polled: at its phase,
/// a slot fixed by `seed` in every period of its bound less a margin
/// (a twentieth of the bound, 30 seconds to five minutes), so a row is
/// re-read once per period whatever its observations, rows spread evenly
/// over the period instead of clustering where they were first read, and a
/// run finds a row fresh while the poller keeps up. Lateness does not
/// accumulate: the next slot is counted from the period, not from the
/// observation. Due at once when it was never observed; never with a zero
/// bound.
/// EXPERIMENT: batched polling for batchable sources (OSV listings and
/// GraphQL tag and ref digests), on when `PATCHULA_EXP_BATCHED` is set.
pub fn exp_batched() -> bool {
    std::env::var_os("PATCHULA_EXP_BATCHED").is_some()
}
/// EXPERIMENT: the kinds batched polling pulls forward.
fn exp_batchable(kind: Kind) -> bool {
    matches!(kind, Kind::Advisory | Kind::Ref | Kind::Tag)
}
/// EXPERIMENT: a batched row's next poll, one period after this one, so
/// rows polled together stay together; still inside the bound.
fn exp_next_batched(observed_at: i64, max_age_ms: i64) -> i64 {
    let margin = (max_age_ms / 20).clamp(30_000, 300_000).min(max_age_ms / 2);
    observed_at + (max_age_ms - margin).max(1)
}

pub(crate) fn next_poll(seed: &str, observed_at: Option<i64>, max_age_ms: i64) -> i64 {
    if max_age_ms <= 0 {
        return NEVER;
    }
    let Some(at) = observed_at else {
        return 0;
    };
    let margin = (max_age_ms / 20).clamp(30_000, 300_000).min(max_age_ms / 2);
    let period = (max_age_ms - margin).max(1);
    // FNV-1a: stable across builds, which a std hasher is not.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in seed.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let phase = (hash % period as u64) as i64;
    let slot = at - at.rem_euclid(period) + phase;
    if slot > at {
        slot
    } else {
        slot.saturating_add(period)
    }
}

/// When a row is polled again after its `failures`-th failure in a row at
/// `now`: from [`RETRY_MS`], doubling, up to its bound.
pub(crate) fn retry_at(now: i64, failures: i64, max_age_ms: i64) -> i64 {
    let backoff = RETRY_MS.saturating_mul(1 << (failures - 1).clamp(0, 30));
    now.saturating_add(backoff.min(max_age_ms.max(RETRY_MS)))
}

/// One watch row as the settle reads it.
struct Watched {
    id: i64,
    content: Option<String>,
    orphaned: bool,
    observed_at: Option<i64>,
    max_age_ms: i64,
    poll_at: i64,
    failures: i64,
}

/// Replaces `repo`'s input rows with `inputs`, writing only the rows that
/// changed, and brings each watch row's content to the newest observation
/// and its bound to the shortest among its dependents. A row the settle
/// moves to new content wakes every other repository that read something
/// else from it, `coalesce_ms` on, as a poll that found the change would:
/// the next poll finds the row as the run left it and wakes nobody.
pub(crate) fn settle(
    tx: &Transaction<'_>,
    installation: u64,
    repo: &str,
    inputs: &[Input],
    now: i64,
    coalesce_ms: i64,
) -> Result<Settled> {
    let started = std::time::Instant::now();
    let mut wanted: BTreeMap<i64, (Option<&str>, i64)> = BTreeMap::new();
    let mut kinds = BTreeMap::new();
    {
        let mut find = tx.prepare_cached(WATCH_ROW)?;
        let mut insert = tx.prepare_cached(
            "INSERT INTO fleet_watch (kind,scope,key,source,name,content,changed_at,\
             observed_at,max_age_ms,poll_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )?;
        let mut update = tx.prepare_cached(
            "UPDATE fleet_watch SET content=?2,\
             changed_at=CASE WHEN content IS ?2 THEN changed_at ELSE ?3 END,\
             observed_at=?4,poll_at=?5,failures=?6,orphaned_at=NULL WHERE id=?1",
        )?;
        let mut readers = tx.prepare_cached(OTHER_READERS)?;
        for input in inputs {
            let scope = scope_column(installation, input.scope.as_deref());
            let kind = input.kind.stored();
            let found = find
                .query_row(params![kind, scope, input.key], |r| {
                    Ok(Watched {
                        id: r.get(0)?,
                        content: r.get(1)?,
                        orphaned: r.get::<_, Option<i64>>(2)?.is_some(),
                        observed_at: r.get(3)?,
                        max_age_ms: r.get(4)?,
                        poll_at: r.get(5)?,
                        failures: r.get(6)?,
                    })
                })
                .optional()?;
            let observed_at = input.observed_at.filter(|_| input.content.is_some());
            let id = match found {
                Some(row) => {
                    // Only an observation at least as new moves the row: a
                    // run that read the store, or an older view, read what
                    // the row already holds or something the poller has
                    // since replaced. One from the same instant as the
                    // row's was stored after it, so it is what the store
                    // holds.
                    let newer =
                        observed_at.is_some_and(|at| row.observed_at.is_none_or(|seen| at >= seen));
                    if newer && input.content != row.content {
                        wake_readers(
                            tx,
                            &mut readers,
                            row.id,
                            input.kind,
                            input.content.as_deref(),
                            (installation, repo),
                            now + coalesce_ms,
                        )?;
                    }
                    if newer || row.orphaned {
                        let (content, observed_at, failures) = if newer {
                            (input.content.as_deref(), observed_at, 0)
                        } else {
                            (row.content.as_deref(), row.observed_at, row.failures)
                        };
                        // A row backing off keeps its retry; one the orphan
                        // pass stopped polling is scheduled again.
                        let poll_at = if failures > 0 && row.poll_at != NEVER {
                            row.poll_at
                        } else {
                            next_poll(&input.key, observed_at, row.max_age_ms)
                        };
                        update.execute(params![
                            row.id,
                            content,
                            now,
                            observed_at,
                            poll_at,
                            failures
                        ])?;
                    }
                    row.id
                }
                None => {
                    insert.execute(params![
                        kind,
                        scope,
                        input.key,
                        input.source,
                        input.name,
                        input.content,
                        now,
                        observed_at,
                        input.max_age_ms,
                        next_poll(&input.key, observed_at, input.max_age_ms),
                    ])?;
                    tx.last_insert_rowid()
                }
            };
            match wanted.entry(id) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert((input.content.as_deref(), input.max_age_ms));
                    *kinds.entry(input.kind).or_default() += 1;
                }
                // The same row listed twice keeps the shorter bound.
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let bound = &mut entry.get_mut().1;
                    *bound = (*bound).min(input.max_age_ms);
                }
            }
        }
    }
    let stored: BTreeMap<i64, (Option<String>, i64)> = {
        let mut query = tx.prepare_cached(INPUT_ROWS)?;
        query
            .query_map(params![installation as i64, repo], |r| {
                Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
            })?
            .collect::<std::result::Result<_, _>>()?
    };
    let mut written = 0;
    // Watch rows whose dependents' bounds moved: an input added, dropped
    // or given another bound.
    let mut bounds = Vec::new();
    {
        let mut delete = tx.prepare_cached(
            "DELETE FROM fleet_inputs WHERE installation=?1 AND repo=?2 AND watch=?3",
        )?;
        for watch in stored.keys().filter(|watch| !wanted.contains_key(watch)) {
            delete.execute(params![installation as i64, repo, watch])?;
            bounds.push(*watch);
            written += 1;
        }
        let mut upsert = tx.prepare_cached(
            "INSERT INTO fleet_inputs (installation,repo,watch,read,max_age_ms) \
             VALUES (?1,?2,?3,?4,?5) ON CONFLICT(installation,repo,watch) \
             DO UPDATE SET read=excluded.read,max_age_ms=excluded.max_age_ms",
        )?;
        for (watch, (read, bound)) in &wanted {
            let known = stored.get(watch);
            if known.map(|(read, bound)| (read.as_deref(), *bound)) != Some((*read, *bound)) {
                upsert.execute(params![installation as i64, repo, watch, read, bound])?;
                if known.is_none_or(|(_, known)| known != bound) {
                    bounds.push(*watch);
                }
                written += 1;
            }
        }
    }
    rebound(tx, &bounds)?;
    Ok(Settled {
        installation,
        repo: repo.to_owned(),
        inputs: kinds,
        written,
        micros: started.elapsed().as_micros() as u64,
    })
}

/// Wakes, at `at`, every repository but `except` that read something other
/// than `content` from watch row `id`, which just changed to it.
fn wake_readers(
    tx: &Transaction<'_>,
    readers: &mut rusqlite::CachedStatement<'_>,
    id: i64,
    kind: Kind,
    content: Option<&str>,
    except: (u64, &str),
    at: i64,
) -> Result<usize> {
    let cause = crate::queue::Attribution::cause(crate::queue::Cause::Upstream(kind));
    let woken: Vec<(i64, String)> = readers
        .query_map(params![id, content, except.0 as i64, except.1], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    for (installation, repo) in &woken {
        crate::queue::enqueue_in(
            tx,
            &crate::queue::Work::new(*installation as u64, repo.clone()),
            &cause,
            at,
        )?;
    }
    Ok(woken.len())
}

/// The readers of a watch row other than one repository, by what they
/// read: [`wake_readers`]' query.
const OTHER_READERS: &str = "SELECT installation,repo FROM fleet_inputs WHERE watch=?1 \
     AND read IS NOT ?2 AND NOT (installation=?3 AND repo=?4)";

/// Brings each of `watches`' bound to the shortest among its dependents,
/// and its next poll with it, after any change to their input rows: a
/// settle, a removal or a listing. A row left with no dependents keeps its
/// bound until the orphan pass stops polling it; one that has dependents
/// but nothing schedules is scheduled again.
pub(crate) fn rebound(tx: &Transaction<'_>, watches: &[i64]) -> Result<()> {
    let watches: std::collections::BTreeSet<i64> = watches.iter().copied().collect();
    let mut shortest = tx.prepare_cached(SHORTEST_BOUND)?;
    let mut read = tx.prepare_cached(
        "SELECT key,observed_at,max_age_ms,poll_at,failures FROM fleet_watch WHERE id=?1",
    )?;
    let mut update =
        tx.prepare_cached("UPDATE fleet_watch SET max_age_ms=?2,poll_at=?3 WHERE id=?1")?;
    for watch in watches {
        let Some(bound) = shortest.query_row([watch], |r| r.get::<_, Option<i64>>(0))? else {
            continue;
        };
        let (key, observed_at, max_age_ms, poll_at, failures) = read.query_row([watch], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        if bound == max_age_ms && (poll_at != NEVER || bound <= 0) {
            continue;
        }
        let scheduled = next_poll(&key, observed_at, bound);
        // A row backing off after failures keeps its retry unless the new
        // bound comes first.
        let poll_at = if failures > 0 && poll_at != NEVER {
            poll_at.min(scheduled)
        } else {
            scheduled
        };
        update.execute(params![watch, bound, poll_at])?;
    }
    Ok(())
}

/// Deletes the input rows of `installation`'s repositories not in `listed`.
pub(crate) fn retain_listed(
    tx: &Transaction<'_>,
    installation: u64,
    listed: &std::collections::HashSet<&str>,
) -> Result<()> {
    let repos: Vec<String> = {
        let mut query = tx.prepare_cached(INPUT_REPOS)?;
        query
            .query_map([installation as i64], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    let mut delete = tx.prepare_cached(
        "DELETE FROM fleet_inputs WHERE installation=?1 AND repo=?2 RETURNING watch",
    )?;
    let mut watches = Vec::new();
    for repo in repos.iter().filter(|repo| !listed.contains(repo.as_str())) {
        for watch in delete.query_map(params![installation as i64, repo], |r| r.get(0))? {
            watches.push(watch?);
        }
    }
    drop(delete);
    rebound(tx, &watches)
}

/// The index of the `share` percentile in `len` sorted values, by nearest
/// rank: the smallest value at least `share` percent of them do not exceed.
pub fn nearest_rank(len: usize, share: usize) -> usize {
    (len * share).div_ceil(100).clamp(1, len.max(1)) - 1
}

/// A watch row due for a poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Due {
    pub id: i64,
    pub kind: Kind,
    /// The scope column: '' for a public row, else what [`parse_scope`]
    /// reads.
    pub scope: String,
    pub key: String,
    /// The source or ecosystem the row was read from.
    pub source: String,
    pub max_age_ms: i64,
    pub failures: i64,
}

/// What a poll of one watch row found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Poll {
    /// Upstream answered; `content` hashes the answer, as a run's input
    /// would.
    Observed { content: String },
    /// The read failed; the row keeps its content and backs off.
    Failed,
    /// The poller cannot read the row (no installation serves its scope any
    /// more, or nothing is stored to read it from); runs that still list it
    /// read it themselves. Polled again after its bound.
    Deferred,
}

/// What a batch of polls wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Polled {
    /// Rows whose content changed.
    pub changed: usize,
    /// Repositories those changes queued.
    pub woken: usize,
    /// Rows whose read failed.
    pub failed: usize,
}

/// A watch row's freshness, as a run reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Freshness {
    pub observed_at: Option<i64>,
    pub max_age_ms: i64,
    pub content: Option<String>,
}
impl Freshness {
    /// Whether a run at `now` whose own bound for the row is `bound` may
    /// serve it from the store: it holds an answer upstream confirmed
    /// within the shorter of the row's bound and the run's. The run's own
    /// counts because the row's covers only dependents already settled: a
    /// repository that starts reading a key, or waits less for it, must
    /// not be served by a bound a slower reader set.
    pub fn fresh(&self, now: i64, bound: i64) -> bool {
        let bound = self.max_age_ms.min(bound);
        self.content.is_some()
            && bound > 0
            && self
                .observed_at
                .is_some_and(|at| at <= now && now - at < bound)
    }
}

/// One of a repository's settled input rows with its watch row, as a
/// quiet check's replay reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub kind: Kind,
    /// The watch row's scope column ([`scope_column`]).
    pub scope: String,
    pub key: String,
    /// The watch row's freshness: its content, when upstream last
    /// confirmed it, and its bound.
    pub row: Freshness,
    /// The bound the repository's own input row carries.
    pub max_age_ms: i64,
}

/// A repository's settled input rows joined with their watch rows.
pub(crate) const LISTED_INPUTS: &str = "SELECT w.kind,w.scope,w.key,w.content,w.observed_at,\
     w.max_age_ms,i.max_age_ms FROM fleet_inputs i JOIN fleet_watch w ON w.id=i.watch \
     WHERE i.installation=?1 AND i.repo=?2";

impl Cache {
    /// Records what a run read fresh outside its settle (the catalogs a
    /// write reads again first) on the watch rows `repo` reads under
    /// `kind` and each key: a row whose observation is no newer than
    /// `observed_at` and whose content differs takes the new content and
    /// wakes, `coalesce_ms` on, every other repository that read something
    /// else from it, as a poll that found the change would. Without it the
    /// store would hold content the row never names, and the next poll,
    /// finding the store's content, would wake nobody. Returns the
    /// repositories woken.
    pub async fn observed_reads(
        &self,
        installation: u64,
        repo: &str,
        kind: Kind,
        observed: Vec<(String, String)>,
        observed_at: i64,
        coalesce_ms: i64,
    ) -> Result<usize> {
        let repo = repo.to_owned();
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let mut woken = 0;
            {
                let mut rows = tx.prepare_cached(
                    "SELECT w.id,w.content,w.observed_at,w.max_age_ms FROM fleet_inputs i \
                     JOIN fleet_watch w ON w.id=i.watch \
                     WHERE i.installation=?1 AND i.repo=?2 AND w.kind=?3 AND w.key=?4",
                )?;
                let mut update = tx.prepare_cached(
                    "UPDATE fleet_watch SET content=?2,changed_at=?3,observed_at=?3,poll_at=?4,\
                     failures=0 WHERE id=?1",
                )?;
                let mut readers = tx.prepare_cached(OTHER_READERS)?;
                for (key, content) in &observed {
                    let found: Vec<(i64, Option<String>, Option<i64>, i64)> = rows
                        .query_map(
                            params![installation as i64, repo, kind.stored(), key],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )?
                        .collect::<std::result::Result<_, _>>()?;
                    for (id, held, seen, max_age_ms) in found {
                        if held.as_deref() == Some(content.as_str())
                            || seen.is_some_and(|seen| seen > observed_at)
                        {
                            continue;
                        }
                        update.execute(params![
                            id,
                            content,
                            observed_at,
                            next_poll(key, Some(observed_at), max_age_ms)
                        ])?;
                        woken += wake_readers(
                            &tx,
                            &mut readers,
                            id,
                            kind,
                            Some(content),
                            (installation, &repo),
                            observed_at + coalesce_ms,
                        )?;
                    }
                }
            }
            tx.commit()?;
            Ok(woken)
        })
        .await
    }
}

#[cfg(feature = "testing")]
impl Cache {
    /// Settles `repo`'s `inputs` in `installation` at `now`, as a claim
    /// that finishes done would, without the queue. Test builds only.
    pub async fn settle_inputs(
        &self,
        installation: u64,
        repo: &str,
        inputs: Vec<Input>,
        now: i64,
    ) -> Result<Settled> {
        let repo = repo.to_owned();
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let settled = settle(&tx, installation, &repo, &inputs, now, 0)?;
            tx.commit()?;
            Ok(settled)
        })
        .await
    }
}

impl Cache {
    /// The input rows `repo`'s last settle in `installation` wrote, each with
    /// its watch row: what a quiet check's replay may read digests from.
    pub async fn listed_inputs(&self, installation: u64, repo: &str) -> Result<Vec<Listed>> {
        let repo = repo.to_owned();
        self.read(move |store| {
            let mut query = store.conn.prepare_cached(LISTED_INPUTS)?;
            let rows = query
                .query_map(params![installation as i64, repo], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        Freshness {
                            content: r.get(3)?,
                            observed_at: r.get(4)?,
                            max_age_ms: r.get(5)?,
                        },
                        r.get::<_, i64>(6)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows
                .into_iter()
                .filter_map(|(kind, scope, key, row, max_age_ms)| {
                    Some(Listed {
                        kind: Kind::from_stored(kind)?,
                        scope,
                        key,
                        row,
                        max_age_ms,
                    })
                })
                .collect())
        })
        .await
    }

    /// The repositories of `installation` whose input rows list watch row
    /// `watch`, each with whether it is private, by name: a mise listing's
    /// poll is made for one of them, as a batch's lookup is made for a
    /// repository that asked for the tool.
    pub async fn watch_dependents(
        &self,
        watch: i64,
        installation: u64,
    ) -> Result<Vec<(String, bool)>> {
        self.read(move |store| {
            let mut query = store.conn.prepare_cached(
                "SELECT i.repo,r.private FROM fleet_inputs i JOIN server_repositories r \
                 ON r.repo=i.repo AND r.installation=i.installation \
                 WHERE i.watch=?1 AND i.installation=?2 ORDER BY i.repo",
            )?;
            let rows = query
                .query_map(params![watch, installation as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Up to `limit` watch rows due for a poll at `now`, oldest due first.
    pub async fn due_watches(&self, now: i64, limit: usize) -> Result<Vec<Due>> {
        self.read(move |store| {
            let mut query = store.conn.prepare_cached(DUE)?;
            let rows = query
                .query_map(params![now, limit as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut rows = rows;
            // EXPERIMENT: a batchable source with a row due polls every row
            // of it due within the next quarter of its bound too.
            if exp_batched() {
                let groups: std::collections::BTreeSet<(i64, String)> = rows
                    .iter()
                    .filter(|row| Kind::from_stored(row.1).is_some_and(exp_batchable))
                    .map(|row| (row.1, row.2.clone()))
                    .collect();
                let seen: std::collections::BTreeSet<i64> = rows.iter().map(|row| row.0).collect();
                let mut ahead = store.conn.prepare_cached(
                    "SELECT id,kind,scope,key,source,max_age_ms,failures FROM fleet_watch \
                     WHERE kind=?1 AND scope=?2 AND max_age_ms>0 \
                     AND poll_at<=?3+max_age_ms/4 ORDER BY poll_at LIMIT ?4",
                )?;
                for (kind, scope) in groups {
                    let more = ahead
                        .query_map(params![kind, scope, now, limit as i64], |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, i64>(5)?,
                                r.get::<_, i64>(6)?,
                            ))
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    rows.extend(more.into_iter().filter(|row| !seen.contains(&row.0)));
                }
            }
            Ok(rows
                .into_iter()
                .filter_map(|(id, kind, scope, key, source, max_age_ms, failures)| {
                    Some(Due {
                        id,
                        kind: Kind::from_stored(kind)?,
                        scope,
                        key,
                        source,
                        max_age_ms,
                        failures,
                    })
                })
                .collect())
        })
        .await
    }

    /// Writes what polls started at `now` found, except on a row a run
    /// observed at `now` or later meanwhile: an observation replaces the
    /// content, confirms it and schedules the next poll inside the bound; a
    /// failure keeps the content and backs off from [`RETRY_MS`] up to the
    /// bound; a deferred row is polled again after its bound.
    pub async fn polled(
        &self,
        mut polls: Vec<(i64, Poll)>,
        now: i64,
        coalesce_ms: i64,
    ) -> Result<Polled> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let mut polled = Polled::default();
            {
                let mut read = tx.prepare_cached(
                    "SELECT key,content,max_age_ms,failures,observed_at,orphaned_at IS NOT NULL,\
                     kind FROM fleet_watch WHERE id=?1",
                )?;
                // A changed row wakes each repository that read something
                // else from it, in the transaction that writes the change.
                let mut readers = tx.prepare_cached(
                    "SELECT installation,repo FROM fleet_inputs WHERE watch=?1 AND read IS NOT ?2",
                )?;
                let mut observed = tx.prepare_cached(
                    "UPDATE fleet_watch SET content=?2,\
                     changed_at=CASE WHEN content IS ?2 THEN changed_at ELSE ?3 END,\
                     observed_at=?3,poll_at=?4,failures=0 WHERE id=?1",
                )?;
                let mut reschedule =
                    tx.prepare_cached("UPDATE fleet_watch SET poll_at=?2,failures=?3 WHERE id=?1")?;
                for (id, poll) in std::mem::take(&mut polls) {
                    // A row pruned or re-scoped since it was read is gone.
                    let Some((key, content, max_age_ms, failures, observed_at, orphaned, kind)) =
                        read.query_row([id], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, i64>(3)?,
                                r.get::<_, Option<i64>>(4)?,
                                r.get::<_, bool>(5)?,
                                r.get::<_, i64>(6)?,
                            ))
                        })
                        .optional()?
                    else {
                        continue;
                    };
                    // The orphan pass stopped polling the row while the poll
                    // was in flight: it stays stopped until a run lists it.
                    let max_age_ms = if orphaned { 0 } else { max_age_ms };
                    // A run settled an observation at least as new while
                    // the poll was in flight: it stands, whatever the poll
                    // found.
                    if observed_at.is_some_and(|seen| seen >= now) {
                        continue;
                    }
                    match poll {
                        Poll::Observed { content: found } => {
                            if content.as_deref() != Some(found.as_str()) {
                                polled.changed += 1;
                                let cause = crate::queue::Attribution::cause(
                                    crate::queue::Cause::Upstream(
                                        Kind::from_stored(kind).unwrap_or(Kind::Catalog),
                                    ),
                                );
                                let woken: Vec<(i64, String)> = readers
                                    .query_map(params![id, found], |r| Ok((r.get(0)?, r.get(1)?)))?
                                    .collect::<std::result::Result<_, _>>()?;
                                for (installation, repo) in woken {
                                    crate::queue::enqueue_in(
                                        &tx,
                                        &crate::queue::Work::new(installation as u64, repo),
                                        &cause,
                                        now + coalesce_ms,
                                    )?;
                                    polled.woken += 1;
                                }
                            }
                            let next = match Kind::from_stored(kind) {
                                Some(kind)
                                    if exp_batched() && exp_batchable(kind) && max_age_ms > 0 =>
                                {
                                    exp_next_batched(now, max_age_ms)
                                }
                                _ => next_poll(&key, Some(now), max_age_ms),
                            };
                            observed.execute(params![id, found, now, next])?;
                        }
                        Poll::Failed => {
                            polled.failed += 1;
                            let failures = failures + 1;
                            let poll_at = if max_age_ms > 0 {
                                retry_at(now, failures, max_age_ms)
                            } else {
                                NEVER
                            };
                            reschedule.execute(params![id, poll_at, failures])?;
                        }
                        Poll::Deferred => {
                            let poll_at = if max_age_ms > 0 {
                                now.saturating_add(max_age_ms)
                            } else {
                                NEVER
                            };
                            reschedule.execute(params![id, poll_at, failures])?;
                        }
                    }
                }
            }
            tx.commit()?;
            Ok(polled)
        })
        .await
    }

    /// The freshness of the watch rows of `kind` under `scope` (a
    /// [`scope_column`]) named by `keys`; a key with no row is absent.
    pub async fn freshness(
        &self,
        kind: Kind,
        scope: String,
        keys: Vec<String>,
    ) -> Result<BTreeMap<String, Freshness>> {
        self.read(move |store| {
            let mut query = store.conn.prepare_cached(FRESHNESS)?;
            let mut found = BTreeMap::new();
            for key in &keys {
                if let Some(freshness) = query
                    .query_row(params![kind.stored(), scope, key], |r| {
                        Ok(Freshness {
                            observed_at: r.get(0)?,
                            max_age_ms: r.get(1)?,
                            content: r.get(2)?,
                        })
                    })
                    .optional()?
                {
                    found.insert(key.clone(), freshness);
                }
            }
            Ok(found)
        })
        .await
    }

    /// Marks the watch rows that have no dependents as of `now` and deletes
    /// those that have had none for [`ORPHAN_MS`]. Returns how many it
    /// deleted.
    pub async fn prune_watch(&self, now: i64) -> Result<usize> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let deleted = tx.execute(PRUNE_ORPHANS, [now - ORPHAN_MS])?;
            tx.execute(MARK_ORPHANS, [now])?;
            tx.commit()?;
            Ok(deleted)
        })
        .await
    }

    /// The watch and input tables' size and overlap.
    pub async fn watch_summary(&self) -> Result<Summary> {
        self.read(|store| {
            let mut summary = Summary::default();
            let mut query = store
                .conn
                .prepare("SELECT kind,count(*) FROM fleet_watch GROUP BY kind")?;
            for row in query.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u64))
            })? {
                let (kind, count) = row?;
                if let Some(kind) = Kind::from_stored(kind) {
                    summary.watched.insert(kind, count);
                }
            }
            summary.inputs = store
                .conn
                .query_row("SELECT count(*) FROM fleet_inputs", [], |r| {
                    r.get::<_, i64>(0)
                })? as u64;
            let mut query = store
                .conn
                .prepare("SELECT count(*) AS n FROM fleet_inputs GROUP BY watch ORDER BY n")?;
            let counts: Vec<u64> = query
                .query_map([], |r| r.get::<_, i64>(0).map(|n| n as u64))?
                .collect::<std::result::Result<_, _>>()?;
            if !counts.is_empty() {
                summary.dependents_max = counts[counts.len() - 1];
                summary.dependents_p50 = counts[nearest_rank(counts.len(), 50)];
                summary.dependents_p90 = counts[nearest_rank(counts.len(), 90)];
            }
            Ok(summary)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, queue::*};

    fn input(kind: Kind, key: &str, content: &str) -> Input {
        Input {
            kind,
            scope: (kind == Kind::Ref).then(|| "scope".to_owned()),
            key: key.into(),
            source: "npm".into(),
            name: key.into(),
            content: Some(content.into()),
            observed_at: Some(0),
            max_age_ms: HOUR,
        }
    }

    const HOUR: i64 = 3_600_000;

    async fn cache() -> Cache {
        Cache::open(":memory:", Options::default()).await.unwrap()
    }

    fn only_inputs(inputs: Vec<Input>) -> crate::settled::Settle {
        crate::settled::Settle {
            inputs: Some(inputs),
            update: None,
            follow: Vec::new(),
        }
    }
    /// Claims `repo`'s queued work and finishes it as `finish`, settling
    /// `inputs` when given.
    async fn run(
        cache: &Cache,
        repo: &str,
        finish: Finish,
        inputs: Option<Vec<Input>>,
    ) -> Vec<Settled> {
        cache
            .repositories_added(1, vec![(repo.into(), false)], 0)
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                vec![Work::new(1, repo)],
                [crate::queue::Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(i64::MAX / 2, 10).await.unwrap();
        let settle = inputs
            .map(|inputs| BTreeMap::from([(repo.to_owned(), only_inputs(inputs))]))
            .unwrap_or_default();
        cache
            .finish_work(finish.all(claims), settle, 0, 0)
            .await
            .unwrap()
    }

    /// `repo`'s input rows as `(kind, key, read)`.
    async fn rows(cache: &Cache, repo: &str) -> Vec<(i64, String, Option<String>)> {
        let repo = repo.to_owned();
        cache
            .read(move |store| {
                let mut query = store.conn.prepare(
                    "SELECT w.kind,w.key,i.read FROM fleet_inputs i JOIN fleet_watch w \
                     ON w.id=i.watch WHERE i.repo=?1 ORDER BY w.kind,w.key",
                )?;
                Ok(query
                    .query_map([&repo], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap()
    }

    async fn watch_rows(cache: &Cache) -> i64 {
        cache
            .read(|store| {
                Ok(store
                    .conn
                    .query_row("SELECT count(*) FROM fleet_watch", [], |r| r.get(0))?)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_complete_run_settles_what_it_read_and_shares_watch_rows() {
        let cache = cache().await;
        let a = vec![
            input(Kind::Catalog, "left-pad", "c1"),
            input(Kind::Advisory, "left-pad@1", "a1"),
            input(Kind::Ref, "actions/checkout@v4", "sha"),
        ];
        let settled = run(&cache, "o/a", Finish::Done, Some(a)).await;
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].written, 3);
        assert_eq!(
            settled[0].inputs,
            BTreeMap::from([(Kind::Catalog, 1), (Kind::Advisory, 1), (Kind::Ref, 1)])
        );
        assert_eq!(rows(&cache, "o/a").await.len(), 3);
        // A second repository reading the same public catalog shares its row.
        run(
            &cache,
            "o/b",
            Finish::Done,
            Some(vec![input(Kind::Catalog, "left-pad", "c1")]),
        )
        .await;
        assert_eq!(watch_rows(&cache).await, 3);
        let summary = cache.watch_summary().await.unwrap();
        assert_eq!(summary.inputs, 4);
        assert_eq!(summary.dependents_max, 2);
        assert_eq!(summary.watched[&Kind::Catalog], 1);
    }

    #[tokio::test]
    async fn a_run_that_does_not_complete_leaves_the_old_rows() {
        let cache = cache().await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![input(Kind::Catalog, "left-pad", "c1")]),
        )
        .await;
        for finish in [Finish::Failed, Finish::Requeue] {
            // The server passes no inputs for a run that did not complete;
            // even inputs given for a claim that did not finish done are
            // not settled.
            let settled = run(
                &cache,
                "o/a",
                finish,
                Some(vec![input(Kind::Catalog, "other", "c2")]),
            )
            .await;
            assert!(settled.is_empty());
            assert_eq!(
                rows(&cache, "o/a").await,
                vec![(0, "left-pad".into(), Some("c1".into()))]
            );
        }
    }

    #[tokio::test]
    async fn the_settle_writes_only_the_rows_that_changed() {
        let cache = cache().await;
        let mut inputs: Vec<Input> = (0..50)
            .map(|i| input(Kind::Catalog, &format!("p{i}"), "c"))
            .collect();
        assert_eq!(
            run(&cache, "o/a", Finish::Done, Some(inputs.clone())).await[0].written,
            50
        );
        assert_eq!(
            run(&cache, "o/a", Finish::Done, Some(inputs.clone())).await[0].written,
            0
        );
        // One read changed, one input gone, one new.
        inputs[0].content = Some("changed".into());
        inputs.pop();
        inputs.push(input(Kind::Advisory, "q", "a"));
        let settled = run(&cache, "o/a", Finish::Done, Some(inputs)).await;
        assert_eq!(settled[0].written, 3);
        let rows = rows(&cache, "o/a").await;
        assert_eq!(rows.len(), 50);
        assert!(rows.contains(&(0, "p0".into(), Some("changed".into()))));
        assert!(!rows.iter().any(|row| row.1 == "p49"));
    }

    #[tokio::test]
    async fn scoped_rows_are_kept_per_installation() {
        let cache = cache().await;
        let tx_inputs = vec![input(Kind::Ref, "actions/checkout@v4", "sha")];
        cache
            .call(move |store| {
                let tx = store.conn.transaction()?;
                settle(&tx, 1, "o/a", &tx_inputs, 0, 0)?;
                settle(&tx, 2, "p/a", &tx_inputs, 0, 0)?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(watch_rows(&cache).await, 2);
    }

    #[tokio::test]
    async fn removal_deletes_the_repositorys_input_rows() {
        let cache = cache().await;
        for repo in ["o/a", "o/b", "o/c"] {
            cache
                .repositories_listed(1, vec![(repo.into(), false)], 0)
                .await
                .unwrap();
            run(
                &cache,
                repo,
                Finish::Done,
                Some(vec![input(Kind::Catalog, "left-pad", "c1")]),
            )
            .await;
        }
        cache
            .repositories_removed(vec!["o/a".into()])
            .await
            .unwrap();
        assert!(rows(&cache, "o/a").await.is_empty());
        // A listing that no longer names a repository removes its rows.
        cache
            .repositories_listed(1, vec![("o/c".into(), false)], 0)
            .await
            .unwrap();
        assert!(rows(&cache, "o/b").await.is_empty());
        assert_eq!(rows(&cache, "o/c").await.len(), 1);
        // So does an installation the server no longer serves.
        cache.repositories_retain(vec![2]).await.unwrap();
        assert!(rows(&cache, "o/c").await.is_empty());
    }

    #[tokio::test]
    async fn a_repository_removed_during_its_run_settles_nothing() {
        let cache = cache().await;
        cache
            .repositories_added(1, vec![("o/a".into(), false)], 0)
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                vec![Work::new(1, "o/a")],
                [crate::queue::Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(i64::MAX / 2, 10).await.unwrap();
        // The webhook lands while the claim runs.
        cache
            .repositories_removed(vec!["o/a".into()])
            .await
            .unwrap();
        let settle = BTreeMap::from([(
            "o/a".to_owned(),
            only_inputs(vec![input(Kind::Catalog, "left-pad", "c1")]),
        )]);
        let settled = cache
            .finish_work(Finish::Done.all(claims), settle, 0, 0)
            .await
            .unwrap();
        assert!(settled.is_empty());
        assert!(rows(&cache, "o/a").await.is_empty());
        // The watch row it would have read is never created.
        assert_eq!(watch_rows(&cache).await, 0);
    }

    #[test]
    fn percentiles_are_by_nearest_rank() {
        assert_eq!(nearest_rank(1, 50), 0);
        assert_eq!(nearest_rank(1, 99), 0);
        // Two values: the median is the lower, the 99th percentile the
        // higher.
        assert_eq!(nearest_rank(2, 50), 0);
        assert_eq!(nearest_rank(2, 99), 1);
        assert_eq!(nearest_rank(10, 90), 8);
        assert_eq!(nearest_rank(100, 99), 98);
    }

    #[tokio::test]
    async fn a_watch_row_without_dependents_is_pruned_after_a_week() {
        let cache = cache().await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![
                input(Kind::Catalog, "kept", "c"),
                input(Kind::Catalog, "dropped", "c"),
            ]),
        )
        .await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![input(Kind::Catalog, "kept", "c")]),
        )
        .await;
        let start = 1_000_000_000_000;
        // The first pass only marks the orphan.
        assert_eq!(cache.prune_watch(start).await.unwrap(), 0);
        assert_eq!(watch_rows(&cache).await, 2);
        assert_eq!(cache.prune_watch(start + ORPHAN_MS - 1).await.unwrap(), 0);
        assert_eq!(cache.prune_watch(start + ORPHAN_MS + 1).await.unwrap(), 1);
        assert_eq!(watch_rows(&cache).await, 1);
        // A row listed again before the week is up is no longer an orphan.
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![input(Kind::Catalog, "dropped", "c")]),
        )
        .await;
        let later = start + 2 * ORPHAN_MS;
        cache.prune_watch(later).await.unwrap();
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![
                input(Kind::Catalog, "kept", "c"),
                input(Kind::Catalog, "dropped", "c"),
            ]),
        )
        .await;
        assert_eq!(cache.prune_watch(later + ORPHAN_MS + 1).await.unwrap(), 0);
        assert_eq!(watch_rows(&cache).await, 2);
    }

    /// `(max_age_ms, poll_at, observed_at)` of the watch row keyed `key`.
    /// Each row is polled at a phase of its own once per period (its bound
    /// less the margin), whenever it was observed: rows first read together
    /// spread over the period, and a late poll does not push the next one.
    #[test]
    fn polls_are_phase_locked_and_spread_over_the_period() {
        let period = HOUR - (HOUR / 20).clamp(30_000, 300_000);
        let mut slots = std::collections::BTreeSet::new();
        for index in 0..100 {
            let key = format!("pkg-{index}");
            let first = next_poll(&key, Some(0), HOUR);
            assert!(first > 0 && first <= period, "{key}: {first}");
            // Observed late, at the slot or just after it: the next poll is
            // one period on from the slot, not from the observation.
            assert_eq!(next_poll(&key, Some(first), HOUR), first + period);
            assert_eq!(next_poll(&key, Some(first + 60_000), HOUR), first + period);
            slots.insert(first / (period / 10));
        }
        assert_eq!(slots.len(), 10, "spread over every tenth of the period");
        assert_eq!(next_poll("pkg", None, HOUR), 0);
        assert_eq!(next_poll("pkg", Some(0), 0), NEVER);
    }

    /// A poll that finds new content queues the repositories that read
    /// something else from the row, in the same transaction, and not one
    /// that already read the new content.
    #[tokio::test]
    async fn a_changed_row_wakes_the_repositories_that_read_older_content() {
        let cache = cache().await;
        run(
            &cache,
            "o/old",
            Finish::Done,
            Some(vec![input(Kind::Catalog, "left-pad", "c1")]),
        )
        .await;
        // A reader that already holds the content the poll will find: its
        // older observation leaves the row as it was.
        let mut older = input(Kind::Catalog, "left-pad", "c2");
        older.observed_at = Some(-1);
        run(&cache, "o/new", Finish::Done, Some(vec![older])).await;
        assert!(
            cache
                .claim_batch(i64::MAX / 2, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let id = cache.due_watches(i64::MAX - 1, 10).await.unwrap()[0].id;
        let polled = cache
            .polled(
                vec![(
                    id,
                    Poll::Observed {
                        content: "c2".into(),
                    },
                )],
                10,
                0,
            )
            .await
            .unwrap();
        assert_eq!(polled.woken, 1);
        let claims = cache.claim_batch(i64::MAX / 2, 10).await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].work.repo, "o/old");
        assert_eq!(
            claims[0].attribution.causes,
            [crate::queue::Cause::Upstream(Kind::Catalog)].into()
        );
        // The same content again wakes nobody.
        let polled = cache
            .polled(
                vec![(
                    id,
                    Poll::Observed {
                        content: "c2".into(),
                    },
                )],
                20,
                0,
            )
            .await
            .unwrap();
        assert_eq!(polled.woken, 0);
    }

    async fn schedule(cache: &Cache, key: &str) -> (i64, i64, Option<i64>) {
        let key = key.to_owned();
        cache
            .read(move |store| {
                Ok(store.conn.query_row(
                    "SELECT max_age_ms,poll_at,observed_at FROM fleet_watch WHERE key=?1",
                    [&key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .await
            .unwrap()
    }

    fn bounded(key: &str, max_age_ms: i64, observed_at: i64) -> Input {
        Input {
            max_age_ms,
            observed_at: Some(observed_at),
            ..input(Kind::Catalog, key, "c")
        }
    }

    #[tokio::test]
    async fn a_run_that_moves_a_row_wakes_its_other_readers() {
        let cache = cache().await;
        for repo in ["o/a", "o/b"] {
            run(
                &cache,
                repo,
                Finish::Done,
                Some(vec![input(Kind::Catalog, "left-pad", "c1")]),
            )
            .await;
        }
        // A run reads newer content than the row holds: the row moves, and
        // the repository that read the old content runs, coalescing on.
        let mut newer = input(Kind::Catalog, "left-pad", "c2");
        newer.observed_at = Some(5);
        cache
            .repositories_added(1, vec![("o/c".into(), false)], 0)
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                vec![Work::new(1, "o/c")],
                [crate::queue::Cause::Manual],
                0,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(i64::MAX / 2, 10).await.unwrap();
        cache
            .finish_work(
                Finish::Done.all(claims),
                BTreeMap::from([("o/c".to_owned(), only_inputs(vec![newer]))]),
                10,
                30,
            )
            .await
            .unwrap();
        assert!(cache.claim_batch(39, 10).await.unwrap().is_empty());
        let mut woken: Vec<String> = cache
            .claim_batch(40, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|claim| claim.work.repo)
            .collect();
        woken.sort();
        assert_eq!(woken, ["o/a", "o/b"]);
        // The poll that follows finds the row as the run left it.
        let id = cache.due_watches(i64::MAX - 1, 10).await.unwrap()[0].id;
        let polled = cache
            .polled(
                vec![(
                    id,
                    Poll::Observed {
                        content: "c2".into(),
                    },
                )],
                50,
                0,
            )
            .await
            .unwrap();
        assert_eq!(polled.woken, 0);
    }

    #[tokio::test]
    async fn the_bound_is_the_shortest_among_dependents_and_follows_them() {
        let cache = cache().await;
        let day = 23 * HOUR;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![bounded("pad", day, 0)]),
        )
        .await;
        let (bound, poll_at, _) = schedule(&cache, "pad").await;
        assert_eq!(bound, day);
        assert!(poll_at > 0 && poll_at <= day, "{poll_at}");
        // A dependent with no wait shortens it, and the next poll with it.
        run(
            &cache,
            "o/b",
            Finish::Done,
            Some(vec![bounded("pad", HOUR, 0)]),
        )
        .await;
        let (bound, poll_at, _) = schedule(&cache, "pad").await;
        assert_eq!(bound, HOUR);
        assert!(poll_at <= HOUR, "{poll_at}");
        // Once it stops reading the key, the bound relaxes again.
        run(&cache, "o/b", Finish::Done, Some(vec![])).await;
        assert_eq!(schedule(&cache, "pad").await.0, day);
        // An unwatched input is never polled.
        run(
            &cache,
            "o/c",
            Finish::Done,
            Some(vec![bounded("tool", 0, 0)]),
        )
        .await;
        assert_eq!(schedule(&cache, "tool").await.1, NEVER);
    }

    #[tokio::test]
    async fn only_a_newer_observation_moves_a_row() {
        let cache = cache().await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![bounded("pad", HOUR, 1000)]),
        )
        .await;
        cache
            .polled(
                vec![(
                    1,
                    Poll::Observed {
                        content: "polled".into(),
                    },
                )],
                5000,
                0,
            )
            .await
            .unwrap();
        // A run that read an older view settles without undoing the poll.
        let older = Input {
            content: Some("old".into()),
            ..bounded("pad", HOUR, 2000)
        };
        run(&cache, "o/a", Finish::Done, Some(vec![older])).await;
        let freshness = cache
            .freshness(Kind::Catalog, String::new(), vec!["pad".into()])
            .await
            .unwrap();
        assert_eq!(freshness["pad"].content.as_deref(), Some("polled"));
        assert_eq!(freshness["pad"].observed_at, Some(5000));
        assert!(freshness["pad"].fresh(5000 + HOUR - 1, i64::MAX));
        assert!(!freshness["pad"].fresh(5000 + HOUR, i64::MAX));
        // A run whose own bound is shorter is held to it.
        assert!(!freshness["pad"].fresh(5000 + HOUR / 2, HOUR / 2));
    }

    #[tokio::test]
    async fn due_rows_come_oldest_first_and_orphans_are_not_polled() {
        let cache = cache().await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![
                bounded("late", HOUR, 0),
                bounded("early", HOUR, -HOUR / 2),
            ]),
        )
        .await;
        let due = cache.due_watches(2 * HOUR, 10).await.unwrap();
        let keys: Vec<&str> = due.iter().map(|row| row.key.as_str()).collect();
        assert_eq!(keys, ["early", "late"]);
        assert_eq!(cache.due_watches(2 * HOUR, 1).await.unwrap().len(), 1);
        run(&cache, "o/a", Finish::Done, Some(vec![])).await;
        cache.prune_watch(2 * HOUR).await.unwrap();
        assert!(cache.due_watches(2 * HOUR, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn removing_the_fastest_dependent_relaxes_the_bound() {
        let cache = cache().await;
        let day = 23 * HOUR;
        for (repo, bound) in [("o/a", day), ("o/b", HOUR)] {
            cache
                .repositories_listed(1, vec![("o/a".into(), false), ("o/b".into(), false)], 0)
                .await
                .unwrap();
            run(
                &cache,
                repo,
                Finish::Done,
                Some(vec![bounded("pad", bound, 0)]),
            )
            .await;
        }
        assert_eq!(schedule(&cache, "pad").await.0, HOUR);
        cache
            .repositories_removed(vec!["o/b".into()])
            .await
            .unwrap();
        assert_eq!(schedule(&cache, "pad").await.0, day);
        // So does a listing that drops it, and an installation that goes.
        run(
            &cache,
            "o/c",
            Finish::Done,
            Some(vec![bounded("pad", HOUR, 0)]),
        )
        .await;
        assert_eq!(schedule(&cache, "pad").await.0, HOUR);
        cache
            .repositories_listed(1, vec![("o/a".into(), false)], 0)
            .await
            .unwrap();
        assert_eq!(schedule(&cache, "pad").await.0, day);
    }

    #[tokio::test]
    async fn a_row_orphaned_while_backing_off_is_polled_again_once_listed() {
        let cache = cache().await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![bounded("pad", HOUR, 0)]),
        )
        .await;
        cache.polled(vec![(1, Poll::Failed)], 10, 0).await.unwrap();
        run(&cache, "o/a", Finish::Done, Some(vec![])).await;
        cache.prune_watch(20).await.unwrap();
        assert_eq!(schedule(&cache, "pad").await.1, NEVER);
        // Listed again by a run that read the store: no newer observation.
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![bounded("pad", HOUR, 0)]),
        )
        .await;
        let (_, poll_at, _) = schedule(&cache, "pad").await;
        assert!(poll_at <= HOUR, "{poll_at}");
    }

    #[tokio::test]
    async fn a_poll_never_overwrites_a_newer_settled_observation() {
        let cache = cache().await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![bounded("pad", HOUR, 0)]),
        )
        .await;
        // A run observes at 5000 while a poll that started at 4000 is in
        // flight.
        let newer = Input {
            content: Some("run".into()),
            ..bounded("pad", HOUR, 5000)
        };
        run(&cache, "o/a", Finish::Done, Some(vec![newer])).await;
        let polled = cache
            .polled(
                vec![(
                    1,
                    Poll::Observed {
                        content: "poll".into(),
                    },
                )],
                4000,
                0,
            )
            .await
            .unwrap();
        assert_eq!(polled.changed, 0);
        let freshness = cache
            .freshness(Kind::Catalog, String::new(), vec!["pad".into()])
            .await
            .unwrap();
        assert_eq!(freshness["pad"].content.as_deref(), Some("run"));
        assert_eq!(freshness["pad"].observed_at, Some(5000));
    }

    #[tokio::test]
    async fn a_poll_keeps_a_row_orphaned_while_it_ran_unpolled() {
        let cache = cache().await;
        run(
            &cache,
            "o/a",
            Finish::Done,
            Some(vec![bounded("pad", HOUR, 0)]),
        )
        .await;
        run(&cache, "o/a", Finish::Done, Some(vec![])).await;
        // The orphan pass runs while the poll is in flight.
        cache.prune_watch(10).await.unwrap();
        cache
            .polled(
                vec![(
                    1,
                    Poll::Observed {
                        content: "c2".into(),
                    },
                )],
                20,
                0,
            )
            .await
            .unwrap();
        assert_eq!(schedule(&cache, "pad").await.1, NEVER);
        assert!(
            cache
                .due_watches(i64::MAX - 1, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn the_settle_removal_and_reverse_lookup_use_indexes() {
        let cache = cache().await;
        let plans = cache
            .call(|store| {
                let mut plans = Vec::new();
                for sql in [
                    WATCH_ROW,
                    INPUT_ROWS,
                    INPUT_REPOS,
                    DELETE_REPO_INPUTS,
                    DEPENDENTS,
                    MARK_ORPHANS,
                    PRUNE_ORPHANS,
                    LISTED,
                    DUE,
                    FRESHNESS,
                    SHORTEST_BOUND,
                ] {
                    let mut statement = store.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let count = statement.parameter_count();
                    let values: Vec<i64> = vec![0; count];
                    let plan = statement
                        .query_map(rusqlite::params_from_iter(values), |row| {
                            row.get::<_, String>(3)
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    plans.push((sql, plan.join("\n")));
                }
                Ok(plans)
            })
            .await
            .unwrap();
        for (sql, plan) in &plans {
            if std::env::var_os("PATCHULA_PRINT_PLANS").is_some() {
                println!("{sql}\n{plan}\n");
            }
            assert!(
                !plan.contains("SCAN fleet_inputs") && !plan.contains("SCAN fleet_watch"),
                "{sql}:\n{plan}"
            );
        }
    }
}
