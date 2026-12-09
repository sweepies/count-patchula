//! The base file a lockfile run and the `extract` state's snapshot share.
//! Its shape is part of that stored value, so it lives apart from the rest
//! of the lockfile contract: the `extract` row in
//! `tests/state-versions.tsv` hashes this file, not `lib.rs`.
use serde::{Deserialize, Serialize};

/// A repository file as the base commit holds it. The text is shared with
/// the extraction's copy of the same file rather than held twice.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BaseFile {
    pub sha: String,
    pub mode: String,
    pub content: std::sync::Arc<str>,
}
