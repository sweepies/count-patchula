//! Batch lookup and branch-writing engine shared by the CLI and the server.
#![forbid(unsafe_code)]
mod catalogs;
mod inputs;
mod lookup;
mod overrides;
mod poll;
mod probe;
mod report;
pub mod repository;
pub mod settings;
#[cfg(test)]
mod state_parity;
mod sweep;
mod write;
#[cfg(feature = "testing")]
pub use sweep::{QUIET_RUN, ReplayTime, replay_time, replaying, report_hash};
#[cfg(feature = "testing")]
pub use write::{recheck_changes, rechecked};

use futures_util::{StreamExt, stream};
use patchula_cache::{Cache, State};
use patchula_config::{Config, PackageId, PklPackage};
use patchula_datasource::{Client as Sources, Failure, MiseAccess, MiseRepository};
use patchula_github::{Client as Github, Options as GithubOptions, model};
use patchula_http::{Cached, MAX_CONCURRENCY, PhaseTrace, Transport};
use patchula_lookup::{Evaluation, Evaluator};
use patchula_manager::{Dependency, Extraction, Scanner};
use patchula_report::{
    BranchStatus, Current, Dependency as ReportDependency, LookupFailure, PackageFile,
    PullRequestStatus, Report, Repository, SCHEMA_VERSION, Scope, Status, Warning,
};
use patchula_words::{
    DependencyKind, LookupErrorKind, Recheck, ResolutionKind, Source, Update as UpdateKind,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Configuration(String),
    #[error(transparent)]
    Github(#[from] patchula_github::Error),
    #[error(transparent)]
    Cache(#[from] patchula_cache::Error),
    #[error(transparent)]
    Update(#[from] patchula_update::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Report(#[from] patchula_report::Error),
}
pub type Result<T> = std::result::Result<T, Error>;

/// The stages of a batch that take long enough to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Listing the repositories the token can reach.
    Discovery,
    /// Reading each repository's manifests; counts repositories.
    Extraction,
    /// Reading releases and current digests; counts unique lookups, one per
    /// package and one per action ref whose digest is read, however many
    /// dependencies share them.
    Lookup,
    /// Resolving the digests updates pin to; counts digests.
    Digests,
    /// Regenerating lockfiles for planned branches; counts branches.
    Lockfiles,
    /// Writing one repository's branches and pull requests; the total is its
    /// branch count, and nothing advances.
    Writing,
}

/// Told what a batch is doing as it goes, for a progress display. Calls come
/// from concurrent tasks and must be cheap.
pub trait Progress: Send + Sync {
    /// A stage starts with this many items, or zero when the count is unknown.
    fn stage(&self, stage: Stage, total: usize);
    /// This many more items of the current stage are done.
    fn advance(&self, done: usize);
}

impl Progress for () {
    fn stage(&self, _: Stage, _: usize) {}
    fn advance(&self, _: usize) {}
}
#[derive(Default)]
pub struct Options {
    pub repositories: Vec<String>,
    pub config: Option<Config>,
    pub config_dir: Option<std::path::PathBuf>,
    /// Read one repository from a local directory instead of GitHub. Lookups
    /// still reach registries; nothing is ever written.
    pub local: Option<std::path::PathBuf>,
}
/// How an engine reaches GitHub: a caller's token, or an installation's
/// credentials. The lockfile tools get the same identity.
#[derive(Clone)]
pub enum Auth {
    /// A user token.
    Token(String),
    /// An installation's credentials.
    Credentials(Arc<dyn patchula_github::Credentials>),
}

pub struct Engine {
    lockfiles: Option<patchula_tools::Runner>,
    /// The persistent tool caches' size cap in GiB, applied to the runner.
    lockfile_cache_gib: u64,
    github: Github,
    http: Cached,
    sources: Sources,
    cache: Cache,
    concurrency: usize,
    extraction_hits: AtomicU64,
    recheck: Recheck,
    versions_host_override: Option<bool>,
    /// Whether repositories' `security.advisories` setting may query OSV.dev.
    advisories: bool,
    /// Whether the GitHub identity is an installation's, which discovers
    /// repositories through `installation/repositories` rather than `user/repos`.
    installation: bool,
    /// The server URL hidden in PRs and the dashboard for the CLI to find.
    advertised_server: Option<String>,
    progress: Arc<dyn Progress>,
    /// One digest of every operator registry entry's scope: its prefix and
    /// its credentials' fingerprint. Stored catalog views are keyed by it,
    /// so adding, removing or rotating an entry misses every view read
    /// before, as the HTTP cache misses the responses keyed by the entry.
    registry_scope: String,
    /// Set on the server: runs serve catalogs whose watch row the poller
    /// confirmed within its bound from the store.
    watch: Option<Watch>,
    /// When the sweep's probe may query again, in Unix milliseconds, after
    /// it found the GraphQL budget under half: runs come first.
    probe_resume: std::sync::atomic::AtomicI64,
}
/// How a server engine reads the poller's watch rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watch {
    /// The installation the engine runs for, which owns its scoped rows.
    pub installation: u64,
    /// `server.pollSecs` in milliseconds: the bound of a catalog with no
    /// release-age wait.
    pub poll_ms: i64,
}
/// The bound of a catalog with no release-age wait outside a server: the
/// default `server.pollSecs`.
pub const DEFAULT_POLL_MS: i64 = 3_600_000;
/// Each complete repository's inputs from a run, by repository: what its
/// answer was computed from, for the server's watch and input rows.
pub type Settled = BTreeMap<String, Vec<patchula_cache::watch::Input>>;
/// The Count's open PRs in each repository as its run left them
/// (`patchula_update::open`), by repository; a repository whose run cannot
/// name them all is absent.
pub type OpenPulls = BTreeMap<String, Vec<patchula_github::model::PullRequest>>;
/// A run: its report, each complete repository's inputs, the Count's open
/// PRs as it left them, and each repository's visibility as it read it.
pub struct Ran {
    pub report: Report,
    pub settled: Settled,
    pub open: OpenPulls,
    /// `true` for a private repository, from the head read the scan
    /// extracted at (a writing run's inventory); a repository the run never
    /// read the head of is absent.
    pub visibility: BTreeMap<String, bool>,
}
/// The inputs of each repository in `work` that ended complete.
fn settled(work: &mut [Work]) -> Settled {
    work.iter_mut()
        .filter(|w| w.report.status == Status::Complete)
        .filter_map(|w| Some((w.report.repository.clone(), w.inputs.take()?)))
        .collect()
}
struct Work {
    report: Repository,
    config: Option<Config>,
    /// Extracted dependencies, each with what it needs and what policy proposed.
    dependencies: Vec<Dep>,
    /// Lockfile packages no manifest declares, for advisory checks.
    locked: Vec<patchula_manager::Locked>,
    /// The repository's policy evaluator, once its config is known.
    evaluator: Option<Evaluator>,
    snapshot: patchula_update::Snapshot,
    inventory: Option<patchula_update::Inventory>,
    controls: patchula_update::dashboard::Controls,
    /// [`sweep::hash`] of the lookup-stage report row, before the write
    /// path adds its tooling and warnings; the sweep compares its own.
    lookup_hash: String,
    /// When a `prs.perHour` hold could first lift — the oldest counted
    /// PR's `created_at` plus the hour — set by the write path for
    /// [`Engine::record_quiet`]'s `next_due`.
    per_hour_due: Option<chrono::DateTime<chrono::Utc>>,
    /// The repository's visibility as GitHub reported it; `None` when it
    /// was not read, which counts as private.
    private: Option<bool>,
    /// A local directory rather than a GitHub repository.
    local: bool,
    /// What the lookup read for the repository, when the run built its
    /// inputs and the repository had an evaluator. Only a repository that
    /// ends the run complete settles them.
    inputs: Option<Vec<patchula_cache::watch::Input>>,
    /// The catalog keys the lookup served from a stored view rather than
    /// reading them this run, each with the content hash of the catalog it
    /// evaluated; the write reads the catalog of every version it writes
    /// from one of them again first.
    reused: BTreeMap<LookupKey, Arc<str>>,
    /// The catalogs, as [`inputs::catalog_key`]s, an earlier run's pre-write
    /// re-read found changed: the lookup reads them live, and a complete
    /// run forgets them.
    forced_catalogs: BTreeSet<String>,
    /// The lookup read every forced catalog the repository depends on
    /// fresh, not from a registry's quota fallback: only then does a
    /// complete run forget them.
    forced_read: bool,
    /// The digest keys the repository's own dependencies asked for: all its
    /// report reads, and the digests its inputs list.
    digest_reads: DigestReads,
    /// What the run's inventory saw, and what the run wrote after, for the
    /// sweep's probe; `None` when the inventory did not read it whole.
    observed: Option<sweep::Observed>,
}
/// The digest keys one repository's evaluation asked for.
#[derive(Debug, Default)]
struct DigestReads {
    /// Git refs and tags, forge tags included, each with the dependencies
    /// that asked for it.
    git: BTreeMap<DigestKey, Vec<Asker>>,
    /// Image tags.
    images: BTreeSet<DigestKey>,
}
/// A dependency that asked for a git digest: the source of the catalog it
/// reads, if it reads one, and its wait for that catalog. What kind of input
/// the digest is follows from these, never from another dependency that
/// merely shares the package name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Asker {
    catalog: Option<Source>,
    wait_hours: u32,
}
impl DigestReads {
    /// Records that `dep` asked for git digest `key`.
    fn ask(&mut self, key: DigestKey, dep: &Dep) {
        let asker = Asker {
            catalog: dep.needs.catalog_key.as_ref().map(|key| key.1.source),
            wait_hours: dep.needs.wait_hours,
        };
        let askers = self.git.entry(key).or_default();
        if !askers.contains(&asker) {
            askers.push(asker);
        }
    }
}
impl Work {
    /// A repository's work before extraction: its report and config, with
    /// nothing extracted, fetched or read yet.
    fn empty(report: Repository, config: Option<Config>) -> Self {
        Self {
            report,
            config,
            dependencies: Vec::new(),
            locked: Vec::new(),
            evaluator: None,
            snapshot: patchula_update::Snapshot::default(),
            inventory: None,
            controls: patchula_update::dashboard::Controls::default(),
            lookup_hash: String::new(),
            per_hour_due: None,
            private: None,
            inputs: None,
            local: false,
            reused: BTreeMap::new(),
            forced_catalogs: BTreeSet::new(),
            forced_read: false,
            digest_reads: DigestReads::default(),
            observed: None,
        }
    }
    /// A repository's work from its extraction: the report carries the
    /// extraction's warnings and skipped files.
    fn from_extraction(mut report: Repository, config: Config, cached: Extracted) -> Self {
        report.warnings = cached.extraction.warnings;
        report.skipped = skipped(&cached.extraction.skipped);
        Self {
            dependencies: cached
                .extraction
                .dependencies
                .into_iter()
                .map(Dep::new)
                .collect(),
            locked: cached.extraction.locked,
            snapshot: cached.snapshot,
            ..Self::empty(report, Some(config))
        }
    }
}
/// One extracted dependency plus what the lookup stages made of it.
struct Dep {
    /// The dependency as extraction reported it.
    dependency: Dependency,
    needs: Needs,
    evaluation: Evaluation,
    /// For a package only a lockfile records, the direct dependencies that
    /// pull it in.
    via: Vec<String>,
}
impl Dep {
    fn new(dependency: Dependency) -> Self {
        Self {
            dependency,
            needs: Needs::default(),
            evaluation: Evaluation::default(),
            via: Vec::new(),
        }
    }
}
impl std::ops::Deref for Dep {
    type Target = Dependency;
    fn deref(&self) -> &Dependency {
        &self.dependency
    }
}
/// What the batch fetches and checks for one dependency, decided once its
/// evaluator exists and read by every later stage rather than re-derived.
#[derive(Default)]
struct Needs {
    /// The catalog key its versions or forge tags are read under. Only a
    /// dependency that reads its catalog has one (see `Engine::needs`), so a
    /// dependency that needs no lookup never borrows a batch-mate's catalog.
    catalog_key: Option<LookupKey>,
    /// Its versions are looked up; a forge catalog alone does not count.
    versions: bool,
    /// Its forge-action tag catalog feeds digest pins.
    forge: bool,
    wait_hours: u32,
    /// The OSV query its advisories are read under; whether they are fetched
    /// is the repository's settings' decision, not the query's.
    advisory: Option<patchula_datasource::AdvisoryQuery>,
    current_ref: Option<DigestKey>,
    digest_policy: bool,
    ignored: bool,
    image: bool,
    sboms: bool,
    revalidate: bool,
}
/// Everything the fetch stages produced, read by digest resolution and
/// report assembly.
#[derive(Default)]
struct Lookups {
    /// The batch's catalogs, keyed by versions-host flag and package.
    catalogs: Catalogs,
    /// When each catalog was fetched, and whether it was reused.
    evidence: catalogs::Evidence,
    credentialed: BTreeSet<LookupKey>,
    /// The keys whose catalog is a public view, shared by every
    /// installation.
    public: BTreeSet<LookupKey>,
    /// When upstream last confirmed each catalog.
    observed: BTreeMap<LookupKey, i64>,
    /// Git ref digests read so far: hints, current refs, proposals.
    digests: BTreeMap<DigestKey, std::result::Result<String, Failure>>,
    advisories:
        BTreeMap<patchula_datasource::AdvisoryQuery, Vec<Arc<patchula_datasource::Advisory>>>,
    /// The OSV batch failed, so `advisories` says nothing.
    advisories_failed: bool,
    /// The listing `advisories` was read from: each query's advisory IDs
    /// and modification times, as OSV listed them.
    advisory_listing: patchula_datasource::AdvisoryListing,
    /// When OSV answered each query, direct or from an image comparison.
    advisory_observed: patchula_datasource::Observed,
    /// What `advisories` holds is public (`Engine::public_read`): no
    /// operator entry covers OSV for this run and no read carried a
    /// credential. False until the batch says so, so its rows stay scoped.
    advisories_public: bool,
    /// The OSV queries each repository's image comparisons asked, by
    /// repository: the SBOM listings of both sides of its replacements, on
    /// its own platforms.
    image_queries: BTreeMap<String, BTreeSet<patchula_datasource::AdvisoryQuery>>,
    /// What `image_listing` holds is public, as `advisories_public` is.
    image_listing_public: bool,
    image_digests: BTreeMap<DigestKey, std::result::Result<String, Failure>>,
    image_sboms: ImageSboms,
    image_listing: patchula_datasource::AdvisoryListing,
    image_found: patchula_lookup::images::Found,
    osv_failure: Option<String>,
}
impl Lookups {
    /// The commit read for git ref `key`, as a report whose repository asked
    /// for `reads` sees it: nothing for a key it did not ask for, whatever
    /// the batch's prefetch or another repository read. Test builds log the
    /// read for the completeness guard.
    fn digest(
        &self,
        reads: &DigestReads,
        key: &DigestKey,
    ) -> Option<&std::result::Result<String, Failure>> {
        if !reads.git.contains_key(key) {
            return None;
        }
        inputs::read(|logged| {
            logged.git.insert(key.clone());
        });
        self.digests.get(key)
    }
    /// The digest read for image tag `key`, as [`Lookups::digest`] reads a
    /// ref.
    fn image_digest(
        &self,
        reads: &DigestReads,
        key: &DigestKey,
    ) -> Option<&std::result::Result<String, Failure>> {
        if !reads.images.contains(key) {
            return None;
        }
        inputs::read(|logged| {
            logged.images.insert(key.clone());
        });
        self.image_digests.get(key)
    }
}
type ImageSboms =
    BTreeMap<(String, String, String), std::result::Result<patchula_datasource::ImageSbom, String>>;

