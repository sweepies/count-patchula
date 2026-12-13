//! Check the registered cache states and their format versions.
use crate::cleanup::NotOurs;
use patchula_cache::State;

/// Every `CODE_VERSIONED` state the crate registers.
fn states() -> std::collections::BTreeMap<&'static str, u32> {
    [(NotOurs::NAMESPACE, NotOurs::VERSION)]
        .into_iter()
        .collect()
}

#[test]
fn every_code_versioned_state_registers_its_format_version() {
    patchula_testkit::state::check("update", &states());
}
