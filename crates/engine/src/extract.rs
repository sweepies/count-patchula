//! Cache the extracted dependencies and split the snapshot texts by
//! whether lookup or only planning needs them.
use super::*;
use repository::repository_scope;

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
/// The extraction of the files `files_hash` names under the config
/// `config_hash` names.
#[derive(Serialize, Deserialize)]
pub(super) struct FileExtraction {
    files_hash: String,
    config_hash: String,
    extraction: Extraction,
}
impl State for CachedExtraction {
    const NAMESPACE: &'static str = "extract";
    const VERSION: u32 = 104;
    const CODE_VERSIONED: bool = true;
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for CachedTexts {
    const NAMESPACE: &'static str = "extract-texts";
    const VERSION: u32 = 104;
    const CODE_VERSIONED: bool = true;
    // The text of every file with a dependency, which in a large
    // repository runs to megabytes of JSON.
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for FileExtraction {
    const NAMESPACE: &'static str = "files";
    const VERSION: u32 = 104;
    const CODE_VERSIONED: bool = true;
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
type Entry = model::TreeEntry;

impl Engine {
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
        let (config, tree) = if let Some(config) = override_config {
            (Some(config.clone()), None)
        } else {
            self.repository_config(repo, &commit, tree_sha).await?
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
                self.github.tree(repo, tree_sha).await?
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
