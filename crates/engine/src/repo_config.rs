//! The commit cache covers module discovery and credential checks.
//! The evaluation cache is consulted only after checking every module.
use super::*;
use repository::repository_scope;
type Entry = model::TreeEntry;

/// A repository's config at `commit`, `None` when it has none.
#[derive(Serialize, Deserialize)]
pub(super) struct RepoConfig {
    commit: String,
    schema_hash: String,
    config: Option<Config>,
}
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
impl State for RepoConfig {
    const NAMESPACE: &'static str = "config";
    const VERSION: u32 = 101;
    const CODE_VERSIONED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for EvaluatedConfig {
    const NAMESPACE: &'static str = "config-files";
    const VERSION: u32 = 101;
    const CODE_VERSIONED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}

impl Engine {
    async fn file(&self, repo: &str, sha: &str) -> Result<String> {
        String::from_utf8(self.blob(repo, sha).await?)
            .map_err(|_| Error::Invalid("selected file is not UTF-8".into()))
    }
    async fn blob(&self, repo: &str, sha: &str) -> Result<Vec<u8>> {
        self.github
            .blobs(repo, &[sha.to_owned()])
            .await?
            .remove(sha)
            .ok_or_else(|| Error::Invalid("blob missing from the batch".into()))
    }
    /// The repository's saved config at `commit`: `Some(None)` when it has
    /// none, `None` when no config is saved for that commit.
    pub(super) async fn saved_config(
        &self,
        repo: &str,
        commit: &str,
    ) -> Result<Option<Option<Config>>> {
        Ok(self
            .cache
            .state::<RepoConfig>(&repository_scope(repo))
            .await?
            .filter(|saved| saved.commit == commit && saved.schema_hash == schema_hash())
            .map(|saved| saved.config))
    }

    /// Return the tree as well when a cache miss required reading it.
    pub(super) async fn repository_config(
        &self,
        repo: &str,
        commit: &str,
        tree_sha: &str,
    ) -> Result<(Option<Config>, Option<Vec<Entry>>)> {
        if let Some(config) = self.saved_config(repo, commit).await? {
            return Ok((config, None));
        }
        let entries = self.github.tree(repo, tree_sha).await?;
        let path = patchula_config::CONFIG_PATH;
        let config = if entries
            .iter()
            .any(|entry| entry.path == path && entry.kind == "blob")
        {
            Some(self.config(repo, path, &entries).await?)
        } else {
            None
        };
        let saved = RepoConfig {
            commit: commit.into(),
            schema_hash: schema_hash(),
            config,
        };
        self.cache
            .set_state(&repository_scope(repo), &saved)
            .await?;
        Ok((saved.config, Some(entries)))
    }
    async fn config(&self, repo: &str, path: &str, entries: &[Entry]) -> Result<Config> {
        // The config's local-module closure is the config crate's walk; the
        // module texts it asks for come from the tree's blobs.
        // Symlinks are never read, as in the view: a linked config module
        // is missing here, not fetched as the link's target text. A config
        // reads a few modules, so each is found in the tree as asked rather
        // than indexing every path.
        let mut read = |module: &str| {
            let sha = entries
                .iter()
                .find(|entry| {
                    entry.path == module
                        && entry.kind == "blob"
                        && entry.mode != repository::SYMLINK_MODE
                })
                .map(|entry| entry.sha.as_str());
            async move {
                match sha {
                    Some(sha) => self
                        .file(repo, sha)
                        .await
                        .map(Some)
                        .map_err(|error| error.to_string()),
                    None => Ok(None),
                }
            }
        };
        let modules = patchula_config::import_files(
            path,
            patchula_config::SCHEMA_NAME,
            patchula_config::SCHEMA,
            &mut read,
        )
        .await
        .map_err(Error::Invalid)?;
        let files: BTreeMap<String, String> = modules
            .into_iter()
            .map(|(path, text)| (format!("/repo/{path}"), text))
            .collect();
        for (path, text) in &files {
            let path = path.strip_prefix("/repo/").unwrap_or(path);
            if let Some(kind) = patchula_manager::committed_credentials(path, text) {
                return Err(Error::Invalid(patchula_manager::credential_reason(
                    path, &kind,
                )));
            }
        }
        let path = format!("/repo/{path}");
        // Evaluation is a function of the modules read, so the same modules
        // on another commit reuse it. CODE_VERSIONED covers the decoding and
        // validation the schema text does not.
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
