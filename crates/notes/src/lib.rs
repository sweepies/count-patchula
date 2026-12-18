//! Release notes for changed dependencies: upstream changelogs and releases,
//! parsed and rendered for pull request bodies.
#![forbid(unsafe_code)]
mod adapters;
mod changelog;
mod chart;
#[cfg(test)]
mod derive_parity;
mod forge;
mod markdown;
mod releases;
mod source;
pub use adapters::{parse_go_history, parse_release_sgml};
pub use changelog::{Section, parse_changelog};
pub use chart::render_changes;
use forge::{compare_link, releases_url};
use markdown::demote_headings;
pub use markdown::{Links, fit, inert, sanitise};
use patchula_cache::State;
use patchula_config::{PackageId, split_package};
use patchula_datasource::Failure;
use patchula_datasource::upstream::{ChartNotes, MirrorList, directory, mapped, mirror_url};
pub use patchula_datasource::upstream::{Forge, ForgeKind, Repository};
use patchula_versioning::{Ecosystem, Parsed};
use patchula_words::Source;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
/// Why release notes could not be read.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A datasource read failed.
    #[error(transparent)]
    Source(#[from] patchula_datasource::Error),
    /// An upstream answer lacks what the notes need.
    #[error("release-note read failed: {0}")]
    Upstream(&'static str),
    /// The same read failed earlier in this batch; its kind and message.
    #[error("{0}")]
    Earlier(Failure),
}
impl From<patchula_github::Error> for Error {
    fn from(error: patchula_github::Error) -> Self {
        Self::Source(error.into())
    }
}
impl From<patchula_http::CacheError> for Error {
    fn from(error: patchula_http::CacheError) -> Self {
        Self::Source(error.into())
    }
}
impl From<patchula_cache::Error> for Error {
    fn from(error: patchula_cache::Error) -> Self {
        Self::Source(error.into())
    }
}
impl From<patchula_mise_run::Error> for Error {
    fn from(error: patchula_mise_run::Error) -> Self {
        Self::Source(error.into())
    }
}
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Source(error.into())
    }
}
impl Error {
    /// Whether retrying this package would repeat the same failure. A
    /// memoised failure preserves only its kind, so only a missing release
    /// settles it unless the package name itself is invalid.
    pub fn lasting(&self, id: &PackageId) -> bool {
        use patchula_words::LookupErrorKind;
        if !patchula_datasource::package_name_safe(&id.name)
            || (id.source == patchula_words::Source::Mise
                && patchula_mise::check(&id.name).is_err())
        {
            return true;
        }
        match self {
            Self::Upstream(_) | Self::Source(patchula_datasource::Error::Invalid) => true,
            Self::Source(error) => error.kind() == LookupErrorKind::NotFound,
            Self::Earlier(failure) => failure.kind == LookupErrorKind::NotFound,
        }
    }
    /// The kind and message a memoised read keeps for later callers.
    fn failure(&self) -> Failure {
        match self {
            Error::Source(error) => Failure {
                kind: error.kind(),
                message: error.to_string(),
            },
            Error::Upstream(_) => Failure {
                kind: patchula_words::LookupErrorKind::Other,
                message: self.to_string(),
            },
            Error::Earlier(failure) => failure.clone(),
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;

type SharedSections = Arc<tokio::sync::Mutex<Option<Arc<Vec<Section>>>>>;
/// Parsed upstream blobs memoised per batch, keyed like their stored state.
type ChangelogCache = Arc<tokio::sync::Mutex<BTreeMap<BlobScope, SharedSections>>>;
type SharedRead = Arc<tokio::sync::Mutex<Option<std::result::Result<bytes::Bytes, Failure>>>>;
type ReadCache = Arc<tokio::sync::Mutex<BTreeMap<String, SharedRead>>>;

/// The parsed sections of one immutable upstream blob: a changelog file or
/// an adapter's notes document.
#[derive(Serialize, Deserialize)]
struct BlobSections(Vec<Section>);
/// One blob read through one parser: the representation names the parser,
/// so one blob read two ways is two entries.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct BlobScope {
    repository: String,
    path: String,
    blob_sha: String,
    representation: String,
}
impl State for BlobSections {
    const NAMESPACE: &'static str = "changelog";
    const VERSION: u32 = 33;
    const CODE_VERSIONED: bool = true;
    type Scope = BlobScope;
}

#[derive(Clone, Debug, Default)]
pub struct Notes {
    /// The version the project is on, and the one it moves to.
    pub from: String,
    pub to: String,
    pub source: Option<Repository>,
    pub sections: Vec<Section>,
    pub compare: Option<String>,
    pub compare_inferred: bool,
    pub incomplete: bool,
    /// The sections are the chart's own list of changes, not its upstream's.
    pub from_chart: bool,
}

/// Whether `path` sits inside `directory`, the way the changelog sort and
/// filter mean it.
fn under_directory(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn parsed(text: &str) -> Option<Parsed> {
    let text = text.replace('_', ".");
    Ecosystem::Loose
        .parse(&text)
        .or_else(|_| Ecosystem::Pep440.parse(&text))
        .ok()
}
fn version_id(version: &Parsed) -> String {
    version
        .1
        .as_ref()
        .map_or_else(|| version.0.to_string(), ToString::to_string)
}
fn boundary(text: &str, source: Source) -> Option<Parsed> {
    let text = text.split("@sha256:").next()?.split("@sha512:").next()?;
    if matches!(source, Source::Docker | Source::Oci) {
        return Ecosystem::Docker
            .parse(text)
            .ok()
            .and_then(|p| parsed(&p.0.to_string()))
            // An OCI catalog reads a chart's `_` build metadata back as `+`,
            // which no image tag holds.
            .or_else(|| (source == Source::Oci).then(|| parsed(text)).flatten());
    }
    parsed(text.trim_start_matches(['^', '~', '=', '>', ' ']))
}
fn in_range(version: &Parsed, old: &Parsed, new: &Parsed) -> bool {
    Ecosystem::Loose.order(version, old).is_gt()
        && !Ecosystem::Loose.order(version, new).is_gt()
        && (version.0.pre.is_empty() || !new.0.pre.is_empty())
}
/// Upstream prereleases stay out of a stable target's notes; a prerelease
/// target sees them.
fn hidden_prerelease(upstream_prerelease: bool, target: &Parsed) -> bool {
    upstream_prerelease && target.0.pre.is_empty()
}
/// A PR body renders at most this many upstream-text bytes per dependency.
const NOTES_BYTES: usize = 12_000;
/// ... and at most this many version sections.
const NOTES_SECTIONS: usize = 32;
/// What a package's tags are namespaced by.
pub(crate) enum Namespace<'a> {
    /// Its name, or a Helm chart's name rather than its repository's URL,
    /// which name heuristics read tags by.
    Name(&'a str),
    /// A Pkl package's exact spelling of its own tags, which no name
    /// heuristic may widen.
    Pkl(patchula_config::PklPackage),
}
/// `id`'s tag namespace. A Pkl package whose name does not parse has none,
/// so it finds no notes rather than falling back to name heuristics.
fn tag_name(id: &PackageId) -> Option<Namespace<'_>> {
    Some(match id.source {
        Source::Pkl => Namespace::Pkl(patchula_config::PklPackage::parse(&id.name)?),
        Source::Helm => {
            Namespace::Name(split_package(&id.name).map_or(id.name.as_str(), |(_, chart)| chart))
        }
        Source::Npm
        | Source::GithubReleases
        | Source::GithubTags
        | Source::GithubRunners
        | Source::Docker
        | Source::Crates
        | Source::Go
        | Source::Terraform
        | Source::Pypi
        | Source::Oci
        | Source::Mise
        | Source::ForgeTags
        | Source::Maven
        | Source::Nuget
        | Source::Rubygems
        | Source::Packagist
        | Source::Nix => Namespace::Name(&id.name),
    })
}
fn tag_version<'a>(
    tag: &'a str,
    package: &Namespace<'_>,
    repository: &Repository,
) -> Option<&'a str> {
    // A Pkl package's tags are spelled one way; a monorepo's other packages
    // and its plain `v` tags are not this package's releases.
    let package = match package {
        Namespace::Pkl(pkl) => return pkl.version(tag),
        Namespace::Name(name) => *name,
    };
    if parsed(tag).is_some() {
        return Some(tag);
    }
    // Upstream-specific prefixes exist only for these GitHub repositories;
    // namespaced monorepo tags apply to every forge.
    let special = match repository.github.as_deref() {
        Some("golang/go") => Some("go"),
        Some("jqlang/jq") => Some("jq-"),
        Some("oven-sh/bun") => Some("bun-v"),
        Some("nginx/nginx") => Some("release-"),
        Some("postgres/postgres") => Some("REL_"),
        _ => None,
    };
    if let Some(version) = special
        .and_then(|p| tag.strip_prefix(p))
        .filter(|v| parsed(v).is_some())
    {
        return Some(version);
    }
    // Match only this package's namespace, never another monorepo package.
    let short = package.rsplit('/').next().unwrap_or(package);
    let directory = repository.directory.as_deref().unwrap_or("");
    for name in [
        package,
        short,
        directory,
        directory.rsplit('/').next().unwrap_or(""),
    ] {
        if name.is_empty() {
            continue;
        }
        // chart-releaser tags `<chart>-<version>`; elsewhere a bare `-` would
        // also take tags like `foo-2` for a version of `foo`.
        let chart = repository.chart_sources.then_some("-");
        for separator in ["@", "-v", "/v"].into_iter().chain(chart) {
            if let Some(version) = tag
                .strip_prefix(&format!("{name}{separator}"))
                .filter(|v| parsed(v).is_some())
            {
                return Some(version);
            }
        }
    }
    None
}
fn segment_url(base: &str, segment: &str) -> String {
    let mut url = reqwest::Url::parse(base).expect("validated upstream URL");
    url.path_segments_mut()
        .expect("HTTP URL")
        .pop_if_empty()
        .push(segment);
    url.into()
}
fn compare(repo: &str, old: &str, new: &str) -> String {
    segment_url(
        &format!("https://github.com/{repo}/compare/"),
        &format!("{old}...{new}"),
    )
}
/// The compare page between two tags of a repository looked up through
/// \`github-tags\` or \`forge-tags\`; \`None\` for other sources.
pub fn compare_url(source: Source, package: &str, old: &str, new: &str) -> Option<String> {
    match source {
        Source::GithubTags => Some(compare(package, old, new)),
        Source::ForgeTags => Repository::from_url(&format!("https://{package}"))?
            .forge
            .map(|forge| compare_link(&forge, old, new)),
        Source::Npm
        | Source::GithubReleases
        | Source::GithubRunners
        | Source::Docker
        | Source::Crates
        | Source::Go
        | Source::Terraform
        | Source::Pypi
        | Source::Helm
        | Source::Oci
        | Source::Mise
        | Source::Maven
        | Source::Nuget
        | Source::Rubygems
        | Source::Packagist
        | Source::Nix
        | Source::Pkl => None,
    }
}
fn inferred_tag(
    template: &str,
    package: &Namespace<'_>,
    repository: &Repository,
    version: &Parsed,
) -> Option<String> {
    let raw = tag_version(template, package, repository)?;
    if let Namespace::Pkl(pkl) = package {
        return Some(format!(
            "{}{}{}",
            pkl.prefix,
            version_id(version),
            pkl.suffix
        ));
    }
    let prefix = &template[..template.len() - raw.len()];
    let v = if raw.starts_with('v') { "v" } else { "" };
    let components = raw
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()?
        .split(['.', '_'])
        .count();
    let mut number = version_id(version);
    if components == 2 && version.0.patch == 0 {
        number = format!("{}.{}", version.0.major, version.0.minor);
    }
    if raw.contains('_') {
        number = number.replace('.', "_");
    }
    Some(format!("{prefix}{v}{number}"))
}

