//! Shared registry lookups with conditional GETs and incremental GitHub history.
#![forbid(unsafe_code)]
mod advisories;
pub use advisories::{
    Advisory, AdvisoryListing, AdvisoryQuery, Affected, Event, Observed, OsvAccess, Range,
    advisory_urls,
};
mod candidates;
pub use candidates::Candidates;
mod catalog;
pub use catalog::{Catalog, Published, Sorted, Version};
pub(crate) use catalog::{sha256_hex, sort};
mod compact;
pub use compact::NPM_CATALOG;
pub use docker::OCI_TAGS;
pub use mirror::MISE_VERSIONS;
mod contents;
mod dates;
#[cfg(test)]
mod derive_parity;
mod docker;
mod forge;
mod github;
mod helm;
mod images;
pub use images::{ImageSbom, Sbom};
mod maven;
mod mirror;
mod mise;
pub use mise::{MiseAccess, MiseRepository, mise_scope_rule};
mod nix;
pub use nix::Flakes;
mod nuget;
mod packagist;
mod pkl;
pub use pkl::pkl_catalog;
mod pkl_metadata;
pub use pkl_metadata::PklMetadata;
mod registries;
pub mod upstream;
pub use registries::HelmChart;
mod repository_advisories;
pub use repository_advisories::{
    REPOSITORY_ECOSYSTEM, RepositoryAdvisories, RepositoryAdvisory, RepositoryVulnerability,
};
mod rubygems;
mod rules;
mod terraform;
use patchula_cache::{Cache, Release, State};
use patchula_config::{PackageId, Registry};
use patchula_github::Error as GithubError;
use patchula_http::Cached;
use patchula_versioning::Ecosystem;
use patchula_words::{LookupErrorKind, Source};
pub use rules::{cached, http_options, registry_rules};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
mod versions_host;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Http(#[from] patchula_http::CacheError),
    #[error(transparent)]
    Github(#[from] patchula_github::Error),
    #[error(transparent)]
    Cache(#[from] patchula_cache::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Mise(#[from] patchula_mise_run::Error),
    #[error("mise lookups need the Count's tool store, which this cache does not have")]
    NoMise,
    #[error("flake input lookups need the Count's tool store, which this cache does not have")]
    NoNix,
    #[error("nix failed: {0}")]
    Nix(String),
    /// A Pkl package's catalog is its repository's release catalog narrowed
    /// to its tags, which the engine derives with [`pkl_catalog`] from the
    /// release batches; the client never looks one up on its own.
    #[error("Pkl package catalogs are derived by the engine from their repository's releases")]
    PklDerived,
    #[error("invalid package identity or upstream payload")]
    Invalid,
    /// A repository has no ref of this name: GitHub's commit endpoint
    /// answers 422 for one, where the GraphQL lookup reads no object.
    #[error("ref {0} not found")]
    RefNotFound(String),
    #[error("{0}")]
    Registry(String),
    /// A registry's 401 named a token service the Count does not ask: not
    /// on the registry's origin, not one of its known token services, and
    /// not an HTTPS host on port 443 under the registry's registrable domain.
    #[error(
        "the registry {registry} names the token service {realm}, which the Count does not ask for a token: it is neither the registry's own nor an HTTPS host under the registry's domain"
    )]
    RefusedRealm { registry: String, realm: String },
    #[error("registry rate limit reached; retry after {0} seconds")]
    RateLimit(u64),
    #[error(
        "mise lists no release versions of `{tool}`, only `{sample}`: it installs from a Git ref"
    )]
    NoReleases { tool: String, sample: String },
}
pub type Result<T> = std::result::Result<T, Error>;
impl Error {
    /// Every variant is classified explicitly: a new one must pick a kind.
    pub fn kind(&self) -> LookupErrorKind {
        use patchula_http::{CacheError, Error as HttpError};
        match self {
            Error::Http(CacheError::Status(status))
            | Error::Github(GithubError::Status(status)) => status_kind(*status),
            Error::Http(CacheError::Transport(
                HttpError::Network | HttpError::Timeout | HttpError::Connect,
            ))
            | Error::Github(GithubError::Transport(_)) => LookupErrorKind::Network,
            Error::Http(CacheError::Document)
            | Error::Github(GithubError::Json | GithubError::Decode { .. })
            | Error::Json(_)
            | Error::Mise(patchula_mise_run::Error::Unreadable(_)) => LookupErrorKind::Parse,
            Error::Github(GithubError::RateLimit)
            | Error::Http(CacheError::Throttled(_))
            | Error::RateLimit(_) => LookupErrorKind::RateLimit,
            Error::Mise(patchula_mise_run::Error::Empty(_))
            | Error::NoReleases { .. }
            | Error::RefNotFound(_) => LookupErrorKind::NotFound,
            Error::Http(
                CacheError::Worker
                | CacheError::Configuration
                | CacheError::Metadata
                | CacheError::MissingBody
                | CacheError::Cache(_)
                | CacheError::Transport(HttpError::Configuration),
            )
            | Error::Github(
                GithubError::Configuration
                | GithubError::Url
                | GithubError::Cache
                | GithubError::Graphql(_)
                | GithubError::Pagination
                | GithubError::Redirect
                | GithubError::Unrevalidated
                | GithubError::TruncatedTree
                | GithubError::MissingBody,
            )
            | Error::Cache(_)
            | Error::Mise(
                patchula_mise_run::Error::Refused(_) | patchula_mise_run::Error::Failed(_),
            )
            | Error::NoMise
            | Error::NoNix
            | Error::Nix(_)
            | Error::PklDerived
            | Error::Invalid
            | Error::Registry(_)
            | Error::RefusedRealm { .. } => LookupErrorKind::Other,
        }
    }
}
/// The guard on a paginated walk: a repeated cursor, or a cursor past the
/// page limit, fails the walk rather than paging forever.
pub(crate) struct Pages {
    /// The first page's own cursor, when it has one, so a cursor back to it
    /// is a cycle too.
    first: Option<String>,
    followed: std::collections::HashSet<String>,
    limit: usize,
}
impl Pages {
    /// A walk of at most `limit` pages, its first already read without a
    /// cursor.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            first: None,
            followed: Default::default(),
            limit,
        }
    }
    /// A walk of at most `limit` pages whose first page `first` names.
    pub(crate) fn starting_at(limit: usize, first: &str) -> Self {
        Self {
            first: Some(first.to_owned()),
            ..Self::new(limit)
        }
    }
    /// Read the page `cursor` names next.
    pub(crate) fn follow(&mut self, cursor: &str) -> Result<()> {
        if self.followed.len() + 1 >= self.limit
            || self.first.as_deref() == Some(cursor)
            || !self.followed.insert(cursor.to_owned())
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
fn status_kind(status: u16) -> LookupErrorKind {
    match status {
        401 | 403 | 407 => LookupErrorKind::Auth,
        404 | 410 => LookupErrorKind::NotFound,
        429 => LookupErrorKind::RateLimit,
        500.. => LookupErrorKind::Network,
        _ => LookupErrorKind::Other,
    }
}
/// A lookup error kept for the report, which several dependencies may share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: LookupErrorKind,
    pub message: String,
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
/// A stored listing or resolution is reused for this long. The tools keep
/// their own version lists for about as long, and a release-age wait is
/// evaluated against the dates in the listing, so a stored one never hides
/// a release for longer than this.
pub(crate) const FRESH_MS: i64 = 3_600_000;
/// State stamped with when it was fetched, for the FRESH_MS reuse window.
trait FetchedAt {
    fn fetched_at(&self) -> i64;
}
/// npm's public registry, which a dependency without its own registry reads.
pub const NPM_REGISTRY: &str = "https://registry.npmjs.org";

/// A cached registry read a rate limit made stale: the package's whole tag
/// catalog, or one tag's manifest.
/// Built only through [`StaleKey::CATALOG`] and [`StaleKey::digest`], so a
/// digest key always holds the normalized tag.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StaleKey(Stale);
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stale {
    /// The package's tag catalog.
    Catalog,
    /// One tag's manifest, by the reference it was requested with.
    Digest(String),
}
impl StaleKey {
    /// The package's tag catalog.
    pub const CATALOG: Self = Self(Stale::Catalog);
    /// The key a tag's manifest read is recorded under.
    pub fn digest(tag: &str) -> Self {
        Self(Stale::Digest(oci_tag(tag)))
    }
    /// Whether this key is the manifest `reference` was read through.
    pub fn is_manifest_of(&self, reference: &str) -> bool {
        matches!(&self.0, Stale::Digest(tag) if *tag == oci_tag(reference))
    }
}
impl std::fmt::Display for StaleKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Stale::Catalog => f.write_str("catalog"),
            Stale::Digest(tag) => write!(f, "digest:{tag}"),
        }
    }
}

