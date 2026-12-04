//! Every manager, source and versioning scheme stays documented in its guide
//! page and in the Renovate compatibility matrix.
use patchula_words::{Manager, Scheme, Source};
use std::path::Path;

const COMPATIBILITY: &str = "docs/src/content/docs/renovate/compatibility.md";

fn assert_documented(kind: &str, words: &[&str], page: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(page);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let missing: Vec<&str> = words
        .iter()
        .copied()
        .filter(|word| !text.contains(&format!("`{word}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "{kind} words missing from {page}: {missing:?}"
    );
}

#[test]
fn every_manager_is_documented() {
    assert_documented(
        "Manager",
        Manager::WORDS,
        "docs/src/content/docs/guide/managers.md",
    );
    assert_documented("Manager", Manager::WORDS, COMPATIBILITY);
}

#[test]
fn every_source_is_documented() {
    assert_documented(
        "Source",
        Source::WORDS,
        "docs/src/content/docs/guide/sources.md",
    );
    assert_documented("Source", Source::WORDS, COMPATIBILITY);
}

#[test]
fn every_versioning_scheme_is_documented() {
    assert_documented(
        "Scheme",
        Scheme::WORDS,
        "docs/src/content/docs/guide/versioning.md",
    );
    assert_documented("Scheme", Scheme::WORDS, COMPATIBILITY);
}
