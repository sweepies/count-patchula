//! The server's record of each repository it runs, for its read-only API.
//!
//! The API shows public repositories without a sign-in, so visibility
//! follows one rule, enforced in SQL. Each row keeps `private_at`, the
//! server-clock time (UTC Unix milliseconds) of the newest evidence that the
//! repository is private:
//!
//! - Evidence of private always applies, and moves `private_at` up to now:
//!   a webhook payload, a run, a discovery entry or a live read saying
//!   private.
//! - A public observation carries `observed_at`, the instant it started
//!   (when a live read was sent, when a discovery walk began), and applies
//!   in the same statement only when `private_at < observed_at`. A stale
//!   public observation then never overwrites newer private evidence,
//!   whatever order the writes land in, and there is no second write to
//!   lose.
//! - A webhook payload saying public is not an observation, since GitHub
//!   sends deliveries late and out of order: a repository it names that is
//!   stored private, or new, waits for a live read. A run never makes a
//!   repository public either, because its visibility may come from before a
//!   webhook changed it; it only adds a repository not yet recorded.
//!
//! The rule relies on the server's wall clock moving forward between a
//! write and a later observation.
use crate::{Cache, Result};
use rusqlite::{OptionalExtension, params};

/// One repository. `summary` and `snapshot` are the server's own JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub repo: String,
    pub installation: u64,
    pub private: bool,
    /// UTC Unix seconds when the last recorded run started.
    pub ran_at: Option<i64>,
    pub summary: Option<Vec<u8>>,
    /// Only [`Cache::repository`] reads it.
    pub snapshot: Option<Vec<u8>>,
    /// When queued work for the repository is due, in UTC Unix milliseconds.
    pub queued_at: Option<i64>,
    /// Whether a batch has claimed that work.
    pub running: bool,
}

/// A recorded run of one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub installation: u64,
    pub repo: String,
    pub private: bool,
    /// UTC Unix seconds when the run started.
    pub ran_at: i64,
    pub summary: Vec<u8>,
    pub snapshot: Vec<u8>,
}

const COLUMNS: &str =
    "r.repo,r.installation,r.private,r.ran_at,r.summary,w.available_at,w.claimed IS NOT NULL";
const QUEUE: &str = "LEFT JOIN server_work w ON w.installation=r.installation AND w.repo=r.repo";

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        repo: row.get(0)?,
        installation: row.get::<_, i64>(1)? as u64,
        private: row.get(2)?,
        ran_at: row.get(3)?,
        summary: row.get(4)?,
        snapshot: None,
        queued_at: row.get(5)?,
        running: row.get::<_, Option<bool>>(6)?.unwrap_or(false),
    })
}

/// The server clock in UTC Unix milliseconds, which `private_at` and every
/// `observed_at` use.
pub fn now_ms() -> i64 {
    crate::clock::unix_ms()
}

/// Whether a known repository is stored private; `None` when unknown.
fn stored_private(conn: &rusqlite::Connection, repo: &str) -> rusqlite::Result<Option<bool>> {
    conn.query_row(
        "SELECT private FROM server_repositories WHERE repo=?1",
        [repo],
        |r| r.get(0),
    )
    .optional()
}

/// Evidence that `?1` in installation `?2` is private at `?3`: always applies.
const PRIVATE: &str = "INSERT INTO server_repositories (repo,installation,private,private_at) \
    VALUES (?1,?2,1,?3) ON CONFLICT(repo) DO UPDATE SET installation=excluded.installation,\
    private=1,private_at=MAX(private_at,excluded.private_at)";
/// A public observation of `?1` in installation `?2` that started at `?3`:
/// applies only after the newest private evidence.
const PUBLIC: &str = "INSERT INTO server_repositories (repo,installation,private,private_at) \
    VALUES (?1,?2,0,0) ON CONFLICT(repo) DO UPDATE SET installation=excluded.installation,\
    private=CASE WHEN private_at<?3 THEN 0 ELSE private END";

/// Applies one observation of `(repo, private)` that started at `observed_at`.
fn observe(
    conn: &rusqlite::Connection,
    installation: u64,
    repo: &str,
    private: bool,
    observed_at: i64,
) -> rusqlite::Result<()> {
    if private {
        conn.execute(PRIVATE, params![repo, installation as i64, now_ms()])?;
    } else {
        conn.execute(PUBLIC, params![repo, installation as i64, observed_at])?;
    }
    Ok(())
}

