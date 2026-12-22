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
pub mod request;
pub mod resolve;
pub mod tasks;

pub use policy::{PLUGIN_BACKENDS, bracketed, branch_tool, check, options, plugin_backend, split};
pub use redact::redacted;
pub use registry::{
    advisory_package, backends, github_sources, listed_github_repository, public_source,
};

/// The key mise records a tool under in `mise.lock` and compares two
/// declarations by: its `BackendArg` short name, which drops bracketed
/// options and any leading `core:`, and unaliases `nodejs`, `golang` and
/// `dotnet-core` (`BackendArg::from`, `strip_opts` and `unalias_backend`
/// in mise's source). Registry shorthands stay as written: `gh` is `gh`.
/// Only meaningful for a name `check` admits, whose brackets close at its
/// end.
pub fn lock_key(tool: &str) -> String {
    let name = split(tool).0;
    let name = name.trim_start_matches("core:");
    match name {
        "nodejs" => "node",
        "golang" => "go",
        "dotnet-core" => "dotnet",
        name => name,
    }
    .to_owned()
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Refused(String),
}
