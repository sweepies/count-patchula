//! Byte-for-byte parity between a buffered body and one arriving in chunks
//! for every derive the crate registers, over every body the fixtures
//! serve, and the version guard on their compaction sources.
use patchula_testkit::derived::{Registered, erase, streams_the_same};

/// Every `Derived` the crate registers.
fn derives() -> Vec<Registered> {
    vec![erase(crate::compact_tree::GIT_TREE)]
}

/// Every fixture body derives the same bytes streamed as buffered — and
/// agrees to fail — however its chunks are sized.
#[tokio::test]
async fn every_derive_reads_a_streamed_body_the_same() {
    streams_the_same(&derives()).await;
}

/// A derived body is versioned by its compaction code, not the release:
/// `tests/derived-versions.tsv` hashes the files that produce its bytes,
/// and every `Derived::new` in the crate must be registered in
/// `derives()`. A change to one must bump its `Derived`'s version and
/// update the row in the same commit; this failure names the new hash.
#[test]
fn every_derive_versions_its_compaction_source() {
    let registered: std::collections::BTreeMap<&'static str, u32> = derives()
        .into_iter()
        .map(|(name, version, _)| (name, version))
        .collect();
    patchula_testkit::derived::check("github", &registered);
}
