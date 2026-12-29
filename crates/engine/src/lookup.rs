//! The lookup batch as stages: plan what each dependency needs, fetch it
//! once for the whole batch, evaluate policy, resolve digests and read
//! images. Report assembly lives in `report`.
use super::write::failed;
use super::*;
use chrono::{DateTime, Utc};
use std::sync::Mutex;

/// A catalog read as the batch shares it, so a write can keep a reused one
/// without a copy.
pub(super) type SharedCatalog = std::result::Result<Arc<patchula_datasource::Catalog>, Failure>;
pub(super) type SharedCatalogs = BTreeMap<LookupKey, SharedCatalog>;

/// The advisories OSV lists for each query.
pub(super) type FoundAdvisories =
    BTreeMap<patchula_datasource::AdvisoryQuery, Vec<Arc<patchula_datasource::Advisory>>>;

/// What the settle stage dated.
#[derive(Default)]
pub(super) struct Settled {
    /// The catalogs with pending versions (`Version::pending`) as they were
    /// dated for evaluation, or why they could not be. Hashes and stored
    /// views keep the listed form.
    dated: SharedCatalogs,
    /// The keys a release-date request failed for: their input rows carry
    /// no content, so a later run evaluates them again rather than standing
    /// on a listing that never saw the failure.
    pub(super) undated: BTreeSet<LookupKey>,
    /// The keys every evaluation has the dates it reads for. One whose
    /// catalog or dependents change since is taken out again.
    done: BTreeSet<LookupKey>,
}
impl Settled {
    /// The catalog of `catalogs` evaluation reads for `key`: as it was
    /// dated, else as listed.
    pub(super) fn evaluated<'a>(
        &'a self,
        catalogs: &'a SharedCatalogs,
        key: &LookupKey,
    ) -> Option<&'a SharedCatalog> {
        self.dated.get(key).or_else(|| catalogs.get(key))
    }
    /// Forget what was settled for `key`, whose catalog was read again.
    fn forget(&mut self, key: &LookupKey) {
        self.dated.remove(key);
        self.undated.remove(key);
        self.done.remove(key);
    }
}

/// SBOM reads, flagged where a retry reads them again, and what they found.
type SbomReads = (BTreeMap<(String, String, String), bool>, ImageSboms);

/// What the image lane read beside the other lookups.
#[derive(Default)]
struct ImagesAhead {
    digests: Digests,
    sboms: SbomReads,
}

impl ImagesAhead {
    fn extend(&mut self, other: Self) {
        self.digests.extend(other.digests);
        self.sboms.0.extend(other.sboms.0);
        self.sboms.1.extend(other.sboms.1);
    }
}

/// `catalogs` as the batch shares them.
fn shared(catalogs: Catalogs) -> impl Iterator<Item = (LookupKey, SharedCatalog)> {
    catalogs
        .into_iter()
        .map(|(key, result)| (key, result.map(Arc::new)))
}

/// Independent ref or image digest reads run this many at once; the per-host
/// governors do the real limiting.
pub(super) const DIGEST_FAN_OUT: usize = 100;
/// SBOM reads are heavier than a digest's; fewer run at once.
const SBOM_FAN_OUT: usize = 16;

/// What discovery produced before any repository is read.
pub(super) struct Discovery {
    repos: BTreeSet<String>,
    overrides: BTreeMap<String, Config>,
    /// Hash of the lookup inputs the hints are scoped by.
    inputs_hash: String,
    /// The credential scope the hints are scoped by.
    credential_scope: String,
    pub(super) hint: LookupHint,
    /// Each repository's stored hint as read, so an unchanged one is not
    /// written again.
    known: BTreeMap<String, LookupHint>,
}

impl Discovery {
    /// The scope `repository`'s lookup hint is stored under.
    fn hint_scope(&self, repository: &str) -> LookupHintScope {
        LookupHintScope {
            repository: repository.into(),
            inputs_hash: self.inputs_hash.clone(),
            schema_hash: schema_hash(),
            credential_scope: self.credential_scope.clone(),
        }
    }
}

/// Digests read for each key: a git ref's commit or an image tag's digest.
pub(super) type Digests = BTreeMap<DigestKey, std::result::Result<String, Failure>>;

/// What the hinted digest prefetch read.
pub(super) struct Prefetched {
    /// Hinted ref and mutable tag digests.
    pub(super) digests: Digests,
    /// Hinted image tag digests.
    pub(super) image_digests: Digests,
    /// How long the prefetch took, in microseconds.
    micros: u64,
    /// When it ended.
    ended: Instant,
}

/// The hinted digest prefetch, started beside the scan and driven by it, so
/// it keeps running while the lookup's first stages start; the fetch stage
/// awaits it before the reads that use its answers.
pub(super) type Prefetch<'a> = std::pin::Pin<
    Box<
        futures_util::future::MaybeDone<
            std::pin::Pin<Box<dyn std::future::Future<Output = Prefetched> + Send + 'a>>,
        >,
    >,
>;

/// `work`'s output, with `prefetch` polled beside it so its requests keep
/// moving; the prefetch is not waited for. `work` is the critical path, so
/// it is polled first on every wakeup: its cache reads and governor waits
/// queue ahead of the prefetch's.
async fn beside<F: std::future::Future>(prefetch: &mut Prefetch<'_>, work: F) -> F::Output {
    tokio::pin!(work);
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(output) = work.as_mut().poll(cx) {
            return std::task::Poll::Ready(output);
        }
        let _ = prefetch.as_mut().poll(cx);
        std::task::Poll::Pending
    })
    .await
}

/// What the scan stage produced.
pub(super) struct Scanned<'a> {
    pub work: Vec<Work>,
    pub extraction: u64,
    /// The prefetch, possibly still in flight.
    pub prefetch: Prefetch<'a>,
}

/// The digest keys a run's resolution wanted, for the next run's prefetch
/// hint.
pub(super) struct Wanted {
    /// Mutable GitHub tags, resolved through the batched tag read.
    pub(super) tags: BTreeSet<DigestKey>,
    /// Image tags, resolved through the registry.
    pub(super) images: BTreeSet<DigestKey>,
}

/// What the post-scan stages produced: the finished work, the counts the
/// run's stats read from its lookups and each stage's microseconds.
pub(super) struct LookupTail {
    /// How many catalogs the run looked up.
    pub catalogs: u64,
    /// How many of them came from a stored view.
    pub reused: u64,
    pub work: Vec<Work>,
    pub lookup: u64,
    pub digest: u64,
    pub image: u64,
    pub policy: u64,
}

/// What the plan stage decided the batch must fetch.
#[derive(Default)]
pub(super) struct Plan {
    keys: BTreeSet<LookupKey>,
    waits: BTreeMap<LookupKey, u32>,
    forced: BTreeSet<LookupKey>,
    /// Mutable action refs whose current commit is read up front, and
    /// whether a manual retry revalidates each.
    current_refs: BTreeMap<DigestKey, bool>,
    /// The lookup hint of each repository with an evaluator; a complete
    /// one's replaces its stored hint once the run's mutable tags are known.
    hints: Vec<RepoHint>,
    /// OSV queries to ask, and whether a manual retry revalidates each.
    advisories: BTreeMap<patchula_datasource::AdvisoryQuery, bool>,
    /// The versions each catalog's lookup describes.
    candidates: CatalogCandidates,
}

/// One repository's lookup hint as the plan computed it: the single record
/// of what the repository's run reads, from which both the next run's
/// prefetch hint and the server's input rows are built. Every repository
/// with an evaluator has one, so every read a run sends is some
/// repository's; only a complete one's is saved or settled.
pub(super) struct RepoHint {
    pub(super) repository: String,
    /// The repository was complete when the plan was made; only then is
    /// its hint saved.
    complete: bool,
    scope: LookupHintScope,
    /// The catalogs and current refs the plan named.
    hint: LookupHint,
    /// The packages the repository names, which own its digest keys.
    pub(super) packages: BTreeSet<String>,
    /// The hint stored before the run.
    known: Option<LookupHint>,
    /// The OSV queries the repository's dependencies and lockfile packages
    /// asked.
    pub(super) advisories: BTreeSet<patchula_datasource::AdvisoryQuery>,
}
impl RepoHint {
    /// The hint saved for the next run: the plan's catalogs and current
    /// refs, with the mutable tag and image keys this run's resolution
    /// wanted for the repository's packages.
    pub(super) fn resolved(&self, wanted: &Wanted) -> LookupHint {
        let mut hint = self.hint.clone();
        hint.tags = self.own(&wanted.tags);
        hint.images = self.own(&wanted.images);
        hint
    }
    /// The keys of `keys` whose package the repository names.
    pub(super) fn own(&self, keys: &BTreeSet<DigestKey>) -> BTreeSet<DigestKey> {
        keys.iter()
            .filter(|(package, _)| self.packages.contains(package))
            .cloned()
            .collect()
    }
}

/// The digest keys policy evaluation wants resolved, and whether a manual
/// retry revalidates each.
#[derive(Default)]
pub(super) struct EvalKeys {
    /// Action and image references, keyed by package and reference.
    digests: BTreeMap<DigestKey, bool>,
    images: BTreeMap<DigestKey, bool>,
}

/// Record `key` flagged `revalidate`, keeping the flag once any contributor
/// asked for it.
fn flagged<V: Ord>(map: &mut BTreeMap<V, bool>, key: V, revalidate: bool) {
    map.entry(key)
        .and_modify(|flag| *flag |= revalidate)
        .or_insert(revalidate);
}

/// The advisory IDs one digest's SBOMs list, per the batch OSV listing.
fn listed_ids(
    sboms: &ImageSboms,
    listing: &patchula_datasource::AdvisoryListing,
    package: &str,
    digest: &str,
    platform: &str,
) -> BTreeSet<String> {
    let key = (package.to_owned(), digest.to_owned(), platform.to_owned());
    match sboms.get(&key) {
        Some(Ok(patchula_datasource::ImageSbom::Found(sbom))) => sbom
            .queries()
            .iter()
            .filter_map(|q| listing.get(q))
            .flatten()
            .map(|(id, _)| id.clone())
            .collect(),
        _ => BTreeSet::new(),
    }
}

