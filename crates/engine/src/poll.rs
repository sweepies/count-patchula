//! The poller's reads: re-reading watched catalogs, OSV queries and
//! digests for the whole fleet, through the same catalog path, OSV batch
//! and digest reads a run uses, and writing the same `catalog` and
//! `osv-listing` rows. The server decides which rows are due and which
//! engine reads them (`crates/server`).
use super::*;
use patchula_cache::watch::{Kind, Poll};
use patchula_datasource::AdvisoryQuery;

/// Image digest reads a poll runs at once; the per-host governors do the
/// real limiting.
const IMAGE_POLL_FAN_OUT: usize = 100;

/// GitHub credentials that never yield a token: the public poller's
/// identity. No public source reads GitHub, and should one try, its read
/// fails rather than carry a credential.
struct NoGitHub;
impl patchula_github::Credentials for NoGitHub {
    fn scope(&self) -> &str {
        "public-poller"
    }
    fn token(&self) -> patchula_github::Token<'_> {
        Box::pin(async { Err(patchula_github::Error::Configuration) })
    }
}

impl Engine {
    /// The engine that polls public rows: built from the operator
    /// `settings` with no registry entries and no GitHub token, so nothing
    /// it reads can have been read with a credential.
    pub async fn public_poller(
        settings: &patchula_config::settings::Settings,
        cache: Cache,
        transport: Arc<dyn Transport>,
    ) -> Result<Self> {
        Self::from_settings(
            settings,
            Vec::new(),
            Auth::Credentials(Arc::new(NoGitHub)),
            1,
            Recheck::default(),
            cache,
            transport,
        )
        .await
    }

