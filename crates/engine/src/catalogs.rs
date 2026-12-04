//! Policy-bounded catalog views. Evaluation and mutable digests stay fresh.
use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use patchula_datasource::Catalog;
use patchula_report::CatalogEvidence;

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
    const VERSION: u32 = 62;
    // Code-versioned: the view is datasource output decoded into `Catalog`;
    // a stale-but-decodable view from a release whose transforms moved is
    // worse than a miss.
    const CODE_VERSIONED: bool = true;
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
    /// [`Watch`]), a key's stored view is served only when the poller
    /// confirmed its watch row within the bound, one poll interval whatever
    /// the key's wait (the `vulnerable` keys' shorter one), and read through
    /// otherwise. The
    /// CLI's second pass passes `store` false, so a vulnerable dependency's
    /// catalog is read live. Inside a quiet check's replay nothing is read
    /// through: a key the store does not serve is a miss.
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
        vulnerable: &BTreeSet<LookupKey>,
    ) -> Result<Aged> {
        let watched = store && self.watch.is_some();
        let replay = crate::replay::current();
        let replaying = replay.is_some();
        // The bound this batch's own dependents promise for the key, by the
        // rule their settle records: the row's may not cover them yet.
        let bound = |key: &LookupKey| {
            if vulnerable.contains(key) {
                self.vulnerable_bound(key)
            } else {
                self.exp_demand_bound(key, waits.get(key).copied().unwrap_or(0))
            }
        };
        let mut aged = Aged::default();
        let mut ordinary = BTreeSet::new();
        let mut forced = BTreeSet::new();
        let cached = stream::iter(keys)
            .map(|key| async move {
                // On the server a key is served by its watch row alone; the
                // reuse window is the CLI's.
                let hours = if watched {
                    None
                } else {
                    reuse_hours(*waits.get(&key).unwrap_or(&0))
                };
                // A forced key needs a live read, which a replay never makes.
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
                cached
                    .iter()
                    .filter_map(|(key, _, saved)| Some((key, saved.as_ref()?.1, bound(key)))),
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
                        || (!replaying
                            && hours.is_some_and(|hours| {
                                eligible(saved.fetched_at, now.timestamp_millis(), hours)
                            })))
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
        // A replay looks nothing up: what the store did not serve is a
        // miss, and its readers run in full.
        if let Some(replay) = &replay {
            for key in ordinary.into_iter().chain(forced) {
                replay.miss(|misses| {
                    misses.reads.catalogs.insert(key.clone());
                });
                aged.catalogs.insert(key, Err(crate::replay::not_stored()));
            }
            return Ok(aged);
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
            .store_views(&fetched, sends, candidates, now, false)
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
    pub(super) async fn store_views(
        &self,
        fetched: &Catalogs,
        mut sends: Sends,
        candidates: &CatalogCandidates,
        now: DateTime<Utc>,
        public_only: bool,
    ) -> Result<StoredViews> {
        let mut stored = StoredViews::default();
        let mut views = Vec::new();
        for (key, result) in fetched {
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

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Controls {
    branches: BTreeMap<String, BTreeSet<String>>,
    targets: BTreeMap<String, BTreeSet<String>>,
}
impl State for Controls {
    const NAMESPACE: &'static str = "catalog-controls";
    const VERSION: u32 = 62;
    // Code-versioned: the stored keys come from `identity` and `plan`
    // code, and a key written by older code that no longer matches its
    // dependency quietly un-retries a ticked box.
    const CODE_VERSIONED: bool = true;
    type Scope = CredentialScope;
}
impl Engine {
    /// Whether each dependency is under a manual retry this run: the
    /// dashboard controls' retry box, a recheck, a ticked branch box, or a
    /// create/recreate whose saved controls name it. Parallel to
    /// `repo.dependencies`.
    pub(super) async fn retried(&self, repo: &Work) -> Result<Vec<bool>> {
        let controls = &repo.controls;
        let mut dependencies = BTreeSet::new();
        let mut all = controls.recheck;
        if !controls.branches.is_empty()
            || !controls.create.is_empty()
            || !controls.recreate.is_empty()
        {
            let saved = self
                .cache
                .state::<Controls>(&self.credential_scope(&repo.report.repository))
                .await?;
            if let Some(saved) = saved {
                for (name, entries) in controls
                    .branches
                    .iter()
                    .map(|name| (name, &saved.branches))
                    .chain(
                        controls
                            .create
                            .iter()
                            .chain(&controls.recreate)
                            .map(|name| (name, &saved.targets)),
                    )
                {
                    if let Some(keys) = entries.get(name) {
                        if keys.iter().any(|key| {
                            !repo
                                .dependencies
                                .iter()
                                .any(|dep| patchula_update::identity::extracted_key(dep) == *key)
                        }) {
                            all = true;
                        }
                        dependencies.extend(keys.iter().cloned());
                    } else {
                        all = true;
                    }
                }
            } else {
                all = true;
            }
        }
        Ok(repo
            .dependencies
            .iter()
            .map(|dep| {
                all || dependencies.contains(&patchula_update::identity::extracted_key(dep))
                    || controls
                        .retry
                        .contains(&patchula_update::identity::extracted_retry_key(dep))
            })
            .collect())
    }
    pub(super) async fn save_catalog_controls(
        &self,
        work: &[Work],
        now: DateTime<Utc>,
    ) -> Result<()> {
        for repo in work {
            let Some(config) = &repo.config else { continue };
            if repo.report.status != Status::Complete {
                continue;
            }
            let since = self.last_run(&repo.report.repository).await?;
            let dependencies: Vec<Dependency> = repo
                .dependencies
                .iter()
                .map(|dep| dep.dependency.clone())
                .collect();
            // A plan error keeps the plan-derived controls the last run saved:
            // an empty set would quietly un-retry every ticked box on the
            // next run. This run's held-back targets are saved either way.
            let (mut controls, plans) = match patchula_update::plan(
                &repo.report,
                config,
                &dependencies,
                &repo.snapshot,
                false,
                since,
                now,
            ) {
                Ok(plans) => (Controls::default(), plans),
                Err(error) => {
                    tracing::warn!(target: "patchula_engine", repository = %repo.report.repository,
                        %error, "the plan failed; the saved branch controls stand");
                    let saved = self
                        .cache
                        .state::<Controls>(&self.credential_scope(&repo.report.repository))
                        .await?
                        .unwrap_or_default();
                    (saved, Vec::new())
                }
            };
            for plan in plans {
                let dependencies: BTreeSet<_> = plan
                    .changes()
                    .iter()
                    .flat_map(|change| {
                        repo.dependencies
                            .iter()
                            .filter(move |dep| {
                                change.touches(
                                    &dep.file,
                                    dep.source,
                                    &dep.package,
                                    dep.registry.as_ref().map(|r| r.recorded()),
                                )
                            })
                            .map(|dep| patchula_update::identity::extracted_key(dep))
                    })
                    .collect();
                controls
                    .branches
                    .insert(plan.action().branch.clone(), dependencies.clone());
                controls.targets.insert(plan.update_key(), dependencies);
            }
            for file in &repo.report.package_files {
                for dep in &file.dependencies {
                    for held in dep
                        .metadata
                        .as_ref()
                        .into_iter()
                        .flat_map(|meta| &meta.held_back)
                    {
                        let key = patchula_update::identity::dependency_key(&file.path, dep);
                        for (.., target) in crate::held_targets(&key, held) {
                            controls
                                .targets
                                .insert(target, BTreeSet::from([key.clone()]));
                        }
                    }
                }
            }
            self.cache
                .set_state(&self.credential_scope(&repo.report.repository), &controls)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