fn note_bounds(
    source: Source,
    package: &Namespace<'_>,
    current: &str,
    target: &str,
    repository: &Repository,
) -> Option<(Parsed, Parsed)> {
    let old = boundary(current, source)?;
    let new = matches!(source, Source::Docker | Source::Oci)
        .then(|| {
            repository
                .image_version
                .as_deref()
                .and_then(|v| tag_version(v, package, repository))
                .and_then(parsed)
        })
        .flatten()
        .or_else(|| boundary(target, source))?;
    Ecosystem::Loose
        .order(&old, &new)
        .is_lt()
        .then_some((old, new))
}

/// Release notes read through a datasource client. Constructing one starts
/// a batch: every memoised read lives and dies with it, so callers cannot
/// forget to scope a publication batch. New batches still revalidate mutable
/// upstream resources, including on explicit re-checks.
#[derive(Clone)]
pub struct Client {
    sources: patchula_datasource::Client,
    changelogs: ChangelogCache,
    note_reads: ReadCache,
    release_bodies: releases::BodyCache,
}
impl Client {
    pub fn new(sources: patchula_datasource::Client) -> Self {
        Self {
            sources,
            changelogs: Default::default(),
            note_reads: Default::default(),
            release_bodies: Default::default(),
        }
    }
    /// This client's mise lookups are made for `repository`, with the access
    /// its own lookups had; the in-memory note reads stay shared, keyed by
    /// that access where a mise lookup feeds them.
    pub fn with_mise_repository(
        &self,
        repository: Option<patchula_datasource::MiseRepository>,
    ) -> Self {
        let mut client = self.clone();
        client.sources = client.sources.with_mise_repository(repository);
        client
    }
    async fn note_read(
        &self,
        key: &str,
        fetch: impl std::future::Future<Output = Result<bytes::Bytes>>,
    ) -> Result<bytes::Bytes> {
        let read = self
            .note_reads
            .lock()
            .await
            .entry(key.into())
            .or_default()
            .clone();
        let mut saved = read.lock().await;
        if let Some(result) = &*saved {
            return result.clone().map_err(Error::Earlier);
        }
        let result = fetch.await;
        *saved = Some(match &result {
            Ok(bytes) => Ok(bytes.clone()),
            Err(error) => Err(error.failure()),
        });
        result
    }
    async fn notes_source_repository(
        &self,
        id: &PackageId,
        target: &str,
    ) -> Result<Option<Repository>> {
        // A mise tool's source comes from a listing made with the
        // repository's access, so only lookups with the same access share it.
        let access = (id.source == Source::Mise).then(|| {
            self.sources
                .mise_access(self.sources.mise_repository(), &id.name)
        });
        let key = serde_json::to_string(&("note-source", id, target, access))?;
        let bytes = self
            .note_read(&key, async {
                Ok(serde_json::to_vec(&self.source_repository(id, target).await?)?.into())
            })
            .await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
    async fn notes_directory(&self, repo: &str, directory: &str) -> Result<changelog::Tree> {
        let mut url = self
            .sources
            .github
            .api_url()
            .join(&format!("repos/{repo}/contents"))
            .expect("validated API URL");
        if !directory.is_empty() {
            url.path_segments_mut()
                .expect("HTTP URL")
                .extend(directory.split('/'));
        }
        let bytes = self
            .note_read(url.as_str(), async {
                Ok(self
                    .sources
                    .github
                    .get_derived(url.as_str(), &changelog::NOTES_CHANGELOG_DIRECTORY)
                    .await?
                    .body)
            })
            .await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
    async fn changelog_files(
        &self,
        repo: &str,
        directory: Option<&str>,
    ) -> Result<changelog::Tree> {
        use futures_util::future::join_all;
        // Small directory listings avoid a multi-megabyte recursive source
        // tree. Each level's listings are read together.
        let (root, package) = match directory {
            Some(directory) => {
                let (root, package) = tokio::join!(
                    self.notes_directory(repo, ""),
                    self.notes_directory(repo, directory)
                );
                (root, Some(package))
            }
            None => (self.notes_directory(repo, "").await, None),
        };
        let mut root = root?;
        match package {
            Some(Ok(package)) => {
                root.truncated |= package.truncated;
                root.tree.extend(package.tree);
            }
            Some(Err(_)) => root.truncated = true,
            None => {}
        }
        let directories: Vec<_> = root
            .tree
            .iter()
            .filter(|file| {
                matches!(file.kind.as_str(), "dir" | "tree")
                    && [
                        "doc",
                        "docs",
                        "changelog",
                        "changelogs",
                        "changes",
                        "news",
                        "releases",
                    ]
                    .contains(
                        &file
                            .path
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .as_str(),
                    )
            })
            .map(|file| file.path.clone())
            .collect();
        // One more level handles doc/changelogs and Node's major files.
        let changelogs = |file: &changelog::File| {
            matches!(file.kind.as_str(), "dir" | "tree")
                && file
                    .path
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case("changelogs"))
        };
        let listed = join_all(
            directories
                .iter()
                .map(|directory| self.notes_directory(repo, directory)),
        )
        .await;
        let nested: Vec<_> = listed
            .iter()
            .flatten()
            .flat_map(|tree| tree.tree.iter().filter(|file| changelogs(file)))
            .map(|file| self.notes_directory(repo, &file.path))
            .collect();
        // One answer per nested directory, in the order the files below
        // meet them.
        let mut nested = join_all(nested).await.into_iter();
        for tree in listed {
            match tree {
                Ok(tree) => {
                    root.truncated |= tree.truncated;
                    for file in tree.tree {
                        if !changelogs(&file) {
                            root.tree.push(file);
                            continue;
                        }
                        match nested.next().expect("a read for every nested directory") {
                            Ok(nested) => {
                                root.truncated |= nested.truncated;
                                root.tree.extend(nested.tree);
                            }
                            Err(_) => root.truncated = true,
                        }
                    }
                }
                Err(_) => root.truncated = true,
            }
        }
        root.tree
            .retain(|file| matches!(file.kind.as_str(), "blob" | "file"));
        Ok(root)
    }
    /// The sections `derived` parses from one immutable blob, memoised per
    /// batch and stored by blob SHA.
    async fn blob_sections(
        &self,
        repo: &str,
        path: &str,
        sha: &str,
        derived: patchula_http::Derived<serde_json::Error>,
    ) -> Result<Arc<Vec<Section>>> {
        let scope = BlobScope {
            repository: repo.into(),
            path: path.into(),
            blob_sha: sha.into(),
            representation: derived.representation(),
        };
        let shared = self
            .changelogs
            .lock()
            .await
            .entry(scope.clone())
            .or_default()
            .clone();
        let mut saved = shared.lock().await;
        if let Some(sections) = &*saved {
            return Ok(sections.clone());
        }
        let sections = if let Some(entry) = self.sources.cache.state::<BlobSections>(&scope).await?
        {
            entry.0
        } else {
            let response = self
                .sources
                .github
                .get_derived(&format!("repos/{repo}/git/blobs/{sha}"), &derived)
                .await?;
            let entry = BlobSections(serde_json::from_slice(&response.body)?);
            self.sources.cache.set_state(&scope, &entry).await?;
            entry.0
        };
        let sections = Arc::new(sections);
        *saved = Some(sections.clone());
        Ok(sections)
    }
    async fn notes_list(&self, repo: &str, kind: &str) -> Result<MirrorList> {
        let url = mirror_url(repo, kind);
        let bytes = self
            .note_read(&url, async {
                Ok(self
                    .sources
                    .http
                    .get_derived(
                        &url,
                        "application/json",
                        &patchula_datasource::MISE_VERSIONS,
                    )
                    .await?
                    .body)
            })
            .await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
    /// Fill the caches every body's release notes read, beside the writes
    /// instead of behind them: the batched release bodies
    /// ([`prepare_release_notes`](Self::prepare_release_notes)), then each
    /// range's notes, which reads the changelog directories and blobs a
    /// range falls back to. The notes rendered later read the same answers
    /// from memory.
    pub async fn prefetch_release_notes(&self, ranges: &[(PackageId, String, String)]) {
        use futures_util::{FutureExt, StreamExt, stream};
        self.prepare_release_notes(ranges).await;
        // Built before the stream is awaited, which keeps a spawned
        // caller's future Send.
        let reads: Vec<_> = ranges
            .iter()
            .map(|(id, current, target)| {
                async move {
                    let _ = self.release_notes(id, current, target).await;
                }
                .boxed()
            })
            .collect();
        stream::iter(reads)
            .buffer_unordered(self.sources.github.concurrency())
            .collect::<Vec<_>>()
            .await;
    }
    pub async fn release_notes(
        &self,
        id: &PackageId,
        current: &str,
        target: &str,
    ) -> Result<Notes> {
        let source = id.source;
        let package = &tag_name(id).ok_or(Error::Upstream("no tag namespace"))?;
        let mut notes = Notes {
            from: current.into(),
            to: target.into(),
            ..Notes::default()
        };
        // A chart's own list of changes describes the chart; its `sources`
        // may name the packaged application instead. Read first, so that a
        // source that cannot be read only costs the Source link.
        match self.chart_sections(id, current, target).await {
            Ok(Some((sections, incomplete))) => {
                notes.source = self
                    .notes_source_repository(id, target)
                    .await
                    .ok()
                    .flatten();
                notes.sections = sections;
                notes.incomplete = incomplete;
                notes.from_chart = true;
                return Ok(notes);
            }
            Ok(None) => {}
            // Unread chart changes leave the source's notes, marked incomplete.
            Err(_) => notes.incomplete = true,
        }
        let repository = self.notes_source_repository(id, target).await?;
        if let Some(repository) = &repository
            && let Some((old, new)) = note_bounds(source, package, current, target, repository)
        {
            if let Some(repo) = repository.github.as_deref() {
                self.github_notes(&mut notes, repo, repository, old, new, package)
                    .await?;
            } else if let Some(forge) = &repository.forge {
                self.forge_notes(&mut notes, repository, forge, &old, &new, package)
                    .await;
            }
        }
        notes.source = repository;
        Ok(notes)
    }

    /// Notes for a GitHub upstream: release bodies from the mirror's listing,
    /// then changelog files, then an adapter for upstreams that publish
    /// elsewhere.
    async fn github_notes(
        &self,
        notes: &mut Notes,
        repo: &str,
        repository: &Repository,
        old: Parsed,
        new: Parsed,
        package: &Namespace<'_>,
    ) -> Result<()> {
        let mut observed = Observed::default();
        // The mirror contract does not permit API list fallback, including on
        // errors, empty responses, 404s or truncated lists. Bodies are fetched
        // from GitHub only for releases explicitly present in this listing.
        let catalog = self.notes_list(repo, "releases").await;
        let mut versions = BTreeSet::new();
        match catalog {
            Ok(catalog) => {
                notes.incomplete |= catalog.truncated;
                let mut candidates = Vec::new();
                for release in catalog.releases {
                    let Some(version) =
                        tag_version(&release.tag, package, repository).and_then(parsed)
                    else {
                        continue;
                    };
                    observed.see(&release.tag, &version, &old, &new);
                    if hidden_prerelease(release.prerelease, &new) {
                        continue;
                    }
                    if !in_range(&version, &old, &new) {
                        continue;
                    }
                    candidates.push((version, release));
                }
                newest_first(&mut candidates);
                // Bodies are read only for the releases the budget can take.
                let tags: Vec<_> = candidates
                    .iter()
                    .take(NOTES_SECTIONS)
                    .map(|(_, r)| r.tag.clone())
                    .collect();
                let bodies = self.release_bodies(repo, &tags).await?;
                versions =
                    take_releases(notes, candidates, |release| match &bodies[&release.tag] {
                        Ok(Some(body))
                            if body.draft || hidden_prerelease(body.prerelease, &new) =>
                        {
                            ReleaseText::Empty
                        }
                        Ok(Some(body)) => {
                            match body.body.clone().filter(|b| !b.trim().is_empty()) {
                                Some(body) => ReleaseText::Body {
                                    link: segment_url(
                                        &format!("https://github.com/{repo}/releases/tag/"),
                                        &release.tag,
                                    ),
                                    body,
                                },
                                None => ReleaseText::Empty,
                            }
                        }
                        Ok(None) | Err(_) => ReleaseText::Unread,
                    });
            }
            Err(_) => notes.incomplete = true,
        }
        if !observed.bounded()
            && let Ok(tags) = self.notes_list(repo, "tags").await
        {
            notes.incomplete |= tags.truncated;
            for tag in tags.tags {
                let Some(version) = tag_version(&tag.tag, package, repository).and_then(parsed)
                else {
                    continue;
                };
                observed.see(&tag.tag, &version, &old, &new);
            }
        }
        // Changelogs fill versions with missing/empty releases. Discover once;
        // parse each immutable blob once, irrespective of version/heading count.
        let tree = if notes.sections.iter().map(|s| s.body.len()).sum::<usize>() >= NOTES_BYTES {
            None
        } else {
            Some(
                self.changelog_files(repo, repository.directory.as_deref())
                    .await,
            )
        };
        if let Some(Ok(tree)) = tree {
            notes.incomplete |= tree.truncated;
            let mut files: Vec<_> = tree
                .tree
                .into_iter()
                .filter(|f| {
                    changelog::relevant(
                        f,
                        repository.directory.as_deref(),
                        old.0.major,
                        new.0.major,
                    )
                })
                .collect();
            let local = |file: &changelog::File| {
                repository
                    .directory
                    .as_ref()
                    .is_some_and(|directory| under_directory(&file.path, directory))
            };
            // Package-local notes win over repository-wide notes for monorepos.
            files.sort_by_key(|file| (!local(file), file.path.clone()));
            if files.iter().any(local) {
                files.retain(local);
            }
            // The blobs are read together and merged in file order.
            let read: Vec<_> = {
                use futures_util::{FutureExt, StreamExt, stream};
                let reads: Vec<_> = files
                    .iter()
                    .map(|file| {
                        self.blob_sections(repo, &file.path, &file.sha, changelog::PARSED_CHANGELOG)
                            .boxed()
                    })
                    .collect();
                stream::iter(reads)
                    .buffered(self.sources.github.concurrency())
                    .collect()
                    .await
            };
            for (file, sections) in files.into_iter().zip(read) {
                let Ok(sections) = sections else {
                    notes.incomplete = true;
                    continue;
                };
                merge_changelog(
                    notes,
                    &mut versions,
                    sections.iter(),
                    (&old, &new),
                    |anchor| {
                        let mut link =
                            reqwest::Url::parse(&format!("https://github.com/{repo}/blob/HEAD/"))
                                .expect("upstream URL");
                        link.path_segments_mut()
                            .expect("HTTP URL")
                            .pop_if_empty()
                            .extend(file.path.split('/'));
                        link.set_fragment(Some(anchor));
                        link.into()
                    },
                );
            }
        } else if notes.sections.is_empty() {
            notes.incomplete = true;
        }
        // Upstreams without GitHub releases publish their notes elsewhere.
        if notes.sections.is_empty()
            && let Some(adapter) = adapters::adapter(repo)
        {
            match self.adapter_notes(adapter, &old, &new).await {
                Ok((sections, complete)) => {
                    notes.incomplete |= !complete;
                    if sections.is_empty() {
                        notes.incomplete = true;
                    }
                    notes.sections.extend(sections);
                }
                Err(_) => notes.incomplete = true,
            }
        }
        let ends = Ends {
            package,
            repository,
            old: &old,
            new: &new,
        };
        finish(notes, observed, &ends, |old, new| compare(repo, old, new));
        Ok(())
    }
}

/// The tags an upstream's listings showed: the compare tags of the current
/// and the target version, and the first tag seen, which spells the ones
/// not seen.
#[derive(Default)]
struct Observed {
    bounds: (Option<String>, Option<String>),
    template: Option<String>,
}
impl Observed {
    /// Record `tag`, which names `version`.
    fn see(&mut self, tag: &str, version: &Parsed, old: &Parsed, new: &Parsed) {
        self.template.get_or_insert_with(|| tag.to_owned());
        if Ecosystem::Loose.order(version, old).is_eq() {
            self.bounds.0 = Some(tag.to_owned());
        }
        if Ecosystem::Loose.order(version, new).is_eq() {
            self.bounds.1 = Some(tag.to_owned());
        }
    }
    /// Whether both compare tags were seen.
    fn bounded(&self) -> bool {
        self.bounds.0.is_some() && self.bounds.1.is_some()
    }
}

/// Changelog sections for the in-range versions no release body covered,
/// each linked by `link` from its anchor in the file.
fn merge_changelog<'s>(
    notes: &mut Notes,
    versions: &mut BTreeSet<String>,
    sections: impl IntoIterator<Item = &'s Section>,
    (old, new): (&Parsed, &Parsed),
    link: impl Fn(&str) -> String,
) {
    for section in sections {
        let Some(version) = parsed(&section.version) else {
            continue;
        };
        if !in_range(&version, old, new) || !versions.insert(version_id(&version)) {
            continue;
        }
        notes.sections.push(Section {
            version: version_id(&version),
            link: link(&section.link),
            body: section.body.clone(),
        });
    }
}

/// What one release in the budget contributes.
enum ReleaseText {
    /// Its notes, and where they are published.
    Body { link: String, body: String },
    /// No notes to show: an empty body, a draft or a hidden prerelease.
    Empty,
    /// Its body could not be read.
    Unread,
}

/// Newest version first, parsed once rather than inside the comparator.
fn newest_first<T>(items: &mut [(Parsed, T)]) {
    items.sort_by(|(a, _), (b, _)| Ecosystem::Loose.order(b, a));
}

/// The one release budget every forge follows: in-range candidates newest
/// first, at most `NOTES_SECTIONS` of them considered and `NOTES_BYTES` of
/// bodies taken. Past either, the notes are incomplete and older releases
/// are not read. The versions that got a section.
fn take_releases<T>(
    notes: &mut Notes,
    candidates: Vec<(Parsed, T)>,
    mut text: impl FnMut(T) -> ReleaseText,
) -> BTreeSet<String> {
    let mut versions = BTreeSet::new();
    let mut bytes = 0;
    for (index, (version, candidate)) in candidates.into_iter().enumerate() {
        if bytes >= NOTES_BYTES || index >= NOTES_SECTIONS {
            notes.incomplete = true;
            break;
        }
        match text(candidate) {
            ReleaseText::Body { link, body } => {
                bytes += body.len();
                versions.insert(version_id(&version));
                notes.sections.push(Section {
                    version: version_id(&version),
                    link,
                    body,
                });
            }
            ReleaseText::Empty => {}
            ReleaseText::Unread => notes.incomplete = true,
        }
    }
    versions
}

/// The range and naming the compare tags are inferred from.
struct Ends<'a> {
    package: &'a Namespace<'a>,
    repository: &'a Repository,
    old: &'a Parsed,
    new: &'a Parsed,
}