    /// Re-reads the catalogs `keys` name (each a watch row's key JSON),
    /// public rows when `public`, else this engine's scoped ones, and
    /// stores the views as a run would. Each view is read again for the
    /// versions its stored lookup described, revalidating through the HTTP
    /// cache so no freshness floor answers it. A mise listing is made for
    /// one of the row's `dependents` (each a repository of this engine's
    /// installation that lists the row, with whether it is private): the
    /// repository its key names, or one whose own lookup would have the
    /// key's access, as a batch makes it for a repository that asked for
    /// the tool. A row that has no stored view to describe, or a mise
    /// listing no dependent can be made for, is deferred to the runs that
    /// list it.
    pub async fn poll_catalogs(
        &self,
        keys: &[String],
        dependents: &[Vec<(String, bool)>],
        public: bool,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Poll>> {
        let mut parsed: Vec<Option<LookupKey>> = Vec::with_capacity(keys.len());
        let mut candidates = CatalogCandidates::new();
        let mut vias = MiseVias::new();
        for (at, json) in keys.iter().enumerate() {
            let key = serde_json::from_str::<LookupKey>(json)
                .ok()
                .filter(|key| self.catalog_bound(key) > 0)
                .filter(|key| {
                    if key.2 == MiseAccess::Run {
                        return true;
                    }
                    let via =
                        dependents
                            .get(at)
                            .into_iter()
                            .flatten()
                            .find_map(|(name, private)| {
                                let repository = MiseRepository {
                                    name: name.clone(),
                                    private: Some(*private),
                                };
                                (self.sources.mise_access(Some(&repository), &key.1.name) == key.2)
                                    .then_some(repository)
                            });
                    match via {
                        Some(via) => {
                            vias.insert(key.clone(), via);
                            true
                        }
                        None => false,
                    }
                });
            let key = match key {
                Some(key) => self
                    .view_in(&key, public)
                    .await?
                    .map(|view| (key, view.candidates().clone())),
                None => None,
            };
            parsed.push(key.map(|(key, described)| {
                candidates.insert(key.clone(), described);
                key
            }));
        }
        let wanted: BTreeSet<LookupKey> = parsed.iter().flatten().cloned().collect();
        let (fetched, sends) = self
            .catalogs(wanted, &self.sources.revalidating(), &vias, &candidates)
            .await;
        let stored = self
            .store_views(&fetched, sends, &candidates, now, public)
            .await?;
        Ok(parsed
            .iter()
            .map(|key| match key {
                None => Poll::Deferred,
                Some(key) => match fetched.get(key) {
                    Some(Ok(catalog)) if stored.keys.contains(key) => {
                        match patchula_manager::hash_json(catalog) {
                            Ok(content) => Poll::Observed { content },
                            Err(_) => Poll::Failed,
                        }
                    }
                    _ => Poll::Failed,
                },
            })
            .collect())
    }

    /// Re-reads the OSV queries `keys` name (each a watch row's key JSON)
    /// in one batch, public rows when `public`, else this engine's scoped
    /// ones, storing the listings as a run would. A public poll that sent a
    /// credential stores nothing public, and fails.
    pub async fn poll_advisories(&self, keys: &[String], public: bool) -> Result<Vec<Poll>> {
        let parsed: Vec<Option<AdvisoryQuery>> = keys
            .iter()
            .map(|json| {
                let (ecosystem, package, version) =
                    serde_json::from_str::<(String, String, String)>(json).ok()?;
                Some(AdvisoryQuery {
                    ecosystem,
                    package,
                    version,
                })
            })
            .collect();
        let queries: BTreeSet<AdvisoryQuery> = parsed.iter().flatten().cloned().collect();
        let scope = self.input_scope();
        let osv_public = |sent: &patchula_http::Sent| self.public_read(sent);
        let osv = patchula_datasource::OsvAccess {
            public: &osv_public,
            scope: &scope,
        };
        let fresh = self.sources.revalidating();
        let (listing, mut sent) = Box::pin(patchula_http::tracked(
            fresh.advisory_listing(&queries, &osv),
        ))
        .await;
        sent.urls.extend(patchula_datasource::advisory_urls());
        let listing = match listing {
            Ok((listing, _)) if !public || self.public_read(&sent) => Some(listing),
            _ => None,
        };
        Ok(parsed
            .iter()
            .map(|query| match (query, &listing) {
                (None, _) => Poll::Deferred,
                (Some(_), None) => Poll::Failed,
                (Some(query), Some(listing)) => Poll::Observed {
                    content: patchula_manager::hash_json(&listing.get(query))
                        .expect("advisory IDs serialize"),
                },
            })
            .collect())
    }

    /// Re-reads the digests `keys` name (each a watch row's key JSON, a
    /// `[package, reference]` pair) of `kind`, public rows when `public`,
    /// else this engine's scoped ones. Git refs and mutable tags go through
    /// the batched tag read, a few requests for a whole installation's rows;
    /// an image tag through its registry, as a run reads it. A row's
    /// content is the digest itself. A git row is always scoped, since the
    /// installation token reads it, so a public one fails, as does a public
    /// image poll that sent a credential or asked a URL an operator entry
    /// covers.
    pub async fn poll_digests(
        &self,
        kind: Kind,
        keys: &[String],
        public: bool,
    ) -> Result<Vec<Poll>> {
        let parsed: Vec<Option<DigestKey>> = keys
            .iter()
            .map(|json| serde_json::from_str::<DigestKey>(json).ok())
            .collect();
        let wanted: BTreeSet<DigestKey> = parsed.iter().flatten().cloned().collect();
        let fresh = self.sources.revalidating();
        let found: BTreeMap<DigestKey, Option<String>> = match kind {
            Kind::Ref | Kind::Tag if !public => fresh
                .fresh_tag_digests(&wanted)
                .await
                .into_iter()
                .map(|(key, found)| (key, found.ok()))
                .collect(),
            Kind::Image => {
                stream::iter(wanted)
                    .map(|(package, tag)| {
                        let fresh = &fresh;
                        async move {
                            let (found, sent) = patchula_http::tracked(Box::pin(
                                fresh.registry_digest(&package, &tag),
                            ))
                            .await;
                            let found = found.ok().filter(|_| !public || self.public_read(&sent));
                            ((package, tag), found)
                        }
                    })
                    .buffer_unordered(IMAGE_POLL_FAN_OUT)
                    .collect()
                    .await
            }
            _ => BTreeMap::new(),
        };
        Ok(parsed
            .iter()
            .map(|key| match key {
                None => Poll::Deferred,
                Some(key) => match found.get(key).cloned().flatten() {
                    Some(content) => Poll::Observed { content },
                    None => Poll::Failed,
                },
            })
            .collect())
    }
}
