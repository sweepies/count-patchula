//! The repository-derived states and the code that derives what they
//! store: a repository's config (`config`), the config its modules evaluate
//! to (`config-files`), the extraction of the files it reads (`files`),
//! that extraction with its snapshot (`extract`), and the snapshot texts
//! only planning reads (`extract-texts`). The tree and blob reads,
//! the repository view and the config evaluation that produce their values
//! live here too. Their rows in `tests/state-versions.tsv` hash this file
//! rather than `lib.rs`, so the rest of the engine changes without
//! invalidating them. The head read that picks the commit and tree stays in
//! `lib.rs`: the commit is the key a value answers for, not something
//! derived from the files.
use super::*;

/// An extraction with the snapshot of the files it read.
#[derive(Serialize, Deserialize)]
pub(super) struct Extracted {
    pub(super) extraction: Extraction,
    pub(super) snapshot: patchula_update::Snapshot,
}
// The repository-derived states below each keep one row per repository,
// holding the key the value answers for: a read under another key misses
// and a write replaces the row. Only the newest is ever read again — the
// scan and the sweep both ask about the head the run read — so a
// repository's rows stay one per state however many commits it sees.
// Reading the value still takes that key, as it did when the key was the
// scope: the commit comes from a head read under the run's own credential.
/// A repository's extraction at `commit` under the config `config_hash`
/// names, its snapshot holding only the texts lookup reads.
#[derive(Serialize, Deserialize)]
pub(super) struct CachedExtraction {
    commit: String,
    config_hash: String,
    extracted: Extracted,
}
/// The snapshot texts of the same extraction that only planning reads
/// ([`patchula_update::Snapshot::split_planning_texts`]): most of a large
/// repository's, read only by a run.
#[derive(Serialize, Deserialize)]
pub(super) struct CachedTexts {
    commit: String,
    config_hash: String,
    files: BTreeMap<String, patchula_lockfiles::BaseFile>,
}
/// A repository's config at `commit`, `None` when it has none.
#[derive(Serialize, Deserialize)]
pub(super) struct RepoConfig {
    commit: String,
    schema_hash: String,
    config: Option<Config>,
}
/// The extraction of the files `files_hash` names under the config
/// `config_hash` names.
#[derive(Serialize, Deserialize)]
pub(super) struct FileExtraction {
    files_hash: String,
    config_hash: String,
    extraction: Extraction,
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
/// The scope of a repository's one row of a repository-derived state.
fn repository_scope(repository: &str) -> patchula_cache::RepositoryScope {
    patchula_cache::RepositoryScope {
        repository: repository.into(),
    }
}
impl State for RepoConfig {
    const NAMESPACE: &'static str = "config";
    const VERSION: u32 = 100;
    const CODE_VERSIONED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for CachedExtraction {
    const NAMESPACE: &'static str = "extract";
    const VERSION: u32 = 103;
    const CODE_VERSIONED: bool = true;
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for CachedTexts {
    const NAMESPACE: &'static str = "extract-texts";
    const VERSION: u32 = 103;
    const CODE_VERSIONED: bool = true;
    // The text of every file with a dependency, which in a large
    // repository runs to megabytes of JSON.
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for FileExtraction {
    const NAMESPACE: &'static str = "files";
    const VERSION: u32 = 103;
    const CODE_VERSIONED: bool = true;
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for EvaluatedConfig {
    const NAMESPACE: &'static str = "config-files";
    const VERSION: u32 = 100;
    const CODE_VERSIONED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
type Entry = model::TreeEntry;

impl Engine {
    async fn tree(&self, repo: &str, sha: &str) -> Result<Vec<Entry>> {
        // A tree named by SHA cannot change; a cached answer needs no
        // revalidation, and a later full write reads the same tree from it.
        Ok(self.github.tree(repo, sha).await?)
    }
    /// The repository view for `entries`: the shared selection-and-reading
    /// engine, its blob reads answered by GitHub batches — one `blobs`
    /// call per selection and per round of the include chain.
    async fn repository_view(
        &self,
        repo: &str,
        entries: Vec<Entry>,
        config: &Config,
    ) -> Result<repository::View> {
        let listing = repository::Listing {
            entries: entries
                .into_iter()
                .filter(|entry| entry.kind == "blob")
                .map(|entry| repository::Entry {
                    path: entry.path,
                    sha: Some(entry.sha),
                    mode: entry.mode,
                    size: entry.size,
                })
                .collect(),
            hidden: Vec::new(),
        };
        let scanner = Scanner::new(config).map_err(Error::Invalid)?;
        let mut source = Remote {
            client: &self.github,
            repo,
        };
        repository::view(&mut source, listing, &scanner, config).await
    }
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
    /// The extraction of `view` with the snapshot it was read from, or the
    /// view's refusal.
    pub(super) async fn extract_view(
        &self,
        repo: &str,
        scanner: Scanner,
        view: repository::View,
        config_hash: String,
    ) -> Result<std::result::Result<Extracted, String>> {
        let repository::View {
            paths,
            files,
            blobs,
            unsupported,
            warnings,
            refusal,
        } = view;
        if let Some(reason) = refusal {
            return Ok(Err(reason));
        }
        let mut extraction = self
            .extract_files(repo, scanner, files, config_hash)
            .await?;
        extraction.skipped.extend(unsupported);
        extraction.warnings.extend(warnings);
        let mut snapshot = patchula_update::Snapshot {
            paths,
            files: blobs,
            blobs: BTreeMap::new(),
            public_only: extraction.public_only.clone(),
            cargo_cooldowns: extraction.cargo_cooldowns.clone(),
        };
        snapshot.keep_read_texts(&extraction.dependencies);
        Ok(Ok(Extracted {
            extraction,
            snapshot,
        }))
    }
    /// The extraction of `files` under the config `config_hash` names.
    /// Extraction is a function of the config and the files it reads, so a
    /// checkout or commit that leaves those as they were, whatever else it
    /// changes, reuses the earlier result without scanning. Unlike a
    /// commit, the same files recur across releases, so the key carries the
    /// version as well as the namespace. The repository keeps the newest
    /// files' extraction only.
    async fn extract_files(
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
    pub(super) async fn extract(
        &self,
        repo: &str,
        override_config: Option<&Config>,
        mut report: Repository,
        commit: String,
        tree_sha: &str,
        texts: bool,
    ) -> Result<Work> {
        let mut tree = None;
        let config = if let Some(config) = override_config {
            Some(config.clone())
        } else {
            if let Some(config) = self.saved_config(repo, &commit).await? {
                config
            } else {
                let entries = self.tree(repo, tree_sha).await?;
                let path = Some(patchula_config::CONFIG_PATH).filter(|p| {
                    entries
                        .iter()
                        .any(|entry| entry.path == *p && entry.kind == "blob")
                });
                let saved = RepoConfig {
                    commit: commit.clone(),
                    schema_hash: schema_hash(),
                    config: if let Some(path) = path {
                        Some(self.config(repo, path, &entries).await?)
                    } else {
                        None
                    },
                };
                self.cache
                    .set_state(&repository_scope(repo), &saved)
                    .await?;
                tree = Some(entries);
                saved.config
            }
        };
        let Some(config) = config else {
            report.status = Status::Skipped;
            report.reason = Some(NO_CONFIG.into());
            return Ok(Work::empty(report, None));
        };
        let config_hash = patchula_manager::hash(&serde_json::to_vec(&config)?);
        let cached: Extracted = if let Some(cached) = self
            .saved_extraction(repo, &commit, &config_hash, texts)
            .await?
        {
            self.extraction_hits.fetch_add(1, Ordering::Relaxed);
            cached
        } else {
            let scanner = Scanner::new(&config).map_err(Error::Invalid)?;
            let entries = if let Some(tree) = tree {
                tree
            } else {
                self.tree(repo, tree_sha).await?
            };
            let view = self.repository_view(repo, entries, &config).await?;
            let cached = match self
                .extract_view(repo, scanner, view, config_hash.clone())
                .await?
            {
                Ok(cached) => cached,
                Err(reason) => {
                    report.status = Status::Error;
                    report.reason = Some(reason);
                    return Ok(Work::empty(report, Some(config)));
                }
            };
            self.save_extraction(repo, commit, config_hash, cached, texts)
                .await?
        };
        Ok(Work::from_extraction(report, config, cached))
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
    /// Saves `extracted` as the repository's extraction at `commit`, its
    /// planning-only texts in their own row, written first: an extraction
    /// row never answers for texts that were not saved. Returns it with
    /// those texts when `texts` asks for them.
    async fn save_extraction(
        &self,
        repo: &str,
        commit: String,
        config_hash: String,
        mut extracted: Extracted,
        texts: bool,
    ) -> Result<Extracted> {
        let scope = repository_scope(repo);
        let planning = CachedTexts {
            commit,
            config_hash,
            files: extracted.snapshot.split_planning_texts(),
        };
        self.cache.set_state(&scope, &planning).await?;
        let CachedTexts {
            commit,
            config_hash,
            files,
        } = planning;
        let saved = CachedExtraction {
            commit,
            config_hash,
            extracted,
        };
        self.cache.set_state(&scope, &saved).await?;
        let mut extracted = saved.extracted;
        if texts {
            extracted.snapshot.restore_texts(files);
        }
        Ok(extracted)
    }
    /// The repository's saved extraction at `commit` under the config
    /// `config_hash` names. Its snapshot keeps the texts lookup reads, and
    /// with `texts` also those planning reads, which a run needs: a
    /// missing texts row misses the whole extraction.
    pub(super) async fn saved_extraction(
        &self,
        repo: &str,
        commit: &str,
        config_hash: &str,
        texts: bool,
    ) -> Result<Option<Extracted>> {
        let scope = repository_scope(repo);
        let answers = |saved_commit: &str, saved_config: &str| {
            saved_commit == commit && saved_config == config_hash
        };
        let Some(saved) = self
            .cache
            .state::<CachedExtraction>(&scope)
            .await?
            .filter(|saved| answers(&saved.commit, &saved.config_hash))
        else {
            return Ok(None);
        };
        let mut extracted = saved.extracted;
        if texts {
            let Some(saved) = self
                .cache
                .state::<CachedTexts>(&scope)
                .await?
                .filter(|saved| answers(&saved.commit, &saved.config_hash))
            else {
                return Ok(None);
            };
            extracted.snapshot.restore_texts(saved.files);
        }
        Ok(Some(extracted))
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
/// The remote side of a repository view: each read is one `blobs` batch
/// over the round's entries, answered in their order.
struct Remote<'a> {
    client: &'a Github,
    repo: &'a str,
}

impl repository::Source for Remote<'_> {
    async fn read(&mut self, entries: &[repository::Entry]) -> repository::Contents {
        // Sizes let the client read large blobs raw and bound its batches.
        let items: Vec<(String, Option<u64>)> = entries
            .iter()
            .filter_map(|entry| entry.sha.clone().map(|sha| (sha, entry.size)))
            .collect();
        let contents = self.client.blobs_sized(self.repo, &items).await?;
        let mut out = Vec::with_capacity(entries.len());
        let mut missing = false;
        for entry in entries {
            match contents.get(entry.sha.as_deref().unwrap_or_default()) {
                Some(bytes) => out.push(Ok(bytes.clone())),
                None => missing = true,
            }
        }
        if missing {
            return Err(Error::Invalid("blob missing from the batch".into()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
