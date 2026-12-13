//! Scanner output keyed by the selected file contents and configuration.
//! Tree discovery, read warnings and the planning snapshot live outside it.
use super::*;
use repository::repository_scope;

/// The extraction of the files `files_hash` names under the config
/// `config_hash` names.
#[derive(Serialize, Deserialize)]
pub(super) struct FileExtraction {
    files_hash: String,
    config_hash: String,
    extraction: Extraction,
}
impl State for FileExtraction {
    const NAMESPACE: &'static str = "files";
    const VERSION: u32 = 104;
    const CODE_VERSIONED: bool = true;
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl Engine {
    /// The extraction of `files` under the config `config_hash` names.
    /// Extraction is a function of the config and the files it reads, so a
    /// checkout or commit that leaves those as they were, whatever else it
    /// changes, reuses the earlier result without scanning. Unlike a
    /// commit, the same files recur across releases, so the key carries the
    /// version as well as the namespace. The repository keeps the newest
    /// files' extraction only.
    pub(super) async fn extract_files(
        &self,
        repo: &str,
        scanner: Scanner,
        files: patchula_manager::Files,
        config_hash: String,
    ) -> Result<Extraction> {
        let scope = repository_scope(repo);
        let files_hash = patchula_manager::hash_json(&files)?;
        if let Some(saved) = self.cache.state::<FileExtraction>(&scope).await?
            && saved.files_hash == files_hash
            && saved.config_hash == config_hash
        {
            self.extraction_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(saved.extraction);
        }
        let extraction = tokio::task::spawn_blocking(move || scanner.extract(&files))
            .await
            .map_err(|e| Error::Invalid(e.to_string()))?
            .map_err(Error::Invalid)?;
        let saved = FileExtraction {
            files_hash,
            config_hash,
            extraction,
        };
        self.cache.set_state(&scope, &saved).await?;
        Ok(saved.extraction)
    }
}

#[cfg(test)]
mod tests;
