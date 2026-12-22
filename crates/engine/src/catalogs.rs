//! Catalog lookups and their policy-bounded views. Evaluation and mutable
//! digests stay fresh.
use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use patchula_datasource::Catalog;
use patchula_report::CatalogEvidence;

/// A catalog: whether the versions host may stand in, the package, and whom
/// a mise listing is made for (`Run` for every other source).
pub(crate) type LookupKey = (bool, PackageId, MiseAccess);
/// The repository each scoped mise key is looked up for: one that asked for
/// it. A `Public` key's token is scoped to it, so it is never the repository
/// the tool is released from.
pub(crate) type MiseVias = BTreeMap<LookupKey, MiseRepository>;
/// The versions each key's lookup describes; a key without an entry
/// describes every version.
pub(crate) type CatalogCandidates = BTreeMap<LookupKey, patchula_datasource::Candidates>;
pub(crate) type Catalogs = BTreeMap<LookupKey, std::result::Result<Catalog, Failure>>;
/// What each key's catalog lookup sent.
type Sends = BTreeMap<LookupKey, patchula_http::Sent>;
/// Whether `key` is a forge tag catalog: a tag listing followed by serial
/// date pages, the longest chain in the lookup stage. These run in their own
/// fan-out beside the registry reads, so they start with the stage instead
/// of queueing behind hundreds of single-request reads on other hosts, and
/// a batch with many of them never holds registry reads back either.
fn chained((_, id, _): &LookupKey) -> bool {
    matches!(
        id.source,
        Source::GithubTags | Source::GithubReleases | Source::ForgeTags
    )
}

/// Whether `key` is a mise listing: a run of the pinned mise, which a cold
/// tool store installs first. Those runs share the mise lookup's few slots,
/// so they too get a fan-out of their own and start with the stage: in the
/// shared one they would wait behind every key that sorts before `mise`,
/// such as hundreds of Go modules, and finish after them.
fn listed_by_mise((_, id, _): &LookupKey) -> bool {
    id.source == Source::Mise
}

/// Saved catalogs read at once while deciding what to refetch.
const READ_FAN_OUT: usize = 4;

/// A stored catalog view. Read back owned; written borrowing the catalog
/// the run fetched, so saving it copies nothing.
#[derive(Serialize, Deserialize)]
pub(crate) struct Saved<'a> {
    fetched_at: i64,
    catalog: std::borrow::Cow<'a, Catalog>,
    credentialed: bool,
    /// The versions the lookup described: a view serves only a lookup
    /// whose candidates these cover, since the rest are listed unchecked.
    candidates: patchula_datasource::Candidates,
    /// Every URL the lookup asked for. A run reads a public view only when
    /// none of its own operator entries covers one of them, so a view read
    /// anonymously never stands in for a lookup that would have gone
    /// through a mirror or carried credentials.
    urls: BTreeSet<String>,
}
/// Whom a stored view serves.
#[derive(Serialize)]
pub(crate) enum CatalogScope {
    /// Every run whose own lookup would send no credential: no credential
    /// of any kind reached the view, and no operator entry covered a URL it
    /// was read from. Shared by every installation and credential.
    Public {
        versions_host: bool,
        package: PackageId,
    },
    /// The credential and operator entries it was read under.
    Scoped {
        versions_host: bool,
        package: PackageId,
        credential_scope: String,
        /// The operator registry entries the view may have been read with,
        /// as `Engine::registry_scope` digests them.
        registries: String,
        /// Whom a mise catalog was listed for; `Run` for every other source.
        access: CatalogAccess,
    },
}
/// A key's `MiseAccess` with a repository named by its numeric id, so a
/// repository that later takes a renamed one's name never reads its views.
#[derive(Serialize)]
pub(crate) enum CatalogAccess {
    Run,
    Public,
    Repository(u64),
}
impl State for Saved<'_> {
    const NAMESPACE: &'static str = "catalog";
    const VERSION: u32 = 109;
    // Code-versioned: the view is datasource output decoded into `Catalog`;
    // a stale-but-decodable view from a release whose transforms moved is
    // worse than a miss.
    const CODE_VERSIONED: bool = true;
    // An image's view can list hundreds of thousands of tags, tens of
    // megabytes of JSON; postcard reads and writes it faster.
    const COMPRESSED: bool = true;
    const BINARY: bool = true;
    type Scope = CatalogScope;
}
pub(super) type Evidence = BTreeMap<LookupKey, CatalogEvidence>;

