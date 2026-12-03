//! The server's settled table: one row per listed repository, saying what
//! its last settle left (the answer's report hash, the demand its plans
//! made, the dashboard's content, what GitHub held), when time alone can
//! next change its answer, and when the catch-up probe next reads it.
//! Triggers keep a row for every `server_repositories` row; the queue's
//! `finish_work` writes it in the transaction that finishes the claim.
use crate::{Cache, Result};
use rusqlite::{OptionalExtension, Transaction, params};

/// Why a settled row is due.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum DueReason {
    /// Nothing settled the repository yet.
    Unsettled,
    /// The last run left no complete answer.
    NoAnswer,
    /// A held-back release becomes eligible.
    ReleaseAge,
    /// A schedule window's next instant.
    Window,
    /// Lockfile maintenance's defer ends.
    Lockfile,
    /// A `prs.perHour` hold frees.
    PerHour,
    /// An input nothing polls is due again.
    Unwatched,
    /// An instant could not be computed.
    Uncomputable,
    /// The dashboard's content changed since the last run.
    Dashboard,
    /// The operator settings or the build changed since the answer.
    Settings,
}
impl DueReason {
    const ALL: [DueReason; 10] = [
        DueReason::Unsettled,
        DueReason::NoAnswer,
        DueReason::ReleaseAge,
        DueReason::Window,
        DueReason::Lockfile,
        DueReason::PerHour,
        DueReason::Unwatched,
        DueReason::Uncomputable,
        DueReason::Dashboard,
        DueReason::Settings,
    ];
    fn stored(self) -> i64 {
        Self::ALL.iter().position(|r| *r == self).unwrap_or(0) as i64
    }
    fn from_stored(value: Option<i64>) -> Option<Self> {
        Self::ALL.get(usize::try_from(value?).ok()?).copied()
    }
}

/// A repository's fixed offset within `span_ms`: FNV-1a over its
/// installation and name, the same every time.
fn spread(installation: u64, repo: &str, span_ms: i64) -> i64 {
    let hash = installation
        .to_le_bytes()
        .iter()
        .chain(repo.to_ascii_lowercase().as_bytes())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    (hash % span_ms.max(1) as u64) as i64
}

/// What the catch-up probe found different from a settled observation.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Difference {
    /// The default branch or its head moved.
    Head,
    /// A branch under the Count's prefix appeared, moved or went.
    Refs,
    /// An open pull request on one of his branches changed.
    Pulls,
    /// An open issue of his changed: the dashboard.
    Dashboard,
    /// A repository without a config has one now.
    Config,
    /// The last run left no observation to compare with.
    Unobserved,
    /// The probe could not read the repository twice in a row.
    Error,
}

/// A due instant and why.
pub type Due = (i64, DueReason);

/// What a run settles for one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Answer {
    /// The credential scope the answer was computed under.
    pub scope: String,
    /// The operator settings and build the answer was computed with.
    pub fingerprint: String,
    /// Whether the head has a `patchula.pkl`.
    pub configured: bool,
    pub head: Option<String>,
    pub branch: Option<String>,
    /// The report row's hash; `None` when the run left no complete answer.
    pub evaluated: Option<String>,
    /// The demand the run's plans made, as the replay compares it.
    pub demand: Option<String>,
    /// The hash of the dashboard content the plans render, when the
    /// repository keeps a dashboard.
    pub dashboard: Option<String>,
    /// What the run saw or left on GitHub, as the probe compares it;
    /// `None` when it cannot say (it wrote), which the probe treats as a
    /// difference.
    pub observation: Option<String>,
    /// Whether the answer depends on checks: auto-merge or a batch's green
    /// proofs.
    pub reads_checks: bool,
    pub due: Option<Due>,
    /// When a `prs.perHour` hold frees, which only a run computes.
    pub per_hour_due: Option<i64>,
    /// How long after the settle the probe first reads the repository: at
    /// once after a run that wrote but could not read what it left, so a
    /// run reads it; an
    /// interval on when the run could not observe what the probe compares,
    /// so it never runs in a loop.
    pub probe_after_ms: i64,
}

/// How a settle changes a repository's row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    /// A run: what it left.
    Ran(Answer),
    /// A replay that did not run: the report hash it reached, its due
    /// time, and the dashboard content it would render.
    Replayed { evaluated: String, due: Option<Due> },
}