/// The shared end of every forge's notes: sections sorted newest first, and
/// the compare link between the observed tags. A tag not observed is
/// inferred from the namespace `template` and marks the link inferred; with
/// either tag still unknown there is no link. Either way the notes are
/// incomplete.
fn finish(
    notes: &mut Notes,
    observed: Observed,
    ends: &Ends<'_>,
    compare_link: impl FnOnce(&str, &str) -> String,
) {
    let mut sections: Vec<_> = notes
        .sections
        .drain(..)
        .filter_map(|s| Some((parsed(&s.version)?, s)))
        .collect();
    newest_first(&mut sections);
    notes.sections.extend(sections.into_iter().map(|(_, s)| s));
    let bounded = observed.bounded();
    let Observed {
        mut bounds,
        template,
    } = observed;
    if !bounded {
        notes.compare_inferred = true;
        notes.incomplete = true;
        if let Some(template) = template {
            let infer = |version| inferred_tag(&template, ends.package, ends.repository, version);
            bounds.0 = bounds.0.take().or_else(|| infer(ends.old));
            bounds.1 = bounds.1.take().or_else(|| infer(ends.new));
        }
    }
    if let (Some(old), Some(new)) = (bounds.0, bounds.1) {
        notes.compare = Some(compare_link(&old, &new));
    } else {
        // No observed tag namespace: do not invent a compare URL.
        notes.incomplete = true;
    }
}