pub(crate) fn reuse_hours(wait_hours: u32) -> Option<u32> {
    (wait_hours != 0).then(|| wait_hours.saturating_sub(1).clamp(1, 24))
}
/// Milliseconds in an hour, the unit catalog timestamps are kept in.
const MS_PER_HOUR: i64 = 3_600_000;
fn eligible(fetched: i64, now: i64, hours: u32) -> bool {
    now >= fetched && now.saturating_sub(fetched) < i64::from(hours) * MS_PER_HOUR
}
/// Whether `key`'s lookup can be public at all: its source reads no GitHub
/// with the run's token and hands no tool a token. GitHub releases and tags
/// (and the Pkl packages read from them), mise listings and flake inputs
/// stay scoped; a mise lookup's `Public` listing is shared as
/// `mise-ls-remote` state already.
fn public_source((_, id, access): &LookupKey) -> bool {
    *access == MiseAccess::Run
        && !matches!(
            id.source,
            Source::GithubReleases | Source::GithubTags | Source::Pkl | Source::Mise | Source::Nix
        )
}
fn public_scope(key: &LookupKey) -> CatalogScope {
    CatalogScope::Public {
        versions_host: key.0,
        package: key.1.clone(),
    }
}
impl Engine {
    /// `key`'s scoped view's scope; `None` when its repository's id cannot
    /// be read, and then nothing is reused or stored for it.
    async fn scoped(&self, key: &LookupKey) -> Option<CatalogScope> {
        let access = match &key.2 {
            MiseAccess::Run => CatalogAccess::Run,
            MiseAccess::Public => CatalogAccess::Public,
            MiseAccess::Repository(repository) => {
                CatalogAccess::Repository(self.github.scoped_repository_id(repository)?.await.ok()?)
            }
        };
        Some(CatalogScope::Scoped {
            versions_host: key.0,
            package: key.1.clone(),
            credential_scope: self.github.credential_scope().into(),
            registries: self.registry_scope.clone(),
            access,
        })
    }
    /// Whether an operator entry of this run's, with or without
    /// credentials, or a mirror covers any of `urls`.
    fn operator_covers(&self, urls: &BTreeSet<String>) -> bool {
        urls.iter().any(|url| self.http.operator_covers(url))
    }
    /// Whether what a read found is public, the same for every
    /// installation: it sent no credential, and no operator entry of this
    /// run's, with or without credentials, or a mirror covers a URL it
    /// asked for. The one rule for every catalog view and input row shared
    /// across installations.
    pub(crate) fn public_read(&self, sent: &patchula_http::Sent) -> bool {
        !sent.credentials && !self.operator_covers(&sent.urls)
    }
    /// `key`'s stored view, if any, and whether it is the public one: the
    /// public one when this run's lookup would send no credential to the
    /// URLs it was read from, else the scoped one.
    async fn saved(&self, key: &LookupKey) -> Result<Option<(Saved<'static>, bool)>> {
        if public_source(key)
            && let Some(saved) = self
                .cache
                .state::<Saved<'static>>(&public_scope(key))
                .await?
            && !self.operator_covers(&saved.urls)
        {
            return Ok(Some((saved, true)));
        }
        match self.scoped(key).await {
            Some(scope) => Ok(self
                .cache
                .state::<Saved<'static>>(&scope)
                .await?
                .map(|saved| (saved, false))),
            None => Ok(None),
        }
    }
    /// The scope a view fetched for `key` is stored under, given what its
    /// lookup sent. Public only when its source can be, no operator entry
    /// covered a URL it asked for, and no request carried credentials. A
    /// lookup that met the first two but sent a credential anyway is stored
    /// scoped, and logged: the prediction was wrong.
    async fn view_scope(
        &self,
        key: &LookupKey,
        sent: &patchula_http::Sent,
    ) -> Option<CatalogScope> {
        if public_source(key) {
            if self.public_read(sent) {
                return Some(public_scope(key));
            }
            if !self.operator_covers(&sent.urls) {
                tracing::warn!(target: "patchula_engine", package = %key.1.name,
                source = ?key.1.source,
                "a lookup predicted public sent a credential; its view is stored scoped");
            }
        }
        self.scoped(key).await
    }
    /// The catalogs for `keys`: a stored view inside its key's reuse
    /// window, else a fresh lookup. On the server (`store`, with a
    /// [`Watch`]), a stored view whose watch row the poller confirmed within
    /// its bound is served too, whatever the key's wait. The second pass
    /// passes `store` false, so a vulnerable dependency's catalog is read
    /// live.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn age_catalogs(
        &self,
        keys: BTreeSet<LookupKey>,
        waits: &BTreeMap<LookupKey, u32>,
        force: &BTreeSet<LookupKey>,
        vias: &MiseVias,
        candidates: &CatalogCandidates,
        now: DateTime<Utc>,
        store: bool,
    ) -> Result<Aged> {
        let watched = store && self.watch.is_some();
        let mut aged = Aged::default();
        let mut ordinary = BTreeSet::new();
        let mut forced = BTreeSet::new();
        let cached = stream::iter(keys)
            .map(|key| async move {
                let hours = reuse_hours(*waits.get(&key).unwrap_or(&0));
                let saved = if !force.contains(&key) && (hours.is_some() || watched) {
                    self.saved(&key).await?
                } else {
                    None
                };
                Ok::<_, Error>((key, hours, saved))
            })
            .buffer_unordered(READ_FAN_OUT)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        let fresh = if watched {
            self.fresh_views(
                cached.iter().filter_map(|(key, _, saved)| {
                    // The bound this batch's own dependents promise for the
                    // key, by the rule their settle records: the row's may
                    // not cover them yet.
                    let bound = self.catalog_bound(key, *waits.get(key).unwrap_or(&0));
                    Some((key, saved.as_ref()?.1, bound))
                }),
                now.timestamp_millis(),
            )
            .await?
        } else {
            BTreeSet::new()
        };
        // On the server a lookup describes what every stored reader of the
        // view needed too, so readers whose floors differ do not take turns
        // reading it through.
        let mut widened: Option<CatalogCandidates> = None;
        for (key, hours, saved) in cached {
            let wanted = candidates.get(&key).cloned().unwrap_or_default();
            let serve = saved.as_ref().is_some_and(|(saved, _)| {
                saved.candidates.covers(&wanted)
                    && (fresh.contains(&key)
                        || hours.is_some_and(|hours| {
                            eligible(saved.fetched_at, now.timestamp_millis(), hours)
                        }))
            });
            if serve && let Some((saved, shared)) = saved {
                if shared {
                    aged.public.insert(key.clone());
                }
                let fetched_at = DateTime::from_timestamp_millis(saved.fetched_at)
                    .ok_or_else(|| Error::Invalid("invalid catalog timestamp".into()))?;
                self.progress.advance(1);
                if saved.credentialed {
                    aged.credentialed.insert(key.clone());
                }
                aged.observed.insert(key.clone(), saved.fetched_at);
                aged.catalogs
                    .insert(key.clone(), Ok(saved.catalog.into_owned()));
                aged.evidence.insert(
                    key,
                    CatalogEvidence {
                        fetched_at: fetched_at.to_rfc3339_opts(SecondsFormat::Millis, true),
                        reused: true,
                    },
                );
                continue;
            }
            if watched && let Some((saved, _)) = saved {
                let mut described = wanted;
                described.widen(&saved.candidates);
                widened
                    .get_or_insert_with(|| candidates.clone())
                    .insert(key.clone(), described);
            }
            if force.contains(&key) {
                forced.insert(key);
            } else {
                ordinary.insert(key);
            }
        }
        let candidates = widened.as_ref().unwrap_or(candidates);
        crate::inputs::read(|reads| {
            reads
                .catalogs
                .extend(ordinary.iter().chain(&forced).cloned());
        });
        let fresh = self.sources.revalidating();
        let ((mut fetched, mut sends), (forced, sends_forced)) = tokio::join!(
            self.catalogs(ordinary, &self.sources, vias, candidates),
            self.catalogs(forced, &fresh, vias, candidates)
        );
        fetched.extend(forced);
        sends.extend(sends_forced);
        aged.credentialed.extend(
            sends
                .iter()
                .filter(|(_, sent)| sent.credentials)
                .map(|(key, _)| key.clone()),
        );
        let stored = self
            .store_views(&mut fetched, sends, candidates, now, false)
            .await?;
        for key in &stored.read {
            aged.observed.insert(key.clone(), now.timestamp_millis());
            aged.evidence.insert(
                key.clone(),
                CatalogEvidence {
                    fetched_at: now.to_rfc3339_opts(SecondsFormat::Millis, true),
                    reused: false,
                },
            );
        }
        aged.public.extend(stored.public);
        aged.catalogs.extend(fetched);
        Ok(aged)
    }

    /// The keys of `views` (each with whether its stored view is the
    /// public one, and the run's own bound for it) whose watch row upstream
    /// confirmed within the shorter of the row's bound and the run's at
    /// `now`.
    async fn fresh_views<'a>(
        &self,
        views: impl Iterator<Item = (&'a LookupKey, bool, i64)>,
        now: i64,
    ) -> Result<BTreeSet<LookupKey>> {
        let Some(watch) = &self.watch else {
            return Ok(BTreeSet::new());
        };
        let mut by_scope: BTreeMap<String, BTreeMap<String, (&LookupKey, i64)>> = BTreeMap::new();
        let scoped = self.input_scope();
        for (key, public, bound) in views {
            let scope = patchula_cache::watch::scope_column(
                watch.installation,
                (!public).then_some(scoped.as_str()),
            );
            by_scope
                .entry(scope)
                .or_default()
                .insert(crate::inputs::catalog_key(key), (key, bound));
        }
        let mut fresh = BTreeSet::new();
        for (scope, keys) in by_scope {
            let rows = self
                .cache
                .freshness(
                    patchula_cache::watch::Kind::Catalog,
                    scope,
                    keys.keys().cloned().collect(),
                )
                .await?;
            fresh.extend(rows.iter().filter_map(|(json, row)| {
                let (key, bound) = keys.get(json)?;
                row.fresh(now, *bound).then(|| (*key).clone())
            }));
        }
        Ok(fresh)
    }

    /// Stores the views `fetched` holds, each under the scope what its
    /// lookup sent allows, described by `candidates`. `public_only` stores
    /// only public ones, for a reader that must never write a scoped view.
    /// Returns the keys read fresh, those stored and those stored public.
    ///
    /// Each catalog first drops the releases its candidates never read
    /// ([`patchula_datasource::Candidates::prune`]), in place: the run reads
    /// the catalog as a later run reads its view, so both hash the same
    /// content.
    pub(super) async fn store_views(
        &self,
        fetched: &mut Catalogs,
        mut sends: Sends,
        candidates: &CatalogCandidates,
        now: DateTime<Utc>,
        public_only: bool,
    ) -> Result<StoredViews> {
        for (key, result) in fetched.iter_mut() {
            if let (Ok(catalog), Some(candidates)) = (result, candidates.get(key)) {
                candidates.prune(catalog);
            }
        }
        let mut stored = StoredViews::default();
        let mut views = Vec::new();
        for (key, result) in &*fetched {
            if let Ok(catalog) = result {
                // Quota fallbacks may expose an older registry snapshot. Never
                // reset its age by promoting it into a newly fetched view.
                if !self.read_fresh(key).await {
                    continue;
                }
                stored.read.insert(key.clone());
                // A view with no record of what its lookup sent is scoped.
                let (scope, sent) = match sends.remove(key) {
                    Some(sent) => (self.view_scope(key, &sent).await, sent),
                    None => (
                        self.scoped(key).await,
                        patchula_http::Sent {
                            credentials: true,
                            ..Default::default()
                        },
                    ),
                };
                let Some(scope) = scope else {
                    continue;
                };
                let public = matches!(scope, CatalogScope::Public { .. });
                if public_only && !public {
                    continue;
                }
                if public {
                    stored.public.insert(key.clone());
                }
                stored.keys.insert(key.clone());
                views.push((
                    scope,
                    Saved {
                        fetched_at: now.timestamp_millis(),
                        catalog: std::borrow::Cow::Borrowed(catalog),
                        credentialed: sent.credentials,
                        candidates: candidates.get(key).cloned().unwrap_or_default(),
                        urls: sent.urls,
                    },
                ));
            }
        }
        self.cache.set_states(&views).await?;
        Ok(stored)
    }

    /// Whether `key`'s catalog, just looked up, was read from upstream now
    /// rather than from a registry's quota fallback, an older snapshot.
    pub(super) async fn read_fresh(&self, key: &LookupKey) -> bool {
        !matches!(key.1.source, Source::Docker | Source::Oci)
            || self.sources.registry_stale(&key.1.name).await.is_empty()
    }

    /// `key`'s stored view under the public scope when `public`, else
    /// under this engine's scoped one.
    pub(super) async fn view_in(
        &self,
        key: &LookupKey,
        public: bool,
    ) -> Result<Option<Saved<'static>>> {
        let scope = if public {
            public_scope(key)
        } else {
            match self.scoped(key).await {
                Some(scope) => scope,
                None => return Ok(None),
            }
        };
        Ok(self.cache.state::<Saved<'static>>(&scope).await?)
    }
    /// `key`'s stored view as a run reads it, if any.
    pub(super) async fn stored_view(&self, key: &LookupKey) -> Result<Option<Saved<'static>>> {
        Ok(self.saved(key).await?.map(|(saved, _)| saved))
    }
}

