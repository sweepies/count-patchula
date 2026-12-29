//! The poller's reads: re-reading watched catalogs and advisory listings for
//! the whole fleet, through the same catalog path, OSV batch and GitHub
//! endpoint a run uses, and writing the same rows. The server decides
//! which rows are due and which engine reads them (`crates/server`).
use super::*;
use futures_util::{StreamExt, stream};
use patchula_cache::watch::Poll;
use patchula_datasource::AdvisoryQuery;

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
    /// cache so no freshness floor answers it. A row whose key the poller
    /// does not watch, or that has no stored view to describe, is
    /// deferred to the runs that list it.
    pub async fn poll_catalogs(
        &self,
        keys: &[String],
        public: bool,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Poll>> {
        let mut parsed: Vec<Option<LookupKey>> = Vec::with_capacity(keys.len());
        let mut candidates = CatalogCandidates::new();
        for json in keys {
            let key = serde_json::from_str::<LookupKey>(json)
                .ok()
                .filter(|key| self.catalog_bound(key, 0) > 0);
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
        let (mut fetched, sends) = self
            .catalogs(
                wanted,
                &self.sources.revalidating(),
                &MiseVias::new(),
                &candidates,
            )
            .await;
        let stored = self
            .store_views(&mut fetched, sends, &candidates, now, public)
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

    /// Re-reads the advisory queries `keys` name (each a watch row's key JSON)
    /// as a run would, storing the listings: OSV's in one batch, public rows
    /// when `public`, else this engine's scoped ones, and each GitHub
    /// repository's own, which are always scoped. A public poll that sent a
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
        let (repositories, queries): (BTreeSet<AdvisoryQuery>, BTreeSet<AdvisoryQuery>) = parsed
            .iter()
            .flatten()
            .cloned()
            .partition(|query| query.ecosystem == patchula_datasource::REPOSITORY_ECOSYSTEM);
        let scope = self.input_scope();
        let osv_public = |sent: &patchula_http::Sent| self.public_read(sent);
        let osv = patchula_datasource::OsvAccess {
            public: &osv_public,
            scope: &scope,
        };
        let fresh = self.sources.revalidating();
        let sources = &fresh;
        let published: patchula_datasource::AdvisoryListing = stream::iter(repositories)
            .map(|query| async move {
                let read = sources.repository_advisories(&query.package).await;
                read.ok().map(|read| (query, read.listing()))
            })
            .buffer_unordered(crate::lookup::DIGEST_FAN_OUT)
            .filter_map(|read| async { read })
            .collect()
            .await;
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
            .map(|query| {
                let Some(query) = query else {
                    return Poll::Deferred;
                };
                let listed = if query.ecosystem == patchula_datasource::REPOSITORY_ECOSYSTEM {
                    published.get(query).map(Some)
                } else {
                    listing.as_ref().map(|listing| listing.get(query))
                };
                listed.map_or(Poll::Failed, |listed| Poll::Observed {
                    content: patchula_manager::hash_json(&listed).expect("advisory IDs serialize"),
                })
            })
            .collect())
    }
}
