//! What the Count knows about mise without running it: tool-string policy,
//! the published registry snapshot, and how mise lays configuration out in
//! a repository (configuration names, includes, task files, lockfiles).
//! Pure mappings and checks every caller can use without starting mise,
//! resolving a name or touching the filesystem.
#![forbid(unsafe_code)]
pub mod keys;
pub mod paths;
mod policy;
mod redact;
mod registry;
pub mod resolve;
pub mod tasks;

pub use policy::{PLUGIN_BACKENDS, bracketed, branch_tool, check, options, plugin_backend, split};
pub use redact::redacted;
pub use registry::{backends, github_sources, listed_github_repository, public_source};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Refused(String),
}
