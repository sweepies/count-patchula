//! Evaluate an already discovered and credential-checked module set.
//! The same input texts can recur on another commit.
use super::*;
use repository::repository_scope;

/// The config the modules `files_hash` names evaluate to.
#[derive(Serialize, Deserialize)]
pub(super) struct EvaluatedConfig {
    files_hash: String,
    schema_hash: String,
    config: Config,
}
/// The config schema's hash, which config-derived state is keyed by.
pub(super) fn schema_hash() -> String {
    patchula_manager::hash(patchula_config::SCHEMA.as_bytes())
}
impl State for EvaluatedConfig {
    const NAMESPACE: &'static str = "config-files";
    const VERSION: u32 = 101;
    const CODE_VERSIONED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}

impl Engine {
    pub(super) async fn evaluate_config(
        &self,
        repo: &str,
        path: String,
        files: BTreeMap<String, String>,
    ) -> Result<Config> {
        let scope = repository_scope(repo);
        let files_hash = patchula_manager::hash_json(&(&path, &files))?;
        if let Some(saved) = self.cache.state::<EvaluatedConfig>(&scope).await?
            && saved.files_hash == files_hash
            && saved.schema_hash == schema_hash()
        {
            return Ok(saved.config);
        }
        let config = tokio::task::spawn_blocking(move || {
            patchula_config::load_files(&path, files).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))?
        .map_err(Error::Invalid)?;
        let saved = EvaluatedConfig {
            files_hash,
            schema_hash: schema_hash(),
            config,
        };
        self.cache.set_state(&scope, &saved).await?;
        Ok(saved.config)
    }
}