/// The tag an OCI catalog writes for `tag`: OCI tags cannot hold `+`, so
/// the catalog writes `_` where the reference has `+`.
fn oci_tag(tag: &str) -> String {
    tag.replace('+', "_")
}

/// Whether a registry the repository names is a URL the Count requests: a
/// value the manager could not read (`${VAR}`, a redacted URL, find-links,
/// which its readers record in brackets) is none, though a URL parser may
/// take it.
pub(crate) fn requestable(url: &str) -> bool {
    !url.contains([' ', '$', '{', '(', '@', '?', '#']) && patchula_http::url_prefix(url).is_some()
}

/// The error for a registry the Count cannot look `package` up in.
pub(crate) fn unreachable_registry(package: &str, url: &str) -> Error {
    Error::Registry(format!(
        "cannot look up {package} where the repository says it comes from: {url}"
    ))
}

/// The entries of a `merged: ` list, or the one registry `registry` names.
pub(crate) fn merged_entries(registry: &str) -> Vec<&str> {
    match registry.strip_prefix(patchula_config::MERGED) {
        Some(list) => list.split(", ").collect(),
        None => vec![registry],
    }
}

/// Whether a lookup error means the registry does not have the package, so
/// a tool that asks several goes on to the next.
pub(crate) fn not_there(error: &Error) -> bool {
    matches!(
        error,
        Error::Http(patchula_http::CacheError::Status(404 | 410))
    )
}