/// Upstream's top heading level inside a version's notes: each version is
/// `####`, so upstream's own headings start one below it.
const NOTE_HEADINGS: usize = 5;
/// The smallest budget a dependency's notes render into at all.
pub const MIN_RENDER: usize = 512;
/// The longest package name a section names, after escaping.
const PACKAGE_NAME: usize = 160;
/// The longest source or release link rendered.
const LINK: usize = 512;
/// Room for the markup around the package name and the source link.
const SOURCE_MARKUP: usize = 160;
/// Room past the opening a release needs for the notes to list any.
const RELEASE_ROOM: usize = 200;
/// Body room a release heading needs beside it to be shown.
const BODY_ROOM: usize = 40;
/// The longest version a summary line shows, in characters.
const SUMMARY_VERSION: usize = 40;

/// A version inside a summary line: plain text, whatever the project calls it.
fn summary_text(version: &str) -> String {
    version
        .chars()
        .filter(|c| c.is_alphanumeric() || ".+-_~^:/!".contains(*c))
        .take(SUMMARY_VERSION)
        .collect()
}

/// `text` safe inside HTML text or a double-quoted attribute: the four
/// characters that could open a tag, an entity or close the attribute are
/// escaped, which also keeps `<!--` and `-->` from forming.
pub fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// [`fit`], with the lines that close what the cut left open counted too:
/// the result is never longer than `limit`, and whatever `text` leaves open
/// is closed even when all of it fits. When the closing lines push it past
/// `limit`, the next cut lands strictly before the one that failed, so the
/// tries are bounded by the blocks, not the bytes; nothing at all is the
/// last resort. The flag says whether all of `text` was kept.
pub fn fit_within(text: &str, limit: usize) -> (String, bool) {
    let mut room = limit;
    loop {
        let (cut, kept, whole) = markdown::fit_at(text, room);
        if kept.len() <= limit {
            return (kept, whole);
        }
        if cut == 0 {
            return (String::new(), false);
        }
        room = cut - 1;
    }
}