impl Engine {
    /// The catalog for `key`, and what the requests made for it sent.
    async fn lookup_key(
        sources: &Sources,
        key: &LookupKey,
        vias: &MiseVias,
        candidates: &CatalogCandidates,
    ) -> Fetched {
        let (result, sent) =
            // Boxed: lookups are large futures, and the run holds many.
            patchula_http::tracked(Box::pin(
                sources
                    .clone()
                    .with_versions_host(key.0)
                    .with_mise_access(key.2.clone(), vias.get(key).cloned())
                    .with_candidates(candidates.get(key).cloned().unwrap_or_default())
                    .lookup(&key.1),
            ))
            .await;
        (result.map_err(Failure::from), sent)
    }
    /// The catalogs for `keys`, and what each key's lookup sent. A Pkl
    /// package's catalog is its repository's release catalog narrowed to
    /// its own tags, so each repository is fetched once, in the release
    /// batches, however many of its packages the run holds:
    /// `apple/pkl-pantry` publishes dozens. A pinned Pkl key (see
    /// [`patchula_config::pkl_pinned_name`]) finds its repository through
    /// its declared version's metadata when its name does not give it, and
    /// keeps only the releases its host serves, each with its checksum.
    pub(super) async fn catalogs(
        &self,
        keys: BTreeSet<LookupKey>,
        sources: &Sources,
        vias: &MiseVias,
        candidates: &CatalogCandidates,
    ) -> (Catalogs, Sends) {
        /// Pkl metadata lookups run this many at once.
        const PKL_FAN_OUT: usize = 32;
        let (pkl, mut keys): (BTreeSet<_>, BTreeSet<_>) = keys
            .into_iter()
            // A Pkl key with a registry (a templated extractor can attach
            // one) is no public repository's: it goes to the client, which
            // refuses it, and is never read from public GitHub.
            .partition(|(_, id, _)| id.source == Source::Pkl && id.is_public());
        let merge = |into: &mut patchula_http::Sent, sent: &patchula_http::Sent| {
            into.credentials |= sent.credentials;
            into.urls.extend(sent.urls.iter().cloned());
        };
        // Each key's package, the version a pinned key starts from, and its
        // release stream, with what finding the stream sent.
        let streams = stream::iter(pkl)
            .map(|key| async move {
                let (package, declared) = match patchula_config::pkl_pinned(&key.1.name) {
                    Some((package, version)) => (package.to_owned(), Some(version.to_owned())),
                    None => (key.1.name.clone(), None),
                };
                let (stream, sent) = match (PklPackage::parse(&package), &declared) {
                    (Some(stream), _) => (Ok(stream), patchula_http::Sent::default()),
                    (None, Some(version)) => {
                        let (stream, sent) = patchula_http::tracked(Box::pin(
                            sources.pkl_released(&package, version),
                        ))
                        .await;
                        (stream.map_err(Failure::from), sent)
                    }
                    (None, None) => (
                        Err(Failure::from(patchula_datasource::Error::Invalid)),
                        patchula_http::Sent::default(),
                    ),
                };
                (key, package, declared, stream, sent)
            })
            .buffer_unordered(PKL_FAN_OUT)
            .collect::<Vec<_>>()
            .await;
        // Repository keys only Pkl packages asked for, dropped from the answer.
        let mut borrowed = BTreeSet::new();
        let packages: Vec<_> = streams
            .into_iter()
            .map(|(key, package, declared, stream, sent)| {
                let stream = stream.map(|stream| {
                    let repository = (
                        key.0,
                        PackageId::public(Source::GithubReleases, &stream.repository),
                        MiseAccess::Run,
                    );
                    if keys.insert(repository.clone()) {
                        borrowed.insert(repository.clone());
                    }
                    (repository, stream)
                });
                (key, package, declared, stream, sent)
            })
            .collect();
        let (mut results, mut sends) = self.fetch_catalogs(keys, sources, vias, candidates).await;
        // A borrowed repository's fetch stands in for its packages' progress.
        self.progress
            .advance(packages.len().saturating_sub(borrowed.len()));
        let (fetched, sent_for) = (&results, &sends);
        let derived = stream::iter(packages)
            .map(|(key, package, declared, stream, mut sent)| async move {
                let narrowed = stream.and_then(|(repository, stream)| {
                    if let Some(fetch) = sent_for.get(&repository) {
                        merge(&mut sent, fetch);
                    }
                    match fetched.get(&repository) {
                        Some(Ok(releases)) => {
                            Ok(patchula_datasource::pkl_catalog(&stream, releases.clone()))
                        }
                        Some(Err(failure)) => Err(failure.clone()),
                        None => Err(Failure::from(patchula_datasource::Error::Invalid)),
                    }
                });
                let result = match (narrowed, declared) {
                    (Ok(releases), Some(declared)) => {
                        let client = sources
                            .clone()
                            .with_candidates(candidates.get(&key).cloned().unwrap_or_default());
                        let (served, checked) = patchula_http::tracked(Box::pin(
                            client.pkl_served(&package, &declared, releases),
                        ))
                        .await;
                        merge(&mut sent, &checked);
                        served.map_err(Failure::from)
                    }
                    (narrowed, _) => narrowed,
                };
                (key, result, sent)
            })
            .buffer_unordered(PKL_FAN_OUT)
            .collect::<Vec<_>>()
            .await;
        for (key, result, sent) in derived {
            sends.insert(key.clone(), sent);
            results.insert(key, result);
        }
        for repository in &borrowed {
            results.remove(repository);
            sends.remove(repository);
        }
        (results, sends)
    }
    /// The catalogs for `keys` as their sources answer, and what each key's
    /// lookup sent.
    async fn fetch_catalogs(
        &self,
        keys: BTreeSet<LookupKey>,
        sources: &Sources,
        vias: &MiseVias,
        candidates: &CatalogCandidates,
    ) -> (Catalogs, Sends) {
        /// Packages one release-catalog batch asks for.
        const RELEASES_PER_BATCH: usize = 16;
        /// Concurrent release-catalog batch reads.
        const RELEASES_FAN_OUT: usize = 16;
        /// Concurrent per-package lookups inside a failed batch.
        const FALLBACK_FAN_OUT: usize = 16;
        /// Independent catalog lookups run this many at once: enough that
        /// one registry's share, waiting for its host's slots, doesn't keep
        /// the next registry's from starting.
        const LOOKUP_FAN_OUT: usize = 512;
        /// Forge tag catalogs run this many at once, beside the others:
        /// enough to keep a forge's request slots busy while chains wait on
        /// their date pages.
        const CHAIN_FAN_OUT: usize = 32;
        /// mise listings run this many at once, beside the others.
        const MISE_FAN_OUT: usize = 8;
        let (releases, others): (Vec<_>, Vec<_>) = keys
            .into_iter()
            .partition(|(_, id, _)| id.source == Source::GithubReleases && id.is_public());
        let (tags, others): (Vec<_>, Vec<_>) = others
            .into_iter()
            .partition(|(_, id, _)| id.source == Source::GithubTags && id.is_public());
        let (chains, others): (Vec<_>, Vec<_>) = others.into_iter().partition(chained);
        let (listings, others): (Vec<_>, Vec<_>) = others.into_iter().partition(listed_by_mise);
        let mut groups = Vec::new();
        for enabled in [true, false] {
            let packages: Vec<_> = releases
                .iter()
                .filter(|(host, _, _)| *host == enabled)
                .map(|(_, id, _)| id.name.clone())
                .collect();
            groups.extend(
                packages
                    .chunks(RELEASES_PER_BATCH)
                    .map(|chunk| (enabled, chunk.to_vec())),
            );
        }
        let batched = stream::iter(groups)
            .map(|(enabled, packages)| async move {
                let client = sources.clone().with_versions_host(enabled);
                let count = packages.len();
                let (batch, sent) =
                    patchula_http::tracked(Box::pin(client.release_catalogs(&packages))).await;
                let catalogs: Vec<(LookupKey, Fetched)> = match batch {
                    Ok(results) => results
                        .into_iter()
                        .map(|(package, result)| {
                            (
                                (
                                    enabled,
                                    PackageId::public(Source::GithubReleases, package),
                                    MiseAccess::Run,
                                ),
                                (result.map_err(Failure::from), sent.clone()),
                            )
                        })
                        .collect(),
                    Err(_) => {
                        stream::iter(packages)
                            .map(|package| async move {
                                let key = (
                                    enabled,
                                    PackageId::public(Source::GithubReleases, package),
                                    MiseAccess::Run,
                                );
                                let result =
                                    Self::lookup_key(sources, &key, vias, candidates).await;
                                (key, result)
                            })
                            .buffer_unordered(FALLBACK_FAN_OUT)
                            .collect()
                            .await
                    }
                };
                self.progress.advance(count);
                catalogs
            })
            .buffer_unordered(RELEASES_FAN_OUT)
            .collect::<Vec<_>>();
        let tags = self.fetch_tags(tags, sources, candidates);
        let lookup = |key: LookupKey| async move {
            let result = Self::lookup_key(sources, &key, vias, candidates).await;
            self.progress.advance(1);
            (key, result)
        };
        let chains = stream::iter(chains)
            .map(lookup)
            .buffer_unordered(CHAIN_FAN_OUT)
            .collect::<Vec<_>>();
        let listings = stream::iter(listings)
            .map(lookup)
            .buffer_unordered(MISE_FAN_OUT)
            .collect::<Vec<_>>();
        let others = stream::iter(others)
            .map(lookup)
            .buffer_unordered(LOOKUP_FAN_OUT)
            .collect::<Vec<_>>();
        // Boxed: the batch's futures are large.
        let (groups, tags, chains, listings, others) =
            tokio::join!(batched, Box::pin(tags), chains, listings, others);
        let mut results = Catalogs::new();
        let mut sends = Sends::new();
        for (key, (result, sent)) in tags
            .into_iter()
            .chain(chains)
            .chain(listings)
            .chain(others)
            .chain(groups.into_iter().flatten())
        {
            sends.insert(key.clone(), sent);
            results.insert(key, result);
        }
        (results, sends)
    }

