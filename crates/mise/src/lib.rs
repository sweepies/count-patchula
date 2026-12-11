//! Tool-string policy and the published registry snapshot: pure mappings and
//! checks every caller can use without starting mise, resolving a name or
//! touching the filesystem.
#![forbid(unsafe_code)]
mod policy;
mod registry;

pub use policy::{PLUGIN_BACKENDS, bracketed, branch_tool, check, options, plugin_backend, split};
pub use registry::{backends, github_sources, listed_github_repository, public_source};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Refused(String),
}