/// The versions each catalog key's lookup describes: what every evaluated
/// dependency that reads it needs (see `Evaluator::candidates`), widened
/// together. A key no such dependency reads is absent, and its lookup
/// describes every version.
pub(crate) fn catalog_candidates(work: &[Work]) -> CatalogCandidates {
    let mut candidates = CatalogCandidates::new();
    for repo in work {
        let Some(eval) = &repo.evaluator else {
            continue;
        };
        for dep in &repo.dependencies {
            // Only a dependency that reads its catalog has a key.
            let Some(key) = &dep.needs.catalog_key else {
                continue;
            };
            let wanted = eval.candidates(&dep.dependency);
            match candidates.get_mut(key) {
                Some(described) => described.widen(&wanted),
                None => {
                    candidates.insert(key.clone(), wanted);
                }
            }
        }
    }
    candidates
}

/// For each scoped mise key, the first repository (in batch order) whose
/// dependency asked for it: the repository its token is minted for.
pub(crate) fn mise_vias(work: &[Work]) -> MiseVias {
    let mut vias = MiseVias::new();
    for repo in work {
        for dep in &repo.dependencies {
            if let Some(key) = &dep.needs.catalog_key
                && key.2 != MiseAccess::Run
                && let Some(via) = Engine::mise_repository(repo)
            {
                vias.entry(key.clone()).or_insert(via);
            }
        }
    }
    vias
}

impl Engine {
    /// Stage: discovery — the repositories to scan, their config overrides,
    /// and the hashes the lookup hints are scoped by.
    pub(super) async fn discover(&self, options: &Options) -> Result<Discovery> {
        let repos: BTreeSet<String> = if let Some(dir) = &options.local {
            BTreeSet::from([local_name(dir)])
        } else if options.repositories.is_empty() {
            self.progress.stage(Stage::Discovery, 0);
            self.repositories().await?.into_iter().collect()
        } else {
            options.repositories.iter().cloned().collect()
        };
        for repo in &repos {
            validate_repo(repo)?;
        }
        let overrides = overrides::load(options.config_dir.as_deref(), &repos)?;
        // Hints overlap mutable digest reads with the repository head read.
        // Catalogs wait for current policy, age-cache and checkbox decisions.
        let inputs_hash = patchula_manager::hash(&serde_json::to_vec(&(
            &options.config,
            &overrides,
            self.versions_host_override,
        ))?);
        let mut discovery = Discovery {
            repos,
            overrides,
            inputs_hash,
            credential_scope: self.github.credential_scope().to_owned(),
            hint: LookupHint::default(),
            known: BTreeMap::new(),
        };
        for repo in &discovery.repos {
            if let Some(stored) = self
                .cache
                .state::<LookupHint>(&discovery.hint_scope(repo))
                .await?
            {
                discovery
                    .hint
                    .catalogs
                    .extend(stored.catalogs.iter().cloned());
                discovery
                    .hint
                    .digests
                    .extend(stored.digests.iter().cloned());
                discovery.hint.tags.extend(stored.tags.iter().cloned());
                discovery.hint.images.extend(stored.images.iter().cloned());
                discovery.known.insert(repo.clone(), stored);
            }
        }
        Ok(discovery)
    }

