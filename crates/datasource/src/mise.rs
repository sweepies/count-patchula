//! Tool versions as the pinned `mise ls-remote --json` lists them.
use super::*;
use patchula_mise::{Followed, Lookup, Query, Release};
use std::sync::Arc;

/// Who a mise listing is made for, which decides the GitHub token mise is
/// handed and who may reuse what it printed. Every other lookup is `Run`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MiseAccess {
    /// The run's own token, its listing kept under the run's credential
    /// scope: credentials that cannot mint a repository-scoped token, and a
    /// local directory.
    #[default]
    Run,
    /// A `metadata: read` token scoped to a repository that asked for the
    /// tool. Without `contents` it reads no repository's releases but public
    /// ones (not even its own under an old name), so the listing is public
    /// and every repository shares it.
    Public,
    /// A `contents: read` token scoped to this repository (its name,
    /// lowercased), its listing kept for this repository alone: the tool is
    /// released from it, or the Count cannot tell where the tool comes from
    /// and the repository may be private.
    Repository(String),
}

/// The repository mise lookups are made for: its name and visibility as
/// GitHub reported it (`None` when not read counts as private).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiseRepository {
    pub name: String,
    pub private: Option<bool>,
}

/// The scope rule alone: the access a lookup for `tool` in `repository`
/// gets when the run's credentials can mint repository-scoped tokens.
pub fn mise_scope_rule(tool: &str, repository: &MiseRepository) -> MiseAccess {
    let name = repository.name.to_ascii_lowercase();
    match patchula_mise::github_sources(tool) {
        Some(sources) if !sources.contains(&name) => MiseAccess::Public,
        None if repository.private == Some(false) => MiseAccess::Public,
        _ => MiseAccess::Repository(name),
    }
}

/// The scope a public listing is kept under: shared by every credential.
const PUBLIC_SCOPE: &str = "public";

#[derive(Serialize)]
struct ListingScope {
    /// The tool's name, without its options.
    tool: String,
    /// The options passed to mise in brackets, as the tool argument carries
    /// them: canonical when the Count wrote them from the entry's table, as
    /// written when the name carried them. One set of options never shares
    /// another's listing.
    options: String,
    prefix: String,
    /// `public`, the run's credential scope, or the run's credential scope
    /// and the repository a scoped token was minted for.
    credential_scope: String,
    mise_version: String,
    versions_host: bool,
}
#[derive(Serialize, Deserialize)]
struct Listing {
    fetched_at: i64,
    releases: Vec<Release>,
}
impl FetchedAt for Listing {
    fn fetched_at(&self) -> i64 {
        self.fetched_at
    }
}
impl State for Listing {
    const NAMESPACE: &'static str = "mise-ls-remote";
    const VERSION: u32 = 3;
    type Scope = ListingScope;
}

/// What mise lists for a tool installed from a Git ref, with or without a
/// `#tag=`, `#branch=` or `#rev=` fragment.
const GIT_REF: &str = "HEAD";

fn is_node(tool: &str) -> bool {
    matches!(patchula_mise::split(tool).0, "node" | "core:node")
}