/// `text` escaped as [`escape_html`] does, cut to at most `max` bytes on a
/// whole character or entity, so a cut never leaves half an entity.
pub fn escape_html_within(text: &str, max: usize) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        let piece = escape_html(ch.encode_utf8(&mut [0; 4]));
        if escaped.len() + piece.len() > max {
            break;
        }
        escaped.push_str(&piece);
    }
    escaped
}

/// How a one-line note names `package`: not at all for the only package,
/// else as code, escaped and cut to a bounded length.
pub fn subject(package: &str, naming: Naming) -> String {
    match naming {
        Naming::Only => String::new(),
        Naming::Named => format!(
            " for <code>{}</code>",
            escape_html_within(&package.replace(['\n', '\r'], " "), PACKAGE_NAME)
        ),
    }
}

/// How a package's notes name it. A pull request for one package needs no
/// name, since its table has one row; a group's notes name each package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Naming {
    /// The notes are the only package's: "Release notes".
    Only,
    /// The notes name their package.
    Named,
}

impl Notes {
    /// One package's notes, in at most `limit` bytes: a collapsed block of
    /// its releases, or one small line saying why there is none. The source
    /// and compare links live in the update table, not here. Budgets count
    /// UTF-8 bytes, a conservative bound on GitHub's character cap.
    pub fn render(&self, package: &str, naming: Naming, limit: usize) -> String {
        if limit < MIN_RENDER {
            return String::new();
        }
        let text = self.render_within(package, naming, limit);
        if text.len() <= limit {
            return text;
        }
        // A line that outgrew its room says the notes were left out, without
        // the links that made it long.
        let short = format!(
            "<sub>Release notes{} left out to keep this description short.</sub>\n",
            subject(package, naming)
        );
        if short.len() <= limit {
            short
        } else {
            String::new()
        }
    }
    /// [`render`](Self::render) before its final bound.
    fn render_within(&self, package: &str, naming: Naming, limit: usize) -> String {
        let name = escape_html_within(&package.replace(['\n', '\r'], " "), PACKAGE_NAME);
        // What the one-line notes say the notes are for.
        let subject = subject(package, naming);
        let line = |text: String| format!("<sub>{text}</sub>\n");
        // A chart's own list of changes needs no source; anything else does.
        let chart = self.from_chart && !self.sections.is_empty();
        let fits = |source: &&Repository| {
            let url = escape_html(&source.url).len();
            url <= LINK && url + name.len() + SOURCE_MARKUP <= limit
        };
        let source = match &self.source {
            None if !chart => {
                return line(format!(
                    "No release notes{subject}: the Count could not find the source repository."
                ));
            }
            Some(source) if !chart && !fits(&source) => {
                return line(format!(
                    "No release notes{subject}: the source repository's address is too long to link."
                ));
            }
            source => source.as_ref().filter(fits),
        };
        let cut = || match source {
            Some(source) => line(format!(
                "Release notes{subject} left out to keep this description short — <a href=\"{}\">view upstream</a>.",
                escape_html(&source.url)
            )),
            None => line(format!(
                "Release notes{subject} left out to keep this description short."
            )),
        };
        let links = match source {
            _ if chart => Links::None,
            Some(Repository {
                github: Some(repo), ..
            }) => Links::Github(repo),
            Some(Repository {
                forge: Some(forge), ..
            }) => Links::Forge(forge),
            _ => {
                return line(format!(
                    "No release notes{subject}: the source is on a host the Count cannot read. He reads GitHub, GitLab and Gitea/Forgejo."
                ));
            }
        };
        // Upstream's own history, for the notice when text is left out. A
        // chart's own changes have no upstream history to point to.
        let history = source.filter(|_| !chart).map(|source| {
            escape_html(
                &source
                    .forge
                    .as_ref()
                    .map_or_else(|| format!("{}/releases", source.url), releases_url),
            )
        });
        let trimmed_notice = match &history {
            Some(history) => format!(
                "The Count left some release notes out to keep this description short — <a href=\"{history}\">read all releases</a>."
            ),
            None => "The Count left some release notes out to keep this description short.".into(),
        };
        let incomplete_notice = match &history {
            Some(history) => format!(
                "These release notes may be incomplete — <a href=\"{history}\">see upstream's history</a>."
            ),
            None => "These release notes may be incomplete.".into(),
        };
        if self.sections.is_empty() {
            let mut text = line(match naming {
                Naming::Only => "No upstream release notes found for this range.".into(),
                Naming::Named => {
                    format!(
                        "No upstream release notes found for <code>{name}</code> in this range."
                    )
                }
            });
            if self.incomplete {
                text.push_str(&line(incomplete_notice));
            }
            return if text.len() > limit { cut() } else { text };
        }
        let label = match naming {
            Naming::Only => "<strong>Release notes</strong>".to_owned(),
            Naming::Named => format!("<strong>{name}</strong>"),
        };
        let range = if self.from.is_empty() || self.to.is_empty() {
            String::new()
        } else {
            format!(
                " · <code>{}</code> → <code>{}</code>",
                summary_text(&self.from),
                summary_text(&self.to)
            )
        };
        let summary =
            |count: &str| format!("<details>\n<summary>{label}{range} ({count})</summary>\n\n");
        let mut opening = String::new();
        if source.is_some_and(|source| source.chart_sources) && !chart {
            opening.push_str(
                "<sub>The Count found these notes in the repository the chart lists under <code>sources</code>, so they may describe the packaged application rather than the chart itself.</sub>\n\n",
            );
        }
        // Room the fold takes besides the releases: its widest summary, the
        // longer notice and the closing tag.
        let fold = summary(&format!("{0} of {0} releases", self.sections.len())).len()
            + opening.len()
            + "---\n\n<sub></sub>\n\n".len()
            + trimmed_notice.len().max(incomplete_notice.len())
            + "</details>\n".len();
        if fold + RELEASE_ROOM > limit {
            return cut();
        }
        let mut releases = String::new();
        let mut shown = 0;
        let mut trimmed = false;
        let mut unreadable = false;
        for section in &self.sections {
            if section.link.len() > LINK {
                unreadable = true;
                continue;
            }
            let heading = if section.link.is_empty() {
                format!("#### {}\n\n", section.version)
            } else {
                format!("#### [{}]({})\n\n", section.version, section.link)
            };
            let room = limit.saturating_sub(fold + releases.len());
            if heading.len() + BODY_ROOM > room {
                trimmed = true;
                break;
            }
            // Upstream headings sit under the version heading.
            let body = demote_headings(&sanitise(&section.body, links), NOTE_HEADINGS);
            // The fitted body and the blank line after it stay within the
            // room, so the fold never outgrows `limit` and no release that
            // already fit is lost to `cut`.
            let (body, whole) = fit_within(&body, room - heading.len() - 1);
            if body.trim().is_empty() && !section.body.trim().is_empty() {
                // Not even its first block fits; a bare heading says nothing.
                trimmed = true;
                break;
            }
            releases.push_str(&heading);
            releases.push_str(&body);
            if !releases.ends_with('\n') {
                releases.push('\n');
            }
            releases.push('\n');
            shown += 1;
            if !whole {
                trimmed = true;
                break;
            }
        }
        // One notice: either the Count left text out, or upstream's own
        // history couldn't be read in full.
        let notice = if trimmed {
            Some(trimmed_notice)
        } else if self.incomplete || unreadable {
            Some(incomplete_notice)
        } else {
            None
        };
        // With nothing shown, one line on its own names the package and
        // claims no partial notes.
        if shown == 0 {
            if trimmed {
                return cut();
            }
            return line(match &history {
                Some(history) => format!(
                    "The Count could not show the release notes{subject} — <a href=\"{history}\">see upstream's history</a>."
                ),
                None => format!("The Count could not show the release notes{subject}."),
            });
        }
        let total = self.sections.len();
        let count = if shown == total {
            format!(
                "{shown} {}",
                if shown == 1 { "release" } else { "releases" }
            )
        } else {
            format!("{shown} of {total} releases")
        };
        let mut text = summary(&count);
        text.push_str(&opening);
        text.push_str(&releases);
        if let Some(notice) = notice {
            text.push_str(&format!("---\n\n<sub>{notice}</sub>\n\n"));
        }
        text.push_str("</details>\n");
        if text.len() > limit {
            return cut();
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Offline;
    impl patchula_http::Transport for Offline {
        fn send(&self, _: reqwest::Request) -> patchula_http::Exchange<'_> {
            panic!("unexpected network request")
        }
    }

    /// The first failing read returns its own error, so its kind survives;
    /// a later read of the same key in the batch gets the memoised kind and
    /// message without fetching again.
    #[tokio::test]
    async fn a_failed_read_keeps_its_error_and_is_memoised_by_kind() {
        let cache = patchula_cache::Cache::open(":memory:", Default::default())
            .await
            .unwrap();
        let transport = Arc::new(Offline);
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap();
        let sources = patchula_datasource::Client::new(
            github,
            patchula_datasource::cached(cache.clone(), transport, 1).unwrap(),
            cache,
        );
        let client = Client::new(sources);
        let missing = || async { Err(Error::from(patchula_http::CacheError::Status(404))) };
        let first = client.note_read("key", missing()).await.unwrap_err();
        assert!(
            matches!(
                first,
                Error::Source(patchula_datasource::Error::Http(
                    patchula_http::CacheError::Status(404)
                ))
            ),
            "{first:?}"
        );
        let again = client
            .note_read(
                "key",
                std::future::poll_fn(|_| -> std::task::Poll<Result<bytes::Bytes>> {
                    panic!("memoised reads do not fetch")
                }),
            )
            .await
            .unwrap_err();
        let Error::Earlier(failure) = again else {
            panic!("{again:?}")
        };
        assert_eq!(failure.kind, patchula_words::LookupErrorKind::NotFound);
        assert_eq!(failure.message, first.to_string());
    }

    #[test]
    fn chart_releaser_tags_name_the_chart_then_its_version() {
        let id = PackageId::public(Source::Helm, "https://charts.example.com|app");
        let repository = Repository::from_url("https://github.com/example/charts")
            .unwrap()
            .chart_sourced();
        let package = &tag_name(&id).unwrap();
        assert!(matches!(package, Namespace::Name("app")));
        assert_eq!(
            tag_version("app-1.2.3", package, &repository),
            Some("1.2.3")
        );
        assert_eq!(
            tag_version("app-v1.2.3", package, &repository),
            Some("1.2.3")
        );
        // Another chart's tags in the same repository are not this chart's.
        assert_eq!(tag_version("app-extra-1.2.3", package, &repository), None);
        assert_eq!(tag_version("other-1.2.3", package, &repository), None);
        // Only a chart's tags take a bare `-`.
        let plain = Repository::from_url("https://github.com/example/foo").unwrap();
        let foo_id = PackageId::public(Source::GithubReleases, "foo");
        let foo = &tag_name(&foo_id).unwrap();
        assert_eq!(tag_version("foo-2", foo, &plain), None);
        assert_eq!(tag_version("foo-v2", foo, &plain), Some("2"));
    }

    /// A Pkl package's releases are its own tags, spelled exactly: not a
    /// monorepo neighbour's, not a plain `v` tag, and not a prerelease read
    /// into a suffix.
    #[test]
    fn pkl_packages_read_only_their_own_tags() {
        let pantry = Repository::from_url("https://github.com/apple/pkl-pantry").unwrap();
        let toml_id = PackageId::public(Source::Pkl, "pkg.pkl-lang.org/pkl-pantry/pkl.toml");
        let toml = &tag_name(&toml_id).unwrap();
        assert_eq!(tag_version("pkl.toml@1.0.3", toml, &pantry), Some("1.0.3"));
        assert_eq!(tag_version("v1.0.4", toml, &pantry), None);
        assert_eq!(tag_version("pkl.toml.contrib@1.0.3", toml, &pantry), None);
        let b = Repository::from_url("https://github.com/a/b").unwrap();
        let suffixed_id = PackageId::public(
            Source::Pkl,
            "github.com/a/b/releases/download/b-%version%-final/b",
        );
        let suffixed = &tag_name(&suffixed_id).unwrap();
        assert_eq!(tag_version("b-1.3.0-final", suffixed, &b), Some("1.3.0"));
        assert_eq!(tag_version("v1.3.0-final", suffixed, &b), None);
        let version = parsed("1.4.0").unwrap();
        assert_eq!(
            inferred_tag("b-1.3.0-final", suffixed, &b, &version).as_deref(),
            Some("b-1.4.0-final")
        );
        // A Pkl id whose name does not parse has no namespace, so no name
        // heuristic reads its repository's tags.
        assert!(tag_name(&PackageId::public(Source::Pkl, "pkl.toml")).is_none());
    }
}

#[cfg(test)]
mod notes_failure_tests {
    use super::Error as NotesError;
    use patchula_config::PackageId;
    use patchula_datasource::{Error, Failure};
    use patchula_github::Error as GithubError;
    use patchula_http::{CacheError, Error as HttpError};
    use patchula_words::{LookupErrorKind, Source};