    /// The hinted digest reads a scan overlaps: the refs the last runs
    /// recorded, the mutable tags they tracked, and the image tags they
    /// resolved, as ref and image digests. A quiet sweep's lookup prefetches
    /// exactly these beside its stages. Its GitHub reads are speculative:
    /// they leave GitHub request slots free, so a scan's head check starts
    /// beside them instead of queueing behind them.
    pub(super) fn prefetch<'a>(
        &'a self,
        discovery: &'a Discovery,
        sent: &'a Mutex<SentImages>,
    ) -> Prefetch<'a> {
        Box::pin(futures_util::future::maybe_done(Box::pin(async move {
            let started = Instant::now();
            let _phase = PhaseTrace::new("lookup.prefetch");
            let (digests, image_digests) =
                patchula_github::speculative(self.prefetch_digests(discovery, sent)).await;
            Prefetched {
                digests,
                image_digests,
                micros: micros(started),
                ended: Instant::now(),
            }
        })))
    }

    async fn prefetch_digests(
        &self,
        discovery: &Discovery,
        sent: &Mutex<SentImages>,
    ) -> (Digests, Digests) {
        let hint = &discovery.hint;
        let hint_refs: BTreeSet<DigestKey> = hint.digests.union(&hint.tags).cloned().collect();
        let hint_images = hint.images.iter().map(|key| (key.clone(), false)).collect();
        // A stale prefetched image hint dropped later is still recorded as sent
        // conservatively for this run; `save_lookup_hints` narrows the next one.
        tokio::join!(
            self.sources.fresh_tag_digests(&hint_refs),
            self.image_digests(hint_images, &self.sources, false, sent),
        )
    }

    /// Stage: scan — read every repository's config and files; hinted digests
    /// prefetch alongside and may still be in flight when the scan returns.
    /// `texts` keeps the dependency files' texts a run plans from.
    pub(super) async fn scan_all<'a>(
        &'a self,
        discovery: &'a Discovery,
        options: &Options,
        read_controls: bool,
        texts: bool,
        sent: &'a Mutex<SentImages>,
    ) -> Result<Scanned<'a>> {
        self.progress
            .stage(Stage::Extraction, discovery.repos.len());
        let override_config = options.config.as_ref();
        let repos = &discovery.repos;
        let overrides = &discovery.overrides;
        let scans = async {
            let started = Instant::now();
            let _phase = PhaseTrace::new("extraction");
            let local = options.local.as_deref();
            let work: Vec<_> = stream::iter(repos.iter().cloned())
                .map(|repo| async move {
                    let (scanned, early) = match local {
                        Some(dir) => (
                            self.scan_local(dir, &repo, override_config)
                                .await
                                .map(|work| Work {
                                    local: true,
                                    ..work
                                }),
                            None,
                        ),
                        None => {
                            // A server run reads the inventory first and
                            // scans at the head it answered, so the scan
                            // sends no head request and the two never
                            // disagree. It walks under the branch prefix an
                            // override declares, else the last receipted
                            // run's, else the bundled default; a scanned
                            // config naming another reads it again below.
                            // A repository whose last full run found no
                            // config reads no inventory and scans with its
                            // own head check: a scan that finds one reads
                            // the inventory after. So does a scan whose
                            // inventory failed, which leaves a config-less
                            // repository's answer to the scan alone.
                            let config = overrides.get(&repo).or(override_config);
                            let ahead = if read_controls
                                && (config.is_some()
                                    || !self.settled_unconfigured(&repo).await.unwrap_or(false))
                            {
                                patchula_http::site::scope(
                                    "inventory",
                                    patchula_update::Inventory::read_ahead(
                                        &self.github,
                                        &self.cache,
                                        &repo,
                                        config.map(|config| config.prs.branch.as_str()),
                                    ),
                                )
                                .await
                                .ok()
                            } else {
                                None
                            };
                            match ahead {
                                Some((inventory, prefix)) => {
                                    let scanned = match crate::ScanHead::of(&inventory) {
                                        Ok(head) => {
                                            patchula_http::site::scope(
                                                "scan",
                                                self.scan_at(&repo, config, head, texts),
                                            )
                                            .await
                                        }
                                        Err(error) => Err(error),
                                    };
                                    (scanned, Some((inventory, prefix)))
                                }
                                None => (
                                    patchula_http::site::scope(
                                        "scan",
                                        self.scan(&repo, config, texts),
                                    )
                                    .await,
                                    None,
                                ),
                            }
                        }
                    };
                    let mut work = match scanned {
                        Ok(work) => work,
                        Err(error) => Work::empty(
                            repo_report(&repo, Status::Error, Some(error.to_string())),
                            None,
                        ),
                    };
                    if read_controls
                        && work.report.status == Status::Complete
                        && let Some(config) = &work.config
                    {
                        // The inventory read ahead stands when it was read
                        // for the scanned config's prefix; anything else
                        // reads it again, anchored at the scanned head.
                        let read = match early {
                            Some((inventory, prefix)) if prefix == config.prs.branch => {
                                Ok(inventory)
                            }
                            _ => {
                                patchula_http::site::scope(
                                    "inventory",
                                    patchula_update::Inventory::read(
                                        &self.github,
                                        &self.cache,
                                        &work.report,
                                        config,
                                    ),
                                )
                                .await
                            }
                        };
                        match read {
                            Ok(inventory) => {
                                // A read again after the scan may see the
                                // repository made private since the one the
                                // scan took its head from: private from
                                // either read stands, so the record withholds.
                                work.private = match (work.private, inventory.private) {
                                    (Some(true), _) | (_, Some(true)) => Some(true),
                                    (_, Some(private)) => Some(private),
                                    (private, None) => private,
                                };
                                match patchula_update::dashboard::Controls::read(
                                    &inventory,
                                    &repo,
                                    config.prs.dashboard,
                                ) {
                                    Ok(mut controls) => {
                                        controls.age_permits.extend(
                                            patchula_update::dashboard::load_permits(
                                                &self.cache,
                                                &repo,
                                                &inventory.actor,
                                            )
                                            .await?,
                                        );
                                        work.controls = controls;
                                        work.inventory = Some(inventory);
                                    }
                                    Err(error) => {
                                        failed(&mut work.report, error.into());
                                    }
                                }
                            }
                            Err(error) => {
                                failed(&mut work.report, error.into());
                            }
                        }
                    }
                    self.progress.advance(1);
                    Ok::<_, Error>(work)
                })
                .buffer_unordered(self.concurrency)
                .collect()
                .await;
            (
                work.into_iter().collect::<Result<Vec<_>>>(),
                micros(started),
            )
        };
        // The prefetch is polled beside the scans but not waited for: what
        // the plan asks next (the OSV batch) needs only the extraction.
        let mut prefetch = self.prefetch(discovery, sent);
        let (work, extraction) = beside(&mut prefetch, scans).await;
        Ok(Scanned {
            work: work?,
            extraction,
            prefetch,
        })
    }

    /// The stages after a scan — plan, fetch, evaluate, resolve digests,
    /// read images and assemble the report — shared by a run's scanned work
    /// and a quiet sweep's cached work. `record` builds each repository's
    /// inputs, which only a server run settles.
    pub(super) async fn lookup_tail(
        &self,
        discovery: &Discovery,
        scanned: Scanned<'_>,
        now: DateTime<Utc>,
        sent: &Mutex<SentImages>,
        record: bool,
        plans: bool,
    ) -> Result<LookupTail> {
        let mut work = scanned.work;
        let mut prefetch = scanned.prefetch;
        work.sort_by(|a, b| a.report.repository.cmp(&b.report.repository));
        let mut lookups = Lookups::default();
        let phase = PhaseTrace::new("lookup");
        let started = Instant::now();
        let plan = beside(&mut prefetch, self.plan_lookups(&mut work, discovery)).await?;
        // Every pinned image's current digest is read whatever the lookup
        // finds, so those SBOM reads run beside the lookup and digest
        // stages; the image stage reads only what they leave.
        let current_reads = current_sbom_reads(&work);
        let current_sboms = self.read_sboms(current_reads.clone(), sent);
        let stages = async {
            let (prefetched, ahead) = self
                .fetch_lookups(&plan, prefetch, &mut work, &mut lookups, now, sent)
                .await?;
            {
                let _phase = PhaseTrace::new("lookup.dates");
                let Lookups {
                    catalogs,
                    advisories,
                    settled,
                    ..
                } = &mut lookups;
                self.settle_dates(&work, catalogs, advisories, settled, now)
                    .await?;
            }
            // The prefetch's own time plus the lookup work after both it and
            // the scan ended; the OSV batch may overlap the prefetch.
            let lookup = prefetched.micros
                + micros(if prefetched.ended > started {
                    prefetched.ended
                } else {
                    started
                });
            drop(phase);
            let phase = PhaseTrace::new("policy.evaluate");
            let (eval_keys, proposal_cpu_time) =
                self.evaluate_lookups(&mut work, &lookups, now).await?;
            drop(phase);
            let started = Instant::now();
            let phase = PhaseTrace::new("digest");
            let wanted = self
                .resolve_digests(eval_keys, &mut lookups, &plan.waits, sent)
                .await?;
            let digest = micros(started);
            drop(phase);
            Ok::<_, Error>((lookup, proposal_cpu_time, wanted, digest, ahead))
        };
        let ((lookup, proposal_cpu_time, wanted, digest, ahead), current_sboms) =
            tokio::try_join!(stages, async { Ok::<_, Error>(current_sboms.await) })?;
        self.save_lookup_hints(&plan, &wanted).await?;
        let started = Instant::now();
        let phase = PhaseTrace::new("image");
        let (mut reads, mut sboms) = ahead;
        reads.extend(current_reads);
        sboms.extend(current_sboms);
        self.read_images(&work, &mut lookups, (reads, sboms), sent)
            .await?;
        let image = micros(started);
        drop(phase);
        // The catalogs that came from a stored view and could feed a version
        // change in the write path, shared across the batch so each is hashed
        // at most once and every other catalog drops with `lookups`. Only a
        // run (`plans`) writes, so a lookup keeps none of them.
        let mut evaluated: BTreeMap<&LookupKey, Arc<super::write::Evaluated>> = BTreeMap::new();
        for repo in &mut work {
            if plans {
                let mut reused = BTreeMap::new();
                for key in repo
                    .dependencies
                    .iter()
                    .filter(|dep| {
                        dep.evaluation
                            .updates
                            .iter()
                            .any(|p| p.new_version.is_some())
                            || !dep.evaluation.held_back.is_empty()
                    })
                    .filter_map(|dep| dep.needs.catalog_key.as_ref())
                {
                    if !lookups.evidence.get(key).is_some_and(|e| e.reused) {
                        continue;
                    }
                    let Some((key, Ok(catalog))) = lookups.catalogs.get_key_value(key) else {
                        continue;
                    };
                    let entry = evaluated
                        .entry(key)
                        .or_insert_with(|| Arc::new(super::write::Evaluated::new(catalog.clone())));
                    reused.insert(key.clone(), entry.clone());
                }
                repo.reused = reused;
            }
            // A forced catalog read fresh has this run's evidence; a quota
            // fallback leaves none, and the catalog stays forced.
            repo.forced_read = !repo.forced_catalogs.is_empty()
                && repo
                    .dependencies
                    .iter()
                    .filter_map(|dep| dep.needs.catalog_key.as_ref())
                    .filter(|key| {
                        repo.forced_catalogs
                            .contains(&crate::inputs::catalog_key(key))
                    })
                    .all(|key| lookups.evidence.get(key).is_some_and(|e| !e.reused));
        }
        // Test builds always build them, for the completeness guard.
        if record || cfg!(feature = "testing") {
            let sent = sent.lock().expect("sent packages").clone();
            let mut inputs = self.run_inputs(&plan.hints, &work, &lookups, &sent, now);
            for work in &mut work {
                work.inputs = inputs.remove(&work.report.repository);
            }
        }
        let started = Instant::now();
        let _phase = PhaseTrace::new("policy.report");
        self.assemble_reports(&mut work, &lookups, sent, now).await;
        let catalogs = lookups.catalogs.len() as u64;
        let reused = lookups.evidence.values().filter(|e| e.reused).count() as u64;
        // Nothing after the reports reads a catalog.
        drop(lookups);
        // Runs save their controls from the plans they actually build.
        if !plans {
            for repo in &work {
                self.save_lookup_controls(repo).await?;
            }
        }
        let policy = proposal_cpu_time + micros(started);
        Ok(LookupTail {
            catalogs,
            reused,
            work,
            lookup,
            digest,
            image,
            policy,
        })
    }

    /// What the batch fetches and checks for `dep`, decided once its
    /// evaluator exists. `retried` marks a manual retry this run.
    pub(super) fn needs(&self, repo: &Work, dep: &Dependency, retried: bool) -> Needs {
        let config = repo.config.as_ref();
        // The query is kept even without an evaluator: another repository's
        // dependency may have fetched what they share. A catalog is not: a
        // dependency without an evaluator reads none.
        let advisory = patchula_lookup::advisory_query(dep);
        let Some(eval) = &repo.evaluator else {
            return Needs {
                advisory,
                revalidate: retried,
                ..Needs::default()
            };
        };
        let ignored = eval.ignored(dep);
        let versions = eval.needs_lookup(dep);
        let forge = eval.needs_forge_catalog(dep);
        let digest_policy = eval.digest_policy_applies(dep);
        let current_ref = (dep.proposing().pin.commit
            && matches!(dep.source, Source::GithubTags | Source::GithubReleases)
            && !patchula_lookup::unnamed_pin(dep)
            && digest_policy
            && !versions)
            .then(|| {
                (
                    dep.package.clone(),
                    dep.resolved.as_deref().unwrap_or(&dep.current).to_owned(),
                )
            });
        let image = matches!(dep.source, Source::Docker | Source::Oci);
        // Only a dependency that reads its catalog has a key, so one that
        // needs no lookup never borrows a catalog a batch-mate loaded. A
        // vulnerable dependency gets its key once its fix is sought.
        let catalog_key = (!ignored && (versions || forge)).then(|| self.catalog_key(repo, dep));
        Needs {
            // A rule error reuses no catalog (a wait of 0 fetches fresh),
            // and the dependency's evaluation reports the error as its
            // lookup failure.
            wait_hours: if versions || forge {
                eval.catalog_wait_hours(dep).unwrap_or(0)
            } else {
                0
            },
            catalog_key,
            versions,
            forge,
            advisory,
            current_ref,
            digest_policy,
            ignored,
            image,
            sboms: image
                && !ignored
                && dep.digest.is_some()
                && self.advisories
                && config
                    .is_some_and(|config| config.security.advisories && config.security.images),
            revalidate: retried,
        }
    }

    /// The OSV query `needs`' advisories are fetched under this run: the
    /// repository's settings must allow advisory lookups and policy must not
    /// ignore the dependency. The raw query stays on `needs` either way,
    /// since a batch-shared result may still be read for it.
    fn advisory_fetch<'a>(
        &self,
        repo: &Work,
        needs: &'a Needs,
    ) -> Option<&'a patchula_datasource::AdvisoryQuery> {
        if self.advisories
            && repo.evaluator.is_some()
            && repo
                .config
                .as_ref()
                .is_some_and(|config| config.security.advisories)
            && !needs.ignored
        {
            needs.advisory.as_ref()
        } else {
            None
        }
    }

    /// Stage: plan — each repository's evaluator, each dependency's needs,
    /// the fetch key sets, and this run's lookup hints.
    pub(super) async fn plan_lookups(
        &self,
        work: &mut [Work],
        discovery: &Discovery,
    ) -> Result<Plan> {
        let mut plan = Plan::default();
        for repo in work.iter_mut() {
            let retried = self.retried(repo).await?;
            repo.forced_catalogs = self.changed_catalogs(&repo.report.repository).await?;
            // As does one after a registry announced a publish of the
            // catalog's package, until a run observes it after the event.
            if let Some(watch) = self.watch {
                repo.forced_catalogs.extend(
                    self.cache
                        .unobserved(watch.installation, repo.report.repository.clone())
                        .await?,
                );
            }
            repo.evaluator = repo
                .config
                .as_ref()
                .map(|config| {
                    patchula_update::repository_evaluator(
                        config,
                        &repo.snapshot,
                        repo.dependencies.iter().map(|d| &d.dependency).collect(),
                    )
                })
                .transpose()
                .map_err(Error::Invalid)?;
            let needs: Vec<Needs> = repo
                .dependencies
                .iter()
                .enumerate()
                .map(|(i, dep)| self.needs(repo, &dep.dependency, retried[i]))
                .collect();
            for (dep, needs) in repo.dependencies.iter_mut().zip(needs) {
                dep.needs = needs;
            }
        }
        // Catalog reads wait for authoritative policy and checkbox state. Only
        // digest hints are speculative, so a warm cache hit sends no list read.
        let mut asked = Vec::with_capacity(work.len());
        for repo in work.iter() {
            let mut queries = BTreeSet::new();
            for dep in &repo.dependencies {
                if let Some(key) = &dep.needs.catalog_key {
                    // A retry re-reads the dependency's catalog, as does
                    // a run after a pre-write re-read found it changed.
                    if dep.needs.revalidate
                        || repo
                            .forced_catalogs
                            .contains(&crate::inputs::catalog_key(key))
                    {
                        plan.forced.insert(key.clone());
                    }
                    plan.keys.insert(key.clone());
                    let hours = dep.needs.wait_hours;
                    plan.waits
                        .entry(key.clone())
                        .and_modify(|wait| *wait = (*wait).min(hours))
                        .or_insert(hours);
                }
                if let Some(query) = self.advisory_fetch(repo, &dep.needs) {
                    flagged(&mut plan.advisories, query.clone(), dep.needs.revalidate);
                    queries.insert(query.clone());
                }
                if let Some(reference) = &dep.needs.current_ref {
                    flagged(
                        &mut plan.current_refs,
                        reference.clone(),
                        dep.needs.revalidate,
                    );
                }
            }
            if repo.evaluator.is_some() {
                for locked in &repo.locked {
                    let dep = locked.dependency();
                    let needs = self.needs(repo, &dep, false);
                    if let Some(query) = self.advisory_fetch(repo, &needs) {
                        flagged(&mut plan.advisories, query.clone(), false);
                        queries.insert(query.clone());
                    }
                }
            }
            asked.push(queries);
        }
        plan.candidates = catalog_candidates(work);
        // Replace per-repository hints only after successful extraction; the
        // mutable tags join them after digest resolution names the set.
        for (repo, advisories) in work.iter().zip(asked) {
            if repo.evaluator.is_some() {
                let catalogs = repo
                    .dependencies
                    .iter()
                    .filter_map(|dep| dep.needs.catalog_key.clone())
                    .collect();
                let digests = plan
                    .current_refs
                    .keys()
                    .filter(|(package, _)| {
                        repo.dependencies.iter().any(|dep| &dep.package == package)
                    })
                    .cloned()
                    .collect();
                let scope = discovery.hint_scope(&repo.report.repository);
                let packages = repo
                    .dependencies
                    .iter()
                    .map(|dep| dep.package.clone())
                    .collect();
                plan.hints.push(RepoHint {
                    repository: repo.report.repository.clone(),
                    complete: repo.report.status == Status::Complete,
                    scope,
                    hint: LookupHint {
                        catalogs,
                        digests,
                        tags: BTreeSet::new(),
                        images: BTreeSet::new(),
                    },
                    packages,
                    known: discovery.known.get(&repo.report.repository).cloned(),
                    advisories,
                });
            }
        }
        Ok(plan)
    }

    /// Write the hints `plan_lookups` computed, with the mutable tag and
    /// image keys `resolve_digests` returned. Hints are replaced after a
    /// successful run's resolution, so a hint that outlives its run names
    /// only what a later run still wants.
    pub(super) async fn save_lookup_hints(&self, plan: &Plan, wanted: &Wanted) -> Result<()> {
        for repo in plan.hints.iter().filter(|repo| repo.complete) {
            let hint = repo.resolved(wanted);
            // An unchanged hint is not rewritten: each write is a writer
            // round trip and flushes the access-touch set.
            if repo.known.as_ref() != Some(&hint) {
                self.cache.set_state(&repo.scope, &hint).await?;
            }
        }
        Ok(())
    }

    /// Stage: fetch — OSV advisories and aged catalogs beside the rest of
    /// the prefetch, and current-ref digests once it ends; then the
    /// vulnerable catalog refetch and lockfile promotions a vulnerable
    /// package earns. Go modules and images each have a lane of their own
    /// beside the other catalogs, which goes on to the reads its listings
    /// ask for next, a module's release dates and an image's digests and
    /// SBOMs, while slower sources still answer. Returns what the prefetch
    /// read and how long it took, and the SBOMs the image lane read.
    pub(super) async fn fetch_lookups(
        &self,
        plan: &Plan,
        mut prefetch: Prefetch<'_>,
        work: &mut [Work],
        lookups: &mut Lookups,
        now: DateTime<Utc>,
        sent: &Mutex<SentImages>,
    ) -> Result<(Prefetched, SbomReads)> {
        let mut plain_queries = BTreeSet::new();
        let mut fresh_queries = BTreeSet::new();
        for (query, revalidate) in &plan.advisories {
            if *revalidate {
                fresh_queries.insert(query.clone());
            } else {
                plain_queries.insert(query.clone());
            }
        }
        crate::inputs::read(|reads| {
            reads.advisories.extend(plan.advisories.keys().cloned());
        });
        let osv_scope = self.input_scope();
        let osv_public = |sent: &patchula_http::Sent| self.public_read(sent);
        let osv = &patchula_datasource::OsvAccess {
            public: &osv_public,
            scope: &osv_scope,
        };
        // Boxed: the batch's future is large, and tracking it would
        // otherwise sit inline in every caller's future. The listing is
        // kept beside the records: a run's advisory inputs hash it, as the
        // poller's reads do.
        let advisories = Box::pin(patchula_http::tracked(async {
            let fresh = self.sources.revalidating();
            let (plain, revalidated) = tokio::join!(
                self.sources.advisory_listing(&plain_queries, osv),
                fresh.advisory_listing(&fresh_queries, osv),
            );
            let ((plain, mut observed), (revalidated, revalidated_at)) = (plain?, revalidated?);
            let (mut records, revalidated_records) = tokio::try_join!(
                self.sources.advisory_records(&plain, osv, |_| true),
                fresh.advisory_records(&revalidated, osv, |_| true),
            )?;
            records.extend(revalidated_records);
            let mut listing = plain;
            listing.extend(revalidated);
            observed.extend(revalidated_at);
            Ok::<_, patchula_datasource::Error>((records, listing, observed))
        }));
        let vias = mise_vias(work);
        // The OSV batch and catalog aging need only the plan, so they go out
        // beside the prefetch; the current-ref reads wait for the prefetch,
        // whose answers they reuse. Refs the prefetch answered count as done
        // in the stage's total.
        self.progress
            .stage(Stage::Lookup, plan.keys.len() + plan.current_refs.len());
        let (modules, others): (BTreeSet<_>, BTreeSet<_>) = plan
            .keys
            .iter()
            .cloned()
            .partition(|(_, id, _)| id.source == Source::Go);
        let (images, others): (BTreeSet<_>, BTreeSet<_>) = others
            .into_iter()
            .partition(|(_, id, _)| matches!(id.source, Source::Docker | Source::Oci));
        let age = |keys| {
            self.age_catalogs(
                keys,
                &plan.waits,
                &plan.forced,
                &vias,
                &plan.candidates,
                now,
                true,
            )
        };
        let dependents: &[Work] = work;
        // The image tags the prefetch answered.
        let hinted = tokio::sync::SetOnce::new();
        let modules = async {
            let mut aged = age(modules).await?;
            let catalogs: SharedCatalogs = shared(std::mem::take(&mut aged.catalogs)).collect();
            // Without waiting for OSV: few modules are vulnerable, and what
            // else their fixes read is settled after the join.
            let (unlisted, mut settled) = (FoundAdvisories::new(), Settled::default());
            self.settle_dates(dependents, &catalogs, &unlisted, &mut settled, now)
                .await?;
            Ok::<_, Error>((aged, catalogs, settled))
        };
        let images = self.read_images_ahead(dependents, images, age, &hinted, now, sent);
        let reads = async {
            let refs = async {
                prefetch.as_mut().await;
                let prefetched = prefetch
                    .as_mut()
                    .take_output()
                    .expect("the prefetch is awaited once");
                let _ = hinted.set(prefetched.image_digests.keys().cloned().collect());
                // Hints may refer to dependencies removed by the new
                // commit/config. A ref under a manual retry is read again
                // even when a hint has it.
                let current_refs: BTreeSet<DigestKey> = plan
                    .current_refs
                    .iter()
                    .filter(|(key, revalidate)| {
                        **revalidate || !prefetched.digests.contains_key(*key)
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                let refs = self.ref_digests(&current_refs).await;
                self.progress.advance(plan.current_refs.len());
                (prefetched, refs)
            };
            // Boxed: each lane's future is large.
            tokio::join!(
                Box::pin(age(others)),
                Box::pin(modules),
                Box::pin(images),
                refs,
            )
        };
        let ((others, modules, images, (mut prefetched, refs)), (advisories, mut asked)) =
            tokio::join!(reads, advisories);
        // A listing answered from state was still read from OSV's URLs.
        // The same rule `osv` stored the rows by: a public input's rows are
        // public, since a credential or a covered URL scoped them too.
        asked.urls.extend(patchula_datasource::advisory_urls());
        lookups.advisories_public = self.public_read(&asked);
        lookups.digests = std::mem::take(&mut prefetched.digests);
        lookups.image_digests = std::mem::take(&mut prefetched.image_digests);
        lookups.advisories = match advisories {
            Ok((records, listing, observed)) => {
                lookups.advisory_listing = listing;
                lookups.advisory_observed = observed;
                Ok(records)
            }
            Err(error) => Err(error),
        }
        .unwrap_or_else(|error| {
            lookups.advisories_failed = true;
            for repo in work.iter_mut() {
                if repo.evaluator.is_some()
                    && repo.dependencies.iter().any(|dep| {
                        !dep.needs.ignored
                            && dep
                                .needs
                                .advisory
                                .as_ref()
                                .is_some_and(|q| plan.advisories.contains_key(q))
                    })
                {
                    // Security proposals can vanish for any package.
                    repo.report.warnings.push(Warning::new(
                        Scope::Repository,
                        format!("advisory lookup on OSV.dev failed: {error}"),
                    ));
                }
            }
            BTreeMap::new()
        });
        let (modules, module_catalogs, settled) = modules?;
        let (images, ahead) = images?;
        for aged in [others?, modules].into_iter().chain(images) {
            lookups.catalogs.extend(shared(aged.catalogs));
            lookups.evidence.extend(aged.evidence);
            lookups.credentialed.extend(aged.credentialed);
            lookups.public.extend(aged.public);
            lookups.observed.extend(aged.observed);
        }
        lookups.catalogs.extend(module_catalogs);
        lookups.settled = settled;
        lookups.digests.extend(refs);
        lookups.image_digests.extend(ahead.digests);
        // A lockfile-only package joins the dependencies once it is vulnerable.
        for repo in work.iter_mut() {
            if repo.evaluator.is_none() {
                continue;
            }
            let vulnerable: Vec<(Dependency, Vec<String>)> = repo
                .locked
                .iter()
                .map(|locked| (locked.dependency(), locked.via.clone()))
                .filter(|(dep, _)| {
                    patchula_lookup::advisory_query(dep)
                        .and_then(|q| lookups.advisories.get(&q))
                        .is_some_and(|found| !found.is_empty())
                })
                .collect();
            for (dependency, via) in vulnerable {
                let needs = self.needs(repo, &dependency, false);
                repo.dependencies.push(Dep {
                    dependency,
                    needs,
                    evaluation: Evaluation::default(),
                    via,
                    sboms_fixed: false,
                });
            }
        }
        // Boxed: its future is large.
        Box::pin(self.read_repository_advisories(work, lookups, sent)).await;
        // A vulnerable dependency's fix may be newer than a catalog reused
        // under its release-age wait, so those catalogs are read again. So is a
        // forge action's: its tags may have moved, and their commits are its pins.
        // A vulnerable dependency that read no catalog earns a first read
        // when its fix may be proposed: a lockfile-only package's transitive
        // fix's publish date, which marks it inside or past the cooldown, only
        // lives in its catalog, and so does a direct fix.
        let mut vulnerable = BTreeSet::new();
        for repo in work.iter_mut() {
            for i in 0..repo.dependencies.len() {
                let dep = &repo.dependencies[i];
                let advisory_found = dep
                    .needs
                    .advisory
                    .as_ref()
                    .and_then(|q| lookups.advisories.get(q))
                    .is_some_and(|found| !found.is_empty());
                // Its fix reads the catalog, so a dependency that read none
                // so far (a lockfile package, or one whose rules turn every
                // version update off while `security.apply` turns one on)
                // gets its own key and a first read.
                if dep.needs.catalog_key.is_none()
                    && advisory_found
                    && repo
                        .evaluator
                        .as_ref()
                        .is_some_and(|eval| eval.security_fix_reads_catalog(&dep.dependency))
                {
                    let key = self.catalog_key(repo, &dep.dependency);
                    repo.dependencies[i].needs.catalog_key = Some(key.clone());
                    repo.second_pass = true;
                    vulnerable.insert(key);
                    continue;
                }
                let Some(key) = &dep.needs.catalog_key else {
                    continue;
                };
                // Its fixes may read dates the module lane did not settle.
                if advisory_found {
                    lookups.settled.done.remove(key);
                }
                let live = dep.needs.forge || (dep.needs.versions && advisory_found);
                // Whether this run reused the catalog or not, the next one
                // may, and then reads it again here.
                if live {
                    let key = key.clone();
                    repo.second_pass = true;
                    if lookups.evidence.get(&key).is_some_and(|e| e.reused) {
                        vulnerable.insert(key);
                    }
                }
            }
        }
        if !vulnerable.is_empty() {
            let fresh_keys = vulnerable.clone();
            self.progress.stage(Stage::Lookup, vulnerable.len());
            // Promoted lockfile packages may name keys the first pass had not.
            let vias = mise_vias(work);
            let candidates = catalog_candidates(work);
            let aged = self
                .age_catalogs(
                    vulnerable,
                    &BTreeMap::new(),
                    &BTreeSet::new(),
                    &vias,
                    &candidates,
                    now,
                    false,
                )
                .await?;
            // The fresh reads win over the aged ones they replace.
            lookups.catalogs.extend(shared(aged.catalogs));
            lookups.evidence.extend(aged.evidence);
            lookups.credentialed.extend(aged.credentialed);
            for key in fresh_keys {
                lookups.public.remove(&key);
                lookups.settled.forget(&key);
            }
            lookups.public.extend(aged.public);
            lookups.observed.extend(aged.observed);
        }
        Ok((prefetched, ahead.sboms))
    }

    /// The image lane: the catalogs of `keys`, as `age` reads one, and
    /// beside them the digests of the tags in use. Each catalog goes on by
    /// itself to the digests of the tags its evaluations propose, and each
    /// digest that replaces a pin to its SBOMs, so a slow registry holds
    /// back only its own images. The later stages find these answers and
    /// read only what they lack: `hinted` names the tags the prefetch
    /// answered, and a dependency under a manual retry is left to them.
    async fn read_images_ahead<Fut>(
        &self,
        work: &[Work],
        keys: BTreeSet<LookupKey>,
        age: impl Fn(BTreeSet<LookupKey>) -> Fut,
        hinted: &tokio::sync::SetOnce<BTreeSet<DigestKey>>,
        now: DateTime<Utc>,
        sent: &Mutex<SentImages>,
    ) -> Result<(Vec<super::catalogs::Aged>, ImagesAhead)>
    where
        Fut: std::future::Future<Output = Result<super::catalogs::Aged>>,
    {
        // Dependencies by index: a closure over borrowed ones returning a
        // future is not general enough for the run's futures to be `Send`.
        let mut tags = BTreeMap::<DigestKey, Vec<(usize, usize)>>::new();
        let mut listings: BTreeMap<LookupKey, Vec<(usize, usize)>> =
            keys.into_iter().map(|key| (key, Vec::new())).collect();
        for (r, repo) in work.iter().enumerate() {
            if repo.evaluator.is_none() {
                continue;
            }
            for (d, dep) in repo.dependencies.iter().enumerate() {
                let needs = &dep.needs;
                if !needs.image || needs.ignored || needs.revalidate {
                    continue;
                }
                if needs.digest_policy {
                    let tag = (dep.package.clone(), dep.current.clone());
                    tags.entry(tag).or_default().push((r, d));
                }
                if let Some(users) = needs
                    .catalog_key
                    .as_ref()
                    .and_then(|key| listings.get_mut(key))
                {
                    users.push((r, d));
                }
            }
        }
        let age = &age;
        let current = stream::iter(tags)
            .map(|(tag, users)| async move {
                let users = users.into_iter().map(|at| (at, Evaluation::default()));
                self.follow_images(work, users.collect(), BTreeSet::from([tag]), hinted, sent)
                    .await
            })
            .buffer_unordered(DIGEST_FAN_OUT)
            .collect::<Vec<_>>();
        let proposed = stream::iter(listings)
            .map(|(key, users)| async move {
                let aged = age(BTreeSet::from([key.clone()])).await?;
                let Some(Ok(catalog)) = aged.catalogs.get(&key) else {
                    return Ok((aged, ImagesAhead::default()));
                };
                let mut tags = BTreeSet::new();
                let mut evaluated = Vec::with_capacity(users.len());
                for (r, d) in users {
                    let (repo, dep) = (&work[r], &work[r].dependencies[d]);
                    let eval = repo.evaluator.as_ref().expect("checked above");
                    let (first, second) =
                        evaluate_dependency(eval, dep, catalog, now, &repo.controls, None);
                    let Ok(evaluation) = second.map_or(first, |(second, _)| second) else {
                        continue;
                    };
                    tags.extend(
                        proposed_tags(eval, dep, &evaluation)
                            .map(|tag| (dep.package.clone(), tag.to_owned())),
                    );
                    evaluated.push(((r, d), evaluation));
                }
                let ahead = self
                    .follow_images(work, evaluated, tags, hinted, sent)
                    .await;
                Ok::<_, Error>((aged, ahead))
            })
            .buffer_unordered(DIGEST_FAN_OUT)
            .collect::<Vec<_>>();
        // Boxed: both are large futures.
        let (current, proposed) = tokio::join!(Box::pin(current), Box::pin(proposed));
        let mut ahead = ImagesAhead::default();
        let mut listed = Vec::with_capacity(proposed.len());
        for read in proposed {
            let (aged, read) = read?;
            listed.push(aged);
            ahead.extend(read);
        }
        current.into_iter().for_each(|read| ahead.extend(read));
        Ok((listed, ahead))
    }

    /// The digests of the image tags `tags` the prefetch did not answer, and
    /// the SBOMs of those that replace the pin of a dependency in `users`,
    /// each with its evaluation.
    async fn follow_images(
        &self,
        work: &[Work],
        users: Vec<((usize, usize), Evaluation)>,
        tags: BTreeSet<DigestKey>,
        hinted: &tokio::sync::SetOnce<BTreeSet<DigestKey>>,
        sent: &Mutex<SentImages>,
    ) -> ImagesAhead {
        let hinted = hinted.wait().await;
        let tags = tags.into_iter().filter(|tag| !hinted.contains(tag));
        let tags = tags.map(|tag| (tag, false)).collect();
        let digests = self.image_digests(tags, &self.sources, false, sent).await;
        let mut reads = BTreeMap::new();
        for ((r, d), evaluation) in &users {
            let (repo, dep) = (&work[*r], &work[*r].dependencies[*d]);
            let (Some(eval), Some(config)) = (&repo.evaluator, &repo.config) else {
                continue;
            };
            if !dep.needs.sboms {
                continue;
            }
            for digest in replacements(eval, dep, evaluation, |tag| {
                let digest = digests.get(&(dep.package.clone(), tag.to_owned()))?;
                digest.as_ref().ok()
            }) {
                for platform in &config.security.image_platforms {
                    let key = (dep.package.clone(), digest.clone(), platform.clone());
                    reads.insert(key, false);
                }
            }
        }
        let sboms = self.read_sboms(reads.clone(), sent).await;
        ImagesAhead {
            digests,
            sboms: (reads, sboms),
        }
    }

    /// Stage: settle dates — date what evaluation reads of the catalogs
    /// whose versions are pending (`Version::pending`, Go's). Every
    /// dependency on such a catalog is evaluated as the evaluate stage and
    /// the report will evaluate it, and the versions those evaluations
    /// want are dated; the evaluations are then repeated for the catalogs
    /// that changed, until none wants more. The evaluate stage then reads
    /// only settled dates, so its answer is the one dating every version
    /// up front would give. Catalogs `settled` has already are left alone.
    pub(super) async fn settle_dates(
        &self,
        work: &[Work],
        catalogs: &SharedCatalogs,
        advisories: &FoundAdvisories,
        settled: &mut Settled,
        now: DateTime<Utc>,
    ) -> Result<()> {
        /// Catalogs dated at once; each fans its own requests out.
        const DATE_FAN_OUT: usize = 32;
        let pending = |catalog: &SharedCatalog| {
            catalog
                .as_ref()
                .is_ok_and(|catalog| catalog.versions.iter().any(|v| v.pending))
        };
        // What each catalog's lookup would have dated up front.
        let candidates = catalog_candidates(work);
        let mut dirty: BTreeSet<LookupKey> = catalogs
            .iter()
            .filter(|(key, catalog)| pending(catalog) && !settled.done.contains(*key))
            .map(|(key, _)| key.clone())
            .collect();
        settled.done.extend(dirty.iter().cloned());
        while !dirty.is_empty() {
            let mut wanted: BTreeMap<LookupKey, BTreeSet<String>> = BTreeMap::new();
            for repo in work {
                let Some(eval) = &repo.evaluator else {
                    continue;
                };
                for dep in &repo.dependencies {
                    let Some(key) = dep
                        .needs
                        .catalog_key
                        .as_ref()
                        .filter(|k| dirty.contains(*k))
                    else {
                        continue;
                    };
                    let Some(Ok(catalog)) = settled.evaluated(catalogs, key) else {
                        continue;
                    };
                    let query = dep.needs.advisory.as_ref();
                    let found = query.and_then(|query| {
                        advisories.get(query).map(|found| (query, found.as_slice()))
                    });
                    let mut request = |result: patchula_lookup::EvaluationResult| {
                        if let Some(versions) = Evaluation::dates_wanted(result) {
                            wanted.entry(key.clone()).or_default().extend(versions);
                        }
                    };
                    if !dep.needs.ignored {
                        let (first, second) = dry_evaluate(
                            eval,
                            &dep.dependency,
                            catalog,
                            now,
                            &repo.controls,
                            found,
                        );
                        request(first);
                        if let Some((next, _)) = second {
                            request(next);
                        }
                    }
                    // The report seeks a vulnerable lockfile package's fix.
                    if let Some(found) = found.filter(|(_, found)| !found.is_empty()) {
                        request(eval.transitive_fix(&dep.dependency, found, Some(catalog), now));
                    }
                }
            }
            let jobs: Vec<_> = wanted
                .into_iter()
                .filter_map(|(key, versions)| match settled.evaluated(catalogs, &key) {
                    Some(Ok(catalog)) => {
                        let described = candidates.get(&key).cloned().unwrap_or_default();
                        Some((key, versions, catalog.clone(), described))
                    }
                    _ => None,
                })
                .collect();
            let dated: Vec<(LookupKey, SharedCatalog, bool, bool)> = stream::iter(jobs)
                .map(|(key, versions, catalog, described)| async move {
                    let mut dated = (*catalog).clone();
                    let sources = self.sources.clone().with_candidates(described);
                    match sources.date_pending(&key.1, &mut dated, &versions).await {
                        Ok(failed) => {
                            // A round that settles nothing would repeat.
                            let moved = dated.versions.len() != catalog.versions.len()
                                || dated
                                    .versions
                                    .iter()
                                    .zip(&catalog.versions)
                                    .any(|(a, b)| a.pending != b.pending);
                            (key, Ok(Arc::new(dated)), failed, moved)
                        }
                        // Undated too, so its input row holds no content
                        // a quiet sweep could stand on.
                        Err(error) => (key, Err(Failure::from(error)), true, false),
                    }
                })
                .buffer_unordered(DATE_FAN_OUT)
                .collect()
                .await;
            dirty.clear();
            for (key, catalog, failed, moved) in dated {
                if failed {
                    settled.undated.insert(key.clone());
                }
                if moved {
                    dirty.insert(key.clone());
                }
                settled.dated.insert(key, catalog);
            }
        }
        Ok(())
    }

    /// Stage: evaluate — policy proposals per dependency, held targets,
    /// permit pruning, and the digest and image keys to resolve. Returns the
    /// keys and the evaluation loop's CPU time in microseconds.
    pub(super) async fn evaluate_lookups(
        &self,
        work: &mut [Work],
        lookups: &Lookups,
        now: DateTime<Utc>,
    ) -> Result<(EvalKeys, u64)> {
        let started = Instant::now();
        let mut keys = EvalKeys::default();
        // Per repository, the targets held back this run, or `None` when a
        // lookup failed and the set may be missing some: saved age permits
        // are pruned to these, so a permit lasts while its version is held.
        let mut held_targets = Vec::with_capacity(work.len());
        for repo in work.iter_mut() {
            let mut held = Some(BTreeSet::new());
            let eval = repo.evaluator.as_ref();
            // What this repository's report reads: the digest keys its own
            // dependencies asked for, and no other.
            let mut reads = DigestReads::default();
            for dep in repo.dependencies.iter_mut() {
                let mut evaluation = Evaluation::default();
                if let Some(eval) = eval
                    && !dep.needs.ignored
                {
                    let found = dep.needs.advisory.as_ref().and_then(|query| {
                        lookups
                            .advisories
                            .get(query)
                            .map(|found| (query, found.as_slice()))
                    });
                    let catalog = dep
                        .needs
                        .catalog_key
                        .as_ref()
                        .and_then(|key| lookups.evaluated(key));
                    match catalog {
                        Some(Ok(catalog)) => {
                            let (first, second) = evaluate_dependency(
                                eval,
                                &dep.dependency,
                                catalog,
                                now,
                                &repo.controls,
                                found,
                            );
                            match first {
                                Ok(p) => {
                                    if let Some(held) = &mut held {
                                        let dep_key = patchula_update::identity::extracted_key(
                                            &dep.dependency,
                                        );
                                        held.extend(
                                            p.held_back
                                                .iter()
                                                .flat_map(|h| {
                                                    patchula_update::identity::held_targets(
                                                        &dep_key, h,
                                                    )
                                                })
                                                .map(|(.., t)| t),
                                        );
                                    }
                                    match second {
                                        None => evaluation = p,
                                        Some((Ok(p), permits)) => {
                                            repo.controls.age_permits.extend(permits);
                                            evaluation = p;
                                        }
                                        Some((Err(e), _)) => {
                                            held = None;
                                            repo.report
                                                .warnings
                                                .push(package_warning(&dep.dependency, e));
                                        }
                                    }
                                }
                                Err(e) => {
                                    held = None;
                                    repo.report
                                        .warnings
                                        .push(package_warning(&dep.dependency, e));
                                }
                            }
                        }
                        Some(Err(error)) => {
                            held = None;
                            repo.report.lookup_failures.push(lookup_failure(
                                &dep.dependency,
                                error,
                                error.message.clone(),
                            ));
                        }
                        // A dependency that needs no lookup holds nothing back.
                        None => {}
                    }
                    if dep.needs.image {
                        for tag in proposed_tags(eval, dep, &evaluation) {
                            let key = (dep.package.clone(), tag.to_owned());
                            reads.images.insert(key.clone());
                            flagged(&mut keys.images, key, dep.needs.revalidate);
                        }
                        if dep.needs.digest_policy {
                            let key = (dep.package.clone(), dep.current.clone());
                            reads.images.insert(key.clone());
                            flagged(&mut keys.images, key, dep.needs.revalidate);
                        }
                    }
                    if dep.proposing().pin.commit {
                        for proposal in &evaluation.updates {
                            if eval.needs_digest(&dep.dependency, proposal)
                                && let Some(reference) =
                                    patchula_lookup::digest_ref(&dep.dependency, proposal)
                            {
                                let key = (dep.package.clone(), reference.to_owned());
                                reads.ask(key.clone(), dep);
                                flagged(&mut keys.digests, key, dep.needs.revalidate);
                            }
                        }
                        // A pin without a version comment was evaluated as
                        // the tag at its commit, or warned why there is none.
                        if !patchula_lookup::unnamed_pin(&dep.dependency)
                            && (matches!(dep.source, Source::GithubTags | Source::GithubReleases)
                                || dep.needs.forge)
                        {
                            // A forge resolves only tags, which its catalog
                            // already carries; branch refs stay unpinned. A
                            // pin evaluated against its catalog is checked
                            // against the tag its commit was named by, or
                            // not at all when evaluation named none and
                            // warned why; the report reads the same key.
                            let named = dep.proposing().pin.comment
                                && dep.digest.is_some()
                                && matches!(catalog, Some(Ok(_)));
                            evaluation.current_tag = if named {
                                evaluation.current_tag.take()
                            } else {
                                Some(dep.resolved.as_deref().unwrap_or(&dep.current).to_owned())
                            };
                            if dep.needs.digest_policy
                                && let Some(reference) = &evaluation.current_tag
                            {
                                let key = (dep.package.clone(), reference.clone());
                                reads.ask(key.clone(), dep);
                                flagged(&mut keys.digests, key, dep.needs.revalidate);
                            }
                        }
                    }
                }
                // A current ref the plan read up front is read for the
                // report too.
                if let Some(reference) = dep.needs.current_ref.clone() {
                    reads.ask(reference, dep);
                }
                dep.evaluation = evaluation;
            }
            repo.digest_reads = reads;
            held_targets.push(held);
        }
        let proposal_cpu_time = micros(started);
        for (repo, held) in work.iter().zip(&held_targets) {
            if let Some(inventory) = &repo.inventory {
                let permits = match held {
                    Some(held) => repo
                        .controls
                        .age_permits
                        .intersection(held)
                        .cloned()
                        .collect(),
                    None => repo.controls.age_permits.clone(),
                };
                patchula_update::dashboard::save_permits(
                    &self.cache,
                    &repo.report.repository,
                    &inventory.actor,
                    permits,
                )
                .await?;
            }
        }
        Ok((keys, proposal_cpu_time))
    }

    /// Stage: resolve — catalog-carried digests, mutable-tag GraphQL, ref
    /// digests, and image tag digests. Returns the mutable tag and image
    /// keys this run wanted, for the next run's prefetch hint.
    pub(super) async fn resolve_digests(
        &self,
        mut keys: EvalKeys,
        lookups: &mut Lookups,
        waits: &BTreeMap<LookupKey, u32>,
        sent: &Mutex<SentImages>,
    ) -> Result<Wanted> {
        // The revalidated complete tag namespace already carries peeled target
        // commits, which answer both current and proposed action tags without
        // a /commits/{tag} request per tag.
        // Each package's catalogs, in key order, so a package's lookups scan
        // only its own.
        let mut by_package: BTreeMap<&str, Vec<(&LookupKey, &_)>> = BTreeMap::new();
        for (key, result) in &lookups.catalogs {
            by_package
                .entry(key.1.name.as_str())
                .or_default()
                .push((key, result));
        }
        let catalogs = |package: &str| by_package.get(package).into_iter().flatten().copied();
        // Digests a catalog fetched this run carries: fresh, even on a retry.
        let mut carried = BTreeSet::new();
        for (package, reference) in keys.digests.keys() {
            if let Some(Ok(catalog)) = catalogs(package).find_map(|(key, result)| {
                (key.1.source == Source::ForgeTags
                    || (key.1.source == Source::GithubTags
                        && lookups.evidence.get(key).is_none_or(|e| !e.reused)))
                .then_some(result)
            }) && let Some(digest) = catalog
                .versions
                .iter()
                .find(|version| &version.version == reference)
                .and_then(|version| version.digest.as_deref())
            {
                lookups
                    .digests
                    .insert((package.clone(), reference.clone()), Ok(digest.to_owned()));
                carried.insert((package.clone(), reference.clone()));
            }
        }
        // Every ref of a package whose GitHub tag catalog the next run may
        // reuse is that run's prefetch hint, whether a prefetch answered it
        // this run, the read below did, or a catalog fetched this run carried
        // it: a run that reuses the catalog sends exactly these to the
        // batched tag read, so hinting only sent keys would leave the first
        // warm run to read them in this stage. A catalog no wait lets the
        // next run reuse is fetched again and carries its tags, and a forge
        // ref resolves only through its tag catalog: neither is hinted.
        let github_tags = |package: &str| {
            catalogs(package).any(|(key, _)| {
                key.1.source == Source::GithubTags
                    && super::catalogs::reuse_hours(waits.get(key).copied().unwrap_or(0)).is_some()
            }) && !catalogs(package).any(|(key, _)| key.1.source == Source::ForgeTags)
        };
        let hinted_tags: BTreeSet<DigestKey> = keys
            .digests
            .keys()
            .filter(|(package, _)| github_tags(package))
            .cloned()
            .collect();
        // Every image key is next run's prefetch hint. A prefetched answer
        // stands unless a manual retry revalidates it; one this run no longer
        // wants is dropped, so the stage answers exactly the keys asked.
        let hinted_images: BTreeSet<DigestKey> = keys.images.keys().cloned().collect();
        lookups
            .image_digests
            .retain(|key, _| hinted_images.contains(key));
        keys.images
            .retain(|key, revalidate| *revalidate || !lookups.image_digests.contains_key(key));
        // A ref under a manual retry is read again when only a prior run's
        // hint holds it; one a catalog fetched this run carries is fresh.
        keys.digests.retain(|key, revalidate| {
            !lookups.digests.contains_key(key) || (*revalidate && !carried.contains(key))
        });
        // Forge refs resolve only through their tag catalog. A ref missing
        // from it is not sent to GitHub.
        keys.digests.retain(|(package, reference), _| {
            let Some(result) = catalogs(package)
                .find_map(|(key, result)| (key.1.source == Source::ForgeTags).then_some(result))
            else {
                return true;
            };
            if result.is_ok() {
                lookups.digests.insert(
                    (package.clone(), reference.clone()),
                    Err(Failure {
                        kind: LookupErrorKind::NotFound,
                        message: format!("tag {reference} not found"),
                    }),
                );
            }
            false
        });
        self.progress
            .stage(Stage::Digests, keys.digests.len() + keys.images.len());
        // Refs and image digests are independent, so they resolve side by
        // side rather than in turn.
        let digest_keys: BTreeSet<DigestKey> = keys.digests.into_keys().collect();
        let refs = async {
            let found = self.ref_digests(&digest_keys).await;
            self.progress.advance(digest_keys.len());
            found
        };
        let fresh_sources = &self.sources.revalidating();
        let images = self.image_digests(keys.images, fresh_sources, true, sent);
        let (refs, image_digests) = tokio::join!(refs, images);
        lookups.digests.extend(refs);
        lookups.image_digests.extend(image_digests);
        Ok(Wanted {
            tags: hinted_tags,
            images: hinted_images,
        })
    }

    /// The SBOM of each `(package, digest, platform)` in `reads`, the
    /// flagged ones read again.
    async fn read_sboms(
        &self,
        reads: BTreeMap<(String, String, String), bool>,
        sent: &Mutex<SentImages>,
    ) -> ImageSboms {
        let fresh_sources = &self.sources.revalidating();
        self.read_each(
            reads,
            fresh_sources,
            SBOM_FAN_OUT,
            false,
            sent,
            |sources, (package, digest, platform)| {
                (package.clone(), async move {
                    let result = sources.image_sbom(&package, &digest, &platform).await;
                    (
                        (package, digest, platform),
                        result.map_err(|e| e.to_string()),
                    )
                })
            },
        )
        .await
    }

    /// Stage: images — SBOM reads for pinned digests and the OSV
    /// image-advisory comparison for replacements. `current` holds the
    /// reads `current_sbom_reads` named and their SBOMs, already read.
    pub(super) async fn read_images(
        &self,
        work: &[Work],
        lookups: &mut Lookups,
        current: (BTreeMap<(String, String, String), bool>, ImageSboms),
        sent: &Mutex<SentImages>,
    ) -> Result<()> {
        // Every pinned image's current digest is read, so the dashboard shows a
        // gap before the first rebuild; OSV is asked only about replacements.
        let mut image_reads = BTreeMap::new();
        let mut image_deps = Vec::new();
        for repo in work {
            let (Some(eval), Some(config)) = (&repo.evaluator, &repo.config) else {
                continue;
            };
            for dep in &repo.dependencies {
                if !dep.needs.sboms {
                    continue;
                }
                let Some(old) = dep.dependency.digest.as_ref() else {
                    continue;
                };
                let reads = &repo.digest_reads;
                let mut digests = vec![old.clone()];
                digests.extend(replacements(eval, dep, &dep.evaluation, |tag| {
                    lookups
                        .image_digest(reads, &(dep.package.clone(), tag.to_owned()))?
                        .as_ref()
                        .ok()
                }));
                for digest in &digests {
                    for platform in &config.security.image_platforms {
                        flagged(
                            &mut image_reads,
                            (dep.package.clone(), digest.clone(), platform.clone()),
                            dep.needs.revalidate,
                        );
                    }
                }
                image_deps.push((
                    repo.report.repository.as_str(),
                    dep.package.clone(),
                    digests,
                    &config.security.image_platforms,
                    BTreeSet::new(),
                    dep.needs.revalidate,
                ));
            }
        }
        // What was read ahead is read again only where a retry wants it
        // fresh and the read ahead was not.
        let (current_reads, mut image_sboms) = current;
        image_reads.retain(|key, revalidate| {
            !image_sboms.contains_key(key) || (*revalidate && current_reads.get(key) != Some(&true))
        });
        image_sboms.extend(self.read_sboms(image_reads, sent).await);
        // An image with none of the configured platforms is read for the first
        // platform its index lists, on every digest of the dependency.
        let mut fallback_reads = BTreeMap::new();
        for (_, package, digests, configured, listed, revalidate) in &mut image_deps {
            for digest in digests.iter() {
                let side = image_side(
                    &image_sboms,
                    package.as_str(),
                    digest,
                    configured.as_slice(),
                );
                let Some(platform) = patchula_lookup::images::fallback(&side) else {
                    continue;
                };
                for digest in digests.iter() {
                    let key = (package.clone(), digest.clone(), platform.clone());
                    if !image_sboms.contains_key(&key) {
                        flagged(&mut fallback_reads, key, *revalidate);
                    }
                }
                listed.insert(platform);
            }
        }
        image_sboms.extend(self.read_sboms(fallback_reads, sent).await);
        // A retried image asks OSV for its listings again, as it re-reads
        // its SBOMs and digests.
        let retried_images: BTreeSet<&str> = image_deps
            .iter()
            .filter(|(.., revalidate)| *revalidate)
            .map(|(_, package, ..)| package.as_str())
            .collect();
        // OSV is asked about exactly what the comparisons read: both sides
        // of each repository's replacements, on its own platforms. Each
        // repository's queries are kept apart, so its inputs list only what
        // its own comparisons asked.
        let (mut image_queries, mut retried_queries) = (BTreeSet::new(), BTreeSet::new());
        for (repo, package, digests, configured, listed, _) in &image_deps {
            if digests.len() < 2 {
                continue;
            }
            let target = if retried_images.contains(package.as_str()) {
                &mut retried_queries
            } else {
                &mut image_queries
            };
            let asked = lookups.image_queries.entry((*repo).to_owned()).or_default();
            for digest in digests {
                for platform in configured.iter().chain(listed.iter()) {
                    let key = (package.clone(), digest.clone(), platform.clone());
                    if let Some(Ok(patchula_datasource::ImageSbom::Found(sbom))) =
                        image_sboms.get(&key)
                    {
                        let queries = sbom.queries();
                        asked.extend(queries.iter().cloned());
                        target.extend(queries);
                    }
                }
            }
        }
        image_queries.retain(|query| !retried_queries.contains(query));
        let image_queries_all: BTreeSet<_> =
            image_queries.union(&retried_queries).cloned().collect();
        crate::inputs::read(|reads| {
            reads.advisories.extend(image_queries_all.iter().cloned());
        });
        // Only an advisory one side of a replacement has and the other lacks
        // can be fixed or brought in, so only those records are read.
        // Each replacement is judged on its own repository's platforms.
        let replacements: Vec<(String, String, String, BTreeSet<String>)> = image_deps
            .iter()
            .flat_map(|(_, package, digests, configured, listed, _)| {
                let (old, news) = digests.split_first().expect("a dependency's own digest");
                let platforms: BTreeSet<String> =
                    configured.iter().chain(listed).cloned().collect();
                news.iter()
                    .map(|new| (package.clone(), old.clone(), new.clone(), platforms.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        // Which advisories a rebuild leaves behind comes from the IDs alone, but
        // only a record read in full marks it a security fix. The most severe
        // few it fixes or brings in are read; when every fix read is
        // withdrawn, the next ones are read in rank order until one isn't.
        let ((image_listing, image_found, raw_listing, image_observed), osv_failure) =
            if image_queries_all.is_empty() {
                (Default::default(), None)
            } else {
                let fresh_sources = &self.sources.revalidating();
                let osv_scope = self.input_scope();
                let osv_public = |sent: &patchula_http::Sent| self.public_read(sent);
                let osv = &patchula_datasource::OsvAccess {
                    public: &osv_public,
                    scope: &osv_scope,
                };
                let read = Box::pin(patchula_http::tracked(async {
                    let (plain, retried) = tokio::join!(
                        self.sources.advisory_listing(&image_queries, osv),
                        fresh_sources.advisory_listing(&retried_queries, osv),
                    );
                    let ((mut listing, mut observed), (retried, retried_at)) = (plain?, retried?);
                    listing.extend(retried);
                    observed.extend(retried_at);
                    // As OSV listed it, before withdrawn records are dropped:
                    // what the advisory inputs hash, as the poller's reads do.
                    let raw = listing.clone();
                    let mut fixes = Vec::new();
                    let mut wanted = BTreeSet::new();
                    for (package, old, new, platforms) in &replacements {
                        let (mut fixed, mut introduced) = (BTreeSet::new(), BTreeSet::new());
                        for platform in platforms {
                            let before = listed_ids(&image_sboms, &listing, package, old, platform);
                            let after = listed_ids(&image_sboms, &listing, package, new, platform);
                            fixed.extend(before.difference(&after).cloned());
                            introduced.extend(after.difference(&before).cloned());
                        }
                        let ranked = |ids: &BTreeSet<String>| -> Vec<String> {
                            patchula_lookup::images::most_severe(ids.iter().map(String::as_str))
                                .into_iter()
                                .map(str::to_owned)
                                .collect()
                        };
                        wanted.extend(
                            ranked(&introduced)
                                .into_iter()
                                .take(patchula_lookup::images::SHOWN),
                        );
                        fixes.push(ranked(&fixed));
                    }
                    let mut found = patchula_lookup::images::Found::new();
                    let mut fetched = BTreeSet::<String>::new();
                    let mut verified = BTreeSet::<String>::new();
                    loop {
                        for ranked in &fixes {
                            if ranked.iter().any(|id| verified.contains(id)) {
                                continue;
                            }
                            wanted.extend(
                                ranked
                                    .iter()
                                    .filter(|id| !fetched.contains(*id))
                                    .take(patchula_lookup::images::SHOWN)
                                    .cloned(),
                            );
                        }
                        let batch: BTreeSet<String> =
                            wanted.difference(&fetched).cloned().collect();
                        if batch.is_empty() {
                            break;
                        }
                        let records = self
                            .sources
                            .advisory_records(&listing, osv, |id| batch.contains(id))
                            .await?;
                        for (query, advisories) in records {
                            verified.extend(advisories.iter().map(|a| a.id.clone()));
                            found.entry(query).or_default().extend(advisories);
                        }
                        fetched.extend(batch);
                    }
                    for ids in listing.values_mut() {
                        ids.retain(|(id, _)| !fetched.contains(id) || verified.contains(id));
                    }
                    Ok::<_, patchula_datasource::Error>((listing, found, raw, observed))
                }));
                let (read, mut asked) = read.await;
                asked.urls.extend(patchula_datasource::advisory_urls());
                lookups.image_listing_public = self.public_read(&asked);
                match read {
                    Ok(read) => (read, None),
                    Err(error) => (Default::default(), Some(format!("OSV.dev failed: {error}"))),
                }
            };
        lookups.image_sboms = image_sboms;
        lookups.image_listing = image_listing;
        lookups.image_found = image_found;
        // An SBOM query a direct dependency asked too may have been
        // answered twice, from state and revalidated: its input records the
        // newer answer.
        for (query, listed) in raw_listing {
            let at = image_observed.get(&query).copied();
            let newer = match (lookups.advisory_observed.get(&query), at) {
                (Some(known), Some(at)) => at > *known,
                (None, _) => true,
                (Some(_), None) => false,
            };
            if newer || !lookups.advisory_listing.contains_key(&query) {
                if let Some(at) = at {
                    lookups.advisory_observed.insert(query.clone(), at);
                }
                lookups.advisory_listing.insert(query, listed);
            }
        }
        lookups.osv_failure = osv_failure;
        Ok(())
    }

    /// The commits of the Git refs `keys`, as the repositories have them now.
    async fn ref_digests(&self, keys: &BTreeSet<DigestKey>) -> Digests {
        crate::inputs::read(|reads| reads.git.extend(keys.iter().cloned()));
        self.sources.fresh_tag_digests(keys).await
    }

    /// The registry digest of each image `(package, tag)` in `keys`, the
    /// flagged ones read through `fresh`.
    async fn image_digests(
        &self,
        keys: BTreeMap<DigestKey, bool>,
        fresh: &Sources,
        counted: bool,
        sent: &Mutex<SentImages>,
    ) -> Digests {
        if counted {
            crate::inputs::read(|reads| reads.images.extend(keys.keys().cloned()));
        }
        self.read_each(
            keys,
            fresh,
            DIGEST_FAN_OUT,
            counted,
            sent,
            |sources, (package, tag)| {
                (package.clone(), async move {
                    let result = sources.registry_digest(&package, &tag).await;
                    ((package, tag), result.map_err(Failure::from))
                })
            },
        )
        .await
    }

    /// `read` for each key, the flagged ones through `fresh`, `fan_out` at a
    /// time. `read` names the package its key's credentialed read marks in
    /// `sent`; `counted` advances the current progress stage per key.
    pub(super) async fn read_each<'a, K, R, Fut>(
        &'a self,
        keys: BTreeMap<K, bool>,
        fresh: &'a Sources,
        fan_out: usize,
        counted: bool,
        sent: &'a Mutex<SentImages>,
        read: impl Fn(&'a Sources, K) -> (String, Fut),
    ) -> BTreeMap<K, R>
    where
        K: Ord,
        Fut: std::future::Future<Output = (K, R)>,
    {
        let read = &read;
        stream::iter(keys)
            .map(|(key, revalidate)| async move {
                let sources = if revalidate { fresh } else { &self.sources };
                let (package, reading) = read(sources, key);
                let ((key, result), what) = patchula_http::tracked(Box::pin(reading)).await;
                if what.credentials {
                    mark_sent(sent, package);
                }
                if counted {
                    self.progress.advance(1);
                }
                (key, result)
            })
            .buffer_unordered(fan_out)
            .collect()
            .await
    }
}

/// The image tags whose digests `evaluation`'s proposals for `dep` write.
fn proposed_tags<'a>(
    eval: &'a Evaluator,
    dep: &'a Dep,
    evaluation: &'a Evaluation,
) -> impl Iterator<Item = &'a str> {
    let dep = &dep.dependency;
    evaluation
        .updates
        .iter()
        .filter(move |proposal| eval.needs_digest(dep, proposal))
        .filter_map(move |proposal| patchula_lookup::digest_ref(dep, proposal))
}

/// The digests that could replace the one `dep` pins, `digest` giving each
/// tag's: its own tag's, when that is an update, and the proposed tags'.
fn replacements<'a>(
    eval: &Evaluator,
    dep: &Dep,
    evaluation: &Evaluation,
    digest: impl Fn(&str) -> Option<&'a String>,
) -> Vec<String> {
    let current = digest(&dep.current).filter(|new| {
        eval.digest_proposal(&dep.dependency, new)
            .is_ok_and(|p| p.is_some())
    });
    current
        .into_iter()
        .chain(proposed_tags(eval, dep, evaluation).filter_map(&digest))
        .filter(|new| Some(*new) != dep.digest.as_ref())
        .cloned()
        .collect()
}

/// The SBOM reads of every pinned image's current digest on its
/// repository's platforms, flagged where a retry reads them again. They are
/// known once `plan_lookups` has set each dependency's needs, and are the
/// first reads `read_images` would make for those digests.
fn current_sbom_reads(work: &[Work]) -> BTreeMap<(String, String, String), bool> {
    let mut reads = BTreeMap::new();
    for repo in work {
        let (Some(_), Some(config)) = (&repo.evaluator, &repo.config) else {
            continue;
        };
        for dep in &repo.dependencies {
            let Some(old) = dep.dependency.digest.as_ref().filter(|_| dep.needs.sboms) else {
                continue;
            };
            for platform in &config.security.image_platforms {
                flagged(
                    &mut reads,
                    (dep.package.clone(), old.clone(), platform.clone()),
                    dep.needs.revalidate,
                );
            }
        }
    }
    reads
}

/// Record that a read for `package` carried credentials.
fn mark_sent(sent: &Mutex<SentImages>, package: String) {
    sent.lock().expect("sent packages").insert(package);
}

/// A dependency's plain evaluation, and the one with the dashboard's age
/// overrides and the permits it uses, when there are overrides.
type Evaluated<E> = (
    std::result::Result<Evaluation, E>,
    Option<(std::result::Result<Evaluation, E>, Vec<String>)>,
);
/// One dependency's evaluation against `catalog`: plainly, then again with
/// the dashboard's age overrides, and the permits they use, when it ticks a
/// release the first held back. The settle stage dry-runs exactly this, so
/// the stage that keeps it reads only dates already settled. An evaluation
/// that still wants dates fails closed: it is an error, never a proposal.
pub(super) fn evaluate_dependency(
    eval: &Evaluator,
    dep: &Dependency,
    catalog: &patchula_datasource::Catalog,
    now: DateTime<Utc>,
    controls: &patchula_update::dashboard::Controls,
    found: Option<patchula_lookup::Advisories<'_>>,
) -> Evaluated<String> {
    let (first, second) = dry_evaluate(eval, dep, catalog, now, controls, found);
    let settled = |evaluation: patchula_lookup::EvaluationResult| {
        evaluation.map_err(|error| error.to_string())
    };
    (
        settled(first),
        second.map(|(evaluation, permits)| (settled(evaluation), permits)),
    )
}
/// [`evaluate_dependency`] as it ran, wanted dates and all.
fn dry_evaluate(
    eval: &Evaluator,
    dep: &Dependency,
    catalog: &patchula_datasource::Catalog,
    now: DateTime<Utc>,
    controls: &patchula_update::dashboard::Controls,
    found: Option<patchula_lookup::Advisories<'_>>,
) -> Evaluated<patchula_lookup::EvaluationError> {
    let first = eval.evaluate_with(dep, catalog, now, &BTreeSet::new(), found);
    let second = first.as_ref().ok().and_then(|p| {
        let (overrides, permits) = age_overrides(controls, dep, &p.held_back);
        (!overrides.is_empty()).then(|| {
            (
                eval.evaluate_with(dep, catalog, now, &overrides, found),
                permits,
            )
        })
    });
    (first, second)
}

/// The dashboard overrides `controls` gives `dep`'s `held_back` releases:
/// each ticked or age-permitted release as `(version, kind)`, and the
/// targets that permit them.
pub(super) fn age_overrides(
    controls: &patchula_update::dashboard::Controls,
    dep: &Dependency,
    held_back: &[patchula_report::HeldBack],
) -> (BTreeSet<(String, String)>, Vec<String>) {
    let dep_key = patchula_update::identity::extracted_key(dep);
    let mut permits = Vec::new();
    let overrides = held_back
        .iter()
        .flat_map(|h| patchula_update::identity::held_targets(&dep_key, h))
        .filter(|(.., target)| {
            controls.create.contains(target) || controls.age_permits.contains(target)
        })
        .map(|(v, k, target)| {
            permits.push(target);
            (v.to_owned(), k.to_owned())
        })
        .collect();
    (overrides, permits)
}