/// A default branch head a scan extracts at.
pub(crate) struct ScanHead {
    pub(crate) branch: String,
    pub(crate) commit: String,
    pub(crate) tree: String,
    /// The repository's visibility, when the head read reported it.
    pub(crate) private: Option<bool>,
}
impl ScanHead {
    /// The head an inventory read: the scan of a server run extracts at it.
    pub(crate) fn of(inventory: &patchula_update::Inventory) -> Result<Self> {
        let head = &inventory.default_branch;
        let (Some(branch), Some(commit)) = (head.name.clone(), head.oid.clone()) else {
            return Err(Error::Invalid("repository has no default branch".into()));
        };
        let tree = head
            .tree
            .clone()
            .ok_or_else(|| Error::Invalid("default branch head is not a commit".into()))?;
        Ok(Self {
            branch,
            commit,
            tree,
            private: inventory.private,
        })
    }
}

/// The SBOM side of one image digest on `platforms`.
fn image_side(
    sboms: &ImageSboms,
    package: &str,
    digest: &str,
    platforms: &[String],
) -> patchula_lookup::images::Side {
    platforms
        .iter()
        .filter_map(|platform| {
            let key = (package.to_owned(), digest.to_owned(), platform.clone());
            Some((platform.clone(), sboms.get(&key)?.clone()))
        })
        .collect()
}
/// An extraction with the snapshot of the files it read.
#[derive(Serialize, Deserialize)]
struct Extracted {
    extraction: Extraction,
    snapshot: patchula_update::Snapshot,
}
// The repository-derived states below each keep one row per repository,
// holding the key the value answers for: a read under another key misses
// and a write replaces the row. Only the newest is ever read again — the
// scan and the sweep both ask about the head the run read — so a
// repository's rows stay one per state however many commits it sees.
// Reading the value still takes that key, as it did when the key was the
// scope: the commit comes from a head read under the run's own credential.
/// A repository's extraction at `commit` under the config `config_hash`
/// names.
#[derive(Serialize, Deserialize)]
struct CachedExtraction {
    commit: String,
    config_hash: String,
    extracted: Extracted,
}
#[derive(Serialize, Deserialize)]
struct LastRun(i64);
#[derive(Serialize, Deserialize)]
struct BranchHint(String);
/// A repository's config at `commit`, `None` when it has none.
#[derive(Serialize, Deserialize)]
struct RepoConfig {
    commit: String,
    schema_hash: String,
    config: Option<Config>,
}
/// The extraction of the files `files_hash` names under the config
/// `config_hash` names.
#[derive(Serialize, Deserialize)]
struct FileExtraction {
    files_hash: String,
    config_hash: String,
    extraction: Extraction,
}
/// The config the modules `files_hash` names evaluate to.
#[derive(Serialize, Deserialize)]
struct EvaluatedConfig {
    files_hash: String,
    schema_hash: String,
    config: Config,
}
/// Every held-back target `held` names for the dependency `key`: the
/// summary version and each blocked release in its class, as `(version,
/// update kind, target)`.
fn held_targets<'a>(
    key: &'a str,
    held: &'a patchula_report::HeldBack,
) -> impl Iterator<Item = (&'a str, &'a str, String)> + 'a {
    let kind = held.update_type.as_str();
    std::iter::once(&held.version)
        .chain(&held.versions)
        .map(move |version| {
            (
                version.as_str(),
                kind,
                patchula_update::identity::held_target(key, version, kind),
            )
        })
}
/// Every repository an installation's token reaches. One unreadable
/// entry fails the listing: a silently skipped repository would never be
/// updated and never be reported.
pub async fn installation_repositories(
    github: &Github,
) -> std::result::Result<Vec<model::ListedRepository>, patchula_github::Error> {
    github
        .rest_pages_envelope(
            "installation/repositories?per_page=100",
            |body: model::InstallationRepositories| body.repositories,
            |page| page.len() < 100,
        )
        .await
}
/// Why a repository without a config is skipped.
const NO_CONFIG: &str =
    "no patchula.pkl: the Count visits only repositories that invite him; add one to opt in";
