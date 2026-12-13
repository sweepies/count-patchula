//! Byte-for-byte parity between a buffered body and one arriving in chunks:
//! every derive the crate registers reads the same document either way, over
//! every body the fixtures serve.
use patchula_cache::State;
use patchula_testkit::derived::{Registered, erase, streams_the_same};

/// Every `Derived` the crate registers.
fn derives() -> Vec<Registered> {
    vec![
        erase(crate::source::NOTES_SOURCE_NPM),
        erase(crate::source::NOTES_SOURCE_CRATES),
        erase(crate::source::NOTES_SOURCE_PYPI),
        erase(crate::forge::NOTES_GITLAB_RELEASES),
        erase(crate::forge::NOTES_GITEA_RELEASES),
        erase(crate::forge::NOTES_FORGE_TAGS),
        erase(crate::forge::NOTES_FORGE_FILES),
        erase(crate::forge::NOTES_FORGE_CHANGELOG),
        erase(crate::changelog::NOTES_CHANGELOG_DIRECTORY),
        erase(crate::changelog::PARSED_CHANGELOG),
        erase(crate::adapters::NOTES_ADAPTER_LISTING),
        erase(crate::adapters::PARSED_POSTGRES_SGML),
        erase(crate::adapters::PARSED_GO_HISTORY),
    ]
}

/// Every fixture body derives the same bytes streamed as buffered — and
/// agrees to fail — however its chunks are sized.
#[tokio::test]
async fn every_derive_reads_a_streamed_body_the_same() {
    streams_the_same(&derives()).await;
}

#[test]
fn every_derive_registers_its_format_version() {
    let registered: std::collections::BTreeMap<&'static str, u32> = derives()
        .into_iter()
        .map(|(name, version, _)| (name, version))
        .collect();
    patchula_testkit::derived::check("notes", &registered);
}

#[test]
fn every_code_versioned_state_registers_its_format_version() {
    let registered: std::collections::BTreeMap<&'static str, u32> = [
        (crate::BlobSections::NAMESPACE, crate::BlobSections::VERSION),
        (
            crate::releases::SavedRelease::NAMESPACE,
            crate::releases::SavedRelease::VERSION,
        ),
    ]
    .into_iter()
    .collect();
    patchula_testkit::state::check("notes", &registered);
}
