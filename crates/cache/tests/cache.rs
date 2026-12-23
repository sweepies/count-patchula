#![forbid(unsafe_code)]

use patchula_cache::{Cache, HttpEntry, HttpKey, Options, Release, State};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Item {
    dependencies: Vec<String>,
}
#[derive(Clone, Debug, Serialize)]
struct ItemScope {
    repo: String,
    commit: String,
    config_hash: String,
}
impl State for Item {
    const NAMESPACE: &'static str = "test-item";
    const VERSION: u32 = 1;
    type Scope = ItemScope;
}
fn item_scope(repo: &str) -> ItemScope {
    ItemScope {
        repo: repo.into(),
        commit: "commit".into(),
        config_hash: "config".into(),
    }
}

fn key(name: &str) -> HttpKey {
    HttpKey::new(
        "get",
        &format!("https://example.com/{name}"),
        BTreeMap::new(),
    )
    .unwrap()
}
fn entry(body: Vec<u8>) -> HttpEntry {
    HttpEntry {
        status: 200,
        body: body.into(),
        meta: patchula_cache::HttpMeta {
            etag: Some("\"v1\"".into()),
            last_modified: Some("Wed, 14 Oct 2026 00:00:00 GMT".into()),
            headers: BTreeMap::from([(
                "link".into(),
                "<https://example.com/?page=2>; rel=\"next\"".into(),
            )]),
            fetched_at: 100,
            expires_at: Some(200),
            cache_control: Some("max-age=100".into()),
        },
    }
}
fn releases(versions: &[&str]) -> Vec<Release> {
    versions
        .iter()
        .map(|version| Release {
            version: (*version).into(),
            published_at: Some("2026-10-14T00:00:00Z".into()),
            digest: Some(format!("digest-{version}")),
        })
        .collect()
}
async fn cache(directory: &tempfile::TempDir) -> Cache {
    Cache::open(directory.path().join("cache.sqlite"), Options::default())
        .await
        .unwrap()
}

