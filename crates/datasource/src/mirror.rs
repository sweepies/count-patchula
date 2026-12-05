//! The mise-versions mirror's documents as the cache keeps them: each
//! release's and tag's name, date, commit and prerelease flag, without the
//! fetch metadata and asset counts nothing reads. Lookups and release notes
//! read the mirror through this one representation, so a URL is stored once.
use crate::upstream::MirrorList;
use patchula_http::{CacheError, Derived, conditional};

fn compact(body: &mut dyn std::io::Read) -> Result<Vec<u8>, CacheError> {
    let list: MirrorList = conditional::json_document(body).map_err(|_| CacheError::Document)?;
    serde_json::to_vec(&list).map_err(|_| CacheError::Document)
}
/// The representation every mirror document is stored under.
pub const MISE_VERSIONS: Derived<CacheError> = Derived::new("mise-versions", 1, compact);
