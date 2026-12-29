//! Deterministic manifest plans, signed GitHub branches and pull request lifecycle.
#![forbid(unsafe_code)]
pub mod advertise;
pub mod automerge;
pub mod batch;
mod body;
mod cleanup;
pub mod dashboard;
mod error;
pub mod evidence;
pub mod identity;
pub mod maintenance;
pub mod markers;
pub mod observe;
pub mod open;
mod receipts;
mod settle;
pub mod text;
mod trailers;
pub use cleanup::{cleanup, delete_owned, owned};
pub use error::{Error, PlanError};
pub use evidence::{Certain, Depends, Evidence};
pub use receipts::{
    DefaultBranch, DefaultCommit, INVENTORY_QUERY, Inventory, Issue, Listing, Page, RestoreOutcome,
    receipted_pulls, restore_inventory, save_receipts,
};
#[cfg(feature = "testing")]
pub use receipts::{seed_receipts, seed_verified, stored_receipts};
pub use settle::{Settlement, settle};
mod plan;
mod pr;
#[cfg(test)]
mod state_parity;
#[cfg(feature = "testing")]
pub use plan::testing;
mod write;
pub use plan::{
    Change, Hold, Plan, PlanControl, Planning, ReviewedTarget, actions_locked_workflows, blob_sha,
    branch_name, lock_all, plan, plan_controls, repository_evaluator, unified,
};
mod snapshot;
pub use snapshot::{Blob, Snapshot};
pub use write::{REF_UPDATE, Receipted, apply_all};

pub mod pull_requests;
pub mod tooling;

/// The cache scope of state kept per repository.
pub(crate) fn repository_scope(repository: &str) -> patchula_cache::RepositoryScope {
    patchula_cache::RepositoryScope {
        repository: repository.into(),
    }
}
pub use pull_requests::{BODY_LIMIT, Lifecycle};