#[derive(Serialize)]
pub(crate) struct CredentialScope {
    repository: String,
    credential_scope: String,
}
#[derive(Serialize)]
struct LookupHintScope {
    repository: String,
    inputs_hash: String,
    schema_hash: String,
    credential_scope: String,
}
/// The config schema's hash, which config-derived state is keyed by.
fn schema_hash() -> String {
    patchula_manager::hash(patchula_config::SCHEMA.as_bytes())
}
/// The scope of a repository's one row of a repository-derived state.
fn repository_scope(repository: &str) -> patchula_cache::RepositoryScope {
    patchula_cache::RepositoryScope {
        repository: repository.into(),
    }
}
impl State for LastRun {
    const NAMESPACE: &'static str = "last-run";
    const VERSION: u32 = 1;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for LookupHint {
    const NAMESPACE: &'static str = "lookup-hint";
    const VERSION: u32 = 4;
    // Not code-versioned: a hint only names what to prefetch. A stale one
    // costs a wasted read — `resolve_digests` re-reads or overrides it —
    // never a wrong answer, so `VERSION` covers the shape alone and a
    // release keeps the entries.
    type Scope = LookupHintScope;
}
impl State for BranchHint {
    const NAMESPACE: &'static str = "branch-hint";
    const VERSION: u32 = 1;
    // Not code-versioned for the same reason as `LookupHint`: a stale
    // default-branch guess costs one re-read of the authoritative branch.
    type Scope = CredentialScope;
}
impl State for RepoConfig {
    const NAMESPACE: &'static str = "config";
    const VERSION: u32 = 67;
    const CODE_VERSIONED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for CachedExtraction {
    const NAMESPACE: &'static str = "extract";
    const VERSION: u32 = 70;
    const CODE_VERSIONED: bool = true;
    // The snapshot keeps the text of every file with a dependency, which
    // in a large repository runs to megabytes of JSON.
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for FileExtraction {
    const NAMESPACE: &'static str = "files";
    const VERSION: u32 = 70;
    const CODE_VERSIONED: bool = true;
    const COMPRESSED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
impl State for EvaluatedConfig {
    const NAMESPACE: &'static str = "config-files";
    const VERSION: u32 = 67;
    const CODE_VERSIONED: bool = true;
    type Scope = patchula_cache::RepositoryScope;
}
type Entry = model::TreeEntry;

/// A catalog: whether the versions host may stand in, the package, and whom
/// a mise listing is made for (`Run` for every other source).
type LookupKey = (bool, PackageId, MiseAccess);
/// An image digest to resolve: the image and its reference.
type DigestKey = (String, String);
/// A package whose digest, image or SBOM read carried credentials, so the
/// report can mark what was found private.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Sent {
    /// A git ref's commit, read through `Sources::digest`.
    Git(String),
    /// A container image's tag digest, manifest config or SBOM.
    Image(String),
}
impl Sent {
    /// The key `dep`'s credentialed reads are recorded and checked under.
    fn of(dep: &Dependency) -> Self {
        if matches!(dep.source, Source::Docker | Source::Oci) {
            Self::Image(dep.package.clone())
        } else {
            Self::Git(dep.package.clone())
        }
    }
}
/// The repository each scoped mise key is looked up for: one that asked for
/// it. A `Public` key's token is scoped to it, so it is never the repository
/// the tool is released from.
type MiseVias = BTreeMap<LookupKey, MiseRepository>;
/// The versions each key's lookup describes; a key without an entry
/// describes every version.
type CatalogCandidates = BTreeMap<LookupKey, patchula_datasource::Candidates>;
type Catalogs = BTreeMap<LookupKey, std::result::Result<patchula_datasource::Catalog, Failure>>;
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
#[allow(dead_code)]
mod repository_head {
    use graphql_client::GraphQLQuery;

    /// `GitObjectID` scalar the generated types resolve as
    /// `super::GitObjectID`.
    type GitObjectID = String;

    /// `repository-head.graphql`, checked against the vendored GitHub
    /// schema. `repository` and `defaultBranchRef` are nullable — a
    /// repository the token cannot see or one with no commits — while
    /// `name`, a commit `target` and its `tree` are non-null once the ref
    /// exists.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "../github/graphql/schema.docs.graphql",
        query_path = "src/repository-head.graphql",
        response_derives = "Debug"
    )]
    pub struct RepositoryHeadQuery;
}
use repository_head::repository_head_query::{
    RepositoryHeadQueryRepositoryDefaultBranchRefTarget as HeadTarget,
    ResponseData as RepositoryHead,
};

/// The repository-head document, exported for tests that compare request
/// bodies.
pub const REPOSITORY_HEAD_QUERY: &str = repository_head::repository_head_query::QUERY;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct LookupHint {
    catalogs: BTreeSet<LookupKey>,
    digests: BTreeSet<DigestKey>,
    /// The mutable tag keys the last run's digest resolution wanted.
    tags: BTreeSet<DigestKey>,
    /// The image `(package, tag)` keys the last run's digest resolution
    /// wanted.
    images: BTreeSet<DigestKey>,
}

impl Engine {
    /// The cache scope of `repo`'s state under this engine's credential.
    pub(crate) fn credential_scope(&self, repo: &str) -> CredentialScope {
        CredentialScope {
            repository: repo.into(),
            credential_scope: self.github.credential_scope().into(),
        }
    }
    /// An installation engine for tests, on the same batch path as a
    /// caller-token run; production builds engines with `from_settings`.
    #[cfg(feature = "testing")]
    pub fn with_credentials(
        credentials: Arc<dyn patchula_github::Credentials>,
        cache: Cache,
        concurrency: usize,
        transport: Arc<dyn Transport>,
        http_options: patchula_http::Options,
        github_options: GithubOptions,
    ) -> Result<Self> {
        let github = Github::with_credentials(
            credentials.clone(),
            cache.clone(),
            github_options,
            transport.clone(),
        )?;
        Self::assemble(
            github,
            &Auth::Credentials(credentials),
            cache,
            concurrency,
            transport,
            http_options,
            patchula_tools::DEFAULT_CACHE_GIB,
        )
    }
    /// Settings change only between batches; warm clients and receipts stay intact.
    pub fn set_batch_options(&mut self, concurrency: usize, recheck: Recheck) -> Result<()> {
        check_concurrency(concurrency)?;
        self.concurrency = concurrency;
        self.recheck = recheck;
        Ok(())
    }
    /// The persistent tool caches' size cap in GiB; 0 turns them off.
    pub fn set_lockfile_cache_limit(&mut self, cache_gib: u64) {
        self.lockfile_cache_gib = cache_gib;
        self.lockfiles = self
            .lockfiles
            .take()
            .map(|runner| runner.with_cache_limit(cache_gib));
    }
    /// A server sets this before each run: `Some` for a queued batch,
    /// which serves catalogs the poller keeps fresh from the store; `None`
    /// for a remote run, which reads as the CLI does.
    pub fn set_watch(&mut self, watch: Option<Watch>) {
        self.watch = watch;
    }
    /// A server sets this between batches as its settings change.
    pub fn set_advertised_server(&mut self, url: Option<String>) {
        self.advertised_server = url;
    }
    pub fn with_recheck(mut self, recheck: Recheck) -> Self {
        self.recheck = recheck;
        self
    }
    #[cfg(feature = "testing")]
    pub fn with_transport(
        token: &str,
        cache: Cache,
        concurrency: usize,
        transport: Arc<dyn Transport>,
    ) -> Result<Self> {
        Self::with_http_options(token, cache, concurrency, transport, Default::default())
    }
    #[cfg(feature = "testing")]
    pub fn with_http_options(
        token: &str,
        cache: Cache,
        concurrency: usize,
        transport: Arc<dyn Transport>,
        http_options: patchula_http::Options,
    ) -> Result<Self> {
        let github = Github::with_transport(
            token,
            cache.clone(),
            GithubOptions {
                concurrency: http_options.github_limit(),
                ..Default::default()
            },
            transport.clone(),
        )?;
        Self::assemble(
            github,
            &Auth::Token(token.into()),
            cache,
            concurrency,
            transport,
            http_options,
            patchula_tools::DEFAULT_CACHE_GIB,
        )
    }
    /// Everything every constructor shares once its GitHub client exists:
    /// the lockfile runner under the same identity as `github`, the cached
    /// HTTP client and the sources over both.
    fn assemble(
        github: Github,
        auth: &Auth,
        cache: Cache,
        concurrency: usize,
        transport: Arc<dyn Transport>,
        mut http_options: patchula_http::Options,
        lockfile_cache_gib: u64,
    ) -> Result<Self> {
        check_concurrency(concurrency)?;
        // Limited before the runner is cloned into `sources` for Nix
        // lookups, so every copy shares the limit.
        let lockfiles = cache.workspace_dir().map(|path| {
            let runner = match auth {
                Auth::Token(token) => patchula_tools::Runner::new(path.into(), token),
                Auth::Credentials(credentials) => patchula_tools::Runner::new(path.into(), "")
                    .with_credentials(credentials.clone()),
            };
            runner
                .with_cache_limit(lockfile_cache_gib)
                .with_registries(&http_options.credentials)
        });
        let mut registries: Vec<&str> = http_options
            .credentials
            .iter()
            .map(patchula_http::Credential::scope)
            .collect();
        registries.sort_unstable();
        let registry_scope = patchula_manager::hash(&serde_json::to_vec(&registries)?);
        http_options.rules = patchula_datasource::registry_rules(&http_options);
        let http = Cached::with_options(cache.clone(), transport, http_options)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let sources = Sources::new(github.clone(), http.clone(), cache.clone());
        let mut engine = Self {
            lockfiles,
            lockfile_cache_gib,
            github,
            http,
            sources,
            cache,
            concurrency,
            extraction_hits: AtomicU64::new(0),
            recheck: Recheck::default(),
            versions_host_override: None,
            advisories: false,
            installation: matches!(auth, Auth::Credentials(_)),
            advertised_server: None,
            progress: Arc::new(()),
            registry_scope,
            watch: None,
            probe_resume: std::sync::atomic::AtomicI64::new(0),
        };
        engine.look_up_mise_tools_with_runner();
        Ok(engine)
    }
    /// Tool versions come from the pinned mise in the lockfile runner's tool
    /// store, through its executor. An in-memory cache has neither.
    fn look_up_mise_tools_with_runner(&mut self) {
        if let Some(runner) = &self.lockfiles {
            self.sources = self
                .sources
                .clone()
                .with_mise(runner.mise_lookup())
                .with_nix(std::sync::Arc::new(RunnerFlakes(runner.clone())));
        }
    }
    pub fn with_lockfile_runner(mut self, runner: patchula_tools::Runner) -> Self {
        self.lockfiles = Some(runner.with_cache_limit(self.lockfile_cache_gib));
        self.look_up_mise_tools_with_runner();
        self
    }
    /// Seed the lockfile tool store from this mise data directory's installs.
    pub fn with_tool_seed(mut self, mise_data: std::path::PathBuf) -> Self {
        self.lockfiles = self.lockfiles.map(|runner| runner.with_seed(mise_data));
        self
    }
    /// Report each stage of a batch as it runs.
    pub fn with_progress(mut self, progress: Arc<dyn Progress>) -> Self {
        self.progress = progress;
        self
    }
    pub fn with_versions_host(mut self, enabled: bool) -> Self {
        self.versions_host_override = Some(enabled);
        self
    }
    /// Check dependencies against OSV.dev where a repository's config allows
    /// it. Off by default, so offline callers never reach the advisory API.
    pub fn with_advisories(mut self) -> Self {
        self.advisories = true;
        self
    }
    /// The one engine construction the CLI and the server share. Operator
    /// `settings` supply the HTTP options, GitHub options, registry
    /// `credentials` (already resolved for this caller) and the lockfile
    /// cache limit; `auth` is the GitHub identity; `concurrency` and `recheck`
    /// are the batch's current values. Advisory checks are on, as both entry
    /// points run them.
    pub async fn from_settings(
        settings: &patchula_config::settings::Settings,
        credentials: Vec<patchula_http::Credential>,
        auth: Auth,
        concurrency: usize,
        recheck: Recheck,
        cache: Cache,
        transport: Arc<dyn Transport>,
    ) -> Result<Self> {
        self::settings::check(settings)
            .map_err(|(_, message)| Error::Configuration(message.to_owned()))?;
        let mut http_options = self::settings::http_options(settings);
        http_options.credentials = credentials;
        let github_options = self::settings::github_options(settings);
        let github = match &auth {
            // A token run is the CLI's: its GitHub concurrency is the HTTP
            // options' GitHub host limit, not the server's setting. Its cache
            // scope is the token's reach when GitHub reports one, so an
            // installation token minted per run still finds the last run's
            // entries.
            Auth::Token(token) => {
                Github::with_transport(
                    token,
                    cache.clone(),
                    GithubOptions {
                        concurrency: http_options.github_limit(),
                        write_burst: github_options.write_burst,
                        ..Default::default()
                    },
                    transport.clone(),
                )?
                .identify()
                .await
            }
            Auth::Credentials(credentials) => Github::with_credentials(
                credentials.clone(),
                cache.clone(),
                github_options,
                transport.clone(),
            )?,
        };
        let mut engine = Self::assemble(
            github,
            &auth,
            cache,
            concurrency,
            transport,
            http_options,
            settings.lockfiles.cache_gib,
        )?
        .with_recheck(recheck);
        engine.advisories = true;
        Ok(engine)
    }
    /// The repository `repo`'s mise lookups are made for; none for a local
    /// directory, which no token can be scoped to.
    fn mise_repository(repo: &Work) -> Option<MiseRepository> {
        (!repo.local).then(|| MiseRepository {
            name: repo.report.repository.clone(),
            private: repo.private,
        })
    }
    /// Whom `dep`'s mise listing in `repo` is made for, as
    /// `Sources::mise_access` decides; `Run` for every other source.
    fn mise_access(&self, repo: &Work, dep: &Dependency) -> MiseAccess {
        if dep.source != Source::Mise {
            return MiseAccess::Run;
        }
        self.sources
            .mise_access(Self::mise_repository(repo).as_ref(), &dep.package)
    }
    fn catalog_key(&self, repo: &Work, dep: &Dependency) -> LookupKey {
        let config = repo.config.as_ref();
        let enabled = self
            .versions_host_override
            .unwrap_or_else(|| config.is_none_or(|config| config.use_versions_host));
        let mut id = dep.id();
        // A flake input is looked up by the reference it was written with: the
        // same repository can be followed on different branches.
        if dep.source == Source::Nix {
            id.name.clone_from(&dep.current);
        }
        // A Pkl package whose name gives no repository, or a URI that pins a
        // checksum, is looked up from its declared version: its metadata
        // names the repository, and each newer version needs its own
        // metadata's checksum.
        if dep.source == Source::Pkl
            && id.is_public()
            && (dep.digest.is_some() || PklPackage::parse(&dep.package).is_none())
        {
            id.name = patchula_config::pkl_pinned_name(&dep.package, &dep.current);
        }
        (enabled, id, self.mise_access(repo, dep))
    }
    /// The catalog for `key`, and what the requests made for it sent.
    async fn lookup_key(
        sources: &Sources,
        key: &LookupKey,
        vias: &MiseVias,
        candidates: &CatalogCandidates,
    ) -> (
        std::result::Result<patchula_datasource::Catalog, Failure>,
        patchula_http::Sent,
    ) {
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
    pub async fn lookup(&self, options: Options) -> Result<Report> {
        self.lookup_at(options, chrono::Utc::now()).await
    }
    pub async fn lookup_at(
        &self,
        options: Options,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Report> {
        self.lookup_work_at(options, now, false, false)
            .await
            .map(|(report, _)| report)
    }
    pub async fn run(
        &self,
        options: Options,
        dry_run: bool,
        allow_lockfile_pending: bool,
    ) -> Result<Report> {
        self.run_at(options, dry_run, allow_lockfile_pending, chrono::Utc::now())
            .await
    }
    pub async fn run_at(
        &self,
        options: Options,
        dry_run: bool,
        allow_lockfile_pending: bool,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Report> {
        self.run_recorded_at(options, dry_run, allow_lockfile_pending, now, false)
            .await
            .map(|ran| ran.report)
    }
    /// A run, with what each repository that ended it complete read, for
    /// the server to settle as its input rows, and the Count's open PRs as
    /// the run left them and each repository's visibility as the run read
    /// it, for its public record.
    pub async fn run_settled_at(
        &self,
        options: Options,
        dry_run: bool,
        allow_lockfile_pending: bool,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Ran> {
        self.run_recorded_at(options, dry_run, allow_lockfile_pending, now, true)
            .await
    }
    /// A lookup, with what each repository that ended it complete read, as
    /// a server run would settle it.
    #[cfg(feature = "testing")]
    pub async fn lookup_settled_at(
        &self,
        options: Options,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(Report, Settled)> {
        let (report, mut work) = self.lookup_work_at(options, now, false, true).await?;
        Ok((report, settled(&mut work)))
    }
    /// A run; `record` builds what each complete repository read, which is
    /// otherwise empty.
    async fn run_recorded_at(
        &self,
        options: Options,
        dry_run: bool,
        allow_lockfile_pending: bool,
        now: chrono::DateTime<chrono::Utc>,
        record: bool,
    ) -> Result<Ran> {
        if options.local.is_some() && !dry_run {
            return Err(Error::Configuration(
                "a local directory is never written; read it with lookup or run --dry-run".into(),
            ));
        }
        let started = Instant::now();
        let (mut report, work) = self.lookup_work_at(options, now, !dry_run, record).await?;
        let write_started = Instant::now();
        let before = self.github.stats().await;
        // Each `Work` carries its own report row, so the write pairs them by
        // identity: no positional zip, and the report is rebuilt from the
        // rows the pipeline actually wrote.
        let write = write::Write::new(self, now, dry_run, allow_lockfile_pending);
        // Repositories write side by side — their reads and lockfile tools
        // overlap each other's governor-paced writes — and the actions they
        // return join the report in the same sorted order they would in a
        // sequential pass, so the report is identical.
        //
        // A repository's error does not cancel the others: dropping one
        // mid-write could leave a published branch without its pull request.
        // Every repository runs to the end, and the run fails with the first
        // error in repository order, so which error it reports does not
        // depend on timing.
        let mut finished: Vec<(String, Result<(Work, write::Written)>)> = stream::iter(work)
            .map(|mut work| {
                let write = &write;
                async move {
                    let name = work.report.repository.clone();
                    // A repository without a config, or one the lookup did
                    // not complete, writes nothing: the inventory, if read
                    // unfiltered, still shows every open PR of his.
                    let idle = match work.inventory.as_ref() {
                        Some(inventory)
                            if work.config.is_none() || work.report.status != Status::Complete =>
                        {
                            // A receipts read that fails leaves no view:
                            // the record lists instead.
                            patchula_update::open::unwritten(&self.cache, inventory, &name)
                                .await
                                .ok()
                                .flatten()
                        }
                        _ => None,
                    };
                    let done = write.repository(&mut work).await.map(|mut done| {
                        if done.open.is_none() {
                            done.open = idle;
                        }
                        if let Some(observed) = &mut work.observed {
                            observed.wrote(&done, patchula_cache::clock::unix_ms());
                        }
                        (work, done)
                    });
                    (name, done)
                }
            })
            .buffer_unordered(self.concurrency)
            .collect()
            .await;
        finished.sort_by(|a, b| a.0.cmp(&b.0));
        let written: Vec<(Work, write::Written)> = finished
            .into_iter()
            .map(|(_, done)| done)
            .collect::<Result<_>>()?;
        let mut work = Vec::with_capacity(written.len());
        let mut branches = Vec::new();
        let mut pull_requests = Vec::new();
        let mut open = OpenPulls::new();
        for (w, mut done) in written {
            if let Some(mut pulls) = done.open {
                // A PR the run closed or merged is no longer open, whatever
                // view the write left of it, nor is one whose head branch
                // it deleted: GitHub closes that PR.
                pulls.retain(|pr| {
                    !done.pull_requests.iter().any(|action| {
                        action.number == Some(pr.number)
                            && matches!(
                                action.status,
                                PullRequestStatus::Closed | PullRequestStatus::Merged
                            )
                    }) && !done.branches.iter().any(|action| {
                        action.branch == pr.head.branch && action.status == BranchStatus::Deleted
                    })
                });
                open.insert(w.report.repository.clone(), pulls);
            }
            work.push(w);
            branches.append(&mut done.branches);
            pull_requests.append(&mut done.pull_requests);
        }
        write.record_runs(&mut work).await;
        let settled = if record {
            settled(&mut work)
        } else {
            Settled::new()
        };
        let visibility = work
            .iter()
            .filter_map(|w| Some((w.report.repository.clone(), w.private?)))
            .collect();
        report.repositories = work.into_iter().map(|w| w.report).collect();
        branches.sort_by(|a, b| (&a.repository, &a.branch).cmp(&(&b.repository, &b.branch)));
        report.actions = Some(patchula_report::Actions {
            schema_version: patchula_report::ACTIONS_SCHEMA_VERSION,
            dry_run,
            branches,
            pull_requests,
        });
        if let Some(stats) = &mut report.stats {
            let after = self.github.stats().await;
            stats.requests += after.requests - before.requests;
            stats.not_modified += after.not_modified - before.not_modified;
            stats
                .phase_micros
                .insert("write".into(), micros(write_started));
            stats.phase_micros.insert("total".into(), micros(started));
        }
        report.validate()?;
        Ok(Ran {
            report,
            settled,
            open,
            visibility,
        })
    }
    /// When this repository last completed a real run. Schedule windows are
    /// due when one of their times falls between that run and this one.
    pub(crate) async fn last_run(
        &self,
        repo: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        let scope = patchula_cache::RepositoryScope {
            repository: repo.into(),
        };
        let run = self.cache.state::<LastRun>(&scope).await?;
        Ok(run.and_then(|run| chrono::DateTime::from_timestamp(run.0, 0)))
    }
    async fn record_run(&self, repo: &str, now: chrono::DateTime<chrono::Utc>) -> Result<()> {
        let scope = patchula_cache::RepositoryScope {
            repository: repo.into(),
        };
        self.cache
            .set_state(&scope, &LastRun(now.timestamp()))
            .await?;
        Ok(())
    }
    async fn lookup_work_at(
        &self,
        options: Options,
        now: chrono::DateTime<chrono::Utc>,
        read_controls: bool,
        record: bool,
    ) -> Result<(Report, Vec<Work>)> {
        if options.config.is_some() && options.config_dir.is_some() {
            return Err(Error::Configuration(
                "--config and --config-dir are mutually exclusive".into(),
            ));
        }
        if options.local.is_some() && !options.repositories.is_empty() {
            return Err(Error::Configuration(
                "a local directory is read alone; name no repositories with it".into(),
            ));
        }
        // Packages any of whose digest, image or SBOM reads carried
        // credentials, as their catalogs' lookups record too.
        let sent = std::sync::Mutex::new(BTreeSet::<Sent>::new());
        let sent = &sent;
        let total = Instant::now();
        let _total_span = PhaseTrace::new("total");
        let before_g = self.github.stats().await;
        let before_h = self.http.stats();
        let before_hits = self.extraction_hits.load(Ordering::Relaxed);
        let started = Instant::now();
        let phase = PhaseTrace::new("discovery");
        let discovery = self.discover(&options).await?;
        let discovery_time = micros(started);
        drop(phase);
        let scanned = self
            .scan_all(&discovery, &options, read_controls, sent)
            .await?;
        let extraction_time = scanned.extraction;
        #[cfg(not(feature = "testing"))]
        let tail = self
            .lookup_tail(&discovery, scanned, now, sent, record)
            .await?;
        #[cfg(feature = "testing")]
        let tail = {
            let (tail, reads) =
                inputs::logged(self.lookup_tail(&discovery, scanned, now, sent, record)).await;
            let tail = tail?;
            // The completeness guard: each read a lookup stage sent to a
            // source is one of some repository's inputs. Every repository
            // that reads anything has inputs, complete or not, so the check
            // holds whichever repositories failed.
            let missing = inputs::unlisted(&reads, &tail.work);
            assert!(
                missing.is_empty(),
                "the run read what no repository's inputs list: {missing:#?}"
            );
            tail
        };
        let lookups = tail.lookups;
        let work = tail.work;
        let after_g = self.github.stats().await;
        let after_h = self.http.stats();
        let report = Report {
            schema_version: SCHEMA_VERSION,
            repositories: work.iter().map(|w| w.report.clone()).collect(),
            actions: None,
            stats: Some(patchula_report::Stats {
                requests: after_g.requests + after_h.requests
                    - before_g.requests
                    - before_h.requests,
                not_modified: after_g.not_modified + after_h.not_modified
                    - before_g.not_modified
                    - before_h.not_modified,
                cache_hits: after_h.cache_hits - before_h.cache_hits + after_g.not_modified
                    - before_g.not_modified
                    + lookups.evidence.values().filter(|e| e.reused).count() as u64,
                extraction_hits: self.extraction_hits.load(Ordering::Relaxed) - before_hits,
                lookups: lookups.catalogs.len() as u64,
                phase_micros: BTreeMap::from([
                    ("discovery".into(), discovery_time),
                    ("extraction".into(), extraction_time),
                    ("lookup".into(), tail.lookup),
                    ("policy".into(), tail.policy),
                    ("digest".into(), tail.digest),
                    ("image".into(), tail.image),
                    ("total".into(), micros(total)),
                ]),
            }),
        };
        // A `run` attaches `actions` after the writes and validates again;
        // a repository that raced here is `stale` before that section exists.
        report.validate_before_actions()?;
        Ok((report, work))
    }

    /// The catalogs for `keys`, and what each key's lookup sent. A Pkl
    /// package's catalog is its repository's release catalog narrowed to
    /// its own tags, so each repository is fetched once, in the release
    /// batches, however many of its packages the run holds:
    /// `apple/pkl-pantry` publishes dozens. A pinned Pkl key (see
    /// [`patchula_config::pkl_pinned_name`]) finds its repository through
    /// its declared version's metadata when its name does not give it, and
    /// keeps only the releases its host serves, each with its checksum.
    async fn catalogs(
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
        /// Independent catalog lookups run this many at once.
        const LOOKUP_FAN_OUT: usize = 100;
        /// Forge tag catalogs run this many at once, beside the others:
        /// enough to keep a forge's request slots busy while chains wait on
        /// their date pages.
        const CHAIN_FAN_OUT: usize = 32;
        let (releases, others): (Vec<_>, Vec<_>) = keys
            .into_iter()
            .partition(|(_, id, _)| id.source == Source::GithubReleases && id.is_public());
        let (chains, others): (Vec<_>, Vec<_>) = others.into_iter().partition(chained);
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
                let catalogs: Vec<(
                    LookupKey,
                    (std::result::Result<_, Failure>, patchula_http::Sent),
                )> = match batch {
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
        let lookup = |key: LookupKey| async move {
            let result = Self::lookup_key(sources, &key, vias, candidates).await;
            self.progress.advance(1);
            (key, result)
        };
        let chains = stream::iter(chains)
            .map(lookup)
            .buffer_unordered(CHAIN_FAN_OUT)
            .collect::<Vec<_>>();
        let others = stream::iter(others)
            .map(lookup)
            .buffer_unordered(LOOKUP_FAN_OUT)
            .collect::<Vec<_>>();
        let (groups, chains, others) = tokio::join!(batched, chains, others);
        let mut results = Catalogs::new();
        let mut sends = Sends::new();
        for (key, (result, sent)) in chains
            .into_iter()
            .chain(others)
            .chain(groups.into_iter().flatten())
        {
            sends.insert(key.clone(), sent);
            results.insert(key, result);
        }
        (results, sends)
    }
    async fn repositories(&self) -> Result<Vec<String>> {
        // One unreadable entry fails the listing: a silently skipped
        // repository would never be updated and never be reported.
        let repos = if self.installation {
            installation_repositories(&self.github).await?
        } else {
            self.github
                .rest_pages::<model::ListedRepository>("user/repos?per_page=100", |_| false)
                .await?
        };
        Ok(repos.into_iter().map(|repo| repo.full_name).collect())
    }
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
    async fn scan(&self, repo: &str, override_config: Option<&Config>) -> Result<Work> {
        let hint_scope = self.credential_scope(repo);
        let hint = self
            .cache
            .state::<BranchHint>(&hint_scope)
            .await?
            .map(|hint| hint.0);
        let (branch, commit, tree_sha, private) = if let Some(hint) = hint.as_deref() {
            // Conditional REST heads are faster than GraphQL snapshots on the
            // measured warm path. Revalidate metadata and the hinted branch in
            // parallel; a rename retries only the newly authoritative branch.
            let metadata_path = format!("repos/{repo}");
            let (metadata, head) = tokio::join!(
                self.github.get_fresh::<model::Repository>(&metadata_path),
                self.head(repo, hint)
            );
            let metadata = metadata?;
            let private = metadata.private;
            let branch = metadata.default_branch;
            let head = if branch == hint {
                head?
            } else {
                self.head(repo, &branch).await?
            };
            let commit = head.commit.sha;
            let tree = head
                .commit
                .commit
                .map(|detail| detail.tree.sha)
                .ok_or_else(|| Error::Invalid("commit has no tree".into()))?;
            (branch, commit, tree, private)
        } else {
            let (owner, name) = repo.split_once('/').expect("validated repository");
            let data = self
                .github
                .graphql::<RepositoryHead>(
                    REPOSITORY_HEAD_QUERY,
                    serde_json::json!({"owner":owner,"name":name}),
                )
                .await?;
            let repository = data.repository;
            let private = repository.as_ref().map(|repository| repository.is_private);
            let head = repository
                .and_then(|repository| repository.default_branch_ref)
                .ok_or_else(|| Error::Invalid("repository has no default branch".into()))?;
            let Some(HeadTarget::Commit(target)) = head.target else {
                return Err(Error::Invalid("default branch head is not a commit".into()));
            };
            (head.name, target.oid, target.tree.oid, private)
        };
        // An unchanged hint is not rewritten: the write would be a writer
        // round trip on every scan for nothing.
        if hint.as_deref() != Some(branch.as_str()) {
            self.cache
                .set_state(&hint_scope, &BranchHint(branch.clone()))
                .await?;
        }
        self.scan_at(
            repo,
            override_config,
            ScanHead {
                branch,
                commit,
                tree: tree_sha,
                private,
            },
        )
        .await
    }
    /// The scan of `repo` at a head already read: a server run's comes
    /// from its inventory, so the scan sends no head request of its own.
    async fn scan_at(
        &self,
        repo: &str,
        override_config: Option<&Config>,
        head: ScanHead,
    ) -> Result<Work> {
        let mut report = repo_report(repo, Status::Complete, None);
        report.default_branch = Some(head.branch);
        report.commit = Some(head.commit.clone());
        let mut work = self
            .extract(repo, override_config, report, head.commit, &head.tree)
            .await?;
        work.private = head.private;
        Ok(work)
    }
    /// A repository read from disk: the same config discovery, file selection
    /// and Git blob identities as one read through the API.
    async fn scan_local(
        &self,
        dir: &std::path::Path,
        repo: &str,
        override_config: Option<&Config>,
    ) -> Result<Work> {
        let config = match override_config {
            Some(config) => config.clone(),
            None => {
                match patchula_config::discover(dir).map_err(|e| Error::Invalid(e.to_string()))? {
                    Some(path) => tokio::task::spawn_blocking(move || {
                        patchula_config::load(&path).map_err(|e| format!("{e:?}"))
                    })
                    .await
                    .map_err(|e| Error::Invalid(e.to_string()))?
                    .map_err(Error::Invalid)?,
                    None => {
                        return Ok(Work::empty(
                            repo_report(repo, Status::Skipped, Some(NO_CONFIG.into())),
                            None,
                        ));
                    }
                }
            }
        };
        let scanner = Scanner::new(&config).map_err(Error::Invalid)?;
        // The local source reads synchronously; the whole view runs on the
        // blocking pool so a large checkout does not stall engine workers.
        let dir = dir.to_owned();
        let view_config = config.clone();
        let (view, scanner) = tokio::task::spawn_blocking(move || {
            futures_executor::block_on(repository::local_view(&dir, &scanner, &view_config))
                .map(|view| (view, scanner))
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))??;
        let config_hash = patchula_manager::hash(&serde_json::to_vec(&config)?);
        let cached = match self.extract_view(repo, scanner, view, config_hash).await? {
            Ok((cached, _)) => cached,
            Err(reason) => {
                return Ok(Work::empty(
                    repo_report(repo, Status::Error, Some(reason)),
                    Some(config),
                ));
            }
        };
        let mut report = repo_report(repo, Status::Complete, None);
        // Plans are based on a commit; a directory's stands in as a hash of
        // its selected files, stable until they change.
        let snapshot = &cached.snapshot;
        let shas: BTreeMap<&String, &String> = snapshot
            .files
            .iter()
            .map(|(path, file)| (path, &file.sha))
            .chain(snapshot.blobs.iter().map(|(path, blob)| (path, &blob.sha)))
            .collect();
        report.commit = Some(patchula_manager::hash(&serde_json::to_vec(
            &shas.into_iter().collect::<Vec<_>>(),
        )?));
        report.default_branch = Some("local".into());
        Ok(Work::from_extraction(report, config, cached))
    }
    /// The extraction of `view` with the snapshot it was read from, and
    /// whether a commit may keep it (`extract_files`), or the view's
    /// refusal.
    async fn extract_view(
        &self,
        repo: &str,
        scanner: Scanner,
        view: repository::View,
        config_hash: String,
    ) -> Result<std::result::Result<(Extracted, bool), String>> {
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
        let (mut extraction, durable) = self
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
        Ok(Ok((
            Extracted {
                extraction,
                snapshot,
            },
            durable,
        )))
    }
    /// The extraction of `files` under the config `config_hash` names, and
    /// whether a commit may keep it. Extraction is a function of the config,
    /// the files it reads and the parent POMs fetched for it, so a checkout
    /// or commit that leaves those as they were, whatever else it changes,
    /// reuses the earlier result without scanning. Unlike a commit, the
    /// same files recur across releases, so the key carries the version as
    /// well as the namespace. The repository keeps the newest files'
    /// extraction only. A parent POM that could not be fetched leaves the
    /// result unkept, so the next run asks again; one no repository has is
    /// in the key, but a commit does not keep it either, since the parent
    /// may yet be published.
    async fn extract_files(
        &self,
        repo: &str,
        scanner: Scanner,
        files: patchula_manager::Files,
        config_hash: String,
    ) -> Result<(Extraction, bool)> {
        let scanner = Arc::new(scanner);
        let files = Arc::new(files);
        let parents = self.maven_parents(&scanner, &files).await?;
        let failed = parents
            .values()
            .any(|fetched| matches!(fetched, patchula_manager::Fetched::Failed(_)));
        let durable = parents
            .values()
            .all(|fetched| matches!(fetched, patchula_manager::Fetched::Pom(_)));
        let scope = repository_scope(repo);
        let files_hash = if parents.is_empty() {
            patchula_manager::hash_json(&*files)?
        } else {
            patchula_manager::hash_json(&(&*files, parents.iter().collect::<Vec<_>>()))?
        };
        if !failed
            && let Some(saved) = self.cache.state::<FileExtraction>(&scope).await?
            && saved.files_hash == files_hash
            && saved.config_hash == config_hash
        {
            self.extraction_hits.fetch_add(1, Ordering::Relaxed);
            return Ok((saved.extraction, durable));
        }
        let extraction =
            tokio::task::spawn_blocking(move || scanner.extract_with(&files, &parents))
                .await
                .map_err(|e| Error::Invalid(e.to_string()))?
                .map_err(Error::Invalid)?;
        let saved = FileExtraction {
            files_hash,
            config_hash,
            extraction,
        };
        if !failed {
            self.cache.set_state(&scope, &saved).await?;
        }
        Ok((saved.extraction, durable && !failed))
    }
    /// The parent POMs outside the repository its Maven builds name,
    /// fetched in rounds, each parent's own parent in the next, through the
    /// shared HTTP client, which keeps operator credentials to the hosts
    /// their entries cover. A chain deeper than the rounds allow, or more
    /// parents than the cap, stays unfetched, and the lookups that need
    /// them fail.
    async fn maven_parents(
        &self,
        scanner: &Arc<Scanner>,
        files: &Arc<patchula_manager::Files>,
    ) -> Result<patchula_manager::RemotePoms> {
        const ROUNDS: usize = 8;
        const MOST: usize = 64;
        let mut fetched = patchula_manager::RemotePoms::new();
        for _ in 0..ROUNDS {
            let (scanner, files, known) = (scanner.clone(), files.clone(), fetched.clone());
            let needs = tokio::task::spawn_blocking(move || scanner.maven_parents(&files, &known))
                .await
                .map_err(|e| Error::Invalid(e.to_string()))?;
            let needs: Vec<_> = needs
                .into_iter()
                .filter(|need| !fetched.contains_key(need))
                .take(MOST.saturating_sub(fetched.len()))
                .collect();
            if needs.is_empty() {
                break;
            }
            let answers = futures_util::future::join_all(needs.iter().map(|need| {
                self.sources.maven_pom(
                    &need.repositories,
                    &need.group,
                    &need.artifact,
                    &need.version,
                )
            }))
            .await;
            for (need, answer) in needs.into_iter().zip(answers) {
                let answer = match answer {
                    Ok(Some(text)) => patchula_manager::Fetched::Pom(text),
                    Ok(None) => patchula_manager::Fetched::Missing,
                    Err(error) => patchula_manager::Fetched::Failed(error.to_string()),
                };
                fetched.insert(need, answer);
            }
        }
        Ok(fetched)
    }
    async fn head(&self, repo: &str, branch: &str) -> Result<model::BranchHead> {
        let mut url = self
            .github
            .api_url()
            .join(&format!("repos/{repo}/branches/"))
            .expect("validated repository");
        url.path_segments_mut()
            .expect("https URL")
            .pop_if_empty()
            .push(branch);
        Ok(self.github.get_fresh(url.as_str()).await?)
    }
    async fn extract(
        &self,
        repo: &str,
        override_config: Option<&Config>,
        mut report: Repository,
        commit: String,
        tree_sha: &str,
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
        let cached: Extracted =
            if let Some(cached) = self.saved_extraction(repo, &commit, &config_hash).await? {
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
                let (cached, durable) = match self
                    .extract_view(repo, scanner, view, config_hash.clone())
                    .await?
                {
                    Ok(extracted) => extracted,
                    Err(reason) => {
                        report.status = Status::Error;
                        report.reason = Some(reason);
                        return Ok(Work::empty(report, Some(config)));
                    }
                };
                // A parent POM not fetched, or not yet published, is asked
                // for again on the next run of this commit.
                if !durable {
                    return Ok(Work::from_extraction(report, config, cached));
                }
                let saved = CachedExtraction {
                    commit,
                    config_hash,
                    extracted: cached,
                };
                self.cache
                    .set_state(&repository_scope(repo), &saved)
                    .await?;
                saved.extracted
            };
        Ok(Work::from_extraction(report, config, cached))
    }
    /// The repository's saved config at `commit`: `Some(None)` when it has
    /// none, `None` when no config is saved for that commit.
    async fn saved_config(&self, repo: &str, commit: &str) -> Result<Option<Option<Config>>> {
        Ok(self
            .cache
            .state::<RepoConfig>(&repository_scope(repo))
            .await?
            .filter(|saved| saved.commit == commit && saved.schema_hash == schema_hash())
            .map(|saved| saved.config))
    }
    /// The repository's saved extraction at `commit` under the config
    /// `config_hash` names.
    async fn saved_extraction(
        &self,
        repo: &str,
        commit: &str,
        config_hash: &str,
    ) -> Result<Option<Extracted>> {
        Ok(self
            .cache
            .state::<CachedExtraction>(&repository_scope(repo))
            .await?
            .filter(|saved| saved.commit == commit && saved.config_hash == config_hash)
            .map(|saved| saved.extracted))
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
/// `Runner::flake_prefetch` as the datasource's `Flakes`: the tool crate
/// cannot name datasource, so the engine adapts the runner here.
struct RunnerFlakes(patchula_tools::Runner);
impl patchula_datasource::Flakes for RunnerFlakes {
    fn prefetch<'a>(
        &'a self,
        reference: &'a str,
        token: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::result::Result<Vec<u8>, String>> + Send + 'a>,
    > {
        Box::pin(self.0.flake_prefetch(reference, token))
    }
}

/// Mark a repository failed. The first failure of a run names the reason;
/// later ones add nothing, so the cause is never replaced by a consequence.
fn fail(repo: &mut patchula_report::Repository, reason: impl Into<String>) {
    if repo.status != Status::Error {
        repo.status = Status::Error;
        repo.reason = Some(reason.into());
    }
}

/// Mark a repository stale: it changed under the run, so the run stopped
/// before writing against the old view and a rerun retries it. Only a
/// still-complete repository can go stale — a failure outranks a later race.
fn stale(repo: &mut patchula_report::Repository, reason: impl Into<String>) {
    if repo.status == Status::Complete {
        repo.status = Status::Stale;
        repo.reason = Some(reason.into());
    }
}

fn micros(start: Instant) -> u64 {
    start.elapsed().as_micros().min(u64::MAX as u128) as u64
}
/// Whether `concurrency` is one the engine runs with: 1 to
/// [`MAX_CONCURRENCY`].
pub fn check_concurrency(concurrency: usize) -> Result<()> {
    if (1..=MAX_CONCURRENCY).contains(&concurrency) {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "concurrency must be 1..{MAX_CONCURRENCY}"
        )))
    }
}
fn validate_repo(repo: &str) -> Result<()> {
    if patchula_config::settings::valid_repo(repo) {
        Ok(())
    } else if !repo.contains('/') {
        Err(Error::Invalid(format!("expected owner/repo, got {repo}")))
    } else {
        Err(Error::Invalid("invalid repository identity".into()))
    }
}
/// A local directory reports as `local/<directory name>`; a name that is
/// not a valid repository name reports as `local/<hash of the name>` so the
/// identity validates and stays the same on every run.
fn local_name(dir: &std::path::Path) -> String {
    let name = dir
        .canonicalize()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "directory".into());
    let local = format!("local/{name}");
    if patchula_config::settings::valid_repo(&local) {
        local
    } else {
        format!("local/{}", patchula_manager::hash(name.as_bytes()))
    }
}
/// A warning about one dependency's lookup or evaluation, named for it:
/// it leaves only that package uncertain.
fn package_warning(dep: &Dependency, message: impl std::fmt::Display) -> Warning {
    Warning::new(
        Scope::Package {
            source: dep.source,
            package: dep.package.clone(),
        },
        format!("{}: {message}", dep.name),
    )
}
fn lookup_failure(dep: &Dependency, failure: &Failure, message: String) -> LookupFailure {
    LookupFailure {
        manager: dep.manager,
        path: dep.file.clone(),
        name: dep.name.clone(),
        package: dep.package.clone(),
        datasource: dep.source,
        kind: failure.kind,
        message,
    }
}
/// A repository's report row with `status` and `reason` and nothing
/// extracted or found.
pub fn repo_report(repo: &str, status: Status, reason: Option<String>) -> Repository {
    Repository {
        repository: repo.into(),
        status,
        reason,
        package_files: Vec::new(),
        warnings: Vec::new(),
        skipped: Vec::new(),
        notices: Vec::new(),
        lookup_failures: Vec::new(),
        tooling: Vec::new(),
        default_branch: None,
        commit: None,
    }
}
fn skipped(skipped: &[patchula_manager::Skipped]) -> Vec<patchula_report::Skipped> {
    skipped
        .iter()
        .map(|s| patchula_report::Skipped {
            manager: s.manager,
            path: s.file.clone(),
            line: s.line,
            value: s.value.clone(),
            reason: s.reason.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchula_http::{Exchange, Transport};

    /// Forge tag catalogs run in their own fan-out; registry keys don't.
    #[test]
    fn forge_tag_catalogs_are_chained() {
        let key = |source, name: &str| (false, PackageId::public(source, name), MiseAccess::Run);
        assert!(chained(&key(Source::GithubTags, "actions/checkout")));
        assert!(chained(&key(Source::GithubReleases, "cli/cli")));
        assert!(chained(&key(Source::ForgeTags, "codeberg.org/o/r")));
        assert!(!chained(&key(Source::Npm, "a")));
        assert!(!chained(&key(Source::Crates, "serde")));
    }

    struct Never;
    impl Transport for Never {
        fn send(&self, _: reqwest::Request) -> Exchange<'_> {
            panic!("construction issues no requests")
        }
    }

    /// Credentials that mint a repository-scoped token for one repository.
    struct Minting;
    impl patchula_github::Credentials for Minting {
        fn scope(&self) -> &str {
            "installation"
        }
        fn token(&self) -> patchula_github::Token<'_> {
            Box::pin(async { Ok("installation-token".to_owned()) })
        }
        fn mints_scoped_tokens(&self) -> bool {
            true
        }
        fn scoped_token(
            &self,
            repository: &str,
            _: patchula_github::Permissions,
        ) -> Option<patchula_github::Token<'_>> {
            let token = format!("scoped-{repository}");
            Some(Box::pin(async move { Ok(token) }))
        }
    }

    /// A mise lookup's access is chosen here: credentials that mint a
    /// repository-scoped token get the scope rule's answer; a token run, a
    /// local directory and every other source keep the run's own token.
    #[tokio::test]
    async fn mise_access_scopes_only_where_a_token_can_be_minted() {
        let settings = &patchula_config::settings::Settings::default();
        let engine = |auth| async move {
            Engine::from_settings(
                settings,
                Vec::new(),
                auth,
                4,
                patchula_words::Recheck::NextRun,
                Cache::open(":memory:", Default::default()).await.unwrap(),
                Arc::new(Never),
            )
            .await
            .unwrap()
        };
        let installation = engine(Auth::Credentials(Arc::new(Minting))).await;
        let token = engine(Auth::Token("t".into())).await;
        let tool = |package: &str| Dependency {
            package: package.into(),
            ..patchula_manager::testing::dependency(
                patchula_words::Manager::Mise,
                DependencyKind::Tool,
                Source::Mise,
            )
        };
        let work = |name: &str, private: Option<bool>, local: bool| Work {
            private,
            local,
            ..Work::empty(repo_report(name, Status::Complete, None), None)
        };
        let app = work("acme/app", Some(true), false);
        assert_eq!(
            installation.mise_access(&app, &tool("github:acme/tool")),
            MiseAccess::Public
        );
        assert_eq!(
            installation.mise_access(&app, &tool("github:Acme/App")),
            MiseAccess::Repository("acme/app".into())
        );
        // The repository is named in lowercase whatever case it was read in.
        assert_eq!(
            installation.mise_access(
                &work("Acme/App", Some(true), false),
                &tool("github:acme/app")
            ),
            MiseAccess::Repository("acme/app".into())
        );
        assert_eq!(
            installation.mise_access(&app, &tool("go:github.com/acme/tool")),
            MiseAccess::Repository("acme/app".into())
        );
        assert_eq!(
            installation.mise_access(
                &work("acme/site", Some(false), false),
                &tool("go:example.com/tool")
            ),
            MiseAccess::Public
        );
        // Visibility not read counts as private.
        assert_eq!(
            installation.mise_access(
                &work("acme/site", None, false),
                &tool("go:example.com/tool")
            ),
            MiseAccess::Repository("acme/site".into())
        );
        assert_eq!(
            installation.mise_access(&work("local/app", None, true), &tool("github:acme/app")),
            MiseAccess::Run
        );
        assert_eq!(
            token.mise_access(&app, &tool("github:acme/app")),
            MiseAccess::Run
        );
        let npm = Dependency {
            source: Source::Npm,
            ..tool("github:acme/app")
        };
        assert_eq!(installation.mise_access(&app, &npm), MiseAccess::Run);
    }

    /// Answers every request with an empty JSON object.
    struct Empty;
    impl Transport for Empty {
        fn send(&self, _: reqwest::Request) -> Exchange<'_> {
            Box::pin(async {
                Ok(patchula_http::Response {
                    status: reqwest::StatusCode::OK,
                    headers: reqwest::header::HeaderMap::new(),
                    body: b"{}".to_vec(),
                    stale: None,
                })
            })
        }
    }

    /// A token run, the CLI's, paces writes with the operator's
    /// `github.writeBurst`, as a credentialed run does: with a burst of one,
    /// a second write waits for the budget to refill.
    #[tokio::test(start_paused = true)]
    async fn a_token_run_honours_the_write_burst() {
        async fn two_writes(write_burst: usize) -> std::time::Duration {
            let mut settings = patchula_config::settings::Settings::default();
            settings.github.write_burst = write_burst;
            let cache = Cache::open(":memory:", Default::default()).await.unwrap();
            let engine = Engine::from_settings(
                &settings,
                Vec::new(),
                Auth::Token("t".into()),
                4,
                patchula_words::Recheck::NextRun,
                cache,
                Arc::new(Empty),
            )
            .await
            .unwrap();
            let started = tokio::time::Instant::now();
            for _ in 0..2 {
                engine
                    .github
                    .post::<serde_json::Value>("repos/acme/app/git/trees", serde_json::json!({}))
                    .await
                    .unwrap();
            }
            started.elapsed()
        }
        assert!(two_writes(1).await >= std::time::Duration::from_secs(1));
        assert!(two_writes(12).await < std::time::Duration::from_secs(1));
    }

    /// An extraction one release writes is read by the next: the
    /// namespace carries the guarded version and no build stamp. One
    /// written under the previous version — what the parity guard's bump
    /// produces — is missed.
    #[tokio::test]
    async fn a_saved_extraction_survives_a_release() {
        #[derive(Serialize, Deserialize)]
        struct OldFiles(Extraction);
        impl State for OldFiles {
            const NAMESPACE: &'static str = "files";
            const VERSION: u32 = FileExtraction::VERSION - 1;
            type Scope = patchula_cache::RepositoryScope;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let scope = repository_scope("a/b");
        let cache = Cache::open(&path, patchula_cache::Options::default())
            .await
            .unwrap();
        cache
            .set_state(
                &scope,
                &FileExtraction {
                    files_hash: "f".into(),
                    config_hash: "c".into(),
                    extraction: Extraction {
                        warnings: vec![Warning::new(Scope::Run, "current")],
                        ..Extraction::default()
                    },
                },
            )
            .await
            .unwrap();
        cache
            .set_state(&scope, &OldFiles(Extraction::default()))
            .await
            .unwrap();
        drop(cache);
        let next = Cache::open(&path, patchula_cache::Options::default())
            .await
            .unwrap();
        let saved = next
            .state::<FileExtraction>(&scope)
            .await
            .unwrap()
            .expect("the current version's entry is read back");
        assert_eq!(
            saved.extraction.warnings,
            [Warning::new(Scope::Run, "current")]
        );
    }
}