/// A package name that cannot escape its place in a registry URL path: no
/// query, fragment or backslash, and no `.` or `..` path segment.
pub fn package_name_safe(package: &str) -> bool {
    !package.is_empty()
        && !package.contains(['?', '#', '\\'])
        && !package.split('/').any(|part| matches!(part, "." | ".."))
}

/// The URL of `package`'s packument in `registry`, or in npm's public one.
fn npm_url(registry: Option<&str>, package: &str) -> String {
    format!(
        "{}/{}",
        registry.unwrap_or(NPM_REGISTRY).trim_end_matches('/'),
        package.replace('/', "%2f")
    )
}

#[derive(Clone)]
pub struct Client {
    pub github: patchula_github::Client,
    pub http: Cached,
    pub cache: Cache,
    tokens: docker::Tokens,
    use_versions_host: bool,
    mise: Option<std::sync::Arc<patchula_mise_run::Lookup>>,
    /// The repository mise lookups are made for.
    mise_repository: Option<MiseRepository>,
    /// A batch key's access, which the lookup's own must match.
    mise_expected: Option<MiseAccess>,
    nix: Option<std::sync::Arc<dyn Flakes>>,
    /// The versions a lookup describes when its source dates them one
    /// request at a time.
    candidates: Candidates,
    stale_registry: std::sync::Arc<tokio::sync::Mutex<BTreeMap<String, BTreeMap<StaleKey, i64>>>>,
}
impl Client {
    pub fn revalidating(&self) -> Self {
        let mut client = self.clone();
        client.http = client.http.revalidating();
        client
    }
    /// The stored `S` while it is inside the FRESH_MS window and this run
    /// does not revalidate; `None` sends the caller to fetch and `set_state`.
    async fn fresh_state<S>(&self, scope: &S::Scope) -> Result<Option<S>>
    where
        S: State + FetchedAt + Send + 'static,
    {
        self.fresh_state_within(scope, std::time::Duration::from_millis(FRESH_MS as u64))
            .await
    }
    /// `fresh_state` with the caller's window; a zero window never reuses.
    async fn fresh_state_within<S>(
        &self,
        scope: &S::Scope,
        window: std::time::Duration,
    ) -> Result<Option<S>>
    where
        S: State + FetchedAt + Send + 'static,
    {
        if window.is_zero() || self.http.is_revalidating() {
            return Ok(None);
        }
        let Some(saved) = self.cache.state::<S>(scope).await? else {
            return Ok(None);
        };
        let age = patchula_cache::clock::unix_ms().saturating_sub(saved.fetched_at());
        let window = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
        Ok((0..window).contains(&age).then_some(saved))
    }
    pub fn new(github: patchula_github::Client, http: Cached, cache: Cache) -> Self {
        Self {
            github,
            http,
            cache,
            tokens: Default::default(),
            use_versions_host: true,
            mise: None,
            mise_repository: None,
            mise_expected: None,
            nix: None,
            candidates: Candidates::all(),
            stale_registry: Default::default(),
        }
    }
    /// A client whose lookups describe only `candidates`: the versions a
    /// source dates one request at a time (Go, Maven, NuGet's registration
    /// pages, the versions host's tags) outside them are listed unchecked.
    pub fn with_candidates(mut self, candidates: Candidates) -> Self {
        self.candidates = candidates;
        self
    }