    /// Only a condition every run would repeat settles; the network, the
    /// cache, a garbled answer and every other fault stay unsettled.
    #[test]
    fn only_lasting_notes_failures_settle() {
        let id = PackageId::public(Source::Npm, "left-pad");
        let source = |error| NotesError::Source(error);
        let earlier = |kind| {
            NotesError::Earlier(Failure {
                kind,
                message: String::new(),
            })
        };
        for passing in [
            source(Error::Http(CacheError::Transport(HttpError::Timeout))),
            source(Error::Http(CacheError::Status(503))),
            source(Error::Http(CacheError::Status(429))),
            source(Error::Http(CacheError::Status(403))),
            source(Error::RateLimit(60)),
            source(Error::Http(CacheError::Worker)),
            source(Error::Http(CacheError::Document)),
            source(Error::Cache(patchula_cache::Error::Io(
                std::io::Error::other("database is locked"),
            ))),
            source(Error::Github(GithubError::Pagination)),
            earlier(LookupErrorKind::Network),
            earlier(LookupErrorKind::Parse),
            earlier(LookupErrorKind::Other),
        ] {
            assert!(!passing.lasting(&id), "{passing}");
        }
        for repeating in [
            source(Error::Http(CacheError::Status(404))),
            source(Error::Http(CacheError::Status(410))),
            source(Error::Invalid),
            earlier(LookupErrorKind::NotFound),
            NotesError::Upstream("missing release alias"),
        ] {
            assert!(repeating.lasting(&id), "{repeating}");
        }
        // An unsafe name, or a tool name mise refuses, never resolves,
        // whatever the read said.
        let unsafe_name = PackageId::public(Source::Npm, "../etc");
        assert!(earlier(LookupErrorKind::Other).lasting(&unsafe_name));
        let refused = PackageId::public(Source::Mise, "@scope/package");
        assert!(earlier(LookupErrorKind::Other).lasting(&refused));
        assert!(!earlier(LookupErrorKind::Other).lasting(&PackageId::public(Source::Mise, "node")));
    }
}