/// What a finished claim settles: the input rows of a complete answer,
/// the row's update, and causes to queue the repository with again once
/// its claim is done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settle {
    pub inputs: Option<Vec<crate::watch::Input>>,
    pub update: Option<Update>,
    pub follow: Vec<crate::queue::Cause>,
}

/// One settled row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub installation: u64,
    pub repo: String,
    pub version: i64,
    pub scope: Option<String>,
    pub fingerprint: Option<String>,
    /// `None` until something settled the repository.
    pub configured: Option<bool>,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub evaluated: Option<String>,
    pub evaluated_at: Option<i64>,
    /// The report hash at the last run; differs from `evaluated` when a
    /// replay found a new answer that needed no run.
    pub written: Option<String>,
    pub ran_at: Option<i64>,
    pub demand: Option<String>,
    pub dashboard: Option<String>,
    pub observation: Option<String>,
    pub reads_checks: bool,
    pub due_at: Option<i64>,
    pub due_reason: Option<DueReason>,
    pub per_hour_due: Option<i64>,
    pub probe_at: i64,
    pub verified_at: Option<i64>,
    pub probe_failures: i64,
}

const COLUMNS: &str = "installation,repo,version,scope,fingerprint,configured,head,branch,\
     evaluated,evaluated_at,written,ran_at,demand,dashboard,observation,reads_checks,due_at,\
     due_reason,per_hour_due,probe_at,verified_at,probe_failures";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        installation: r.get::<_, i64>(0)? as u64,
        repo: r.get(1)?,
        version: r.get(2)?,
        scope: r.get(3)?,
        fingerprint: r.get(4)?,
        configured: r.get(5)?,
        head: r.get(6)?,
        branch: r.get(7)?,
        evaluated: r.get(8)?,
        evaluated_at: r.get(9)?,
        written: r.get(10)?,
        ran_at: r.get(11)?,
        demand: r.get(12)?,
        dashboard: r.get(13)?,
        observation: r.get(14)?,
        reads_checks: r.get(15)?,
        due_at: r.get(16)?,
        due_reason: DueReason::from_stored(r.get(17)?),
        per_hour_due: r.get(18)?,
        probe_at: r.get(19)?,
        verified_at: r.get(20)?,
        probe_failures: r.get(21)?,
    })
}

/// Writes a finished claim's settle into its row. A repository that is
/// not listed has no row, and the statements change nothing.
pub(crate) fn write(
    tx: &Transaction<'_>,
    installation: u64,
    repo: &str,
    update: &Update,
    now: i64,
) -> Result<()> {
    match update {
        Update::Ran(answer) => {
            let probe_at = now + answer.probe_after_ms;
            tx.execute(
                "UPDATE fleet_settled SET version=version+1,scope=?3,fingerprint=?4,configured=?5,\
                 head=?6,branch=?7,evaluated=?8,evaluated_at=?9,written=?8,ran_at=?9,demand=?10,\
                 dashboard=?11,observation=?12,reads_checks=?13,due_at=?14,due_reason=?15,\
                 per_hour_due=?16,probe_at=?17,\
                 verified_at=CASE WHEN ?12 IS NULL THEN verified_at ELSE ?9 END,probe_failures=0 \
                 WHERE installation=?1 AND repo=?2",
                params![
                    installation as i64,
                    repo,
                    answer.scope,
                    answer.fingerprint,
                    answer.configured,
                    answer.head,
                    answer.branch,
                    answer.evaluated,
                    now,
                    answer.demand,
                    answer.dashboard,
                    answer.observation,
                    answer.reads_checks,
                    answer.due.map(|due| due.0),
                    answer.due.map(|due| due.1.stored()),
                    answer.per_hour_due,
                    probe_at,
                ],
            )?;
        }
        Update::Replayed { evaluated, due } => {
            tx.execute(
                "UPDATE fleet_settled SET version=version+1,evaluated=?3,evaluated_at=?4,\
                 due_at=?5,due_reason=?6 WHERE installation=?1 AND repo=?2",
                params![
                    installation as i64,
                    repo,
                    evaluated,
                    now,
                    due.map(|due| due.0),
                    due.map(|due| due.1.stored()),
                ],
            )?;
        }
    }
    Ok(())
}

