//! Complete tree listings: a recursive answer GitHub truncated is walked
//! subtree by subtree, and every listing is reused from the cache by SHA.
use patchula_cache::Cache;
use patchula_github::{Client, Error, model::TreeEntry};
use patchula_testkit::{github::FakeGitHub, transcripts};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

fn snapshot() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv")
}

fn blob(path: &str) -> Value {
    json!({"path":path,"mode":"100644","type":"blob","sha":format!("sha-{path}")})
}

/// The whole tree lists six entries, its root three (`README.md`, `a`,
/// `c`), `a` four, `a/b` three and `c` one.
fn seeded() -> Arc<FakeGitHub> {
    let fake = Arc::new(FakeGitHub::new("demo/app"));
    fake.seed(
        "main",
        "base",
        [
            "README.md",
            "a/one.txt",
            "a/b/two.txt",
            "a/b/three.txt",
            "a/b/four.txt",
            "c/five.txt",
        ]
        .into_iter()
        .map(blob)
        .collect(),
    );
    fake
}

async fn client(fake: Arc<FakeGitHub>) -> Client {
    Client::with_transport(
        "offline",
        Cache::open(":memory:", Default::default()).await.unwrap(),
        Default::default(),
        fake,
    )
    .unwrap()
}

fn tree_reads(fake: &FakeGitHub) -> usize {
    fake.requests()
        .iter()
        .filter(|(_, path)| path.contains("/git/trees/"))
        .count()
}

fn blobs(entries: &[TreeEntry]) -> BTreeSet<(String, String)> {
    entries
        .iter()
        .filter(|entry| entry.kind == "blob")
        .map(|entry| (entry.path.clone(), entry.sha.clone()))
        .collect()
}

#[tokio::test]
async fn a_tree_that_is_not_truncated_is_one_request() {
    let fake = seeded();
    let entries = client(fake.clone())
        .await
        .tree("demo/app", "base-tree")
        .await
        .unwrap();
    assert_eq!(blobs(&entries).len(), 6);
    assert_eq!(tree_reads(&fake), 1);
    transcripts::check(&snapshot());
}

#[tokio::test]
async fn a_truncated_tree_is_walked_to_every_entry_and_then_cached() {
    let complete_fake = seeded();
    let complete = client(complete_fake.clone())
        .await
        .tree("demo/app", "base-tree")
        .await
        .unwrap();
    let fake = seeded();
    fake.state().settings.truncate_above = Some(3);
    let github = client(fake.clone()).await;
    let walked = github.tree("demo/app", "base-tree").await.unwrap();
    assert_eq!(blobs(&walked), blobs(&complete));
    let paths: Vec<&str> = walked.iter().map(|entry| entry.path.as_str()).collect();
    let unique: BTreeSet<&str> = paths.iter().copied().collect();
    assert_eq!(paths.len(), unique.len(), "{paths:?}");
    assert!(
        walked
            .iter()
            .any(|entry| entry.kind == "tree" && entry.path == "a/b"),
        "{paths:?}"
    );
    // Every listing is named by its SHA: listing the tree again asks
    // GitHub nothing.
    let reads = tree_reads(&fake);
    assert!(reads > 1);
    let again = github.tree("demo/app", "base-tree").await.unwrap();
    assert_eq!(blobs(&again), blobs(&complete));
    assert_eq!(tree_reads(&fake), reads);
    transcripts::check(&snapshot());
}

#[tokio::test]
async fn a_directory_too_large_for_one_answer_fails() {
    let fake = seeded();
    fake.state().settings.truncate_above = Some(2);
    let error = client(fake.clone())
        .await
        .tree("demo/app", "base-tree")
        .await
        .unwrap_err();
    assert_eq!(error, Error::TruncatedTree);
    transcripts::check(&snapshot());
}

/// The listing read at `HEAD` beside the head answers for the tree it turns
/// out to be; one read at another head answers for nothing.
#[tokio::test]
async fn a_head_listing_stands_for_its_commits_tree_and_no_other() {
    let fakes = [seeded(), seeded()];
    for (fake, (commit, reads)) in fakes.iter().zip([("base", 1), ("moved", 2)]) {
        let github = client(fake.clone()).await;
        let listed = github.head_tree("demo/app").await.unwrap();
        github
            .keep_head_tree("demo/app", commit, "base-tree", listed)
            .await
            .unwrap();
        let entries = github.tree("demo/app", "base-tree").await.unwrap();
        assert_eq!(blobs(&entries).len(), 6);
        assert_eq!(tree_reads(fake), reads, "{commit}");
    }
    transcripts::check(&snapshot());
}