impl Cache {
    /// Sets an installation's repositories to a discovery listing of
    /// `(repo, private)` whose walk began at `observed_at`: new ones are
    /// added, visibility is refreshed under the module's rule, and ones no
    /// longer listed are removed with their runs and input rows.
    pub async fn repositories_listed(
        &self,
        installation: u64,
        listed: Vec<(String, bool)>,
        observed_at: i64,
    ) -> Result<()> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let known = {
                let mut query =
                    tx.prepare("SELECT repo FROM server_repositories WHERE installation=?1")?;
                query
                    .query_map([installation as i64], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            let names: std::collections::HashSet<&str> =
                listed.iter().map(|(name, _)| name.as_str()).collect();
            for repo in known.iter().filter(|repo| !names.contains(repo.as_str())) {
                tx.execute("DELETE FROM server_repositories WHERE repo=?1", [repo])?;
            }
            crate::watch::retain_listed(&tx, installation, &names)?;
            for (repo, private) in &listed {
                observe(&tx, installation, repo, *private, observed_at)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Adds `(repo, private)` repositories, as observed from `observed_at`
    /// on, to an installation, keeping any runs. Visibility follows the
    /// module's rule.
    pub async fn repositories_added(
        &self,
        installation: u64,
        added: Vec<(String, bool)>,
        observed_at: i64,
    ) -> Result<()> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            for (repo, private) in &added {
                observe(&tx, installation, repo, *private, observed_at)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Adds the `(repo, private)` repositories a webhook delivery names to
    /// an installation, keeping any runs. A delivery can make a repository
    /// private but never public: GitHub may send it late or out of order, so
    /// what it says may be stale. A new repository is stored private with no
    /// private evidence, and a known one keeps its visibility unless the
    /// delivery says private.
    /// Returns the repositories the delivery says are public that are stored
    /// private: only a live read of each can make it public.
    pub async fn repositories_delivered(
        &self,
        installation: u64,
        delivered: Vec<(String, bool)>,
    ) -> Result<Vec<String>> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let mut unread = Vec::new();
            for (repo, private) in &delivered {
                if *private {
                    tx.execute(PRIVATE, params![repo, installation as i64, now_ms()])?;
                    continue;
                }
                tx.execute(
                    "INSERT INTO server_repositories (repo,installation,private,private_at) \
                     VALUES (?1,?2,1,0) ON CONFLICT(repo) DO UPDATE SET installation=excluded.installation",
                    params![repo, installation as i64],
                )?;
                if stored_private(&tx, repo)? == Some(true) {
                    unread.push(repo.clone());
                }
            }
            tx.commit()?;
            Ok(unread)
        })
        .await
    }

    /// Applies the visibility a webhook delivery from `installation` names.
    /// Private applies at once, and to a repository not yet listed too: its
    /// row is added private, so the evidence outlives a run or discovery
    /// that read the repository public before the delivery and adds it
    /// later. Public changes nothing, as in [`Cache::repositories_delivered`].
    /// Returns whether the delivery says public while the repository is
    /// stored private, which only a live read settles.
    pub async fn repository_delivered(
        &self,
        installation: u64,
        repo: &str,
        private: bool,
    ) -> Result<bool> {
        let repo = repo.to_owned();
        self.call(move |store| {
            if private {
                store.conn.execute(
                    "INSERT INTO server_repositories (repo,installation,private,private_at) \
                     VALUES (?1,?2,1,?3) ON CONFLICT(repo) DO UPDATE SET \
                     private=1,private_at=MAX(private_at,excluded.private_at)",
                    params![repo, installation as i64, now_ms()],
                )?;
                return Ok(false);
            }
            Ok(stored_private(&store.conn, &repo)? == Some(true))
        })
        .await
    }

    /// Removes repositories with their runs and input rows.
    pub async fn repositories_removed(&self, removed: Vec<String>) -> Result<()> {
        self.call(move |store| {
            let tx = store.conn.transaction()?;
            let mut watches = Vec::new();
            for repo in &removed {
                let mut delete = tx.prepare_cached(crate::watch::DELETE_REPO_INPUTS)?;
                for watch in delete.query_map([repo], |r| r.get(0))? {
                    watches.push(watch?);
                }
                drop(delete);
                tx.execute("DELETE FROM server_repositories WHERE repo=?1", [repo])?;
            }
            crate::watch::rebound(&tx, &watches)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Sets a known repository's visibility from a live read of it sent at
    /// `observed_at`, under the module's rule. Returns whether the stored
    /// visibility is now what the read found: false for a public read older
    /// than the newest private evidence, or an unknown repository.
    pub async fn repository_visibility(
        &self,
        repo: &str,
        private: bool,
        observed_at: i64,
    ) -> Result<bool> {
        let repo = repo.to_owned();
        self.call(move |store| {
            Ok(if private {
                store.conn.execute(
                    "UPDATE server_repositories SET private=1,private_at=MAX(private_at,?2) WHERE repo=?1",
                    params![repo, now_ms()],
                )?
            } else {
                store.conn.execute(
                    "UPDATE server_repositories SET private=0 WHERE repo=?1 AND private_at<?2",
                    params![repo, observed_at],
                )?
            } > 0)
        })
        .await
    }

    /// Records a run of a known repository in its installation, unless a run
    /// that started later is already recorded. Returns whether it was recorded.
    /// A run can make a repository private but never public: its visibility
    /// was read before a webhook may have changed it.
    pub async fn repository_ran(&self, run: Run) -> Result<bool> {
        self.call(move |store| {
            Ok(store.conn.execute(
                "UPDATE server_repositories SET private=MAX(private,?3),\
                 private_at=CASE WHEN ?3 THEN MAX(private_at,?7) ELSE private_at END,\
                 ran_at=?4,summary=?5,snapshot=?6 \
                 WHERE repo=?1 AND installation=?2 AND (ran_at IS NULL OR ran_at<=?4)",
                params![
                    run.repo,
                    run.installation as i64,
                    run.private,
                    run.ran_at,
                    run.summary,
                    run.snapshot,
                    now_ms()
                ],
            )? > 0)
        })
        .await
    }

    /// Removes the repositories, and their input rows, of installations not
    /// in `installations`.
    pub async fn repositories_retain(&self, installations: Vec<u64>) -> Result<()> {
        self.call(move |store| {
            let ids = installations
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let tx = store.conn.transaction()?;
            tx.execute(
                &format!("DELETE FROM server_repositories WHERE installation NOT IN ({ids})"),
                [],
            )?;
            let watches = {
                let mut delete = tx.prepare(&format!(
                    "DELETE FROM fleet_inputs WHERE installation NOT IN ({ids}) RETURNING watch"
                ))?;
                delete
                    .query_map([], |r| r.get(0))?
                    .collect::<std::result::Result<Vec<i64>, _>>()?
            };
            crate::watch::rebound(&tx, &watches)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Every repository in name order, without snapshots.
    pub async fn repositories(&self) -> Result<Vec<Row>> {
        self.read(|store| {
            let mut query = store.conn.prepare(&format!(
                "SELECT {COLUMNS} FROM server_repositories r {QUEUE} ORDER BY r.repo"
            ))?;
            let rows = query
                .query_map([], row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// One repository, with its snapshot.
    pub async fn repository(&self, repo: &str) -> Result<Option<Row>> {
        let repo = repo.to_owned();
        self.read(move |store| {
            Ok(store
                .conn
                .query_row(
                    &format!(
                        "SELECT {COLUMNS},r.snapshot FROM server_repositories r {QUEUE} WHERE r.repo=?1"
                    ),
                    [&repo],
                    |r| {
                        Ok(Row {
                            snapshot: r.get(7)?,
                            ..row(r)?
                        })
                    },
                )
                .optional()?)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, queue::Work};

    fn run(repo: &str, ran_at: i64) -> Run {
        Run {
            installation: 1,
            repo: repo.into(),
            private: false,
            ran_at,
            summary: b"{}".to_vec(),
            snapshot: format!("{{\"at\":{ran_at}}}").into_bytes(),
        }
    }
    async fn names(cache: &Cache) -> Vec<String> {
        cache
            .repositories()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.repo)
            .collect()
    }

    #[tokio::test]
    async fn listings_add_refresh_and_remove_repositories_and_keep_runs() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        let listed = |repos: &[(&str, bool)]| {
            repos
                .iter()
                .map(|(repo, private)| ((*repo).to_owned(), *private))
                .collect::<Vec<_>>()
        };
        cache
            .repositories_listed(
                1,
                listed(&[("acme/app", false), ("acme/gone", false)]),
                now_ms(),
            )
            .await
            .unwrap();
        assert!(cache.repository_ran(run("acme/app", 100)).await.unwrap());
        assert!(
            !cache
                .repository_ran(run("acme/unknown", 100))
                .await
                .unwrap(),
            "only known repositories are recorded"
        );
        cache
            .repositories_listed(
                1,
                listed(&[("acme/app", true), ("acme/new", false)]),
                now_ms(),
            )
            .await
            .unwrap();
        let rows = cache.repositories().await.unwrap();
        assert_eq!(names(&cache).await, ["acme/app", "acme/new"]);
        assert!(rows[0].private);
        assert_eq!(rows[0].ran_at, Some(100));
        assert_eq!(rows[0].snapshot, None);
        assert_eq!(rows[1].summary, None);
        let app = cache.repository("acme/app").await.unwrap().unwrap();
        assert_eq!(app.snapshot.as_deref(), Some(&b"{\"at\":100}"[..]));
        assert_eq!(cache.repository("acme/gone").await.unwrap(), None);
        assert!(
            !cache.repository_ran(run("acme/gone", 200)).await.unwrap(),
            "a removed repository does not come back from a run"
        );
    }

    #[tokio::test]
    async fn an_earlier_run_never_replaces_a_later_one() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        cache
            .repositories_added(1, vec![("acme/app".into(), false)], 0)
            .await
            .unwrap();
        assert!(cache.repository_ran(run("acme/app", 200)).await.unwrap());
        assert!(!cache.repository_ran(run("acme/app", 100)).await.unwrap());
        assert!(
            !cache
                .repository_ran(Run {
                    installation: 2,
                    ..run("acme/app", 300)
                })
                .await
                .unwrap(),
            "another installation's run is not this repository's"
        );
        let app = cache.repository("acme/app").await.unwrap().unwrap();
        assert_eq!(app.ran_at, Some(200));
        assert_eq!(app.snapshot.as_deref(), Some(&b"{\"at\":200}"[..]));
        assert!(
            cache
                .repository_visibility("acme/app", true, 0)
                .await
                .unwrap()
        );
        assert!(cache.repository_ran(run("acme/app", 400)).await.unwrap());
        assert!(
            cache.repository("acme/app").await.unwrap().unwrap().private,
            "a run read as public does not undo a later privatized webhook"
        );
    }

    /// A private delivery for a repository not listed yet is kept: a run or
    /// discovery that read it public before the delivery cannot add it
    /// public afterwards.
    #[tokio::test]
    async fn private_evidence_for_an_unlisted_repository_outlives_a_stale_add() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        let read_at = now_ms();
        while now_ms() <= read_at {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            !cache
                .repository_delivered(1, "acme/new", true)
                .await
                .unwrap()
        );
        cache
            .repositories_added(1, vec![("acme/new".into(), false)], read_at)
            .await
            .unwrap();
        assert!(cache.repository("acme/new").await.unwrap().unwrap().private);
    }

    #[tokio::test]
    async fn webhooks_change_visibility_and_membership() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        cache
            .repositories_added(
                1,
                vec![("acme/app".into(), false), ("acme/b".into(), false)],
                0,
            )
            .await
            .unwrap();
        cache.repository_ran(run("acme/app", 100)).await.unwrap();
        assert!(
            !cache
                .repository_delivered(1, "acme/app", true)
                .await
                .unwrap()
        );
        assert!(
            !cache
                .repository_delivered(1, "acme/unknown", false)
                .await
                .unwrap()
        );
        let app = cache.repository("acme/app").await.unwrap().unwrap();
        assert!(app.private);
        assert_eq!(app.ran_at, Some(100), "visibility keeps the run");
        assert!(
            cache
                .repository_delivered(1, "acme/app", false)
                .await
                .unwrap(),
            "a delivery saying public asks for a live read"
        );
        assert_eq!(
            cache
                .repositories_delivered(1, vec![("acme/app".into(), false)])
                .await
                .unwrap(),
            ["acme/app"]
        );
        let app = cache.repository("acme/app").await.unwrap().unwrap();
        assert!(app.private, "a delivery never makes a repository public");
        assert_eq!(app.ran_at, Some(100), "adding again keeps the run");
        assert!(
            cache
                .repository_visibility("acme/app", false, i64::MAX)
                .await
                .unwrap()
        );
        assert!(!cache.repository("acme/app").await.unwrap().unwrap().private);
        assert!(
            !cache
                .repository_delivered(1, "acme/app", false)
                .await
                .unwrap(),
            "a public repository needs no read"
        );
        cache
            .repositories_removed(vec!["acme/b".into()])
            .await
            .unwrap();
        assert_eq!(names(&cache).await, ["acme/app"]);
        assert_eq!(
            cache
                .repositories_delivered(
                    2,
                    vec![("acme/new".into(), false), ("acme/hidden".into(), true)]
                )
                .await
                .unwrap(),
            ["acme/new"]
        );
        assert!(
            cache.repository("acme/new").await.unwrap().unwrap().private,
            "a repository a delivery adds starts private"
        );
    }

    async fn private(cache: &Cache, repo: &str) -> bool {
        cache.repository(repo).await.unwrap().unwrap().private
    }
    /// A clock reading strictly after every write so far.
    async fn later() -> i64 {
        let start = now_ms();
        while now_ms() <= start {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        now_ms()
    }

    /// A public read started before a private delivery is rejected,
    /// whichever write lands first, with no second write; one started after
    /// it applies.
    #[tokio::test]
    async fn a_public_observation_applies_only_after_the_newest_private_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        cache
            .repositories_added(1, vec![("acme/app".into(), false)], 0)
            .await
            .unwrap();
        // The read starts, the delivery is stored, then the read's answer.
        let started = later().await;
        later().await;
        assert!(
            !cache
                .repository_delivered(1, "acme/app", true)
                .await
                .unwrap()
        );
        assert!(
            !cache
                .repository_visibility("acme/app", false, started)
                .await
                .unwrap(),
            "a read older than the delivery is rejected"
        );
        assert!(private(&cache, "acme/app").await);
        // The read's answer lands before the delivery: the delivery wins.
        let read = later().await;
        assert!(
            cache
                .repository_visibility("acme/app", false, read)
                .await
                .unwrap()
        );
        let started = later().await;
        later().await;
        cache
            .repository_visibility("acme/app", true, 0)
            .await
            .unwrap();
        assert!(
            !cache
                .repository_visibility("acme/app", false, started)
                .await
                .unwrap()
        );
        assert!(private(&cache, "acme/app").await);
        // A read started after the private evidence applies.
        let after = later().await;
        assert!(
            cache
                .repository_visibility("acme/app", false, after)
                .await
                .unwrap()
        );
        assert!(!private(&cache, "acme/app").await);
        // Evidence at the same instant as the observation wins.
        cache
            .repositories_delivered(1, vec![("acme/app".into(), true)])
            .await
            .unwrap();
        let row_private_at = cache
            .read(|store| {
                Ok(store.conn.query_row(
                    "SELECT private_at FROM server_repositories WHERE repo='acme/app'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap();
        assert!(
            !cache
                .repository_visibility("acme/app", false, row_private_at)
                .await
                .unwrap()
        );
        assert!(private(&cache, "acme/app").await);
    }

    /// Discovery reads a page saying public, the owner privatizes and the
    /// webhook lands, then discovery writes: the listing never overwrites
    /// the newer private evidence. A listing that began later applies, and
    /// private entries and new repositories apply at once.
    #[tokio::test]
    async fn a_stale_discovery_listing_keeps_a_newer_privatize() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        cache
            .repositories_added(1, vec![("acme/app".into(), false)], 0)
            .await
            .unwrap();
        let walk = later().await;
        later().await;
        cache
            .repository_delivered(1, "acme/app", true)
            .await
            .unwrap();
        cache
            .repositories_listed(
                1,
                vec![("acme/app".into(), false), ("acme/new".into(), false)],
                walk,
            )
            .await
            .unwrap();
        assert!(private(&cache, "acme/app").await);
        assert!(
            !private(&cache, "acme/new").await,
            "a new repository has no private evidence"
        );
        let walk = later().await;
        cache
            .repositories_listed(
                1,
                vec![("acme/app".into(), false), ("acme/new".into(), true)],
                walk,
            )
            .await
            .unwrap();
        assert!(!private(&cache, "acme/app").await);
        assert!(private(&cache, "acme/new").await);
        // A run reading public never undoes the listing's private entry.
        assert!(cache.repository_ran(run("acme/new", 100)).await.unwrap());
        assert!(private(&cache, "acme/new").await);
    }

    #[tokio::test]
    async fn rows_show_queued_work_and_uninstalled_repositories_go() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::open(directory.path().join("cache.sqlite"), Options::default())
            .await
            .unwrap();
        cache
            .repositories_added(1, vec![("acme/app".into(), false)], 0)
            .await
            .unwrap();
        cache
            .repositories_added(2, vec![("acme/elsewhere".into(), false)], 0)
            .await
            .unwrap();
        cache
            .enqueue(
                None,
                vec![Work::new(1, "acme/app")],
                [crate::queue::Cause::Upstream(crate::watch::Kind::Catalog)],
                5_000,
                0,
            )
            .await
            .unwrap();
        let app = cache.repository("acme/app").await.unwrap().unwrap();
        assert_eq!((app.queued_at, app.running), (Some(5_000), false));
        cache.claim_batch(5_000, 10).await.unwrap();
        assert!(cache.repository("acme/app").await.unwrap().unwrap().running);
        cache.repositories_retain(vec![1]).await.unwrap();
        assert_eq!(names(&cache).await, ["acme/app"]);
        cache.repositories_retain(Vec::new()).await.unwrap();
        assert!(names(&cache).await.is_empty());
    }
}