    /// Cached registry reads used because of rate limiting, keyed by catalog or digest tag.
    pub async fn registry_stale(&self, package: &str) -> BTreeMap<StaleKey, i64> {
        let Ok((host, path)) = docker::identity(package) else {
            return BTreeMap::new();
        };
        self.stale_registry
            .lock()
            .await
            .get(&format!("{host}/{path}"))
            .cloned()
            .unwrap_or_default()
    }
    /// The versions of `package`, from `registry` when it is given: what
    /// stands in for the source's public registry. npm and PyPI take an
    /// https URL; crates a Cargo sparse index (`sparse+https://…/`); Composer
    /// a repository or a `composer: ` list of them; NuGet a v3 feed or a
    /// `merged: ` list of feeds; RubyGems a gem source; Terraform a registry
    /// host (`patchula_config::takes_registry`). An ambiguous or unusable
    /// registry fails without a request.
    pub async fn lookup(&self, id: &PackageId) -> Result<Catalog> {
        let (source, registry, package) = (id.source, id.registry.as_ref(), id.name.as_str());
        let mut index = None;
        if let Some(registry) = registry {
            match registry {
                Registry::Ambiguous { indexes, .. } => {
                    return Err(Error::Registry(format!(
                        "{package} could come from several registries ({}); commit a lockfile that records where it comes from",
                        indexes.join(", ")
                    )));
                }
                Registry::Named(url) => {
                    let takes_one = match source {
                        Source::Npm | Source::Pypi | Source::Rubygems | Source::Terraform => {
                            requestable(url)
                        }
                        // Lists are checked entry by entry as they are read.
                        Source::Packagist => {
                            url.starts_with(patchula_config::COMPOSER) || requestable(url)
                        }
                        Source::Nuget => {
                            url.starts_with(patchula_config::MERGED) || requestable(url)
                        }
                        Source::Crates => url.strip_prefix("sparse+").is_some_and(requestable),
                        Source::GithubReleases
                        | Source::GithubTags
                        | Source::GithubRunners
                        | Source::Docker
                        | Source::Go
                        | Source::Helm
                        | Source::Oci
                        | Source::Mise
                        | Source::ForgeTags
                        | Source::Maven
                        | Source::Nix
                        | Source::Pkl => false,
                    };
                    debug_assert!(
                        !takes_one
                            || source == Source::Crates
                            || patchula_config::takes_registry(source)
                    );
                    if !takes_one {
                        return Err(unreachable_registry(package, url));
                    }
                    index = Some(url.as_str());
                }
            }
        }
        // npm names are URL-safe; an escape could reach another path on a
        // registry that decodes it.
        if source == Source::Npm && package.contains(['%', ' ']) {
            return Err(Error::Invalid);
        }
        // A flake reference is a URL with a query; the runner checks its scheme.
        if source != Source::Nix && !package_name_safe(package) {
            return Err(Error::Invalid);
        }
        match source {
            Source::Npm => self.npm(index, package).await,
            Source::GithubReleases | Source::GithubTags => {
                self.github_versions(source, package).await
            }
            Source::Crates => self.crates(index, package).await,
            Source::Go => self.go(package).await,
            Source::Pypi => match index {
                Some(index) => self.pypi_index(index, package).await,
                None => self.pypi(package).await,
            },
            Source::Mise => self.mise(package).await,
            Source::GithubRunners => runners(package),
            Source::Docker => self.docker(package).await,
            Source::Oci => self.oci(package).await,
            Source::Terraform => match index {
                Some(registry) => self.terraform_registry(registry, package).await,
                None => self.terraform(package).await,
            },
            Source::Helm => self.helm(package).await,
            Source::ForgeTags => self.forge_tags(package).await,
            Source::Maven => self.maven(package).await,
            Source::Nuget => match index {
                Some(feeds) => self.nuget_feeds(feeds, package).await,
                None => self.nuget(package).await,
            },
            Source::Rubygems => match index {
                Some(source) => self.rubygems_source(source, package).await,
                None => self.rubygems(package).await,
            },
            Source::Packagist => match index {
                Some(repositories) => self.composer_repositories(repositories, package).await,
                None => self.packagist(package).await,
            },
            Source::Nix => self.nix(package).await,
            Source::Pkl => Err(Error::PklDerived),
        }
    }
    async fn npm(&self, registry: Option<&str>, package: &str) -> Result<Catalog> {
        let response = self
            .http
            .get_derived(
                &npm_url(registry, package),
                "application/json",
                &compact::NPM_CATALOG,
            )
            .await?;
        Ok(compact::decode(&response.body)?)
    }
    /// A crate's versions from crates.io's sparse index, or from the Cargo
    /// sparse index `index` (`sparse+https://…/`) names, which lays its files
    /// out the same way.
    async fn crates(&self, index: Option<&str>, package: &str) -> Result<Catalog> {
        if !package
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(Error::Invalid);
        }
        let package = package.to_ascii_lowercase();
        let suffix = match package.len() {
            1 => format!("1/{package}"),
            2 => format!("2/{package}"),
            3 => format!("3/{}/{package}", &package[..1]),
            _ => format!("{}/{}/{package}", &package[..2], &package[2..4]),
        };
        let base = index
            .and_then(|index| index.strip_prefix("sparse+"))
            .unwrap_or("https://index.crates.io");
        let response = self
            .http
            .get_derived(
                &format!("{}/{suffix}", base.trim_end_matches('/')),
                "text/plain",
                &compact::CRATES_CATALOG,
            )
            .await?;
        Ok(compact::decode(&response.body)?)
    }
    async fn go(&self, package: &str) -> Result<Catalog> {
        let escaped = escape_go(package)?;
        let prefix = format!("https://proxy.golang.org/{escaped}/@v");
        let response = self
            .http
            .get(&format!("{prefix}/list"), "text/plain")
            .await?;
        let text = std::str::from_utf8(&response.body).map_err(|_| Error::Invalid)?;
        let mut versions: Vec<Version> = text.lines().map(|v| Version::new(v.into())).collect();
        sort(&mut versions, Ecosystem::Go);
        // Go prefers a tagged release over prereleases and only needs a default
        // branch pseudo-version when no tags exist. Keep @latest for that case.
        let tagged = versions
            .iter()
            .find(|v| {
                Ecosystem::Go
                    .parse(&v.version)
                    .is_ok_and(|v| v.0.pre.is_empty())
            })
            .or_else(|| {
                versions
                    .iter()
                    .find(|v| Ecosystem::Go.parse(&v.version).is_ok())
            });
        let latest_version = if let Some(tagged) = tagged {
            tagged.version.clone()
        } else {
            let latest: Value = serde_json::from_slice(
                &self
                    .http
                    .get(
                        &format!("https://proxy.golang.org/{escaped}/@latest"),
                        "application/json",
                    )
                    .await?
                    .body,
            )?;
            let latest_version = latest["Version"].as_str().ok_or(Error::Invalid)?.to_owned();
            versions.push(Version::new(latest_version.clone()).dated(latest["Time"].as_str()));
            latest_version
        };
        sort(&mut versions, Ecosystem::Go);
        // Every version is pending: policy asks for the dates it reads, and
        // `date_pending` asks `.info` about those alone, newest first per
        // track. The listing alone makes the catalog, so its hash compares
        // across runs and the poller whatever was dated.
        for version in &mut versions {
            version.pending = true;
        }
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::from([("latest".into(), latest_version)]),
            ..Default::default()
        };
        catalog.sort(Ecosystem::Go);
        Ok(catalog)
    }
    /// Settle the pending versions (`Version::pending`) of `catalog`,
    /// `id`'s, as a lookup that dated the client's candidates up front
    /// would have, asking only about the ones in `wanted`: the store's
    /// answers apply, versions outside the candidates are unchecked, and
    /// the wanted ones it has no answer for are asked about now. Versions
    /// the source cannot describe are dropped; a failed request leaves its
    /// version unchecked, so policy holds it. Returns whether a request
    /// failed. A catalog of any other source has nothing pending.
    pub async fn date_pending(
        &self,
        id: &PackageId,
        catalog: &mut Catalog,
        wanted: &BTreeSet<String>,
    ) -> Result<bool> {
        if !catalog.versions.iter().any(|v| v.pending) {
            return Ok(false);
        }
        match id.source {
            Source::Go => self.date_go(&id.name, catalog, wanted).await,
            Source::Npm
            | Source::GithubReleases
            | Source::GithubTags
            | Source::GithubRunners
            | Source::Docker
            | Source::Crates
            | Source::Terraform
            | Source::Pypi
            | Source::Helm
            | Source::Oci
            | Source::Mise
            | Source::ForgeTags
            | Source::Maven
            | Source::Nuget
            | Source::Rubygems
            | Source::Packagist
            | Source::Nix
            | Source::Pkl => Err(Error::Invalid),
        }
    }
    async fn date_go(
        &self,
        package: &str,
        catalog: &mut Catalog,
        wanted: &BTreeSet<String>,
    ) -> Result<bool> {
        let escaped = escape_go(package)?;
        let prefix = format!("https://proxy.golang.org/{escaped}/@v");
        let scope = dates::DatesScope {
            source: Source::Go,
            package: package.into(),
            credential: self
                .http
                .plain_credential(&format!("{prefix}/"))
                .map(|entry| entry.scope().to_owned()),
        };
        // The proxy lists some versions it cannot describe (404), and some
        // whose `go.mod` declares another module path (a module that moved,
        // which `go get` refuses under the old path); neither is an
        // installable release, so both are dropped.
        self.settle_dates(&scope, &mut catalog.versions, wanted, |version| {
            let prefix = &prefix;
            async move {
                #[derive(Deserialize)]
                struct Info {
                    #[serde(rename = "Time")]
                    time: Option<String>,
                }
                let get = |kind: &'static str, accept: &'static str| {
                    let url = format!("{prefix}/{version}.{kind}");
                    async move { self.http.uncached(reqwest::Method::GET, &url, accept).await }
                };
                let (info, module) =
                    tokio::join!(get("info", "application/json"), get("mod", "text/plain"));
                let info: Info = match info {
                    Ok(response) => serde_json::from_slice(&response.body).ok()?,
                    Err(patchula_http::CacheError::Status(404 | 410)) => {
                        return Some(dates::Dated::Missing);
                    }
                    Err(_) => return None,
                };
                match module {
                    Ok(response) => {
                        let text = std::str::from_utf8(&response.body).ok()?;
                        Some(if patchula_manager::go_module_path(text) == Some(package) {
                            dates::Dated::At(info.time)
                        } else {
                            dates::Dated::Missing
                        })
                    }
                    Err(patchula_http::CacheError::Status(404 | 410)) => {
                        Some(dates::Dated::Missing)
                    }
                    Err(_) => None,
                }
            }
        })
        .await
    }
    async fn pypi(&self, package: &str) -> Result<Catalog> {
        let package = registries::normalize_python(package)?;
        let response = self
            .http
            .get_derived(
                &format!("https://pypi.org/pypi/{package}/json"),
                "application/json",
                &compact::PYPI_CATALOG,
            )
            .await;
        let response = match response {
            Ok(v) => v,
            Err(patchula_http::CacheError::Status(404 | 406)) => {
                return self.pypi_simple(&package).await;
            }
            Err(e) => return Err(e.into()),
        };
        Ok(compact::decode(&response.body)?)
    }
}
fn runners(package: &str) -> Result<Catalog> {
    use std::sync::LazyLock;
    static IMAGES: LazyLock<BTreeMap<String, Vec<String>>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("runners.json")).expect("documented runner images")
    });
    let versions = IMAGES
        .get(package)
        .ok_or(Error::Invalid)?
        .iter()
        .map(|v| Version::new(v.clone()))
        .collect();
    Ok(Catalog {
        versions,
        dist_tags: BTreeMap::new(),
        ..Default::default()
    })
}
/// The child manifest an image index offers for `os`/`architecture`/
/// `variant`, when it has an exact platform match.
pub(crate) fn platform_manifest<'a>(
    manifests: &'a [Value],
    os: &str,
    architecture: &str,
    variant: Option<&str>,
) -> Option<&'a Value> {
    manifests.iter().find(|m| {
        m["platform"]["os"] == os
            && m["platform"]["architecture"] == architecture
            && variant.is_none_or(|v| m["platform"]["variant"] == v)
    })
}
pub fn escape_go(package: &str) -> Result<String> {
    let mut out = String::with_capacity(package.len());
    for c in package.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else if c.is_ascii_lowercase()
            || c.is_ascii_digit()
            || matches!(c, '.' | '-' | '_' | '~' | '/')
        {
            out.push(c);
        } else {
            return Err(Error::Invalid);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lookup error keeps the kind a report sorts it under: an empty mise
    /// listing or a release-less tool is "not found", anything the Count
    /// cannot classify stays "other".
    #[test]
    fn error_kinds_classify_failures_for_the_report() {
        assert_eq!(
            Error::NoReleases {
                tool: "t".into(),
                sample: "s".into()
            }
            .kind(),
            LookupErrorKind::NotFound
        );
        assert_eq!(
            Error::Mise(patchula_mise_run::Error::Empty("t".into())).kind(),
            LookupErrorKind::NotFound
        );
        assert_eq!(Error::Invalid.kind(), LookupErrorKind::Other);
        assert_eq!(Error::NoMise.kind(), LookupErrorKind::Other);
    }

    /// The stale keys a rate-limited registry read is remembered under: the
    /// catalog, or one tag's manifest with `+` read back as `_`.
    #[test]
    fn stale_keys_name_the_catalog_and_each_manifest() {
        assert_eq!(StaleKey::CATALOG.to_string(), "catalog");
        assert_eq!(
            StaleKey::digest("1.0+build").to_string(),
            "digest:1.0_build"
        );
        assert!(StaleKey::digest("1.0+build").is_manifest_of("1.0+build"));
        assert!(StaleKey::digest("1.0+build").is_manifest_of("1.0_build"));
        assert!(!StaleKey::digest("1.0").is_manifest_of("2.0"));
        assert!(!StaleKey::CATALOG.is_manifest_of("1.0"));
    }
}
