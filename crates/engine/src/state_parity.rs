//! Check the registered cache states and their format versions.
use super::*;

/// Every `CODE_VERSIONED` state the crate registers.
fn states() -> std::collections::BTreeMap<&'static str, u32> {
    [
        (
            repo_config::RepoConfig::NAMESPACE,
            repo_config::RepoConfig::VERSION,
        ),
        (
            extract::CachedExtraction::NAMESPACE,
            extract::CachedExtraction::VERSION,
        ),
        (
            extract::CachedTexts::NAMESPACE,
            extract::CachedTexts::VERSION,
        ),
        (
            extract::FileExtraction::NAMESPACE,
            extract::FileExtraction::VERSION,
        ),
        (
            repo_config::EvaluatedConfig::NAMESPACE,
            repo_config::EvaluatedConfig::VERSION,
        ),
        (catalogs::Saved::NAMESPACE, catalogs::Saved::VERSION),
        (controls::Controls::NAMESPACE, controls::Controls::VERSION),
    ]
    .into_iter()
    .collect()
}

#[test]
fn every_code_versioned_state_registers_its_format_version() {
    patchula_testkit::state::check("engine", &states());
}
