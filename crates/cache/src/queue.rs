//! Durable single-process queue and transactional webhook delivery deduplication.
use crate::{Cache, Result};
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};

/// Who waits for the work; the smaller value runs first. A trigger that
/// finds the repository already queued keeps the most urgent class, so a
/// person never waits behind a sweep they did not cause. It follows from
/// the causes ([`Cause::priority`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// A dashboard or pull request checkbox, a closed pull request, a push.
    Person = 0,
    /// A completed check event, the Count's own merge, an advisory.
    Check = 1,
    /// Everything else: discovery, the probe, due times, changed inputs.
    #[default]
    Background = 2,
}
impl Priority {
    /// What the queue stored; an unknown value waits behind all of them.
    fn stored(value: i64) -> Self {
        match value {
            0 => Self::Person,
            1 => Self::Check,
            _ => Self::Background,
        }
    }
}

/// Why a repository is queued. A claim carries every cause queued for it
/// since its last run; its [`Entry`] is the strongest among them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Cause {
    /// A person pushed to the default branch.
    Push,
    /// A person closed or edited one of the Count's pull requests.
    PullRequest,
    /// A person ticked a dashboard box.
    Dashboard,
    /// A check completed on these pull requests; it runs the repository
    /// only when one is the Count's and its settled answer reads checks.
    Check { prs: BTreeSet<u64> },
    /// The App was given the repository.
    Added,
    /// Discovery listed the repository, or is to list the installation.
    Discovery,
    /// A watch row the repository read changed.
    Upstream(crate::watch::Kind),
    /// The repository's settled due time passed.
    Due(crate::settled::DueReason),
    /// The catch-up probe found GitHub different from what the last run
    /// left.
    Probe(crate::settled::Difference),
    /// The Count merged one of his pull requests: the default branch moved.
    OwnWrite,
    /// Operator settings or the build changed.
    Settings,
    /// An earlier run of this work failed or was cut short.
    Retry,
    /// Work whose causes were not kept: queued before causes were typed,
    /// or none recorded.
    Recovered,
    /// A person asked for the run outside the queue's triggers.
    Manual,
    /// An input nothing polls is due again.
    Unwatched,
    /// The store fell behind and cannot answer.
    StaleStore,
}
/// How much a run must read afresh, weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Entry {
    /// Re-evaluate from the store; run only if the answer asks for it.
    Replay,
    /// Run, reading GitHub's state through the inventory.
    Inventory,
    /// Run with live reads, as a manual retry does.
    Full,
}
impl Cause {
    pub fn entry(&self) -> Entry {
        match self {
            Self::Upstream(_) | Self::Due(_) => Entry::Replay,
            Self::Push
            | Self::PullRequest
            | Self::Dashboard
            | Self::Check { .. }
            | Self::Added
            | Self::Discovery
            | Self::Probe(_)
            | Self::OwnWrite => Entry::Inventory,
            Self::Settings
            | Self::Retry
            | Self::Recovered
            | Self::Manual
            | Self::Unwatched
            | Self::StaleStore => Entry::Full,
        }
    }
    pub fn priority(&self) -> Priority {
        match self {
            Self::Push | Self::PullRequest | Self::Dashboard | Self::Manual => Priority::Person,
            Self::Check { .. } | Self::OwnWrite | Self::Upstream(crate::watch::Kind::Advisory) => {
                Priority::Check
            }
            _ => Priority::Background,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Work {
    pub installation: u64,
    /// Empty means discover repositories for this installation (not an engine batch).
    pub repo: String,
}
impl Work {
    pub fn new(installation: u64, repo: impl Into<String>) -> Self {
        Self {
            installation,
            repo: repo.into(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Claim {
    pub work: Work,
    pub attribution: Attribution,
    /// The most urgent class any trigger queued the work with.
    pub priority: Priority,
    /// Runs of this repository that ended in a requeue, in a row.
    pub requeues: i64,
    generation: i64,
}
impl Claim {
    /// The strongest entry among the claim's causes.
    pub fn entry(&self) -> Entry {
        self.attribution.entry()
    }
    /// The pull requests to verify first, when every cause is a check
    /// event (or a retry of one): `None` runs unconditionally.
    pub fn check_prs(&self) -> Option<BTreeSet<u64>> {
        let mut prs = BTreeSet::new();
        let mut checks = false;
        for cause in &self.attribution.causes {
            match cause {
                Cause::Check { prs: more } => {
                    checks = true;
                    prs.extend(more);
                }
                Cause::Retry => {}
                _ => return None,
            }
        }
        checks.then_some(prs)
    }
    /// A claim built outside the queue, for tests.
    pub fn new(work: Work, causes: impl IntoIterator<Item = Cause>) -> Self {
        let attribution = Attribution {
            causes: causes.into_iter().collect(),
            deliveries: BTreeSet::new(),
        };
        Self {
            priority: attribution.priority(),
            work,
            attribution,
            requeues: 0,
            generation: 0,
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Attribution {
    pub causes: BTreeSet<Cause>,
    pub deliveries: BTreeSet<String>,
}
impl Attribution {
    pub fn cause(cause: Cause) -> Self {
        Self {
            causes: BTreeSet::from([cause]),
            deliveries: BTreeSet::new(),
        }
    }
    pub fn merge(&mut self, other: &Self) {
        self.causes.extend(other.causes.iter().cloned());
        self.deliveries.extend(other.deliveries.iter().cloned());
    }
    /// The strongest entry among the causes; no cause runs in full.
    pub fn entry(&self) -> Entry {
        self.causes
            .iter()
            .map(Cause::entry)
            .max()
            .unwrap_or(Entry::Full)
    }
    /// The most urgent class among the causes.
    pub fn priority(&self) -> Priority {
        self.causes
            .iter()
            .map(Cause::priority)
            .min()
            .unwrap_or_default()
    }
}

/// How a claimed repository's run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// It ran; its work is done.
    Done,
    /// It failed, and runs again after a backoff that grows with each
    /// consecutive failure.
    Failed,
    /// It must run again, without having failed: the repository changed
    /// under the run.
    Requeue,
}
impl Finish {
    /// Every claim ended the same way.
    pub fn all(self, claims: Vec<Claim>) -> Vec<(Claim, Finish)> {
        claims.into_iter().map(|claim| (claim, self)).collect()
    }
}
/// The delay before a first retry, and before a requeued run.
pub const RETRY_MS: i64 = 60_000;
/// Requeues in a row a repository may take before the next one is a failure
/// instead: a cause that never resolves then backs off like any failure.
pub const MAX_REQUEUES: i64 = 3;
/// The longest retry backoff.
pub const MAX_RETRY_MS: i64 = 3_600_000;
/// The backoff after `failures` consecutive failures: one minute, doubling up
/// to an hour.
pub fn backoff_ms(failures: i64) -> i64 {
    RETRY_MS
        .saturating_mul(1 << (failures - 1).clamp(0, 6))
        .min(MAX_RETRY_MS)
}
/// A repository's retry delay after `failures` consecutive failures: the
/// backoff plus up to a tenth more, always the same share for the same
/// repository, so repositories that failed together do not retry in step.
pub fn retry_delay_ms(installation: u64, repo: &str, failures: i64) -> i64 {
    let backoff = backoff_ms(failures);
    // FNV-1a: stable across processes and releases, unlike std's hasher.
    let hash = installation
        .to_le_bytes()
        .iter()
        .chain(repo.as_bytes())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    backoff + (hash % (backoff as u64 / 10 + 1)) as i64
}

/// How long a webhook delivery id is kept for deduplication: seven days,
/// covering GitHub's normal redelivery.
const DELIVERY_RETENTION_MS: i64 = 7 * 86_400 * 1_000;

const PRUNE_DELIVERIES: &str = "DELETE FROM server_deliveries WHERE received_at < ?1";
const INSERT_DELIVERY: &str =
    "INSERT OR IGNORE INTO server_deliveries(delivery,received_at) VALUES (?1,?2)";
const UPSERT_WORK: &str = "INSERT INTO server_work(installation,repo,available_at,priority) \
     VALUES (?1,?2,?3,?4) ON CONFLICT(installation,repo) DO UPDATE SET \
     generation=server_work.generation+1,\
     available_at=MIN(server_work.available_at,excluded.available_at),\
     priority=MIN(server_work.priority,excluded.priority)";
const INSERT_CAUSE: &str = "INSERT INTO server_work_causes \
     SELECT installation,repo,generation,?3 FROM server_work WHERE installation=?1 AND repo=?2";
const NEXT_INSTALLATION: &str = "SELECT installation FROM server_work \
     WHERE claimed IS NULL AND available_at<=?1 \
     AND installation NOT IN (SELECT installation FROM server_work WHERE claimed IS NOT NULL) \
     ORDER BY priority,available_at,installation,repo LIMIT 1";
const CLAIMABLE: &str = "SELECT repo,generation,requeues,priority FROM server_work \
     WHERE claimed IS NULL AND available_at<=?1 AND installation=?2 \
     ORDER BY priority,available_at,repo LIMIT ?3";
const CAUSES: &str = "SELECT attribution FROM server_work_causes \
     WHERE installation=?1 AND repo=?2 AND generation<=?3";
const CLAIM: &str = "UPDATE server_work SET claimed=generation WHERE installation=?1 AND repo=?2";
const CLAIMED_STATE: &str = "SELECT generation,failures FROM server_work \
     WHERE installation=?1 AND repo=?2 AND claimed=?3";
const DELETE_CAUSES: &str =
    "DELETE FROM server_work_causes WHERE installation=?1 AND repo=?2 AND generation<=?3";
const DELETE_WORK: &str = "DELETE FROM server_work \
     WHERE installation=?1 AND repo=?2 AND generation=?3 AND claimed=?3";
const UNCLAIM: &str = "UPDATE server_work SET claimed=NULL,available_at=?4,failures=?5,requeues=?6 \
     WHERE installation=?1 AND repo=?2 AND claimed=?3";
const RETRY_CAUSE_ONCE: &str = "INSERT INTO server_work_causes SELECT ?1,?2,?3,?4 \
     WHERE NOT EXISTS (SELECT 1 FROM server_work_causes \
     WHERE installation=?1 AND repo=?2 AND generation=?3 AND attribution=?4)";
const RETRY_CLAIMED: &str = "INSERT INTO server_work_causes \
     SELECT installation,repo,generation,?1 FROM server_work WHERE claimed IS NOT NULL";
const CLAIMED: &str =
    "SELECT installation,repo,claimed,failures FROM server_work WHERE claimed IS NOT NULL";
const RECOVER: &str = "UPDATE server_work SET claimed=NULL,failures=?3,requeues=0,\
     available_at=CASE WHEN generation=claimed THEN ?4 ELSE available_at END \
     WHERE installation=?1 AND repo=?2";

/// Queues `work` with `attribution` inside a transaction, available from
/// `available_at` unless it already is earlier.
pub(crate) fn enqueue_in(
    tx: &rusqlite::Transaction<'_>,
    work: &Work,
    attribution: &Attribution,
    available_at: i64,
) -> Result<()> {
    let installation = work.installation as i64;
    tx.execute(
        UPSERT_WORK,
        params![
            installation,
            work.repo,
            available_at,
            attribution.priority() as i64
        ],
    )?;
    tx.execute(
        INSERT_CAUSE,
        params![installation, work.repo, serde_json::to_string(attribution)?],
    )?;
    Ok(())
}

/// The `retry` cause, as `server_work_causes` stores it.
fn retry_cause() -> Result<String> {
    Ok(serde_json::to_string(&Attribution::cause(Cause::Retry))?)
}

/// Record a `retry` cause for one generation of a repository's work, once
/// however often that generation fails.
fn retry_once(
    tx: &rusqlite::Transaction<'_>,
    installation: i64,
    repo: &str,
    generation: i64,
) -> Result<()> {
    tx.execute(
        RETRY_CAUSE_ONCE,
        params![installation, repo, generation, retry_cause()?],
    )?;
    Ok(())
}

impl Cache {
    /// Atomically accept a delivery and persist its work, with its causes,
    /// before acknowledging it. Delivery ids are kept for
    /// [`DELIVERY_RETENTION_MS`].
    pub async fn enqueue(
        &self,
        delivery: Option<String>,
        work: Vec<Work>,
        causes: impl IntoIterator<Item = Cause>,
        now: i64,
        coalesce_ms: i64,
    ) -> Result<bool> {
        let mut attribution = Attribution {
            causes: causes.into_iter().collect(),
            deliveries: BTreeSet::new(),
        };
        attribution.deliveries.extend(delivery.iter().cloned());
        self.enqueue_attributed(delivery, work, now, coalesce_ms, attribution)
            .await
    }
    pub async fn enqueue_attributed(
        &self,
        delivery: Option<String>,
        work: Vec<Work>,
        now: i64,
        coalesce_ms: i64,
        attribution: Attribution,
    ) -> Result<bool> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            tx.execute(PRUNE_DELIVERIES, [now - DELIVERY_RETENTION_MS])?;
            if let Some(delivery) = &delivery {
                let inserted = tx.execute(INSERT_DELIVERY, params![delivery, now])?;
                if inserted == 0 {
                    return Ok(false);
                }
            }
            // A new trigger brings a backed-off retry forward; coalescing
            // still waits for the window the first event opened.
            for item in &work {
                enqueue_in(&tx, item, &attribution, now + coalesce_ms)?;
            }
            tx.commit()?;
            Ok(true)
        })
        .await
    }
    /// One installation per batch so every repository runs with its own App
    /// token, and never one whose earlier batch is still running, so batches
    /// of different installations can run at once.
    pub async fn claim_batch(&self, now: i64, limit: usize) -> Result<Vec<Claim>> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let installation: Option<i64> = tx
                .query_row(NEXT_INSTALLATION, [now], |r| r.get(0))
                .optional()?;
            let Some(installation) = installation else {
                return Ok(Vec::new());
            };
            let rows = {
                let mut query = tx.prepare(CLAIMABLE)?;
                query
                    .query_map(params![now, installation, limit as i64], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            let mut claims = rows
                .into_iter()
                .map(|(repo, generation, requeues, priority)| {
                    Ok(Claim {
                        work: Work::new(installation as u64, repo),
                        priority: Priority::stored(priority),
                        requeues,
                        generation,
                        attribution: Attribution::default(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            for claim in &mut claims {
                let mut query = tx.prepare(CAUSES)?;
                let causes = query.query_map(
                    params![installation, claim.work.repo, claim.generation],
                    |r| r.get::<_, String>(0),
                )?;
                for cause in causes {
                    claim
                        .attribution
                        .merge(&serde_json::from_str::<Attribution>(&cause?)?);
                }
                if claim.attribution.causes.is_empty() {
                    claim.attribution.causes.insert(Cause::Recovered);
                }
                tx.execute(CLAIM, params![installation, claim.work.repo])?;
            }
            tx.commit()?;
            Ok(claims)
        })
        .await
    }
    /// Finishes each claim as its run ended. A claim that finished done and
    /// has an entry in `settle`, keyed by its repository, has its input rows
    /// replaced with what the run read and its settled row updated in the
    /// same transaction, unless its repository is no longer one of its
    /// installation's, and is queued again with the settle's follow-up
    /// causes; the returned [`Settled`](crate::watch::Settled) say what
    /// each wrote.
    pub async fn finish_work(
        &self,
        finished: Vec<(Claim, Finish)>,
        settle: BTreeMap<String, crate::settled::Settle>,
        now: i64,
        coalesce_ms: i64,
    ) -> Result<Vec<crate::watch::Settled>> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let mut settled = Vec::new();
            for (claim, finish) in &finished {
                let installation = claim.work.installation as i64;
                let key = params![installation, claim.work.repo, claim.generation];
                // Work that arrived during the run waits only for coalescing.
                let state: Option<(i64, i64)> = tx
                    .query_row(CLAIMED_STATE, key, |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                let Some((generation, failures)) = state else {
                    continue;
                };
                let newer = generation != claim.generation;
                let (failures, requeues, delay) = match finish {
                    Finish::Done => {
                        tx.execute(DELETE_CAUSES, key)?;
                        tx.execute(DELETE_WORK, key)?;
                        // A repository removed while its run went on
                        // keeps no input rows: removal deleted them, and
                        // nothing would delete them again.
                        if let Some(settle) = settle.get(&claim.work.repo)
                            && tx
                                .query_row(
                                    crate::watch::LISTED,
                                    params![installation, claim.work.repo],
                                    |_| Ok(()),
                                )
                                .optional()?
                                .is_some()
                        {
                            if let Some(inputs) = &settle.inputs {
                                settled.push(crate::watch::settle(
                                    &tx,
                                    claim.work.installation,
                                    &claim.work.repo,
                                    inputs,
                                    now,
                                    coalesce_ms,
                                )?);
                            }
                            if let Some(update) = &settle.update {
                                crate::settled::write(
                                    &tx,
                                    claim.work.installation,
                                    &claim.work.repo,
                                    update,
                                    now,
                                )?;
                            }
                            if !settle.follow.is_empty() {
                                let attribution = Attribution {
                                    causes: settle.follow.iter().cloned().collect(),
                                    deliveries: BTreeSet::new(),
                                };
                                enqueue_in(&tx, &claim.work, &attribution, now + coalesce_ms)?;
                            }
                        }
                        (0, 0, coalesce_ms)
                    }
                    Finish::Failed | Finish::Requeue => {
                        retry_once(&tx, installation, &claim.work.repo, claim.generation)?;
                        let failures = failures + i64::from(*finish == Finish::Failed);
                        let requeues = if *finish == Finish::Requeue {
                            claim.requeues + 1
                        } else {
                            0
                        };
                        let delay = if newer {
                            coalesce_ms
                        } else if *finish == Finish::Failed {
                            retry_delay_ms(claim.work.installation, &claim.work.repo, failures)
                        } else {
                            RETRY_MS
                        };
                        (failures, requeues, delay)
                    }
                };
                tx.execute(
                    UNCLAIM,
                    params![
                        installation,
                        claim.work.repo,
                        claim.generation,
                        now + delay,
                        failures,
                        requeues
                    ],
                )?;
            }
            tx.commit()?;
            Ok(settled)
        })
        .await
    }
    /// Releases the claims of runs a shutdown cut short, to run again without
    /// counting as failures.
    pub async fn release_work(&self) -> Result<()> {
        self.call(|store| {
            let tx = store.conn.transaction()?;
            tx.execute(RETRY_CLAIMED, [retry_cause()?])?;
            tx.execute("UPDATE server_work SET claimed=NULL", [])?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
    /// Called under the server's exclusive process lock, on start and when
    /// the server stops on a failure. A clean shutdown releases its claims, so
    /// a claim left over is a run that died with the process (an OOM kill) or
    /// took it down (a panic): it counts as a failure and backs off, so a run
    /// that kills the server cannot do so at full rate.
    pub async fn recover_work(&self, now: i64) -> Result<()> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let claimed = {
                let mut query = tx.prepare(CLAIMED)?;
                query
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            for (installation, repo, claimed, failures) in claimed {
                retry_once(&tx, installation, &repo, claimed)?;
                let failures = failures + 1;
                // Work that arrived during the run keeps the time its trigger set.
                let at = now + retry_delay_ms(installation as u64, &repo, failures);
                tx.execute(RECOVER, params![installation, repo, failures, at])?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }
    pub async fn queue_len(&self) -> Result<usize> {
        self.call(|store| {
            Ok(store
                .conn
                .query_row("SELECT count(*) FROM server_work", [], |r| {
                    r.get::<_, i64>(0)
                })? as usize)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn attribution_survives_coalescing_followups_retries_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = Cache::open(&path, Default::default()).await.unwrap();
        cache
            .enqueue_attributed(None, work(), 0, 0, Attribution::cause(Cause::Discovery))
            .await
            .unwrap();
        for delivery in ["first", "second"] {
            cache
                .enqueue(
                    Some(delivery.into()),
                    work(),
                    [Cause::Upstream(crate::watch::Kind::Catalog)],
                    0,
                    0,
                )
                .await
                .unwrap();
        }
        let claims = cache.claim_batch(0, 1).await.unwrap();
        assert_eq!(
            claims[0].attribution.deliveries,
            BTreeSet::from(["first".into(), "second".into()])
        );
        assert!(claims[0].attribution.causes.contains(&Cause::Discovery));
        cache
            .enqueue(
                Some("followup".into()),
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        let claims = cache.claim_batch(0, 1).await.unwrap();
        assert_eq!(
            claims[0].attribution.deliveries,
            BTreeSet::from(["followup".into()])
        );
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        drop(cache);
        let cache = Cache::open(path, Default::default()).await.unwrap();
        cache.recover_work(0).await.unwrap();
        let claims = cache
            .claim_batch(retry_delay_ms(1, "owner/repo", 1), 1)
            .await
            .unwrap();
        assert!(claims[0].attribution.causes.contains(&Cause::Retry));
        assert_eq!(
            claims[0].attribution.deliveries,
            BTreeSet::from(["followup".into()])
        );
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        cache
            .enqueue_attributed(
                None,
                work(),
                0,
                0,
                Attribution::cause(Cause::Upstream(crate::watch::Kind::Catalog)),
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(0, 1).await.unwrap();
        assert_eq!(
            claims[0].attribution.causes,
            BTreeSet::from([Cause::Upstream(crate::watch::Kind::Catalog)])
        );
        assert!(claims[0].attribution.deliveries.is_empty());
    }
    fn work() -> Vec<Work> {
        vec![Work::new(1, "owner/repo")]
    }
    #[tokio::test]
    async fn check_candidates_merge_survive_restart_and_yield_to_other_triggers() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = Cache::open(&path, Default::default()).await.unwrap();
        let candidate = |number| Cause::Check {
            prs: BTreeSet::from([number]),
        };
        cache
            .enqueue(None, work(), [candidate(1)], 0, 0)
            .await
            .unwrap();
        let claims = cache.claim_batch(0, 1).await.unwrap();
        cache
            .enqueue(None, work(), [candidate(2)], 0, 0)
            .await
            .unwrap();
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        drop(cache);
        let cache = Cache::open(path, Default::default()).await.unwrap();
        cache.recover_work(0).await.unwrap();
        let claims = cache.claim_batch(0, 1).await.unwrap();
        // The done run answered the first event; the second waits, retried.
        assert_eq!(claims[0].check_prs(), Some(BTreeSet::from([2])));
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        assert_eq!(cache.claim_batch(0, 1).await.unwrap()[0].check_prs(), None);
    }
    #[tokio::test]
    async fn a_running_installation_is_skipped_while_another_is_claimed() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        for work in [Work::new(1, "one/a"), Work::new(2, "two/a")] {
            cache
                .enqueue(
                    None,
                    vec![work],
                    [Cause::Upstream(crate::watch::Kind::Catalog)],
                    0,
                    0,
                )
                .await
                .unwrap();
        }
        let first = cache.claim_batch(0, 1).await.unwrap();
        assert_eq!(first[0].work.installation, 1);
        // Installation 1 has more work, but its batch is still running.
        cache
            .enqueue(
                None,
                vec![Work::new(1, "one/b")],
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let second = cache.claim_batch(0, 10).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].work.installation, 2);
        assert!(cache.claim_batch(0, 10).await.unwrap().is_empty());
        cache
            .finish_work(Finish::Done.all(first), Default::default(), 0, 0)
            .await
            .unwrap();
        let third = cache.claim_batch(0, 10).await.unwrap();
        assert_eq!(third[0].work.repo, "one/b");
    }
    #[tokio::test]
    async fn dedupe_coalesce_and_generation_fence() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        assert!(
            cache
                .enqueue(
                    Some("delivery".into()),
                    work(),
                    [Cause::Upstream(crate::watch::Kind::Catalog)],
                    100,
                    10
                )
                .await
                .unwrap()
        );
        assert!(
            !cache
                .enqueue(
                    Some("delivery".into()),
                    work(),
                    [Cause::Upstream(crate::watch::Kind::Catalog)],
                    100,
                    10
                )
                .await
                .unwrap()
        );
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                105,
                10,
            )
            .await
            .unwrap();
        assert_eq!(cache.queue_len().await.unwrap(), 1);
        assert!(cache.claim_batch(109, 10).await.unwrap().is_empty());
        let batch = cache.claim_batch(110, 10).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                111,
                10,
            )
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                112,
                10,
            )
            .await
            .unwrap();
        assert!(cache.claim_batch(130, 10).await.unwrap().is_empty());
        cache
            .finish_work(Finish::Done.all(batch), Default::default(), 120, 10)
            .await
            .unwrap();
        assert!(cache.claim_batch(129, 10).await.unwrap().is_empty());
        let batch = cache.claim_batch(130, 10).await.unwrap();
        assert_eq!(batch.len(), 1);
        cache
            .finish_work(Finish::Done.all(batch), Default::default(), 131, 10)
            .await
            .unwrap();
        assert_eq!(cache.queue_len().await.unwrap(), 0);
    }
    #[tokio::test]
    async fn restart_recovers_claimed_work_and_delivery_ids() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = Cache::open(&path, Default::default()).await.unwrap();
        cache
            .enqueue(
                Some("delivery".into()),
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        assert_eq!(cache.claim_batch(0, 10).await.unwrap().len(), 1);
        drop(cache);
        let cache = Cache::open(path, Default::default()).await.unwrap();
        cache.recover_work(0).await.unwrap();
        assert!(
            !cache
                .enqueue(
                    Some("delivery".into()),
                    work(),
                    [Cause::Upstream(crate::watch::Kind::Catalog)],
                    0,
                    0
                )
                .await
                .unwrap()
        );
        // The run died with the process: a failure, so it backs off.
        let first = retry_delay_ms(1, "owner/repo", 1);
        assert!(cache.claim_batch(first - 1, 10).await.unwrap().is_empty());
        let batch = cache.claim_batch(first, 10).await.unwrap();
        assert_eq!(batch.len(), 1);
        cache
            .finish_work(Finish::Failed.all(batch), Default::default(), first, 10)
            .await
            .unwrap();
        let second = first + retry_delay_ms(1, "owner/repo", 2);
        assert!(cache.claim_batch(second - 1, 10).await.unwrap().is_empty());
        assert_eq!(cache.claim_batch(second, 10).await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn a_shutdown_releases_its_claims_without_counting_a_failure() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        assert_eq!(cache.claim_batch(0, 10).await.unwrap().len(), 1);
        cache.release_work().await.unwrap();
        let claims = cache.claim_batch(0, 10).await.unwrap();
        assert!(claims[0].attribution.causes.contains(&Cause::Retry));
        // No failure was counted: the next one is the first.
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        assert_eq!(
            cache
                .claim_batch(retry_delay_ms(1, "owner/repo", 1), 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }
    /// Claim and fail `work()` `n` times in a row, each run when its backoff
    /// is up; the time the next retry is due.
    async fn fail_times(cache: &Cache, n: i64) -> i64 {
        let mut now = 0;
        for failures in 1..=n {
            let claims = cache.claim_batch(now, 10).await.unwrap();
            cache
                .finish_work(Finish::Failed.all(claims), Default::default(), now, 0)
                .await
                .unwrap();
            now += retry_delay_ms(1, "owner/repo", failures);
        }
        now
    }
    async fn causes(cache: &Cache) -> i64 {
        cache
            .call(|store| {
                Ok(store
                    .conn
                    .query_row("SELECT count(*) FROM server_work_causes", [], |r| r.get(0))?)
            })
            .await
            .unwrap()
    }
    #[test]
    fn backoff_doubles_from_a_minute_to_an_hour() {
        let minutes: Vec<_> = (1..=9).map(|n| backoff_ms(n) / 60_000).collect();
        assert_eq!(minutes, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }
    #[tokio::test]
    async fn only_failed_repositories_retry_and_their_backoff_grows_until_success() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let repos = [Work::new(1, "o/broken"), Work::new(1, "o/fine")];
        cache
            .enqueue(
                None,
                repos.to_vec(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let mut now = 0;
        for failures in 1..=8 {
            let claims = cache.claim_batch(now, 10).await.unwrap();
            let finished = claims
                .into_iter()
                .map(|claim| {
                    let finish = if claim.work.repo == "o/broken" {
                        Finish::Failed
                    } else {
                        Finish::Done
                    };
                    (claim, finish)
                })
                .collect();
            cache
                .finish_work(finished, Default::default(), now, 0)
                .await
                .unwrap();
            assert_eq!(cache.queue_len().await.unwrap(), 1);
            let delay = retry_delay_ms(1, "o/broken", failures);
            assert!(
                cache
                    .claim_batch(now + delay - 1, 10)
                    .await
                    .unwrap()
                    .is_empty()
            );
            now += delay;
        }
        // However often it failed, its causes are the trigger and one retry.
        assert_eq!(causes(&cache).await, 2);
        let claims = cache.claim_batch(now, 10).await.unwrap();
        assert_eq!(claims.len(), 1);
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        assert_eq!(cache.queue_len().await.unwrap(), 0);
        assert_eq!(causes(&cache).await, 0);
        // A later failure starts over at a minute.
        cache
            .enqueue(
                None,
                vec![repos[0].clone()],
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                now,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(now, 10).await.unwrap();
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        assert_eq!(
            cache
                .claim_batch(now + retry_delay_ms(1, "o/broken", 1), 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }
    #[tokio::test]
    async fn a_new_trigger_brings_a_backed_off_retry_forward() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let now = fail_times(&cache, 4).await;
        // Eight minutes of backoff remain; a push waits only for coalescing.
        let pushed = now - retry_delay_ms(1, "owner/repo", 4) + 1_000;
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                pushed,
                10,
            )
            .await
            .unwrap();
        assert!(cache.claim_batch(pushed + 9, 10).await.unwrap().is_empty());
        assert_eq!(cache.claim_batch(pushed + 10, 10).await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn work_that_arrives_during_a_failed_run_waits_only_for_coalescing() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(0, 10).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                5,
                10,
            )
            .await
            .unwrap();
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), 20, 10)
            .await
            .unwrap();
        assert_eq!(cache.claim_batch(30, 10).await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn a_requeue_retries_after_a_minute_without_counting_as_a_failure() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(0, 10).await.unwrap();
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        let mut now = RETRY_MS;
        for _ in 0..3 {
            let claims = cache.claim_batch(now, 10).await.unwrap();
            cache
                .finish_work(Finish::Requeue.all(claims), Default::default(), now, 0)
                .await
                .unwrap();
            now += RETRY_MS;
        }
        // Still one failure: the next one backs off two minutes.
        let claims = cache.claim_batch(now, 10).await.unwrap();
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        assert!(
            cache
                .claim_batch(now + retry_delay_ms(1, "owner/repo", 2) - 1, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            cache
                .claim_batch(now + retry_delay_ms(1, "owner/repo", 2), 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }
    #[tokio::test]
    async fn requeues_count_in_a_row_and_done_or_a_failure_resets_them() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let mut now = 0;
        for requeues in 0..MAX_REQUEUES {
            let claims = cache.claim_batch(now, 10).await.unwrap();
            assert_eq!(claims[0].requeues, requeues);
            cache
                .finish_work(Finish::Requeue.all(claims), Default::default(), now, 0)
                .await
                .unwrap();
            now += RETRY_MS;
        }
        // Work that arrived during the last run survives the Done, reset.
        let claims = cache.claim_batch(now, 10).await.unwrap();
        assert_eq!(claims[0].requeues, MAX_REQUEUES);
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                now,
                0,
            )
            .await
            .unwrap();
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        let claims = cache.claim_batch(now, 10).await.unwrap();
        assert_eq!(claims[0].requeues, 0);
        // A failure ends a streak too.
        cache
            .finish_work(Finish::Requeue.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        now += RETRY_MS;
        let claims = cache.claim_batch(now, 10).await.unwrap();
        assert_eq!(claims[0].requeues, 1);
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        let claims = cache
            .claim_batch(now + retry_delay_ms(1, "owner/repo", 1), 10)
            .await
            .unwrap();
        assert_eq!(claims[0].requeues, 0);
    }
    /// A clean shutdown is not an outcome, so the streak survives it and a
    /// restart cannot launder a requeue loop; a run that died with the
    /// process counts as a failure and ends the streak.
    #[tokio::test]
    async fn release_keeps_the_requeue_streak_and_recovery_resets_it() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(0, 10).await.unwrap();
        cache
            .finish_work(Finish::Requeue.all(claims), Default::default(), 0, 0)
            .await
            .unwrap();
        cache.claim_batch(RETRY_MS, 10).await.unwrap();
        cache.release_work().await.unwrap();
        let claims = cache.claim_batch(RETRY_MS, 10).await.unwrap();
        assert_eq!(claims[0].requeues, 1);
        cache.recover_work(RETRY_MS).await.unwrap();
        let claims = cache
            .claim_batch(RETRY_MS + retry_delay_ms(1, "owner/repo", 1), 10)
            .await
            .unwrap();
        assert_eq!(claims[0].requeues, 0);
    }
    #[test]
    fn repositories_retry_apart_by_at_most_a_tenth_of_the_backoff() {
        for failures in 1..=8 {
            let backoff = backoff_ms(failures);
            let delays: BTreeSet<_> = (0..20)
                .map(|n| retry_delay_ms(1, &format!("owner/repo-{n}"), failures))
                .collect();
            assert!(delays.len() > 10, "{delays:?}");
            assert!(
                delays
                    .iter()
                    .all(|d| (backoff..=backoff + backoff / 10).contains(d))
            );
            assert_eq!(
                retry_delay_ms(1, "owner/repo-1", failures),
                retry_delay_ms(1, "owner/repo-1", failures)
            );
        }
    }
    #[tokio::test]
    async fn a_success_resets_the_backoff_of_work_that_arrived_during_it() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        let now = fail_times(&cache, 3).await;
        let claims = cache.claim_batch(now, 10).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                now,
                0,
            )
            .await
            .unwrap();
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        // The newer work survives the success, which reset its failures.
        let claims = cache.claim_batch(now, 10).await.unwrap();
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), now, 0)
            .await
            .unwrap();
        let first = now + retry_delay_ms(1, "owner/repo", 1);
        assert!(cache.claim_batch(first - 1, 10).await.unwrap().is_empty());
        assert_eq!(cache.claim_batch(first, 10).await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn work_that_arrived_before_a_crash_keeps_its_time_but_the_crash_counts() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        assert_eq!(cache.claim_batch(0, 10).await.unwrap().len(), 1);
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                5,
                10,
            )
            .await
            .unwrap();
        cache.recover_work(100).await.unwrap();
        let claims = cache.claim_batch(100, 10).await.unwrap();
        assert_eq!(claims.len(), 1);
        cache
            .finish_work(Finish::Failed.all(claims), Default::default(), 100, 0)
            .await
            .unwrap();
        // The crash was the first failure; this is the second.
        let second = 100 + retry_delay_ms(1, "owner/repo", 2);
        assert!(cache.claim_batch(second - 1, 10).await.unwrap().is_empty());
        assert_eq!(cache.claim_batch(second, 10).await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn a_persons_work_runs_before_checks_and_the_sweep() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let check = Cause::Check {
            prs: BTreeSet::from([1]),
        };
        // The sweep's row was queued first; a person's still claims ahead.
        for (repo, cause) in [
            ("owner/swept", Cause::Upstream(crate::watch::Kind::Catalog)),
            ("owner/checked", check),
            ("owner/clicked", Cause::Push),
        ] {
            cache
                .enqueue(None, vec![Work::new(1, repo)], [cause], 0, 0)
                .await
                .unwrap();
        }
        let claims = cache.claim_batch(0, 10).await.unwrap();
        let order: Vec<_> = claims.iter().map(|c| c.work.repo.as_str()).collect();
        assert_eq!(order, ["owner/clicked", "owner/checked", "owner/swept"]);
    }
    #[tokio::test]
    async fn a_persons_installation_runs_before_an_earlier_sweep() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        // The sweep queued at 0; the person's trigger came at 100.
        cache
            .enqueue(
                None,
                vec![Work::new(1, "one/swept")],
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                vec![Work::new(2, "two/clicked")],
                [Cause::Push],
                100,
                0,
            )
            .await
            .unwrap();
        let claims = cache.claim_batch(100, 10).await.unwrap();
        assert_eq!(claims[0].work.installation, 2);
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), 100, 0)
            .await
            .unwrap();
        let claims = cache.claim_batch(100, 10).await.unwrap();
        assert_eq!(claims[0].work.installation, 1);
    }
    #[tokio::test]
    async fn an_upsert_keeps_the_more_urgent_class() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        // A person's trigger upgrades queued sweep work.
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        cache
            .enqueue(None, vec![Work::new(1, "owner/repo")], [Cause::Push], 0, 0)
            .await
            .unwrap();
        let claims = cache.claim_batch(0, 10).await.unwrap();
        assert_eq!(claims[0].priority, Priority::Person);
        // A sweep never downgrades queued person work, and a check event
        // does not either.
        cache
            .enqueue(
                None,
                work(),
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                5,
                0,
            )
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                work(),
                [Cause::Check {
                    prs: BTreeSet::from([1]),
                }],
                5,
                0,
            )
            .await
            .unwrap();
        cache
            .finish_work(Finish::Done.all(claims), Default::default(), 10, 0)
            .await
            .unwrap();
        let claims = cache.claim_batch(10, 10).await.unwrap();
        assert_eq!(claims[0].priority, Priority::Person);
    }
    /// A row's class is the most urgent trigger that ever queued it. A
    /// retry, a requeue, a shutdown's release and a crash's recovery all
    /// keep it: the reason the run is late does not change who is waiting.
    #[tokio::test]
    async fn a_retried_requeued_released_or_recovered_run_keeps_its_class() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .enqueue(None, vec![Work::new(1, "owner/repo")], [Cause::Push], 0, 0)
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                vec![Work::new(2, "other/swept")],
                [Cause::Upstream(crate::watch::Kind::Catalog)],
                0,
                0,
            )
            .await
            .unwrap();
        for finish in [Finish::Failed, Finish::Requeue] {
            let claims = cache.claim_batch(i64::MAX, 10).await.unwrap();
            assert_eq!(claims[0].work.installation, 1);
            cache
                .finish_work(finish.all(claims), Default::default(), 0, 0)
                .await
                .unwrap();
        }
        // However late its own backoff makes it, the person's work still
        // outranks the sweep's whole installation.
        let claims = cache.claim_batch(i64::MAX, 10).await.unwrap();
        assert_eq!(claims[0].work.installation, 1);
        assert_eq!(claims[0].priority, Priority::Person);
        cache.release_work().await.unwrap();
        let claims = cache.claim_batch(i64::MAX, 10).await.unwrap();
        assert_eq!(claims[0].work.installation, 1);
        cache.recover_work(0).await.unwrap();
        let claims = cache.claim_batch(i64::MAX, 10).await.unwrap();
        assert_eq!(claims[0].work.installation, 1);
        assert_eq!(claims[0].priority, Priority::Person);
    }
    /// The server's periodic scans — pruning delivery IDs and expired
    /// installation mappings, picking the next installation — read through
    /// migration 018's indexes rather than every row.
    #[tokio::test]
    async fn server_scans_search_by_index() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let plans = cache
            .call(|store| {
                let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> crate::Result<String> {
                    let mut statement = store.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    Ok(statement
                        .query_map(params, |row| row.get::<_, String>(3))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                        .join("\n"))
                };
                Ok([
                    plan(PRUNE_DELIVERIES, &[&0])?,
                    plan(crate::installations::PRUNE_INSTALLATIONS, &[&0])?,
                    plan(NEXT_INSTALLATION, &[&0])?,
                ])
            })
            .await
            .unwrap();
        for (plan, index) in plans.iter().zip([
            "server_deliveries_received_at",
            "server_installations_expires_at",
            "server_work_next",
        ]) {
            assert!(plan.contains(index), "{index}:\n{plan}");
        }
    }
    #[tokio::test]
    async fn a_schema_12_queue_migrates_its_work_to_the_sweeps_class() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            for migration in &crate::store::MIGRATIONS[..12] {
                conn.execute_batch(migration).unwrap();
            }
            conn.execute(
                "INSERT INTO server_work(installation,repo,available_at) VALUES (1,'owner/repo',0)",
                [],
            )
            .unwrap();
        }
        let cache = Cache::open(&path, Default::default()).await.unwrap();
        let claims = cache.claim_batch(0, 10).await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].priority, Priority::Background);
    }
}