fn date(raw: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(raw).map_or_else(
        |_| raw.to_owned(),
        |date| date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

impl Client {
    /// Where mise runs. Without it (an in-memory cache has no tool store) a
    /// mise tool cannot be looked up.
    pub fn with_mise(mut self, lookup: Arc<Lookup>) -> Self {
        self.mise = Some(lookup);
        self
    }
    pub fn mise_lookup(&self) -> Result<&Arc<Lookup>> {
        self.mise.as_ref().ok_or(Error::NoMise)
    }
    /// The access a mise lookup for `tool` made for `repository` gets: the
    /// one place the token mise is handed is chosen. Without a repository
    /// (a local directory) or with credentials that cannot mint a
    /// repository-scoped token, mise gets the run's own.
    pub fn mise_access(&self, repository: Option<&MiseRepository>, tool: &str) -> MiseAccess {
        match repository {
            Some(repository) if self.github.mints_scoped_tokens() => {
                mise_scope_rule(tool, repository)
            }
            _ => MiseAccess::Run,
        }
    }
    /// This client's mise lookups are made for `repository`, each with the
    /// access `mise_access` gives it.
    pub fn with_mise_repository(mut self, repository: Option<MiseRepository>) -> Self {
        self.mise_repository = repository;
        self.mise_expected = None;
        self
    }
    /// The repository this client's mise lookups are made for.
    pub fn mise_repository(&self) -> Option<&MiseRepository> {
        self.mise_repository.as_ref()
    }
    /// A batch lookup under a key's `access`, made for `via`: a repository
    /// that asked for it. A lookup whose access `via` does not give fails
    /// rather than run with another token — a `Public` key with no
    /// repository among them.
    pub fn with_mise_access(mut self, access: MiseAccess, via: Option<MiseRepository>) -> Self {
        self.mise_repository = via;
        self.mise_expected = Some(access);
        self
    }
    /// `tool`'s access on this client, checked against the batch key's.
    fn tool_access(&self, tool: &str) -> Result<MiseAccess> {
        let access = self.mise_access(self.mise_repository.as_ref(), tool);
        match &self.mise_expected {
            Some(expected) if *expected != access => {
                Err(Error::Github(patchula_github::Error::Configuration))
            }
            _ => Ok(access),
        }
    }
    /// The run's own token, for a tool that reads GitHub itself; only a
    /// token for github.com is handed out.
    pub async fn run_tool_token(&self) -> Option<String> {
        if self.github.versions_host_eligible() {
            self.github.token().await.ok()
        } else {
            None
        }
    }
    /// The token mise is handed under `access`: the run's for `Run`, else a
    /// token scoped to the repository with the permissions the access names,
    /// which fails the lookup rather than fall back to a broader one. Only a
    /// token for github.com is handed out. A tool's options may send it to
    /// another host (`api_url`); the token reaches no further than the
    /// repository whose own entry wrote them, so it is handed out the same.
    async fn mise_token(&self, access: &MiseAccess) -> Result<Option<String>> {
        if !self.github.versions_host_eligible() {
            return Ok(None);
        }
        let (repository, permissions) = match access {
            MiseAccess::Run => return Ok(self.github.token().await.ok()),
            MiseAccess::Public => (
                self.mise_repository
                    .as_ref()
                    .map(|repository| repository.name.as_str())
                    .ok_or(patchula_github::Error::Configuration)?,
                patchula_github::Permissions::MetadataRead,
            ),
            MiseAccess::Repository(repository) => (
                repository.as_str(),
                patchula_github::Permissions::ContentsRead,
            ),
        };
        let token = self
            .github
            .scoped_token(repository, permissions)
            .ok_or(patchula_github::Error::Configuration)?
            .await?;
        Ok(Some(token))
    }
    /// Whom a listing under `access` serves. A repository's own listing is
    /// keyed by the numeric id its token is minted for, so a repository that
    /// later takes the name never reads it. No token reaches mise off
    /// github.com, so such a listing is public too.
    async fn listing_credential_scope(&self, access: &MiseAccess) -> Result<String> {
        if !self.github.versions_host_eligible() {
            return Ok(PUBLIC_SCOPE.into());
        }
        Ok(match access {
            MiseAccess::Run => self.github.credential_scope().into(),
            MiseAccess::Public => PUBLIC_SCOPE.into(),
            MiseAccess::Repository(repository) => format!(
                "{}:{}",
                self.github.credential_scope(),
                self.github
                    .scoped_repository_id(repository)
                    .ok_or(patchula_github::Error::Configuration)?
                    .await?
            ),
        })
    }
    async fn mise_scope(
        &self,
        lookup: &Lookup,
        tool: &str,
        prefix: Option<&str>,
        access: &MiseAccess,
    ) -> Result<ListingScope> {
        let (name, options) = patchula_mise::split(tool);
        Ok(ListingScope {
            tool: name.into(),
            options: options.unwrap_or_default().into(),
            prefix: prefix.unwrap_or_default().into(),
            credential_scope: self.listing_credential_scope(access).await?,
            mise_version: lookup.version().into(),
            versions_host: self.use_versions_host,
        })
    }
    /// The backend mise picks for `tool`, asked with the token the tool's
    /// access gives, as its listing is.
    pub async fn mise_backend(&self, tool: &str) -> Result<String> {
        let access = self.tool_access(tool)?;
        let token = self.mise_token(&access).await?;
        Ok(self.mise_lookup()?.backend(tool, token.as_deref()).await?)
    }
    /// One tool's listing, from the store while fresh and from mise otherwise.
    /// A manual retry skips the stored listing.
    pub async fn mise_releases(&self, tool: &str, prefix: Option<&str>) -> Result<Vec<Release>> {
        patchula_mise::check(tool)?;
        let lookup = self.mise_lookup()?;
        let access = self.tool_access(tool)?;
        let scope = self.mise_scope(lookup, tool, prefix, &access).await?;
        let now = patchula_cache::clock::unix_ms();
        if let Some(saved) = self.fresh_state::<Listing>(&scope).await? {
            return Ok(saved.releases);
        }
        let token = self.mise_token(&access).await?;
        let releases = lookup
            .ls_remote(&Query {
                tool,
                prefix,
                token: token.as_deref(),
                versions_host: self.use_versions_host,
            })
            .await?;
        let saved = Listing {
            fetched_at: now,
            releases,
        };
        self.cache.set_state(&scope, &saved).await?;
        Ok(saved.releases)
    }
    /// The catalog of a mise tool the project's configuration sends to
    /// `registry`, read by the Count from where its backend's package manager
    /// installs it (`patchula_mise::followed`), the way that ecosystem's
    /// packages are read: operator credentials only where an operator entry
    /// covers a URL, and every answer cached under the URL and entry it came
    /// from. A tool of any other backend takes no registry.
    pub(super) async fn mise_followed(&self, registry: &str, tool: &str) -> Result<Catalog> {
        let refused = || unreachable_registry(tool, registry);
        match patchula_mise::followed(tool).ok_or_else(refused)? {
            Followed::Npm(_) if requestable(registry) => self.mise_npm(registry, tool).await,
            Followed::Pypi(package) => self.mise_pypi(registry, tool, package).await,
            Followed::Cargo(package) => match registry.strip_prefix("sparse+") {
                Some(index) if requestable(index) => {
                    let catalog = self.crates(Some(registry), package).await?;
                    mise_listing(tool, catalog.versions.into_iter().filter(|v| !v.yanked))
                }
                _ => Err(refused()),
            },
            Followed::Go(path) => self.mise_go(registry, tool, path).await,
            Followed::Npm(_) => Err(refused()),
        }
    }
    /// The catalog of a `pipx:` tool from the Python indexes `registry`
    /// records (`patchula_mise::python_indexes`), the versions uv installs
    /// from them with the recorded strategy, so a pinned version `mise
    /// install` takes is one the Count offers. Each index is read as a
    /// private Python index is (`registries::pypi_index`), and an index
    /// lacks the tool when it gives an answer uv moves past
    /// (`lacks_package`):
    ///
    /// - `first-index`: the versions of the first index that has the tool.
    /// - `unsafe-first-match` and `unsafe-best-match`: every index's
    ///   versions together, each from the first index that has it.
    ///
    /// Any other failure fails the lookup, as it fails uv. The versions are
    /// listed as mise lists a `pipx:` tool: without releases every file of
    /// which is yanked, each flagged a prerelease by PEP 440.
    async fn mise_pypi(&self, registry: &str, tool: &str, package: &str) -> Result<Catalog> {
        let (strategy, indexes) = patchula_mise::python_indexes(registry);
        if !indexes.iter().all(|index| requestable(index)) {
            return Err(unreachable_registry(tool, registry));
        }
        let Some(strategy) = strategy else {
            let versions = self.pypi_index(indexes[0], package).await?.versions;
            return pipx_listing(tool, versions);
        };
        let mut versions: Vec<Version> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut found = false;
        for index in &indexes {
            let catalog = match self.pypi_index(index, package).await {
                Ok(catalog) => catalog,
                Err(Error::Http(patchula_http::CacheError::Status(status)))
                    if lacks_package(strategy, index, status) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            found = true;
            versions.extend(
                catalog
                    .versions
                    .into_iter()
                    .filter(|v| seen.insert(v.version.clone())),
            );
            if strategy == "first-index" {
                break;
            }
        }
        if !found {
            return Err(Error::Registry(format!(
                "{tool} is on none of its Python indexes: {}",
                indexes.join(", ")
            )));
        }
        pipx_listing(tool, versions)
    }
    /// The catalog of a go tool from the module proxies `registry` records
    /// (a `GOPROXY` list), found as mise 2026.12.0 finds it
    /// (`fetch_proxy_versions` in `src/backend/go.rs`): each module path the
    /// package could be in, deepest first, is asked of the proxies in turn
    /// (`,` moves on past a 404 or 410, `|` past any failure, `direct` is
    /// skipped and `off` ends the list); the first that lists versions is
    /// the tool's, and one that lists none but resolves `@latest` gives that
    /// pseudo-version. Where no proxy serves any module path and the list
    /// reaches `direct`, mise would list the tool from version control,
    /// which the Count does not read, so the lookup fails, as it does for a
    /// list with `direct` before every proxy, where go installs from version
    /// control even though mise lists from the proxies. Versions are
    /// listed without their `v`, as mise lists them, and each candidate is
    /// dated through `.info` from the first proxy that answers.
    async fn mise_go(&self, registry: &str, tool: &str, path: &str) -> Result<Catalog> {
        let proxies = go_proxies(registry).ok_or_else(|| unreachable_registry(tool, registry))?;
        let direct = registry
            .split([',', '|'])
            .map(str::trim)
            .find(|entry| matches!(*entry, "direct" | "off"))
            == Some("direct");
        for module in patchula_mise::go_module_candidates(path) {
            let escaped = escape_go(module)?;
            let Some(listed) = self
                .go_proxy_get(&proxies, &format!("{escaped}/@v/list"))
                .await?
            else {
                continue;
            };
            let text = std::str::from_utf8(&listed).map_err(|_| Error::Invalid)?;
            let mut versions: Vec<Version> = text
                .lines()
                .map(str::trim)
                .filter(|v| Ecosystem::Go.parse(v).is_ok())
                .filter_map(|v| v.strip_prefix('v'))
                .map(|v| Version::new(v.to_owned()))
                .collect();
            if versions.is_empty() {
                // Only pseudo-versions: `@latest` names one.
                let Some(latest) = self
                    .go_proxy_get(&proxies, &format!("{escaped}/@latest"))
                    .await?
                else {
                    continue;
                };
                let latest: Value = serde_json::from_slice(&latest)?;
                let version = latest["Version"].as_str().ok_or(Error::Invalid)?;
                let version = version.strip_prefix('v').ok_or(Error::Invalid)?;
                return mise_listing(
                    tool,
                    [Version {
                        published_at: latest["Time"].as_str().map(str::to_owned),
                        ..Version::new(version.to_owned())
                    }],
                );
            }
            let scope = dates::DatesScope {
                source: Source::Go,
                package: patchula_config::join_package(registry, module),
                credential: Some(
                    proxies
                        .iter()
                        .map(|(proxy, _)| {
                            self.http
                                .plain_credential(&format!("{proxy}/"))
                                .map_or("", |entry| entry.scope())
                        })
                        .collect::<Vec<_>>()
                        .join(","),
                ),
            };
            let proxies = &proxies;
            let escaped = &escaped;
            self.date_versions(&scope, &mut versions, |version| async move {
                #[derive(Deserialize)]
                struct Info {
                    #[serde(rename = "Time")]
                    time: Option<String>,
                }
                let endpoint = format!(
                    "{escaped}/@v/{}.info",
                    escape_go(&format!("v{version}")).ok()?
                );
                match self.go_proxy_get(proxies, &endpoint).await {
                    Ok(Some(body)) => {
                        let info: Info = serde_json::from_slice(&body).ok()?;
                        Some(dates::Dated::At(info.time))
                    }
                    Ok(None) => Some(dates::Dated::Missing),
                    Err(_) => None,
                }
            })
            .await?;
            return mise_listing(tool, versions);
        }
        Err(if direct {
            Error::Registry(format!(
                "no module proxy in GOPROXY serves {tool}, and the list goes on to `direct`: go would fetch it from version control, which the Count does not read"
            ))
        } else {
            patchula_mise::Error::Empty(tool.into()).into()
        })
    }
    /// `endpoint` from the first of `proxies` that serves it, as Go asks a
    /// `GOPROXY` list: `None` when every proxy answered 404 or 410, or one
    /// whose separator is `,` failed with an error the next may not skip.
    async fn go_proxy_get(
        &self,
        proxies: &[(String, bool)],
        endpoint: &str,
    ) -> Result<Option<Vec<u8>>> {
        let mut failure = None;
        for (proxy, past_any_error) in proxies {
            match self.http.get(&format!("{proxy}/{endpoint}"), "*/*").await {
                Ok(response) => return Ok(Some(response.body.to_vec())),
                Err(patchula_http::CacheError::Status(404 | 410)) => {}
                Err(error) if *past_any_error => {
                    failure.get_or_insert(error);
                }
                Err(error) => return Err(failure.unwrap_or(error).into()),
            }
        }
        match failure {
            Some(error) => Err(error.into()),
            None => Ok(None),
        }
    }
    /// The catalog of an npm tool the project's installer fetches from
    /// `registry`: the registry's packument, read the way an npm package's
    /// is (operator credentials only where an operator entry covers the
    /// URL, cached under the registry it came from), listed the way mise
    /// 2026.12.0 lists an npm tool (`npm_registry::list_versions`): without
    /// deprecated versions unless every version is, each flagged a
    /// prerelease by its semver, and no channels.
    pub(super) async fn mise_npm(&self, registry: &str, tool: &str) -> Result<Catalog> {
        let package = patchula_mise::npm_package(tool).ok_or(Error::Invalid)?;
        let catalog = self.npm(Some(registry), package).await?;
        let all_deprecated = catalog.versions.iter().all(|v| v.deprecated);
        let versions: Vec<Version> = catalog
            .versions
            .into_iter()
            .filter(|v| all_deprecated || !v.deprecated)
            .map(|v| Version {
                published_at: v.published_at,
                prerelease: v
                    .version
                    .split('+')
                    .next()
                    .unwrap_or_default()
                    .contains('-'),
                ..Version::new(v.version)
            })
            .collect();
        mise_listing(tool, versions)
    }
    pub(super) async fn mise(&self, tool: &str) -> Result<Catalog> {
        let releases = self.mise_releases(tool, None).await?;
        let mut versions: Vec<Version> = releases
            .into_iter()
            .map(|release| Version {
                published_at: release.created_at.as_deref().map(date),
                // A GitHub-backed tool's release flagged as a prerelease is
                // one, even when its version looks stable.
                prerelease: release.prerelease == Some(true),
                ..Version::new(release.version)
            })
            .collect();
        sort(&mut versions, Ecosystem::Loose);
        // A backend that installs from a Git ref, such as `cargo:` with a Git
        // URL, lists the one version `HEAD`: there is nothing to update to.
        // Any other listing is kept, even when its versions do not order.
        if versions.iter().all(|v| v.version == GIT_REF) {
            return Err(Error::NoReleases {
                tool: tool.into(),
                sample: GIT_REF.into(),
            });
        }
        let mut dist_tags = BTreeMap::new();
        // mise lists no channels, but `lts` selects the newest LTS line. When
        // that listing fails the catalog stays whole and has no LTS evidence,
        // which only a dependency on the LTS channel reports.
        if is_node(tool)
            && let Ok(lts) = self.mise_releases(tool, Some("lts")).await
            && let Some(newest) = lts
                .into_iter()
                .filter_map(|r| Some((Ecosystem::Loose.parse(&r.version).ok()?, r.version)))
                .max_by(|(a, _), (b, _)| Ecosystem::Loose.order(a, b))
        {
            dist_tags.insert("lts".into(), newest.1);
        }
        Ok(Catalog {
            versions,
            dist_tags,
        })
    }
}

/// A followed mise tool's catalog of `versions`, as mise lists them: in
/// version order, with no channels, and none at all an empty listing. A
/// version is a prerelease when its source or its own `-` says so.
fn mise_listing(tool: &str, versions: impl IntoIterator<Item = Version>) -> Result<Catalog> {
    let mut versions: Vec<Version> = versions
        .into_iter()
        .map(|v| Version {
            prerelease: v.prerelease
                || v.version
                    .split('+')
                    .next()
                    .unwrap_or_default()
                    .contains('-'),
            ..v
        })
        .collect();
    if versions.is_empty() {
        return Err(patchula_mise::Error::Empty(tool.into()).into());
    }
    sort(&mut versions, Ecosystem::Loose);
    Ok(Catalog {
        versions,
        dist_tags: BTreeMap::new(),
    })
}

/// A `pipx:` tool's catalog of `versions`, as mise lists one: without
/// yanked releases, each flagged a prerelease by PEP 440.
fn pipx_listing(tool: &str, versions: Vec<Version>) -> Result<Catalog> {
    mise_listing(
        tool,
        versions.into_iter().filter(|v| !v.yanked).map(|v| Version {
            prerelease: Ecosystem::Pep440
                .parse(&v.version)
                .ok()
                .and_then(|parsed| parsed.1)
                .is_some_and(|version| version.any_prerelease()),
            ..v
        }),
    )
}

/// Whether uv, searching with `strategy`, reads an answer of `status` from
/// the Python index `index` as the index lacking the package and asks the
/// next one (`IndexStatusCodeStrategy` in uv's `uv-distribution-types`,
/// chosen in `uv-client`'s registry client): a 404 from any index; under
/// `first-index`, a 403 from PyTorch's index, which answers 403 for a
/// package it lacks; and under the unsafe strategies, an authentication
/// error (401, 403, 407 or 511) from any index.
fn lacks_package(strategy: &str, index: &str, status: u16) -> bool {
    match (strategy, status) {
        (_, 404) => true,
        ("first-index", 403) => reqwest::Url::parse(index)
            .is_ok_and(|url| url.host_str() == Some("download.pytorch.org")),
        ("first-index", _) => false,
        (_, 401 | 403 | 407 | 511) => true,
        _ => false,
    }
}

/// The module proxies of a recorded `GOPROXY` list, each with whether Go
/// moves past any failure of it (`|`) rather than only a 404 or 410 (`,`):
/// `direct` after a proxy is skipped and `off` ends the list, as mise reads
/// it. `None` when a proxy is no URL the Count requests, or when `direct`
/// comes before every proxy: go then fetches from version control first.
fn go_proxies(goproxy: &str) -> Option<Vec<(String, bool)>> {
    let mut proxies = Vec::new();
    for entry in goproxy.split_inclusive([',', '|']) {
        let (name, separator) = match entry.strip_suffix([',', '|']) {
            Some(name) => (name, &entry[name.len()..]),
            None => (entry, ""),
        };
        match name.trim() {
            "" => {}
            "direct" if proxies.is_empty() => return None,
            "direct" => {}
            "off" => break,
            url if requestable(url) => {
                proxies.push((url.trim_end_matches('/').to_owned(), separator == "|"))
            }
            _ => return None,
        }
    }
    Some(proxies)
}