    /// The GitHub tag catalogs for `keys`: from the mise-versions mirror
    /// where it answers, the rest from GitHub in one batch.
    async fn fetch_tags(
        &self,
        keys: Vec<LookupKey>,
        sources: &Sources,
        candidates: &CatalogCandidates,
    ) -> Vec<(LookupKey, Fetched)> {
        /// Mirror documents read at once.
        const MIRROR_FAN_OUT: usize = 100;
        let described = |key: &LookupKey| candidates.get(key).cloned().unwrap_or_default();
        let mirrored = stream::iter(keys)
            .map(|key| async move {
                let client = sources
                    .clone()
                    .with_versions_host(key.0)
                    .with_candidates(described(&key));
                let (answer, sent) =
                    patchula_http::tracked(Box::pin(client.mirrored_tags(&key.1.name))).await;
                (key, answer.map_err(Failure::from).transpose(), sent)
            })
            .buffer_unordered(MIRROR_FAN_OUT)
            .collect::<Vec<_>>()
            .await;
        let mut fetched = Vec::with_capacity(mirrored.len());
        // A repository's keys can only differ in their use of the mirror,
        // and both that it left to GitHub take the one answer.
        let mut asked: BTreeMap<String, patchula_datasource::Candidates> = BTreeMap::new();
        let mut missed = Vec::new();
        for (key, answer, sent) in mirrored {
            match answer {
                Some(result) => {
                    self.progress.advance(1);
                    fetched.push((key, (result, sent)));
                }
                None => {
                    let wanted = described(&key);
                    asked
                        .entry(key.1.name.clone())
                        .and_modify(|described| described.widen(&wanted))
                        .or_insert(wanted);
                    missed.push((key, sent));
                }
            }
        }
        if missed.is_empty() {
            return fetched;
        }
        let (catalogs, batch) = patchula_http::tracked(sources.tag_catalogs(&asked)).await;
        let catalogs: BTreeMap<String, std::result::Result<_, Failure>> = catalogs
            .into_iter()
            .map(|(package, catalog)| (package, catalog.map_err(Failure::from)))
            .collect();
        self.progress.advance(missed.len());
        fetched.extend(missed.into_iter().map(|(key, mut sent)| {
            sent.credentials |= batch.credentials;
            sent.urls.extend(batch.urls.iter().cloned());
            let catalog = catalogs
                .get(&key.1.name)
                .cloned()
                .unwrap_or_else(|| Err(Failure::from(patchula_datasource::Error::Invalid)));
            (key, (catalog, sent))
        }));
        fetched
    }
}

/// A catalog as its source answered, and what its lookup sent.
type Fetched = (
    std::result::Result<patchula_datasource::Catalog, Failure>,
    patchula_http::Sent,
);

/// What [`Engine::age_catalogs`] found.
#[derive(Default)]
pub(super) struct Aged {
    pub catalogs: Catalogs,
    pub evidence: Evidence,
    /// The keys whose catalog was read with credentials.
    pub credentialed: BTreeSet<LookupKey>,
    /// The keys whose catalog is a public view.
    pub public: BTreeSet<LookupKey>,
    /// When upstream last confirmed each catalog: its view's fetch time.
    pub observed: BTreeMap<LookupKey, i64>,
}

/// What [`Engine::store_views`] stored.
#[derive(Default)]
pub(super) struct StoredViews {
    /// The keys whose fresh catalog may be used: read, and not a quota
    /// fallback's older snapshot.
    pub read: BTreeSet<LookupKey>,
    pub keys: BTreeSet<LookupKey>,
    pub public: BTreeSet<LookupKey>,
}

impl Saved<'_> {
    /// The versions the view's lookup described.
    pub(super) fn candidates(&self) -> &patchula_datasource::Candidates {
        &self.candidates
    }
}

#[cfg(test)]
mod tests;
