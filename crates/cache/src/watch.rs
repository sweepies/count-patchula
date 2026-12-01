//! What each settled repository's answer was computed from: the watch rows
//! (`fleet_watch`, one per catalog, OSV query, git ref, mutable tag or image
//! tag) and each repository's input rows (`fleet_inputs`, repository → watch
//! row, with the content hash the run read).
//!
//! Only the server writes them, and nothing reads them back yet. A complete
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

/// `fleet_watch`'s row for one input, as it is looked up.
pub(crate) const WATCH_ROW: &str =
    "SELECT id,content,orphaned_at FROM fleet_watch WHERE kind=?1 AND scope=?2 AND key=?3";
/// A repository's input rows, as the settle diff reads them.
pub(crate) const INPUT_ROWS: &str =
    "SELECT watch,read FROM fleet_inputs WHERE installation=?1 AND repo=?2";
/// The repositories with input rows in one installation.
pub(crate) const INPUT_REPOS: &str = "SELECT DISTINCT repo FROM fleet_inputs WHERE installation=?1";
/// Deletes a repository's input rows in the installation that holds it,
/// before its `server_repositories` row goes. Rows a transfer left under
/// another installation go with that installation's next listing.
pub(crate) const DELETE_REPO_INPUTS: &str = "DELETE FROM fleet_inputs WHERE repo=?1 \
     AND installation=(SELECT installation FROM server_repositories WHERE repo=?1)";
/// Whether a repository is still one of its installation's, as a settle
/// checks before writing its input rows.
pub(crate) const LISTED: &str =
    "SELECT 1 FROM server_repositories WHERE installation=?1 AND repo=?2";
/// The repositories reading one watch row: the reverse lookup a poller
/// takes from a changed row to the repositories to wake.
pub const DEPENDENTS: &str = "SELECT installation,repo FROM fleet_inputs WHERE watch=?1";
/// Marks the watch rows with no dependents, from `?1` on.
pub(crate) const MARK_ORPHANS: &str = "UPDATE fleet_watch SET orphaned_at=?1 \
     WHERE orphaned_at IS NULL AND NOT EXISTS (SELECT 1 FROM fleet_inputs WHERE watch=fleet_watch.id)";
/// Deletes the watch rows that have had no dependents since before `?1`.
pub(crate) const PRUNE_ORPHANS: &str = "DELETE FROM fleet_watch WHERE orphaned_at<?1 \
     AND NOT EXISTS (SELECT 1 FROM fleet_inputs WHERE watch=fleet_watch.id)";

/// The row's scope column: '' for a public row, else the installation and
/// the credential scope digest.
fn scope_column(installation: u64, scope: Option<&str>) -> String {
    scope.map_or_else(String::new, |digest| format!("{installation}:{digest}"))
}

/// Replaces `repo`'s input rows with `inputs`, writing only the rows that
/// changed, and brings each watch row's content to what the run read.
pub(crate) fn settle(
    tx: &Transaction<'_>,
    installation: u64,
    repo: &str,
    inputs: &[Input],
    now: i64,
) -> Result<Settled> {
    let started = std::time::Instant::now();
    let mut wanted: BTreeMap<i64, Option<&str>> = BTreeMap::new();
    let mut kinds = BTreeMap::new();
    {
        let mut find = tx.prepare_cached(WATCH_ROW)?;
        let mut insert = tx.prepare_cached(
            "INSERT INTO fleet_watch (kind,scope,key,source,name,content,changed_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
        )?;
        let mut update = tx.prepare_cached(
            "UPDATE fleet_watch SET content=?2,\
             changed_at=CASE WHEN content IS ?2 THEN changed_at ELSE ?3 END,orphaned_at=NULL \
             WHERE id=?1",
        )?;
        for input in inputs {
            let scope = scope_column(installation, input.scope.as_deref());
            let kind = input.kind.stored();
            let found = find
                .query_row(params![kind, scope, input.key], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })
                .optional()?;
            let id = match found {
                Some((id, content, orphaned)) => {
                    if content != input.content || orphaned.is_some() {
                        update.execute(params![id, input.content, now])?;
                    }
                    id
                }
                None => {
                    insert.execute(params![
                        kind,
                        scope,
                        input.key,
                        input.source,
                        input.name,
                        input.content,
                        now
                    ])?;
                    tx.last_insert_rowid()
                }
            };
            if wanted.insert(id, input.content.as_deref()).is_none() {
                *kinds.entry(input.kind).or_default() += 1;
            }
        }
    }
    let stored: BTreeMap<i64, Option<String>> = {
        let mut query = tx.prepare_cached(INPUT_ROWS)?;
        query
            .query_map(params![installation as i64, repo], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?
    };
    let mut written = 0;
    {
        let mut delete = tx.prepare_cached(
            "DELETE FROM fleet_inputs WHERE installation=?1 AND repo=?2 AND watch=?3",
        )?;
        for watch in stored.keys().filter(|watch| !wanted.contains_key(watch)) {
            delete.execute(params![installation as i64, repo, watch])?;
            written += 1;
        }
        let mut upsert = tx.prepare_cached(
            "INSERT INTO fleet_inputs (installation,repo,watch,read) VALUES (?1,?2,?3,?4) \
             ON CONFLICT(installation,repo,watch) DO UPDATE SET read=excluded.read",
        )?;
        for (watch, read) in &wanted {
            if stored.get(watch).map(Option::as_deref) != Some(*read) {
                upsert.execute(params![installation as i64, repo, watch, read])?;
                written += 1;
            }
        }
    }
    Ok(Settled {
        installation,
        repo: repo.to_owned(),
        inputs: kinds,
        written,
        micros: started.elapsed().as_micros() as u64,
    })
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
    let mut delete =
        tx.prepare_cached("DELETE FROM fleet_inputs WHERE installation=?1 AND repo=?2")?;
    for repo in repos.iter().filter(|repo| !listed.contains(repo.as_str())) {
        delete.execute(params![installation as i64, repo])?;
    }
    Ok(())
}

/// The index of the `share` percentile in `len` sorted values, by nearest
/// rank: the smallest value at least `share` percent of them do not exceed.
pub fn nearest_rank(len: usize, share: usize) -> usize {
    (len * share).div_ceil(100).clamp(1, len.max(1)) - 1
}

impl Cache {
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
        }
    }

    async fn cache() -> Cache {
        Cache::open(":memory:", Options::default()).await.unwrap()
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
            .enqueue(None, vec![Work::repository(1, repo)], 0, 0)
            .await
            .unwrap();
        let claims = cache.claim_batch(i64::MAX / 2, 10).await.unwrap();
        let settle = inputs
            .map(|inputs| BTreeMap::from([(repo.to_owned(), inputs)]))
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
                settle(&tx, 1, "o/a", &tx_inputs, 0)?;
                settle(&tx, 2, "p/a", &tx_inputs, 0)?;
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
            .enqueue(None, vec![Work::repository(1, "o/a")], 0, 0)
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
            vec![input(Kind::Catalog, "left-pad", "c1")],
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