/// How long after a run that left an observation its first probe waits:
/// the run itself just verified GitHub.
pub const PROBE_AFTER_RUN_MS: i64 = 60_000;

/// A probe's answer for one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probed {
    /// GitHub matched the observation.
    Same,
    /// It did not.
    Different(Difference),
    /// The repository could not be read.
    Failed,
    /// Not probed (the allowlist no longer admits it): looked at again at
    /// the next probe time.
    Skipped,
}

/// The probe results applied, by outcome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub same: usize,
    pub different: usize,
    pub failed: usize,
    /// Results dropped: the row moved on, or the repository was queued.
    pub skipped: usize,
}

impl Cache {
    /// Lists `repo` in `installation` if it is not, and writes `update`
    /// into its settled row: what a server's settle would leave. Test
    /// builds only.
    #[cfg(any(test, feature = "testing"))]
    pub async fn settle_row(
        &self,
        installation: u64,
        repo: &str,
        update: Update,
        now: i64,
    ) -> Result<()> {
        let repo = repo.to_owned();
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO server_repositories (repo,installation,private,private_at) \
                 VALUES (?1,?2,0,0)",
                params![repo, installation as i64],
            )?;
            write(&tx, installation, &repo, &update, now)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
    /// One repository's settled row.
    pub async fn settled(&self, installation: u64, repo: &str) -> Result<Option<Row>> {
        let repo = repo.to_owned();
        self.read(move |store| {
            Ok(store
                .conn
                .query_row(
                    &format!(
                        "SELECT {COLUMNS} FROM fleet_settled WHERE installation=?1 AND repo=?2"
                    ),
                    params![installation as i64, repo],
                    row,
                )
                .optional()?)
        })
        .await
    }
    /// Queues every repository whose due time has passed by `now` with
    /// [`Cause::Due`](crate::queue::Cause::Due), which tells the replay
    /// what fired, and moves its due time `fallback_ms` on: the settle that
    /// follows writes the real one, and a claim that settles nothing (a
    /// repository the allowlist no longer admits) is not queued every tick.
    /// Returns how many.
    pub async fn enqueue_due(&self, now: i64, coalesce_ms: i64, fallback_ms: i64) -> Result<usize> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let due: Vec<(i64, String, Option<i64>)> = {
                let mut query = tx.prepare(
                    "SELECT installation,repo,due_reason FROM fleet_settled \
                     WHERE due_at IS NOT NULL AND due_at<=?1",
                )?;
                query
                    .query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<std::result::Result<_, _>>()?
            };
            for (installation, repo, reason) in &due {
                let reason = DueReason::from_stored(*reason).unwrap_or(DueReason::Uncomputable);
                crate::queue::enqueue_in(
                    &tx,
                    &crate::queue::Work::new(*installation as u64, repo.clone()),
                    &crate::queue::Attribution::cause(crate::queue::Cause::Due(reason)),
                    now + coalesce_ms,
                )?;
                tx.execute(
                    "UPDATE fleet_settled SET due_at=?3 WHERE installation=?1 AND repo=?2",
                    params![installation, repo, now + fallback_ms],
                )?;
            }
            tx.commit()?;
            Ok(due.len())
        })
        .await
    }
    /// The watch rows with dependents whose next poll is more than
    /// `overdue_ms` past at `now` with no failure recorded — the poller is
    /// behind on them, not backing off — each with its dependents.
    pub async fn overdue_watches(
        &self,
        now: i64,
        overdue_ms: i64,
    ) -> Result<Vec<(i64, Vec<(u64, String)>)>> {
        self.read(move |store| {
            let mut query = store.conn.prepare(
                "SELECT w.id,i.installation,i.repo FROM fleet_watch w \
                 JOIN fleet_inputs i ON i.watch=w.id \
                 WHERE w.poll_at<?1 AND w.failures=0 ORDER BY w.id",
            )?;
            let mut rows: Vec<(i64, Vec<(u64, String)>)> = Vec::new();
            for row in query.query_map([now - overdue_ms], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, String>(2)?,
                ))
            })? {
                let (watch, installation, repo) = row?;
                match rows.last_mut() {
                    Some((last, readers)) if *last == watch => readers.push((installation, repo)),
                    _ => rows.push((watch, vec![(installation, repo)])),
                }
            }
            Ok(rows)
        })
        .await
    }
    /// The earliest instant anything the server schedules comes due: a
    /// claimable queue row, a settled due time, a watch row's poll or a
    /// probe. `None` when nothing is scheduled.
    pub async fn next_wake(&self) -> Result<Option<i64>> {
        self.read(move |store| {
            Ok(store.conn.query_row(
                "SELECT min(at) FROM (\
                 SELECT min(available_at) AS at FROM server_work WHERE claimed IS NULL \
                 UNION ALL SELECT min(due_at) FROM fleet_settled \
                 UNION ALL SELECT min(probe_at) FROM fleet_settled WHERE configured IS NOT NULL \
                 UNION ALL SELECT min(poll_at) FROM fleet_watch WHERE poll_at<9223372036854775807)",
                [],
                |r| r.get(0),
            )?)
        })
        .await
    }
    /// Spreads the rows nothing has settled yet and that are due at once
    /// (a first start, the first start after the upgrade, a discovery that
    /// listed many) over `fresh_ms`, each at a fixed offset of its own, so
    /// they do not all run together. Returns how many.
    pub async fn spread_unsettled(&self, now: i64, fresh_ms: i64) -> Result<usize> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let rows: Vec<(i64, String)> = {
                let mut query = tx.prepare(
                    "SELECT installation,repo FROM fleet_settled \
                     WHERE configured IS NULL AND due_at=0",
                )?;
                query
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?
            };
            for (installation, repo) in &rows {
                let offset = spread(*installation as u64, repo, fresh_ms);
                tx.execute(
                    "UPDATE fleet_settled SET due_at=?3 WHERE installation=?1 AND repo=?2",
                    params![installation, repo, now + offset],
                )?;
            }
            tx.commit()?;
            Ok(rows.len())
        })
        .await
    }
    /// Makes every settled answer computed under another fingerprint than
    /// `fingerprint` due within `fresh_ms`, each at a fixed offset of its
    /// own (sooner when it is due sooner anyway), so a settings change or
    /// a release runs the fleet spread over the interval. Returns how many.
    pub async fn reschedule_fingerprint(
        &self,
        fingerprint: String,
        now: i64,
        fresh_ms: i64,
    ) -> Result<usize> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let rows: Vec<(i64, String, Option<i64>)> = {
                let mut query = tx.prepare(
                    "SELECT installation,repo,due_at FROM fleet_settled \
                     WHERE configured IS NOT NULL AND fingerprint IS NOT ?1",
                )?;
                query
                    .query_map([&fingerprint], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<std::result::Result<_, _>>()?
            };
            let mut moved = 0;
            for (installation, repo, due_at) in &rows {
                let at = now + spread(*installation as u64, repo, fresh_ms);
                if due_at.is_some_and(|due| due <= at) {
                    continue;
                }
                moved += tx.execute(
                    "UPDATE fleet_settled SET due_at=?3,due_reason=?4 \
                     WHERE installation=?1 AND repo=?2",
                    params![installation, repo, at, DueReason::Settings.stored()],
                )?;
            }
            tx.commit()?;
            Ok(moved)
        })
        .await
    }
    /// How many repositories of the installation have settled rows.
    pub async fn settled_count(&self, installation: u64) -> Result<usize> {
        self.read(move |store| {
            Ok(store.conn.query_row(
                "SELECT count(*) FROM fleet_settled WHERE installation=?1",
                [installation as i64],
                |r| r.get::<_, i64>(0),
            )? as usize)
        })
        .await
    }
    /// Whether the repository's settled inputs include one nothing polls.
    pub async fn reads_unwatched(&self, installation: u64, repo: &str) -> Result<bool> {
        let repo = repo.to_owned();
        self.read(move |store| {
            Ok(store
                .conn
                .query_row(
                    "SELECT 1 FROM fleet_inputs WHERE installation=?1 AND repo=?2 \
                     AND max_age_ms=0 LIMIT 1",
                    params![installation as i64, repo],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
        .await
    }
    /// Every settled row, in installation and name order.
    pub async fn settled_rows(&self) -> Result<Vec<Row>> {
        self.read(move |store| {
            let mut query = store.conn.prepare(&format!(
                "SELECT {COLUMNS} FROM fleet_settled ORDER BY installation,repo"
            ))?;
            Ok(query
                .query_map([], row)?
                .collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .await
    }
    /// The installation's settled rows due a probe at `now`, oldest first,
    /// at most `limit`: rows something settled and no queue row holds.
    pub async fn probe_due(&self, installation: u64, now: i64, limit: usize) -> Result<Vec<Row>> {
        self.read(move |store| {
            let mut query = store.conn.prepare(&format!(
                "SELECT {COLUMNS} FROM fleet_settled s WHERE installation=?1 AND probe_at<=?2 \
                 AND configured IS NOT NULL AND NOT EXISTS (SELECT 1 FROM server_work w \
                 WHERE w.installation=s.installation AND w.repo=s.repo) \
                 ORDER BY probe_at LIMIT ?3"
            ))?;
            Ok(query
                .query_map(params![installation as i64, now, limit as i64], row)?
                .collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .await
    }
    /// The installations with settled rows.
    pub async fn settled_installations(&self) -> Result<Vec<u64>> {
        self.read(move |store| {
            let mut query = store
                .conn
                .prepare("SELECT DISTINCT installation FROM fleet_settled ORDER BY installation")?;
            Ok(query
                .query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?
                .collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .await
    }
    /// Applies probe results, each for the row version it read: a result
    /// for a row that moved on since, or for a repository the queue holds,
    /// is dropped. A difference, or a second failure in a row, queues the
    /// repository with [`Cause::Probe`](crate::queue::Cause::Probe); the
    /// next probe of each row is `next`.
    pub async fn probed(
        &self,
        results: Vec<(Row, Probed)>,
        now: i64,
        next: i64,
        coalesce_ms: i64,
    ) -> Result<Applied> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let mut applied = Applied::default();
            for (seen, probed) in &results {
                let key = params![seen.installation as i64, seen.repo, seen.version];
                let current: Option<i64> = tx
                    .query_row(
                        "SELECT probe_failures FROM fleet_settled s WHERE installation=?1 \
                         AND repo=?2 AND version=?3 AND NOT EXISTS (SELECT 1 FROM server_work w \
                         WHERE w.installation=s.installation AND w.repo=s.repo)",
                        key,
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(failures) = current else {
                    applied.skipped += 1;
                    continue;
                };
                let difference = match probed {
                    Probed::Same => {
                        applied.same += 1;
                        tx.execute(
                            "UPDATE fleet_settled SET verified_at=?4,probe_at=?5,probe_failures=0 \
                             WHERE installation=?1 AND repo=?2 AND version=?3",
                            params![seen.installation as i64, seen.repo, seen.version, now, next],
                        )?;
                        None
                    }
                    Probed::Different(difference) => {
                        applied.different += 1;
                        Some(*difference)
                    }
                    Probed::Failed => {
                        applied.failed += 1;
                        (failures + 1 >= 2).then_some(Difference::Error)
                    }
                    Probed::Skipped => {
                        applied.skipped += 1;
                        tx.execute(
                            "UPDATE fleet_settled SET probe_at=?4 \
                             WHERE installation=?1 AND repo=?2 AND version=?3",
                            params![seen.installation as i64, seen.repo, seen.version, next],
                        )?;
                        None
                    }
                };
                if let Some(difference) = difference {
                    tx.execute(
                        "UPDATE fleet_settled SET probe_at=?4,probe_failures=0 \
                         WHERE installation=?1 AND repo=?2 AND version=?3",
                        params![seen.installation as i64, seen.repo, seen.version, next],
                    )?;
                    crate::queue::enqueue_in(
                        &tx,
                        &crate::queue::Work::new(seen.installation, seen.repo.clone()),
                        &crate::queue::Attribution::cause(crate::queue::Cause::Probe(difference)),
                        now + coalesce_ms,
                    )?;
                } else if matches!(probed, Probed::Failed) {
                    tx.execute(
                        "UPDATE fleet_settled SET probe_failures=probe_failures+1 \
                         WHERE installation=?1 AND repo=?2 AND version=?3",
                        key,
                    )?;
                }
            }
            tx.commit()?;
            Ok(applied)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{Cause, Finish, Work};
    use std::collections::BTreeMap;

    async fn repos(cache: &Cache) -> Vec<(u64, String, Option<bool>)> {
        cache
            .settled_rows()
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.installation, row.repo, row.configured))
            .collect()
    }

    /// Every listed repository has a row from the moment it is listed,
    /// whatever its runs end with, and loses it with its listing.
    #[tokio::test]
    async fn every_listed_repository_has_a_settled_row() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .repositories_listed(1, vec![("o/a".into(), false), ("o/b".into(), true)], 0)
            .await
            .unwrap();
        cache
            .repositories_delivered(2, vec![("p/c".into(), false)])
            .await
            .unwrap();
        assert_eq!(
            repos(&cache).await,
            [
                (1, "o/a".to_owned(), None),
                (1, "o/b".to_owned(), None),
                (2, "p/c".to_owned(), None),
            ]
        );
        // A new row is due at once, with nothing settled.
        let row = cache.settled(1, "o/a").await.unwrap().unwrap();
        assert_eq!(
            (row.due_at, row.due_reason),
            (Some(0), Some(DueReason::Unsettled))
        );
        // Each outcome keeps the row; a done run with an answer fills it.
        for finish in [Finish::Failed, Finish::Requeue, Finish::Done] {
            cache
                .enqueue(None, vec![Work::new(1, "o/a")], [Cause::Push], 0, 0)
                .await
                .unwrap();
            let claims = cache.claim_batch(i64::MAX / 2, 10).await.unwrap();
            let settle = BTreeMap::from([(
                "o/a".to_owned(),
                Settle {
                    inputs: None,
                    update: Some(Update::Ran(Answer {
                        configured: true,
                        evaluated: Some("hash".into()),
                        ..Default::default()
                    })),
                    follow: Vec::new(),
                },
            )]);
            cache
                .finish_work(finish.all(claims), settle, 10, 0)
                .await
                .unwrap();
            let row = cache.settled(1, "o/a").await.unwrap().unwrap();
            let settled = finish == Finish::Done;
            assert_eq!(row.configured, settled.then_some(true), "{finish:?}");
            assert_eq!(row.evaluated.is_some(), settled, "{finish:?}");
        }
        // A transfer moves the row; removal and a narrower listing drop it.
        cache
            .repositories_delivered(3, vec![("p/c".into(), false)])
            .await
            .unwrap();
        cache
            .repositories_removed(vec!["o/b".into()])
            .await
            .unwrap();
        assert_eq!(
            repos(&cache).await,
            [
                (1, "o/a".to_owned(), Some(true)),
                (3, "p/c".to_owned(), None)
            ]
        );
        cache.repositories_listed(1, vec![], 0).await.unwrap();
        cache.repositories_retain(vec![1]).await.unwrap();
        assert!(repos(&cache).await.is_empty());
    }

    /// A probe result applies only to the row version it read and only
    /// while nothing is queued; a difference queues the repository.
    #[tokio::test]
    async fn a_probe_difference_queues_the_repository_once() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .settle_row(
                1,
                "o/a",
                Update::Ran(Answer {
                    configured: true,
                    observation: Some("{}".into()),
                    probe_after_ms: PROBE_AFTER_RUN_MS,
                    ..Default::default()
                }),
                0,
            )
            .await
            .unwrap();
        let due = cache.probe_due(1, PROBE_AFTER_RUN_MS, 10).await.unwrap();
        assert_eq!(due.len(), 1);
        let applied = cache
            .probed(
                vec![(due[0].clone(), Probed::Different(Difference::Head))],
                PROBE_AFTER_RUN_MS,
                10_000_000,
                0,
            )
            .await
            .unwrap();
        assert_eq!(applied.different, 1);
        let claims = cache.claim_batch(i64::MAX / 2, 10).await.unwrap();
        assert_eq!(
            claims[0].attribution.causes,
            [Cause::Probe(Difference::Head)].into()
        );
        // The same read again is stale: the queue holds the repository.
        let applied = cache
            .probed(vec![(due[0].clone(), Probed::Same)], 0, 0, 0)
            .await
            .unwrap();
        assert_eq!(applied.skipped, 1);
    }
}
