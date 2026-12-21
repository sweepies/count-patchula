//! The `mise` runner, used by catalog lookup and lockfile updates.
//! Tool versions come from `mise ls-remote --json` run in a sandbox.
#![forbid(unsafe_code)]
mod lookup;
mod sandbox;
mod targets;

pub use lookup::{Lookup, Query, Release, ToolInfo, lookup_args};
pub use sandbox::sandbox_env;

/// The mise on `PATH`, which lookups and lockfile tools start.
pub fn on_path() -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("mise"))
            .find(|file| file.is_file())
    })
}

/// Refuses a tool argument the Count does not hand mise: a name or options
/// the policy refuses, or options that point mise at a cloud instance-metadata
/// endpoint. Every tool argument reaches mise through this, whether mise
/// lists it or locks it.
pub async fn admit(tool: &str) -> Result<(), Error> {
    patchula_mise::check(tool).map_err(Error::from)?;
    targets::check(tool).await
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Refused(String),
    #[error("mise failed: {0}")]
    Failed(patchula_process::Failure),
    #[error("mise gave an unreadable listing for {0}")]
    Unreadable(String),
    #[error("mise lists no versions of `{0}`")]
    Empty(String),
}

impl From<patchula_mise::Error> for Error {
    fn from(error: patchula_mise::Error) -> Self {
        match error {
            patchula_mise::Error::Refused(message) => Self::Refused(message),
        }
    }
}