#[tokio::test]
async fn conditional_refresh_preserves_compressed_body_and_updates_only_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let cache = cache(&directory).await;
    let key = key("large-registry");
    let original = entry(vec![b'x'; 1024 * 1024]);
    cache.http_put(&key, original.clone()).await.unwrap();
    let conn = rusqlite::Connection::open(directory.path().join("cache.sqlite")).unwrap();
    let body = || {
        conn.query_row("SELECT body FROM http", [], |row| row.get::<_, Vec<u8>>(0))
            .unwrap()
    };
    let before = body();
    let mut refreshed = original.clone();
    refreshed.meta.etag = Some("new-validator".into());
    refreshed.meta.fetched_at = 300;
    refreshed.meta.expires_at = Some(400);
    cache
        .http_refresh(&key, refreshed.meta.clone())
        .await
        .unwrap();
    assert_eq!(body(), before);
    assert_eq!(cache.http_get(&key).await.unwrap(), Some(refreshed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_readers_and_writers_share_persistent_wal() {
    let directory = tempfile::tempdir().unwrap();
    let cache = cache(&directory).await;
    let mut tasks = Vec::new();
    for index in 0..48 {
        let cache = cache.clone();
        tasks.push(tokio::spawn(async move {
            let key = key(&format!("package-{index}"));
            let entry = entry(format!("body-{index}").into_bytes());
            cache.http_put(&key, entry.clone()).await.unwrap();
            assert_eq!(cache.http_get(&key).await.unwrap(), Some(entry));
            let scope = item_scope(&format!("owner/repo-{index}"));
            let item = Item {
                dependencies: vec![format!("dep-{index}")],
            };
            cache.set_state(&scope, &item).await.unwrap();
            assert_eq!(cache.state::<Item>(&scope).await.unwrap(), Some(item));
            let changed = ItemScope {
                config_hash: "changed".into(),
                ..scope
            };
            assert!(cache.state::<Item>(&changed).await.unwrap().is_none());
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let other = Cache::open(directory.path().join("cache.sqlite"), Options::default())
        .await
        .unwrap();
    assert!(other.http_get(&key("package-47")).await.unwrap().is_some());
    let conn = rusqlite::Connection::open(directory.path().join("cache.sqlite")).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let compressed: Vec<u8> = conn
        .query_row("SELECT body FROM http LIMIT 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(&compressed[..4], &[0x28, 0xb5, 0x2f, 0xfd]);
}

#[tokio::test]
async fn merge_pages_preserves_order_and_stops_at_first_known_item() {
    let directory = tempfile::tempdir().unwrap();
    let cache = cache(&directory).await;
    assert!(
        !cache
            .merge_releases("github", "pkg", &releases(&["3", "2"]))
            .await
            .unwrap()
    );
    assert!(
        !cache
            .merge_release_page("github", "pkg", &releases(&["1", "0"]), Some("2"))
            .await
            .unwrap()
    );
    // More than one new page can precede old history: no overlap is not an append.
    assert!(
        !cache
            .merge_releases("github", "pkg", &releases(&["7", "6"]))
            .await
            .unwrap()
    );
    assert!(
        cache
            .merge_release_page(
                "github",
                "pkg",
                &releases(&["5", "4", "3", "ignored"]),
                Some("6")
            )
            .await
            .unwrap()
    );
    let list = cache.releases("github", "pkg").await.unwrap();
    assert_eq!(list.newest.as_deref(), Some("7"));
    assert_eq!(
        list.releases
            .iter()
            .map(|r| r.version.as_str())
            .collect::<Vec<_>>(),
        ["7", "6", "5", "4", "3", "2", "1", "0"]
    );
    assert!(
        cache
            .merge_releases("github", "pkg", &releases(&["7", "ignored"]))
            .await
            .unwrap()
    );
    assert_eq!(cache.releases("github", "pkg").await.unwrap(), list);
    assert!(
        cache
            .releases("other", "pkg")
            .await
            .unwrap()
            .releases
            .is_empty()
    );
    assert!(
        cache
            .merge_release_page("github", "pkg", &releases(&["oops"]), Some("absent"))
            .await
            .is_err()
    );
    assert_eq!(cache.releases("github", "pkg").await.unwrap(), list);
}

#[tokio::test]
async fn corrupt_file_is_quarantined_and_rebuilt_without_losing_the_batch() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cache.sqlite");
    std::fs::write(&path, b"this is not a SQLite database").unwrap();
    let cache = cache(&directory).await;
    assert_eq!(cache.opened().origin, patchula_cache::Origin::Rebuilt);
    assert!(cache.opened().cold());
    assert!(cache.http_get(&key("x")).await.unwrap().is_none());
    cache
        .http_put(&key("x"), entry(b"fresh".to_vec()))
        .await
        .unwrap();
    assert!(cache.http_get(&key("x")).await.unwrap().is_some());
    let backups: Vec<_> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains(".corrupt-"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        std::fs::read(&backups[0]).unwrap(),
        b"this is not a SQLite database"
    );
}

/// The trigger-kept body total and the sum it stands for.
fn counted_bytes(conn: &rusqlite::Connection) -> i64 {
    let (total, sum): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT total FROM http_bytes), \
             (SELECT COALESCE(SUM(length(body)), 0) FROM http)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(total, sum, "the counter drifted from the table");
    total
}

/// The byte counter follows every write to `http` — insert, overwrite
/// with another size, 304 refresh, removal and eviction — including writes
/// from a second handle on the same file, as a concurrent process makes,
/// and eviction keeps the table inside the budget.
#[tokio::test]
async fn the_body_byte_counter_tracks_every_write_and_bounds_the_table() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cache.sqlite");
    let body = |seed: usize, len: usize| -> Vec<u8> {
        (0..len)
            .map(|i| ((i * 31 + seed * 7 + i / 13) % 251) as u8)
            .collect()
    };
    let size = zstd::stream::encode_all(body(0, 4096).as_slice(), 3)
        .unwrap()
        .len() as u64;
    let budget = size * 5;
    let options = Options {
        http_body_budget: budget,
    };
    let first = Cache::open(&path, options.clone()).await.unwrap();
    let second = Cache::open(&path, options).await.unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    first
        .http_put(&key("a"), entry(body(1, 4096)))
        .await
        .unwrap();
    second
        .http_put(&key("b"), entry(body(2, 4096)))
        .await
        .unwrap();
    assert!(counted_bytes(&conn) > 0);
    first.http_put(&key("a"), entry(body(3, 64))).await.unwrap();
    counted_bytes(&conn);
    second
        .http_refresh(&key("b"), entry(Vec::new()).meta)
        .await
        .unwrap();
    counted_bytes(&conn);
    first.http_remove(&key("b")).await.unwrap();
    counted_bytes(&conn);
    for i in 0..40 {
        let cache = if i % 2 == 0 { &first } else { &second };
        cache
            .http_put(&key(&format!("k{i}")), entry(body(i + 10, 4096)))
            .await
            .unwrap();
        let total = counted_bytes(&conn);
        assert!(total as u64 <= budget, "{total} bytes over {budget}");
    }
    assert!(counted_bytes(&conn) as u64 > budget - size * 2);
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM http", [], |row| row.get(0))
        .unwrap();
    assert!((4..=6).contains(&rows), "{rows} rows");
}

#[tokio::test]
async fn eviction_uses_compressed_body_budget_and_recent_access() {
    let directory = tempfile::tempdir().unwrap();
    let body: Vec<_> = (0..2048).map(|i| ((i * 17 + i / 11) % 251) as u8).collect();
    let size = zstd::stream::encode_all(body.as_slice(), 3).unwrap().len() as u64;
    let cache = Cache::open(
        directory.path().join("cache.sqlite"),
        Options {
            http_body_budget: size * 2,
        },
    )
    .await
    .unwrap();
    cache
        .http_put(&key("one"), entry(body.clone()))
        .await
        .unwrap();
    cache
        .http_put(&key("two"), entry(body.clone()))
        .await
        .unwrap();
    cache.http_get(&key("one")).await.unwrap();
    cache
        .merge_releases("github", "pkg", &releases(&["1"]))
        .await
        .unwrap();
    cache.http_put(&key("three"), entry(body)).await.unwrap();
    assert!(cache.http_get(&key("two")).await.unwrap().is_none());
    assert!(cache.http_get(&key("one")).await.unwrap().is_some());
    assert!(cache.http_get(&key("three")).await.unwrap().is_some());
    assert_eq!(
        cache
            .releases("github", "pkg")
            .await
            .unwrap()
            .releases
            .len(),
        1
    );
    let conn = rusqlite::Connection::open(directory.path().join("cache.sqlite")).unwrap();
    conn.execute("UPDATE http SET body=x'000102'", []).unwrap();
    assert!(
        cache.http_get(&key("one")).await.unwrap().is_none(),
        "bad compressed entries are misses"
    );
}

#[test]
fn http_keys_normalize_authority_method_fragment_and_headers_but_keep_query_order() {
    assert!(HttpKey::new("get", "https://user:secret@example.com/", BTreeMap::new()).is_err());
    let a = HttpKey::new(
        "get",
        "https://EXAMPLE.COM:443/a/../b?x=1&x=2#fragment",
        BTreeMap::from([("Accept".into(), " application/json ".into())]),
    )
    .unwrap();
    let b = HttpKey::new(
        "GET",
        "https://example.com/b?x=1&x=2",
        BTreeMap::from([("accept".into(), "application/json".into())]),
    )
    .unwrap();
    assert!(a == b);
    let reversed = HttpKey::new(
        "GET",
        "https://example.com/b?x=2&x=1",
        BTreeMap::from([("accept".into(), "application/json".into())]),
    )
    .unwrap();
    assert!(a != reversed);
    assert!(b.clone().representation("catalog-v1") != b);
    assert!(b.clone().representation("catalog-v1") != b.representation("catalog-v2"));
}

#[tokio::test]
async fn future_schema_is_preserved_instead_of_being_treated_as_corruption() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cache.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE future_data(value TEXT); INSERT INTO future_data VALUES ('keep'); PRAGMA user_version=99;").unwrap();
    }
    assert!(matches!(
        Cache::open(&path, Options::default()).await,
        Err(patchula_cache::Error::FutureSchema(99))
    ));
    let conn = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        conn.query_row("SELECT value FROM future_data", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "keep"
    );
}
