use super::*;

/// An extraction one release writes is read by the next: the
/// namespace carries the guarded version and no build stamp. One
/// written under the previous version — what the parity guard's bump
/// produces — is missed.
#[tokio::test]
async fn a_saved_extraction_survives_a_release() {
    #[derive(Serialize, Deserialize)]
    struct OldFiles(Extraction);
    impl State for OldFiles {
        const NAMESPACE: &'static str = "files";
        const VERSION: u32 = FileExtraction::VERSION - 1;
        type Scope = patchula_cache::RepositoryScope;
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cache.sqlite");
    let scope = repository_scope("a/b");
    let cache = Cache::open(&path, patchula_cache::Options::default())
        .await
        .unwrap();
    cache
        .set_state(
            &scope,
            &FileExtraction {
                files_hash: "f".into(),
                config_hash: "c".into(),
                extraction: Extraction {
                    warnings: vec![Warning::new(Scope::Run, "current")],
                    ..Extraction::default()
                },
            },
        )
        .await
        .unwrap();
    cache
        .set_state(&scope, &OldFiles(Extraction::default()))
        .await
        .unwrap();
    drop(cache);
    let next = Cache::open(&path, patchula_cache::Options::default())
        .await
        .unwrap();
    let saved = next
        .state::<FileExtraction>(&scope)
        .await
        .unwrap()
        .expect("the current version's entry is read back");
    assert_eq!(
        saved.extraction.warnings,
        [Warning::new(Scope::Run, "current")]
    );
}
