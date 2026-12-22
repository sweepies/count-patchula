use super::*;
use futures_util::{StreamExt, stream};
use patchula_github::GraphqlPage;
use serde_json::json;
use std::collections::BTreeSet;

/// The newest releases a catalog refresh starts from.
enum Head<'a> {
    /// A real first page of up to 100 releases, which the walk reuses.
    Page(&'a Value),
    /// Only the newest release, to compare with the saved fingerprint; the
    /// walk fetches its own first page.
    Newest(Value),
}
/// Whether a GitHub release enters a release catalog: drafts and releases
/// GitHub marks as prereleases never do, whichever source listed them.
pub(crate) fn release_counts(draft: bool, prerelease: bool) -> bool {
    !draft && !prerelease
}
#[allow(dead_code)]
mod releases {
    use graphql_client::GraphQLQuery;

    /// `DateTime` scalar the generated types resolve as `super::DateTime`.
    /// The release walk stays `Value`-typed, so the alias is enough.
    type DateTime = String;

    /// `releases.graphql`, checked against the vendored GitHub schema. The
    /// release walk stays `Value`-typed: the same connection feeds the
    /// fingerprint and the page loop below.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "../github/graphql/schema.docs.graphql",
        query_path = "src/releases.graphql",
        response_derives = "Debug"
    )]
    pub struct ReleasesQuery;
}
const RELEASES: &str = releases::releases_query::QUERY;
/// Stored tag objects read at once: enough to keep every cache reader busy.
const TAG_OBJECT_READ_FAN_OUT: usize = 16;
const GIT_OBJECT_FIELDS: &str = "oid __typename ... on Tag{tagger{date} target{__typename ... on Commit{oid} ... on Tag{target{__typename ... on Commit{oid}}}}}";
pub type TagDigests = BTreeMap<(String, String), std::result::Result<String, Failure>>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReleaseHead {
    tag_name: String,
    published_at: Option<String>,
    draft: bool,
    prerelease: bool,
}
fn compact_release_head(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&patchula_http::conditional::json_document::<
        Vec<ReleaseHead>,
    >(body)?)
}
pub(crate) const GITHUB_RELEASE_HEAD: patchula_http::Derived<serde_json::Error> =
    patchula_http::Derived::new("github-release-head", 27, compact_release_head);

/// The newest release's identity on a release source; a change refetches
/// history. `None` records a source with no releases.
#[derive(Serialize, Deserialize)]
pub(crate) struct SourceHead(Option<Value>);
#[derive(Serialize)]
pub(crate) struct SourceHeadScope {
    source: String,
    package: String,
}
impl State for SourceHead {
    const NAMESPACE: &'static str = "source-head";
    const VERSION: u32 = 28;
    // Code-versioned: the stored fingerprint holds the newest release's
    // fields as this build picks them, an entry built by code that picked
    // differently must not compare equal.
    const CODE_VERSIONED: bool = true;
    type Scope = SourceHeadScope;
}
/// When the releases of one repository's tags were published, by tag. The
/// answers stand while the repository's newest release does.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct TagReleases {
    /// The newest release when the answers were read; `None` when the
    /// repository had no release.
    newest: Option<ReleaseHead>,
    /// The date of the release at each tag asked about, `None` when no
    /// release that counts is published there.
    dates: BTreeMap<String, Option<String>>,
}
#[derive(Serialize)]
pub(crate) struct TagReleasesScope {
    package: String,
}
impl State for TagReleases {
    const NAMESPACE: &'static str = "tag-releases";
    const VERSION: u32 = 1;
    // Code-versioned: a stored `None` is this build's reading of which
    // releases count.
    const CODE_VERSIONED: bool = true;
    type Scope = TagReleasesScope;
}
/// What a release is read for: when it was published, and whether it counts.
const RELEASE_FIELDS: &str = "publishedAt isDraft isPrerelease";
/// One thing a batched query reads of a repository.
#[derive(Clone)]
enum RepositoryRead {
    /// Its newest release.
    NewestRelease,
    /// The tag object, or commit, of this SHA.
    Object(String),
    /// The release at this tag.
    Release(String),
}
/// What one repository answered to each read, in their order.
type Answers = Result<Vec<(RepositoryRead, Value)>>;
/// One repository's tag catalog between its reads.
struct TagPlan {
    scope: TagCatalogScope,
    /// The catalog stored for this tag namespace, dated by the taggers.
    stored: Option<TagCatalog>,
    /// Without one: the versions known so far, and the tags at each object
    /// still to be read.
    versions: Vec<Version>,
    objects: BTreeMap<String, Vec<String>>,
    releases_scope: TagReleasesScope,
    releases: TagReleases,
    /// Whether `releases` will hold more than the store does.
    learned: bool,
    /// The tags to date by their releases, and those of them `releases` has
    /// no answer for.
    dated: Vec<String>,
    asked: Vec<String>,
}
/// The version catalog one tag-namespace fingerprint resolves to.
#[derive(Serialize, Deserialize)]
pub(crate) struct TagCatalog(Catalog);
#[derive(Serialize)]
pub(crate) struct TagCatalogScope {
    package: String,
    fingerprint: String,
}
impl State for TagCatalog {
    const NAMESPACE: &'static str = "tag-catalog";
    const VERSION: u32 = 28;
    // Code-versioned: the fingerprint in the key names the refs, not the
    // catalog this build's peel-and-map code derived from them.
    const CODE_VERSIONED: bool = true;
    type Scope = TagCatalogScope;
}
/// The resolved target of one immutable tag object.
#[derive(Serialize, Deserialize)]
pub(crate) struct TagObject(Version);
#[derive(Clone, Serialize)]
pub(crate) struct TagObjectScope {
    package: String,
    object_sha: String,
}
impl State for TagObject {
    const NAMESPACE: &'static str = "tag-object";
    const VERSION: u32 = 28;
    // Code-versioned: the stored version is this build's decode of the
    // object the scope's sha names.
    const CODE_VERSIONED: bool = true;
    type Scope = TagObjectScope;
}

impl Client {
    pub(super) async fn github_versions(&self, source: Source, package: &str) -> Result<Catalog> {
        if source == Source::GithubTags {
            if let Some(catalog) = self.mirrored_tags(package).await? {
                return Ok(catalog);
            }
            let packages = BTreeMap::from([(package.to_owned(), self.candidates.clone())]);
            return self
                .tag_catalogs(&packages)
                .await
                .remove(package)
                .ok_or(Error::Invalid)?;
        }
        self.release_catalogs(&[package.to_owned()])
            .await?
            .remove(package)
            .ok_or(Error::Invalid)?
    }

    /// The release catalogs of `packages`: from the mise-versions mirror
    /// when it is enabled, otherwise from GitHub's API.
    pub async fn release_catalogs(
        &self,
        packages: &[String],
    ) -> Result<BTreeMap<String, Result<Catalog>>> {
        if self.use_versions_host {
            return self.mirror_release_catalogs(packages).await;
        }
        self.api_release_catalogs(packages).await
    }
    /// Batch cold release pages; revalidate warm REST heads concurrently.
    /// Only semantic release fields affect the refresh fingerprint, so asset
    /// download counters cannot cause history refetches. When the cold batch
    /// fails as a whole, each of its packages is asked on its own, so one bad
    /// package cannot fail the others.
    pub(super) async fn api_release_catalogs(
        &self,
        packages: &[String],
    ) -> Result<BTreeMap<String, Result<Catalog>>> {
        let mut result = BTreeMap::new();
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        for package in packages {
            if repository(package).is_err() {
                result.insert(package.clone(), Err(Error::Invalid));
                continue;
            }
            let scope = SourceHeadScope {
                source: "github-releases".into(),
                package: package.clone(),
            };
            match self.cache.state::<SourceHead>(&scope).await? {
                Some(previous) => warm.push((package.clone(), scope, previous)),
                None => cold.push((package.clone(), scope)),
            }
        }
        let cold = async {
            let packages: Vec<String> = cold.iter().map(|(package, _)| package.clone()).collect();
            match self.cold_release_catalogs(cold).await {
                Ok(catalogs) => catalogs,
                Err(error) if packages.len() == 1 => {
                    BTreeMap::from([(packages[0].clone(), Err(error))])
                }
                Err(_) => {
                    stream::iter(packages)
                        .map(|package| async move {
                            let scope = SourceHeadScope {
                                source: "github-releases".into(),
                                package: package.clone(),
                            };
                            match self
                                .cold_release_catalogs(vec![(package.clone(), scope)])
                                .await
                            {
                                Ok(mut answered) => {
                                    let result =
                                        answered.remove(&package).unwrap_or(Err(Error::Invalid));
                                    (package, result)
                                }
                                Err(error) => (package, Err(error)),
                            }
                        })
                        .buffer_unordered(self.github.concurrency())
                        .collect()
                        .await
                }
            }
        };
        let warm = stream::iter(warm).map(|(package, scope, previous)| async move {
            let result = async {
                let response = self.github.get_derived(&format!("repos/{package}/releases?per_page=1"), &GITHUB_RELEASE_HEAD).await?;
                let nodes: Vec<Value> = serde_json::from_slice(&response.body)?;
                let nodes: Vec<_> = nodes.iter().map(|node| json!({"tagName":node["tag_name"],"publishedAt":node["published_at"],"isDraft":node["draft"],"isPrerelease":node["prerelease"]})).collect();
                self.release_catalog(&package, scope, Some(previous), Head::Newest(json!({"nodes":nodes,"pageInfo":{"hasNextPage":true,"endCursor":null}}))).await
            }.await;
            (package, result)
        }).buffer_unordered(self.github.concurrency()).collect::<BTreeMap<_,_>>();
        let (cold, warm) = tokio::join!(cold, warm);
        result.extend(cold);
        result.extend(warm);
        Ok(result)
    }
    /// The release catalogs of packages with no saved head, from one batched
    /// query of their first pages. An error is the whole batch's.
    async fn cold_release_catalogs(
        &self,
        packages: Vec<(String, SourceHeadScope)>,
    ) -> Result<BTreeMap<String, Result<Catalog>>> {
        if packages.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut variables = serde_json::Map::new();
        let mut declarations = Vec::new();
        let mut fields = Vec::new();
        for (i, (package, _)) in packages.iter().enumerate() {
            let (owner, name) = package.split_once('/').ok_or(Error::Invalid)?;
            declarations.push(format!("$o{i}:String!,$n{i}:String!"));
            variables.insert(format!("o{i}"), json!(owner));
            variables.insert(format!("n{i}"), json!(name));
            fields.push(format!("r{i}:repository(owner:$o{i},name:$n{i}){{releases(first:100,orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{tagName {RELEASE_FIELDS}}}pageInfo{{hasNextPage endCursor}}}}}}"));
        }
        let query = format!("query({}){{{}}}", declarations.join(","), fields.join(" "));
        let data = self
            .github
            .graphql::<Value>(&query, Value::Object(variables))
            .await?;
        Ok(stream::iter(packages.into_iter().enumerate())
            .map(|(i, (package, scope))| {
                let data = &data;
                async move {
                    let result = self
                        .release_catalog(
                            &package,
                            scope,
                            None,
                            Head::Page(&data[format!("r{i}")]["releases"]),
                        )
                        .await;
                    (package, result)
                }
            })
            .buffer_unordered(self.github.concurrency())
            .collect()
            .await)
    }

    async fn release_catalog(
        &self,
        package: &str,
        scope: SourceHeadScope,
        previous: Option<SourceHead>,
        head: Head<'_>,
    ) -> Result<Catalog> {
        let (connection, reusable) = match &head {
            Head::Page(connection) => (*connection, true),
            Head::Newest(connection) => (connection, false),
        };
        let first = GraphqlPage::<Value>::from_connection(connection, "")?;
        let fingerprint = SourceHead(first.nodes.first().map(|node| {
            json!([
                node["tagName"],
                node["publishedAt"],
                node["isDraft"],
                node["isPrerelease"]
            ])
        }));
        if previous.as_ref().map(|head| &head.0) != Some(&fingerprint.0) {
            let (owner, name) = package.split_once('/').ok_or(Error::Invalid)?;
            let mut variables = json!({"owner":owner,"name":name,"cursor":null});
            let mut first_page = reusable.then_some(first);
            let mut after = None;
            let mut pages = Pages::new(1000);
            loop {
                let page = if let Some(first) = first_page.take() {
                    first
                } else {
                    GraphqlPage::<Value>::from_connection(
                        &self
                            .github
                            .graphql::<Value>(RELEASES, variables.clone())
                            .await?,
                        "/repository/releases",
                    )?
                };
                let mut releases = Vec::with_capacity(page.nodes.len());
                for node in &page.nodes {
                    if !release_counts(
                        node["isDraft"].as_bool() == Some(true),
                        node["isPrerelease"].as_bool() == Some(true),
                    ) {
                        continue;
                    }
                    releases.push(Release {
                        version: node["tagName"].as_str().ok_or(Error::Invalid)?.into(),
                        published_at: node["publishedAt"].as_str().map(str::to_owned),
                        digest: None,
                    });
                }
                let stopped = self
                    .cache
                    .merge_release_page("github-releases", package, &releases, after.as_deref())
                    .await?;
                if stopped || !page.has_next_page {
                    break;
                }
                after = releases.last().map(|r| r.version.clone()).or(after);
                let cursor = page
                    .end_cursor
                    .filter(|c| !c.is_empty())
                    .ok_or(Error::Invalid)?;
                pages.follow(&cursor)?;
                variables["cursor"] = Value::String(cursor);
            }
            self.cache.set_state(&scope, &fingerprint).await?;
        }
        Ok(Catalog {
            versions: self
                .cache
                .releases("github-releases", package)
                .await?
                .releases
                .into_iter()
                .map(Version::from)
                .collect(),
            dist_tags: BTreeMap::new(),
            ..Default::default()
        })
    }

    /// The tag catalog of each of `packages`, dating the tags its candidates
    /// name. The packages are read together: every tag namespace beside the
    /// newest releases, then the tag objects and release dates the store
    /// lacks, many repositories to a query. A run names dozens of action
    /// repositories, and asked one by one their small requests queue for
    /// GitHub's request slots longer than every other lookup takes.
    pub async fn tag_catalogs(
        &self,
        packages: &BTreeMap<String, Candidates>,
    ) -> BTreeMap<String, Result<Catalog>> {
        /// Repositories one query asks for their newest release.
        const HEADS_PER_QUERY: usize = 16;
        /// Tag objects and releases one query asks for, at least and at
        /// most. Between them, the reads are split over the request slots.
        const READS_PER_QUERY: (usize, usize) = (20, 100);
        let concurrency = self.github.concurrency();
        // Releases can be published after their tags, so the newest release
        // is read on every lookup, whatever is stored of the tags.
        let heads = packages
            .keys()
            .filter(|package| repository(package).is_ok())
            .map(|package| (package.clone(), RepositoryRead::NewestRelease))
            .collect();
        let refs = stream::iter(packages.keys().cloned())
            .map(|package| async move {
                let refs = self.tag_refs(&package).await;
                (package, refs)
            })
            .buffer_unordered(concurrency)
            .collect::<BTreeMap<_, _>>();
        let (mut heads, mut refs) =
            tokio::join!(self.read_repositories(heads, HEADS_PER_QUERY), refs);
        let plans: BTreeMap<String, Result<TagPlan>> = stream::iter(packages.clone())
            .map(|(package, candidates)| {
                let head = heads.remove(&package);
                let refs = refs.remove(&package).unwrap_or(Err(Error::Invalid));
                async move {
                    let plan = async {
                        repository(&package)?;
                        // A failed release read is reported ahead of a
                        // failed tag read.
                        let head = head.unwrap_or(Err(Error::Invalid))?;
                        let (_, head) = head.first().ok_or(Error::Invalid)?;
                        self.plan_tags(&package, &candidates, newest_release(head)?, refs?)
                            .await
                    }
                    .await;
                    (package, plan)
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;
        let reads: Vec<(String, RepositoryRead)> = plans
            .iter()
            .filter_map(|(package, plan)| Some((package, plan.as_ref().ok()?)))
            .flat_map(|(package, plan)| {
                let objects = plan.objects.keys().cloned().map(RepositoryRead::Object);
                let releases = plan.asked.iter().cloned().map(RepositoryRead::Release);
                objects
                    .chain(releases)
                    .map(move |read| (package.clone(), read))
            })
            .collect();
        let per_query = reads
            .len()
            .div_ceil(concurrency.max(1))
            .clamp(READS_PER_QUERY.0, READS_PER_QUERY.1);
        let mut answers = self.read_repositories(reads, per_query).await;
        stream::iter(plans)
            .map(|(package, plan)| {
                let answers = answers.remove(&package).unwrap_or(Ok(Vec::new()));
                async move {
                    let catalog = async { self.finish_tags(&package, plan?, answers?).await }.await;
                    (package, catalog)
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await
    }
    /// The entries of `package`'s tag namespace: each tag's ref, and its
    /// object's SHA and type.
    async fn tag_refs(&self, package: &str) -> Result<Vec<Value>> {
        repository(package)?;
        // Unlike a cursor connection, matching-refs returns the namespace in
        // one read. This also notices changes below the newest tag.
        let refs: Vec<Value> = self
            .github
            .rest_pages(&format!("repos/{package}/git/matching-refs/tags/"), |_| {
                false
            })
            .await?;
        if !refs.is_empty() {
            return Ok(refs);
        }
        // Some repositories return an empty matching-refs namespace even
        // while the tags API exposes version tags. Do not cache that partial
        // view as a complete version catalog. Both APIs supply immutable
        // object SHAs.
        self.github
            .rest_pages(&format!("repos/{package}/tags?per_page=100"), |_| false)
            .await?
            .into_iter()
            .map(|tag: Value| {
                let name = tag["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(Error::Invalid)?;
                let sha = tag["commit"]["sha"].as_str().ok_or(Error::Invalid)?;
                Ok(json!({
                    "ref": format!("refs/tags/{name}"),
                    "object": {"sha": sha, "type": "commit"},
                }))
            })
            .collect()
    }
    /// What the store holds of `package`'s tag catalog, and what is still to
    /// be read: annotated tag objects, and the releases at the tags
    /// `candidates` name. Releases are asked for by tag: walking the release
    /// history instead reads every older release, one page after another.
    async fn plan_tags(
        &self,
        package: &str,
        candidates: &Candidates,
        newest: Option<ReleaseHead>,
        refs: Vec<Value>,
    ) -> Result<TagPlan> {
        let candidates = candidates.wanted();
        let mut dated = Vec::new();
        for reference in &refs {
            let tag = tag_name(reference)?;
            if newest.is_some() && candidates.contains(tag) {
                dated.push(tag.to_owned());
            }
        }
        let releases_scope = TagReleasesScope {
            package: package.into(),
        };
        let mut releases = match newest {
            Some(_) => self.cache.state::<TagReleases>(&releases_scope).await?,
            None => None,
        }
        .unwrap_or_default();
        let moved = releases.newest != newest;
        if let Some(newest) = newest.filter(|_| moved) {
            // A release may since have been published at a tag without one.
            releases.dates.retain(|_, date| date.is_some());
            let date = newest
                .published_at
                .clone()
                .filter(|_| release_counts(newest.draft, newest.prerelease));
            releases.dates.insert(newest.tag_name.clone(), date);
            releases.newest = Some(newest);
        }
        let asked: Vec<String> = dated
            .iter()
            .filter(|tag| !releases.dates.contains_key(*tag))
            .cloned()
            .collect();
        let identity: Vec<_> = refs
            .iter()
            .map(|reference| (&reference["ref"], &reference["object"]["sha"]))
            .collect();
        let scope = TagCatalogScope {
            package: package.into(),
            fingerprint: sha256_hex(&serde_json::to_vec(&identity)?),
        };
        let mut plan = TagPlan {
            stored: self.cache.state::<TagCatalog>(&scope).await?,
            scope,
            versions: Vec::new(),
            objects: BTreeMap::new(),
            learned: moved || !asked.is_empty(),
            releases_scope,
            releases,
            dated,
            asked,
        };
        if plan.stored.is_some() {
            return Ok(plan);
        }
        let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for reference in &refs {
            let name = tag_name(reference)?.to_owned();
            let sha = reference["object"]["sha"].as_str().ok_or(Error::Invalid)?;
            // A lightweight tag names its commit, and has no tagger date to
            // read: nothing to hydrate.
            if reference["object"]["type"] == "commit" {
                plan.versions.push(Version {
                    digest: Some(sha.into()),
                    ..Version::new(name)
                });
                continue;
            }
            targets.entry(sha.into()).or_default().push(name);
        }
        // The stored tag objects are read across the cache's readers at once.
        let saved: Vec<Result<_>> = stream::iter(targets)
            .map(|(sha, names)| async move {
                let scope = TagObjectScope {
                    package: package.into(),
                    object_sha: sha.clone(),
                };
                Ok((sha, names, self.cache.state::<TagObject>(&scope).await?))
            })
            .buffered(TAG_OBJECT_READ_FAN_OUT)
            .collect()
            .await;
        for saved in saved {
            let (sha, names, saved) = saved?;
            match saved {
                Some(saved) => plan.versions.extend(named(&saved.0, names)),
                None => {
                    plan.objects.insert(sha, names);
                }
            }
        }
        Ok(plan)
    }
    /// The catalog `plan` makes with the `answers` to what it asked, each
    /// tag at its commit, dated by its release or else its tagger.
    async fn finish_tags(
        &self,
        package: &str,
        mut plan: TagPlan,
        answers: Vec<(RepositoryRead, Value)>,
    ) -> Result<Catalog> {
        let mut learned = Vec::with_capacity(plan.objects.len());
        for (read, answer) in answers {
            match read {
                RepositoryRead::Object(sha) => {
                    if answer["oid"] != *sha {
                        return Err(Error::Invalid);
                    }
                    let commit = peel(&answer).ok_or(Error::Invalid)?;
                    let target = Version::from(Release {
                        version: String::new(),
                        published_at: answer["tagger"]["date"].as_str().map(str::to_owned),
                        digest: commit["oid"].as_str().map(str::to_owned),
                    });
                    let names = plan.objects.remove(&sha).ok_or(Error::Invalid)?;
                    plan.versions.extend(named(&target, names));
                    let scope = TagObjectScope {
                        package: package.into(),
                        object_sha: sha,
                    };
                    learned.push((scope, TagObject(target)));
                }
                RepositoryRead::Release(tag) => {
                    let date = answer["publishedAt"]
                        .as_str()
                        .filter(|_| {
                            release_counts(
                                answer["isDraft"].as_bool() == Some(true),
                                answer["isPrerelease"].as_bool() == Some(true),
                            )
                        })
                        .map(str::to_owned);
                    plan.releases.dates.insert(tag, date);
                }
                RepositoryRead::NewestRelease => return Err(Error::Invalid),
            }
        }
        // One writer transaction for the package's objects.
        self.cache.set_states(&learned).await?;
        if plan.learned {
            self.cache
                .set_state(&plan.releases_scope, &plan.releases)
                .await?;
        }
        let mut catalog = match plan.stored {
            Some(stored) => stored.0,
            None => {
                let mut versions = plan.versions;
                versions.sort_by(|a, b| {
                    (&b.published_at, &b.version).cmp(&(&a.published_at, &a.version))
                });
                let catalog = TagCatalog(Catalog {
                    versions,
                    ..Default::default()
                });
                self.cache.set_state(&plan.scope, &catalog).await?;
                catalog.0
            }
        };
        let dates: BTreeMap<&str, &str> = plan
            .dated
            .iter()
            .filter_map(|tag| Some((tag.as_str(), plan.releases.dates.get(tag)?.as_deref()?)))
            .collect();
        for tag in &mut catalog.versions {
            if let Some(date) = dates.get(&*tag.version) {
                tag.published_at = None;
                tag.date(Some(date));
            }
        }
        Ok(catalog)
    }
    /// The answers to `reads`, by package, `per_query` of them to a query
    /// and the queries side by side. When a query fails, each package in it
    /// is asked on its own, so one bad package cannot fail the others.
    async fn read_repositories(
        &self,
        reads: Vec<(String, RepositoryRead)>,
        per_query: usize,
    ) -> BTreeMap<String, Answers> {
        let concurrency = self.github.concurrency();
        let mut queries = Vec::new();
        for page in reads.chunks(per_query) {
            let mut query: BTreeMap<String, Vec<RepositoryRead>> = BTreeMap::new();
            for (package, read) in page.iter().cloned() {
                query.entry(package).or_default().push(read);
            }
            queries.push(query);
        }
        let answered: Vec<_> = stream::iter(queries)
            .map(|query| async move {
                match self.read_repository_page(&query).await {
                    Ok(answers) => answers,
                    Err(error) if query.len() == 1 => {
                        let mut packages = query.into_keys();
                        let package = packages.next().expect("one package");
                        vec![(package, Err(error))]
                    }
                    Err(_) => {
                        stream::iter(query)
                            .map(|(package, reads)| async move {
                                let alone = BTreeMap::from([(package.clone(), reads)]);
                                match self.read_repository_page(&alone).await {
                                    Ok(answers) => answers,
                                    Err(error) => vec![(package, Err(error))],
                                }
                            })
                            .buffer_unordered(concurrency)
                            .concat()
                            .await
                    }
                }
            })
            .buffer_unordered(concurrency)
            .concat()
            .await;
        let mut result: BTreeMap<String, Answers> = BTreeMap::new();
        for (package, answers) in answered {
            let entry = result.entry(package).or_insert_with(|| Ok(Vec::new()));
            match (entry.as_mut(), answers) {
                (Ok(all), Ok(answers)) => all.extend(answers),
                (Ok(_), Err(error)) => *entry = Err(error),
                (Err(_), _) => {}
            }
        }
        result
    }
    /// One query for `reads`, by package.
    async fn read_repository_page(
        &self,
        reads: &BTreeMap<String, Vec<RepositoryRead>>,
    ) -> Result<Vec<(String, Answers)>> {
        let mut declarations = Vec::new();
        let mut variables = serde_json::Map::new();
        let mut fields = Vec::with_capacity(reads.len());
        for (r, (package, reads)) in reads.iter().enumerate() {
            let (owner, name) = repository(package)?;
            declarations.push(format!("$o{r}:String!,$n{r}:String!"));
            variables.insert(format!("o{r}"), json!(owner));
            variables.insert(format!("n{r}"), json!(name));
            let mut selections = Vec::with_capacity(reads.len());
            for (i, read) in reads.iter().enumerate() {
                let variable = format!("v{r}_{i}");
                let (field, argument) = match read {
                    RepositoryRead::NewestRelease => (
                        format!(
                            "releases(first:1,orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{tagName {RELEASE_FIELDS}}}}}"
                        ),
                        None,
                    ),
                    RepositoryRead::Object(sha) => (
                        format!("object(oid:${variable}){{{GIT_OBJECT_FIELDS}}}"),
                        Some(("GitObjectID!", sha)),
                    ),
                    RepositoryRead::Release(tag) => (
                        format!("release(tagName:${variable}){{{RELEASE_FIELDS}}}"),
                        Some(("String!", tag)),
                    ),
                };
                selections.push(format!("a{i}:{field}"));
                if let Some((kind, value)) = argument {
                    declarations.push(format!("${variable}:{kind}"));
                    variables.insert(variable, json!(value));
                }
            }
            fields.push(format!(
                "r{r}:repository(owner:$o{r},name:$n{r}){{{}}}",
                selections.join(" ")
            ));
        }
        let query = format!("query({}){{{}}}", declarations.join(","), fields.join(" "));
        let mut data = self
            .github
            .graphql::<Value>(&query, Value::Object(variables))
            .await?;
        Ok(reads
            .iter()
            .enumerate()
            .map(|(r, (package, reads))| {
                let mut repository = data[format!("r{r}")].take();
                let answers = reads
                    .iter()
                    .enumerate()
                    .map(|(i, read)| {
                        let answer = repository
                            .get_mut(format!("a{i}"))
                            .ok_or(Error::Invalid)?
                            .take();
                        Ok((read.clone(), answer))
                    })
                    .collect();
                (package.clone(), answers)
            })
            .collect())
    }
    /// The commits the refs `keys` name now, tags and branches alike, by
    /// `(package, ref)`: refs move, so they are read on every run while
    /// version lists are reused. One missing or inaccessible object falls
    /// back to its own [`Self::digest`] lookup.
    /// Chunks and fallbacks run concurrently under the GitHub governor; a
    /// set keeps each key in one chunk, so the result never depends on
    /// which finishes first.
    pub async fn fresh_tag_digests(&self, keys: &BTreeSet<(String, String)>) -> TagDigests {
        let (tags, repositories) = tag_limits(keys, self.github.concurrency());
        let groups = tag_groups(keys, tags, repositories);
        let chunks = stream::iter(groups)
            .map(|chunk| async move { self.fresh_tag_chunk(&chunk).await })
            .buffer_unordered(self.github.concurrency())
            .collect::<Vec<_>>()
            .await;
        chunks.into_iter().flatten().collect()
    }
    /// One GraphQL query for one `tag_groups` document. Each ref is
    /// asked for as a tag and as a bare expression, which also resolves
    /// branches and commit SHAs; a tag wins over a branch of the same name.
    /// A ref the returned repository answers neither way does not exist. Any
    /// other ref the query leaves unresolved falls back to the REST lookup,
    /// those side by side.
    async fn fresh_tag_chunk(&self, chunk: &[(String, String)]) -> TagDigests {
        let mut declarations = Vec::new();
        let mut fields = Vec::new();
        let mut variables = serde_json::Map::new();
        let mut repositories = BTreeMap::<&str, Vec<usize>>::new();
        let mut locations = BTreeMap::new();
        for (i, (package, reference)) in chunk.iter().enumerate() {
            // Invalid refs stay out of GraphQL so `digest` reports `Error::Invalid`
            // instead of GraphQL answering null and turning them into NotFound.
            if reference.is_empty() || reference.contains(['?', '#']) {
                continue;
            }
            repositories.entry(package).or_default().push(i);
        }
        for (r, (package, indices)) in repositories.into_iter().enumerate() {
            let Some((owner, name)) = package.split_once('/') else {
                continue;
            };
            declarations.push(format!("$o{r}:String!,$n{r}:String!"));
            variables.insert(format!("o{r}"), json!(owner));
            variables.insert(format!("n{r}"), json!(name));
            let mut objects = Vec::new();
            for i in indices {
                declarations.push(format!("$e{i}:String!,$r{i}:String!"));
                variables.insert(format!("e{i}"), json!(format!("refs/tags/{}", chunk[i].1)));
                variables.insert(format!("r{i}"), json!(chunk[i].1));
                objects.push(format!(
                    "t{i}:object(expression:$e{i}){{{GIT_OBJECT_FIELDS}}} \
                     c{i}:object(expression:$r{i}){{{GIT_OBJECT_FIELDS}}}"
                ));
                locations.insert(i, r);
            }
            fields.push(format!(
                "r{r}:repository(owner:$o{r},name:$n{r}){{{}}}",
                objects.join(" ")
            ));
        }
        let data = if fields.is_empty() {
            Err(patchula_github::Error::Graphql(String::new()))
        } else {
            let query = format!(
                "query FreshTagDigests({}){{{}}}",
                declarations.join(","),
                fields.join(" ")
            );
            self.github
                .graphql::<Value>(&query, Value::Object(variables))
                .await
        };
        let mut resolved = TagDigests::new();
        let mut missing = Vec::new();
        for (i, key) in chunk.iter().enumerate() {
            let repository = data.as_ref().ok().and_then(|data| {
                locations
                    .get(&i)
                    .and_then(|r| data.get(format!("r{r}")))
                    .and_then(Value::as_object)
            });
            let commit_sha = |field: String| {
                repository
                    .and_then(|repository| repository.get(&field))
                    .and_then(peel)
                    .and_then(|commit| commit["oid"].as_str())
                    .filter(|sha| {
                        sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
            };
            let sha = commit_sha(format!("t{i}")).or_else(|| commit_sha(format!("c{i}")));
            // Both fields present and null: GitHub read the repository and
            // found no such ref. A field left out says nothing.
            let absent = repository.is_some_and(|repository| {
                [format!("t{i}"), format!("c{i}")]
                    .iter()
                    .all(|field| repository.get(field) == Some(&Value::Null))
            });
            match sha {
                Some(sha) => {
                    resolved.insert(key.clone(), Ok(sha.to_owned()));
                }
                None if absent => {
                    resolved.insert(
                        key.clone(),
                        Err(Failure {
                            kind: LookupErrorKind::NotFound,
                            message: format!("ref {} not found", key.1),
                        }),
                    );
                }
                None => missing.push(key.clone()),
            }
        }
        resolved.extend(
            stream::iter(missing)
                .map(|(package, reference)| async move {
                    let result = self
                        .digest(&package, &reference)
                        .await
                        .map_err(Failure::from);
                    ((package, reference), result)
                })
                .buffer_unordered(self.github.concurrency())
                .collect::<Vec<_>>()
                .await,
        );
        resolved
    }
    /// Resolve moving refs separately: tags may be retargeted without a new head
    /// and branches such as main are not version releases. Conditional every run.
    /// A ref the repository does not have is [`Error::RefNotFound`], as the
    /// GraphQL lookup in [`Self::fresh_tag_digests`] reports it.
    pub async fn digest(&self, package: &str, reference: &str) -> Result<String> {
        self.commit(package, reference).await.map(|(sha, _)| sha)
    }
    /// The commit `reference` names and when it was committed.
    pub(crate) async fn commit(
        &self,
        package: &str,
        reference: &str,
    ) -> Result<(String, Option<Published>)> {
        if reference.is_empty() || reference.contains(['?', '#']) {
            return Err(Error::Invalid);
        }
        let mut url = self
            .github
            .api_url()
            .join(&format!("repos/{package}/commits/"))
            .map_err(|_| Error::Invalid)?;
        url.path_segments_mut()
            .map_err(|_| Error::Invalid)?
            .pop_if_empty()
            .push(reference);
        // Pages the commit's files, whose patches nothing reads.
        url.set_query(Some("per_page=1"));
        let response = match self.github.get(url.as_str()).await {
            Err(patchula_github::Error::Status(422)) => {
                return Err(Error::RefNotFound(reference.to_owned()));
            }
            response => response?,
        };
        let json: Value = serde_json::from_slice(&response.body)?;
        let sha = json["sha"]
            .as_str()
            .map(str::to_owned)
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(Error::Invalid)?;
        let committed = json["commit"]["committer"]["date"]
            .as_str()
            .and_then(Published::parse);
        Ok((sha, committed))
    }
}
/// The owner and name of the GitHub repository `package` names.
pub(crate) fn repository(package: &str) -> Result<(&str, &str)> {
    package
        .split_once('/')
        .filter(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .filter(|_| package_name_safe(package))
        .ok_or(Error::Invalid)
}
/// The tag a `git/matching-refs/tags/` entry names.
fn tag_name(reference: &Value) -> Result<&str> {
    reference["ref"]
        .as_str()
        .and_then(|name| name.strip_prefix("refs/tags/"))
        .ok_or(Error::Invalid)
}
/// `target`, the version a tag object gives, under each of `names`.
fn named(target: &Version, names: Vec<String>) -> impl Iterator<Item = Version> {
    names.into_iter().map(|version| Version {
        version,
        ..target.clone()
    })
}
/// The one release of a newest-first `releases` connection, `None` when the
/// repository has none.
fn newest_release(connection: &Value) -> Result<Option<ReleaseHead>> {
    let nodes = connection["nodes"].as_array().ok_or(Error::Invalid)?;
    nodes
        .first()
        .map(|node| {
            Ok(ReleaseHead {
                tag_name: node["tagName"].as_str().ok_or(Error::Invalid)?.to_owned(),
                published_at: node["publishedAt"].as_str().map(str::to_owned),
                draft: node["isDraft"].as_bool() == Some(true),
                prerelease: node["isPrerelease"].as_bool() == Some(true),
            })
        })
        .transpose()
}
fn peel(value: &Value) -> Option<&Value> {
    let mut value = value;
    for _ in 0..10 {
        if value["__typename"] == "Commit" {
            return Some(value);
        }
        value = value.get("target")?;
    }
    None
}

/// Bounds on the refs one tag-digest document asks about. GitHub's latency
/// for a document grows with the refs in it, and the prefetch wave waits for
/// its slowest document, so documents are kept small, but no smaller than
/// the governor can send side by side: more documents than concurrent slots
/// queue behind each other and finish later than fewer, larger ones
/// (measured in profile 10). Each ref emits two `object(expression:)`
/// fields (tag and bare expression).
const MIN_TAGS_PER_QUERY: usize = 8;
const MAX_TAGS_PER_QUERY: usize = 32;
/// Refs per repository a document's limits allow: a document asks about at
/// most a quarter as many repositories as refs, unless that takes more
/// documents than the governor sends side by side.
const TAGS_PER_REPOSITORY: usize = 4;

/// The refs and repositories one document may ask about when `keys` refs are
/// sent through `concurrency` slots: as many documents as slots, within
/// [`MIN_TAGS_PER_QUERY`] and [`MAX_TAGS_PER_QUERY`].
fn tag_limits(keys: &BTreeSet<(String, String)>, concurrency: usize) -> (usize, usize) {
    let slots = concurrency.max(1);
    let tags = keys
        .len()
        .div_ceil(slots)
        .clamp(MIN_TAGS_PER_QUERY, MAX_TAGS_PER_QUERY);
    let named: BTreeSet<&str> = keys.iter().map(|(package, _)| package.as_str()).collect();
    let repositories = named.len().div_ceil(slots).min(tags);
    (tags, repositories.max(tags / TAGS_PER_REPOSITORY))
}

/// Tag keys grouped into documents of at most `repositories_per_query`
/// repositories and `tags_per_query` refs; a repository with more refs is
/// split across documents.
/// Owned groups: a closure over borrowed slices is not general enough for
/// the server's boxed Send futures.
fn tag_groups(
    keys: &BTreeSet<(String, String)>,
    tags_per_query: usize,
    repositories_per_query: usize,
) -> Vec<Vec<(String, String)>> {
    let mut by_repository = BTreeMap::<&str, Vec<(String, String)>>::new();
    for key in keys {
        by_repository
            .entry(key.0.as_str())
            .or_default()
            .push(key.clone());
    }
    let mut groups = Vec::new();
    let (mut current, mut repositories) = (Vec::<(String, String)>::new(), 0);
    for tags in by_repository.into_values() {
        for piece in tags.chunks(tags_per_query) {
            if repositories == repositories_per_query
                || current.len() + piece.len() > tags_per_query
            {
                groups.push(std::mem::take(&mut current));
                repositories = 0;
            }
            current.extend_from_slice(piece);
            repositories += 1;
        }
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchula_testkit::{
        Body, Cassette, Interaction, RecordedRequest, RecordedResponse, Redactor, Replay,
    };
    use std::{collections::BTreeMap, sync::Arc};

    /// The answer to a batched repository query, from what each repository's
    /// newest release, objects and releases by tag are.
    fn repositories(
        body: &Value,
        newest: impl Fn() -> Value,
        object: impl Fn(&str) -> Value,
        release: impl Fn(&str) -> Value,
    ) -> Value {
        let query = body["query"].as_str().unwrap();
        let variables = body["variables"].as_object().unwrap();
        let mut data = serde_json::Map::new();
        for r in (0..).take_while(|r| variables.contains_key(&format!("o{r}"))) {
            let mut answers = serde_json::Map::new();
            for (name, value) in variables {
                let Some(i) = name.strip_prefix(&format!("v{r}_")) else {
                    continue;
                };
                let value = value.as_str().unwrap();
                let answer = if query.contains(&format!("object(oid:${name})")) {
                    object(value)
                } else {
                    assert!(query.contains(&format!("release(tagName:${name})")));
                    release(value)
                };
                answers.insert(format!("a{i}"), answer);
            }
            if answers.is_empty() {
                assert!(query.contains("a0:releases(first:1,"));
                let newest = Some(newest()).filter(|node| !node.is_null());
                let nodes: Vec<Value> = newest.into_iter().collect();
                answers.insert("a0".into(), json!({"nodes":nodes}));
            }
            data.insert(format!("r{r}"), Value::Object(answers));
        }
        json!({"data":data})
    }

    #[tokio::test]
    async fn tag_age_uses_release_then_tagger_never_commit_and_refreshes_after_publication() {
        use patchula_http::{Exchange, Response, Transport};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Dates {
            phase: AtomicUsize,
            hydrations: AtomicUsize,
        }
        impl Transport for Dates {
            fn send(&self, request: reqwest::Request) -> Exchange<'_> {
                Box::pin(async move {
                    let phase = self.phase.load(Ordering::SeqCst);
                    let body = if request.url().path().contains("matching-refs") {
                        json!((0..3).map(|i|json!({"ref":format!("refs/tags/v{}.0.0",i+1),"object":{"sha":format!("{i:040x}")}})).collect::<Vec<_>>())
                    } else {
                        let body: Value =
                            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                                .unwrap();
                        let query = body["query"].as_str().unwrap();
                        assert!(!query.contains("committedDate"));
                        if query.contains("object(oid:") {
                            assert!(query.contains("tagger{date}"));
                            self.hydrations.fetch_add(1, Ordering::SeqCst);
                        }
                        repositories(
                            &body,
                            || match phase {
                                0 => Value::Null,
                                _ => {
                                    json!({"tagName":"v1.0.0","publishedAt":if phase == 1 {"2026-10-14T00:00:00Z"}else{"2026-10-15T00:00:00Z"},"isDraft":false,"isPrerelease":false})
                                }
                            },
                            |sha| match sha.chars().last() {
                                Some('0') => {
                                    json!({"oid":sha,"__typename":"Tag","tagger":{"date":"2026-10-10T00:00:00Z"},"target":{"__typename":"Commit","oid":"a".repeat(40),"committedDate":"2000-01-01T00:00:00Z"}})
                                }
                                Some('1') => {
                                    json!({"oid":sha,"__typename":"Tag","tagger":{"date":"2026-10-11T00:00:00Z"},"target":{"__typename":"Tag","target":{"__typename":"Commit","oid":"b".repeat(40)}}})
                                }
                                _ => {
                                    json!({"oid":sha,"__typename":"Commit","committedDate":"2000-01-01T00:00:00Z"})
                                }
                            },
                            // The newest release answers for its own tag,
                            // and a changed one has the others asked again.
                            |tag| {
                                assert_ne!(tag, "v1.0.0");
                                Value::Null
                            },
                        )
                    };
                    Ok(Response {
                        status: reqwest::StatusCode::OK,
                        headers: Default::default(),
                        body: serde_json::to_vec(&body).unwrap().into(),
                        stale: None,
                    })
                })
            }
        }
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        // Tag objects under a state version this build does not read must not
        // perpetuate commit-date ages.
        #[derive(Serialize, Deserialize)]
        struct OtherTagObject(Version);
        #[derive(Serialize)]
        struct OtherTagObjectScope {
            package: String,
            object_sha: String,
        }
        impl State for OtherTagObject {
            const NAMESPACE: &'static str = "tag-object";
            const VERSION: u32 = 1;
            type Scope = OtherTagObjectScope;
        }
        cache
            .set_state(
                &OtherTagObjectScope {
                    package: "example/dates".into(),
                    object_sha: format!("{:040x}", 0),
                },
                &OtherTagObject(Version::from(Release {
                    version: String::new(),
                    published_at: Some("2000-01-01T00:00:00Z".into()),
                    digest: Some("a".repeat(40)),
                })),
            )
            .await
            .unwrap();
        let transport = Arc::new(Dates {
            phase: AtomicUsize::new(0),
            hydrations: AtomicUsize::new(0),
        });
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap();
        let client = Client::new(
            github,
            crate::cached(cache.clone(), transport.clone(), 2).unwrap(),
            cache,
        );
        for (phase, date) in [
            (0, "2026-10-10T00:00:00Z"),
            (1, "2026-10-14T00:00:00Z"),
            (2, "2026-10-15T00:00:00Z"),
        ] {
            transport.phase.store(phase, Ordering::SeqCst);
            let tags = client
                .lookup(&patchula_config::PackageId::public(
                    Source::GithubTags,
                    "example/dates",
                ))
                .await
                .unwrap();
            assert_eq!(
                tags.versions
                    .iter()
                    .find(|v| v.version == "v1.0.0")
                    .unwrap()
                    .published_at,
                crate::Published::parse(date)
            );
            assert_eq!(
                tags.versions
                    .iter()
                    .find(|v| v.version == "v2.0.0")
                    .unwrap()
                    .published_at,
                crate::Published::parse("2026-10-11T00:00:00Z")
            );
            assert_eq!(
                tags.versions
                    .iter()
                    .find(|v| v.version == "v3.0.0")
                    .unwrap()
                    .published_at,
                None
            );
        }
        assert_eq!(transport.hydrations.load(Ordering::SeqCst), 1);
    }

    /// A lightweight tag's commit comes from its ref, never a hydration;
    /// only annotated tag objects are hydrated, for their tagger date and
    /// peeled commit.
    #[tokio::test]
    async fn only_annotated_tags_are_hydrated() {
        use patchula_http::{Exchange, Response, Transport};
        use std::sync::Mutex;
        struct Refs {
            hydrated: Mutex<Vec<String>>,
        }
        let sha = |i: u32| format!("{i:040x}");
        impl Transport for Refs {
            fn send(&self, request: reqwest::Request) -> Exchange<'_> {
                Box::pin(async move {
                    let sha = |i: u32| format!("{i:040x}");
                    let body = if request.url().path().contains("matching-refs") {
                        json!([
                            {"ref":"refs/tags/v1.0.0","object":{"sha":sha(1),"type":"tag"}},
                            {"ref":"refs/tags/v2.0.0","object":{"sha":sha(2),"type":"commit"}},
                            {"ref":"refs/tags/v2.1.0","object":{"sha":sha(3),"type":"tag"}},
                        ])
                    } else {
                        let body: Value =
                            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                                .unwrap();
                        repositories(
                            &body,
                            || Value::Null,
                            |oid| {
                                self.hydrated.lock().unwrap().push(oid.to_owned());
                                json!({"oid":oid,"__typename":"Tag","tagger":{"date":"2026-10-10T00:00:00Z"},"target":{"__typename":"Commit","oid":format!("c{}", &oid[1..])}})
                            },
                            |tag| panic!("a repository without releases was asked for {tag}"),
                        )
                    };
                    Ok(Response {
                        status: reqwest::StatusCode::OK,
                        headers: Default::default(),
                        body: serde_json::to_vec(&body).unwrap().into(),
                        stale: None,
                    })
                })
            }
        }
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let transport = Arc::new(Refs {
            hydrated: Mutex::new(Vec::new()),
        });
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap();
        let client = Client::new(
            github,
            crate::cached(cache.clone(), transport.clone(), 2).unwrap(),
            cache,
        );
        let id = patchula_config::PackageId::public(Source::GithubTags, "example/refs");
        let catalog = client.lookup(&id).await.unwrap();
        let find = |name: &str| {
            catalog
                .versions
                .iter()
                .find(|v| v.version == name)
                .unwrap()
                .clone()
        };
        let mut hydrated = transport.hydrated.lock().unwrap().clone();
        hydrated.sort();
        assert_eq!(hydrated, [sha(1), sha(3)]);
        let lightweight = find("v2.0.0");
        assert_eq!(lightweight.digest.as_deref(), Some(sha(2).as_str()));
        assert_eq!(lightweight.published_at, None);
        assert!(!lightweight.unchecked);
        for (name, object) in [("v1.0.0", 1), ("v2.1.0", 3)] {
            let annotated = find(name);
            assert_eq!(
                annotated.digest.as_deref(),
                Some(format!("c{}", &sha(object)[1..]).as_str())
            );
            assert_eq!(
                annotated.published_at,
                crate::Published::parse("2026-10-10T00:00:00Z")
            );
        }
    }

    #[tokio::test]
    async fn empty_matching_refs_falls_back_without_poisoning_warm_catalogs() {
        use patchula_http::{Exchange, Response, Transport};
        struct Tags;
        impl Transport for Tags {
            fn send(&self, request: reqwest::Request) -> Exchange<'_> {
                Box::pin(async move {
                    let body = match request.url().path() {
                        "/repos/example/empty/git/matching-refs/tags/" => json!([]),
                        "/repos/example/empty/tags" => {
                            json!([{"name":"v2.0.0","commit":{"sha":"a".repeat(40)}}])
                        }
                        "/graphql" => {
                            json!({"data":{"r0":{"a0":{"nodes":[]}}}})
                        }
                        path => panic!("unexpected request {path}"),
                    };
                    Ok(Response {
                        status: reqwest::StatusCode::OK,
                        headers: Default::default(),
                        body: serde_json::to_vec(&body).unwrap().into(),
                        stale: None,
                    })
                })
            }
        }
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let transport = Arc::new(Tags);
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap();
        let client = Client::new(
            github,
            crate::cached(cache.clone(), transport, 2).unwrap(),
            cache,
        );
        for _ in 0..2 {
            let catalog = client
                .lookup(&patchula_config::PackageId::public(
                    Source::GithubTags,
                    "example/empty",
                ))
                .await
                .unwrap();
            assert_eq!(catalog.versions.len(), 1);
            assert_eq!(catalog.versions[0].version, "v2.0.0");
            assert_eq!(
                catalog.versions[0].digest.as_deref(),
                Some("a".repeat(40).as_str())
            );
        }
    }

    /// GitHub's commit endpoint answers 422 for a ref the repository does
    /// not have. Read directly, or as the fallback of a GraphQL batch that
    /// failed, that is a missing ref, as the batch reports one.
    #[tokio::test]
    async fn a_missing_ref_is_not_found_on_either_path() {
        use patchula_http::{Exchange, Response, Transport};
        struct Missing;
        impl Transport for Missing {
            fn send(&self, request: reqwest::Request) -> Exchange<'_> {
                Box::pin(async move {
                    let (status, body) = match request.url().path() {
                        "/repos/example/tool/commits/7.0.6" => (
                            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                            json!({"message":"No commit found for SHA: 7.0.6"}),
                        ),
                        "/graphql" => (
                            reqwest::StatusCode::OK,
                            json!({"errors":[{"message":"unavailable"}]}),
                        ),
                        path => panic!("unexpected request {path}"),
                    };
                    Ok(Response {
                        status,
                        headers: Default::default(),
                        body: serde_json::to_vec(&body).unwrap().into(),
                        stale: None,
                    })
                })
            }
        }
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let transport = Arc::new(Missing);
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap();
        let client = Client::new(
            github,
            crate::cached(cache.clone(), transport, 2).unwrap(),
            cache,
        );
        let error = client.digest("example/tool", "7.0.6").await.unwrap_err();
        assert_eq!(error.kind(), LookupErrorKind::NotFound, "{error}");
        let key = ("example/tool".to_owned(), "7.0.6".to_owned());
        let digests = client
            .fresh_tag_digests(&BTreeSet::from([key.clone()]))
            .await;
        assert_eq!(
            digests[&key].as_ref().unwrap_err().kind,
            LookupErrorKind::NotFound
        );
    }

    /// A cold release batch that fails as a whole asks each package on its
    /// own, so one bad package fails alone; a name that is not `owner/repo`
    /// fails alone without failing the batch.
    #[tokio::test]
    async fn one_bad_package_fails_alone_in_a_release_batch() {
        use patchula_http::{Exchange, Response, Transport};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Releases {
            queries: AtomicUsize,
        }
        impl Transport for Releases {
            fn send(&self, request: reqwest::Request) -> Exchange<'_> {
                Box::pin(async move {
                    let body: Value =
                        serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                            .unwrap();
                    self.queries.fetch_add(1, Ordering::SeqCst);
                    let variables = &body["variables"];
                    let body = if variables.get("o1").is_some() || variables["n0"] == "bad" {
                        json!({"data":null,"errors":[{"type":"NOT_FOUND","message":"Could not resolve to a Repository with the name 'example/bad'."}]})
                    } else {
                        json!({"data":{"r0":{"releases":{"nodes":[{"tagName":"v1.0.0","publishedAt":"2026-01-01T00:00:00Z","isDraft":false,"isPrerelease":false}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}})
                    };
                    Ok(Response {
                        status: reqwest::StatusCode::OK,
                        headers: Default::default(),
                        body: serde_json::to_vec(&body).unwrap().into(),
                        stale: None,
                    })
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
            .await
            .unwrap();
        let transport = Arc::new(Releases {
            queries: AtomicUsize::new(0),
        });
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap();
        let client = Client::new(
            github,
            crate::cached(cache.clone(), transport.clone(), 2).unwrap(),
            cache,
        )
        .with_versions_host(false);
        let mut catalogs = client
            .release_catalogs(&[
                "example/good".into(),
                "example/bad".into(),
                "not-a-repository".into(),
            ])
            .await
            .unwrap();
        let good = catalogs.remove("example/good").unwrap().unwrap();
        assert_eq!(good.versions[0].version, "v1.0.0");
        assert!(catalogs.remove("example/bad").unwrap().is_err());
        assert!(matches!(
            catalogs.remove("not-a-repository"),
            Some(Err(Error::Invalid))
        ));
        assert!(catalogs.is_empty());
        // The failed batch of two, then each package on its own.
        assert_eq!(transport.queries.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn tag_hydration_is_parallel_bounded_and_only_refetches_changed_targets() {
        use patchula_http::{Exchange, Response, Transport};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Tags {
            step: AtomicUsize,
            active: AtomicUsize,
            peak: AtomicUsize,
            queries: AtomicUsize,
        }
        impl Transport for Tags {
            fn send(&self, request: reqwest::Request) -> Exchange<'_> {
                Box::pin(async move {
                    let step = self.step.load(Ordering::SeqCst);
                    let sha =
                        |i: usize| format!("{:040x}", if step >= 2 && i == 0 { 9999 } else { i });
                    let body = if request.method() == reqwest::Method::GET {
                        assert_eq!(
                            request.url().path(),
                            "/repos/example/tags/git/matching-refs/tags/"
                        );
                        let count = if step == 3 { 200 } else { 201 };
                        json!((0..count).map(|i| json!({"ref":format!("refs/tags/v1.0.{i}"),"node_id":format!("ref-{i}"),"object":{"sha":sha(i)}})).collect::<Vec<_>>())
                    } else {
                        let body: Value =
                            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                                .unwrap();
                        let objects = body["query"].as_str().unwrap().contains("object(oid:");
                        if objects {
                            assert!(body["variables"].as_object().unwrap().len() <= 2 + 100);
                            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                            self.peak.fetch_max(active, Ordering::SeqCst);
                            self.queries.fetch_add(1, Ordering::SeqCst);
                            tokio::task::yield_now().await;
                            self.active.fetch_sub(1, Ordering::SeqCst);
                        }
                        repositories(
                            &body,
                            || Value::Null,
                            |oid| json!({"__typename":"Commit","oid":oid,"committedDate":"2026-10-01T00:00:00Z"}),
                            |tag| panic!("a repository without releases was asked for {tag}"),
                        )
                    };
                    Ok(Response {
                        status: reqwest::StatusCode::OK,
                        headers: Default::default(),
                        body: serde_json::to_vec(&body).unwrap().into(),
                        stale: None,
                    })
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
            .await
            .unwrap();
        let transport = Arc::new(Tags {
            step: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            queries: AtomicUsize::new(0),
        });
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            patchula_github::Options {
                concurrency: 2,
                ..Default::default()
            },
            transport.clone(),
        )
        .unwrap();
        let client = Client::new(
            github,
            crate::cached(cache.clone(), transport.clone(), 2).unwrap(),
            cache,
        );
        let cold = client
            .lookup(&patchula_config::PackageId::public(
                Source::GithubTags,
                "example/tags",
            ))
            .await
            .unwrap();
        assert_eq!(cold.versions.len(), 201);
        assert_eq!(transport.queries.load(Ordering::SeqCst), 3);
        assert_eq!(transport.peak.load(Ordering::SeqCst), 2);
        transport.step.store(1, Ordering::SeqCst);
        let warm = client
            .lookup(&patchula_config::PackageId::public(
                Source::GithubTags,
                "example/tags",
            ))
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(cold).unwrap(),
            serde_json::to_value(warm).unwrap()
        );
        assert_eq!(
            transport.queries.load(Ordering::SeqCst),
            3,
            "even a 200 namespace needs no unchanged hydration"
        );
        transport.step.store(2, Ordering::SeqCst);
        let changed = client
            .lookup(&patchula_config::PackageId::public(
                Source::GithubTags,
                "example/tags",
            ))
            .await
            .unwrap();
        assert_eq!(transport.queries.load(Ordering::SeqCst), 4);
        assert_eq!(
            changed
                .versions
                .iter()
                .find(|v| v.version == "v1.0.0")
                .unwrap()
                .digest
                .as_deref(),
            Some(format!("{:040x}", 9999).as_str())
        );
        transport.step.store(3, Ordering::SeqCst);
        let deleted = client
            .lookup(&patchula_config::PackageId::public(
                Source::GithubTags,
                "example/tags",
            ))
            .await
            .unwrap();
        assert_eq!(deleted.versions.len(), 200);
        assert_eq!(transport.queries.load(Ordering::SeqCst), 4);
    }
    fn exchange(
        method: &str,
        url: &str,
        body: Body,
        headers: BTreeMap<String, Vec<String>>,
        status: u16,
        response: Value,
        etag: Option<&str>,
    ) -> Interaction {
        Interaction {
            request: RecordedRequest {
                method: method.into(),
                url: url.into(),
                headers,
                body,
            },
            response: RecordedResponse {
                status,
                headers: etag
                    .map(|v| BTreeMap::from([("etag".into(), vec![v.into()])]))
                    .unwrap_or_default(),
                body: Body::Json(response),
            },
        }
    }
    fn page(cursor: Option<&str>, tags: &[&str], next: Option<&str>) -> Interaction {
        let nodes:Vec<_>=tags.iter().map(|tag|json!({"tagName":tag,"publishedAt":"2026-01-01T00:00:00Z","isDraft":false,"isPrerelease":false})).collect();
        exchange(
            "POST",
            "https://api.github.com/graphql",
            Body::Json(
                json!({"query":RELEASES,"variables":{"owner":"example","name":"spec","cursor":cursor}}),
            ),
            BTreeMap::from([
                ("accept".into(), vec!["application/vnd.github+json".into()]),
                ("x-github-api-version".into(), vec!["2022-11-28".into()]),
                ("content-type".into(), vec!["application/json".into()]),
            ]),
            200,
            json!({"data":{"repository":{"releases":{"nodes":nodes,"pageInfo":{"hasNextPage":next.is_some(),"endCursor":next}}}}}),
            None,
        )
    }
    fn warm_head(tag: &str, etag: Option<&str>, response_etag: &str, status: u16) -> Interaction {
        let mut headers = BTreeMap::from([
            ("accept".into(), vec!["application/vnd.github+json".into()]),
            ("x-github-api-version".into(), vec!["2022-11-28".into()]),
        ]);
        if let Some(etag) = etag {
            headers.insert("if-none-match".into(), vec![etag.into()]);
        }
        exchange(
            "GET",
            "https://api.github.com/repos/example/spec/releases?per_page=1",
            Body::Text(String::new()),
            headers,
            status,
            json!([{"tag_name":tag,"published_at":"2026-01-01T00:00:00Z","draft":false,"prerelease":false,"assets":[{"download_count":response_etag.len()}]}]),
            Some(response_etag),
        )
    }
    fn head(count: usize, tags: &[&str], next: Option<&str>) -> Interaction {
        let mut interaction = page(None, tags, next);
        let query = format!(
            "query($o0:String!,$n0:String!){{r0:repository(owner:$o0,name:$n0){{releases(first:{count},orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{tagName publishedAt isDraft isPrerelease}}pageInfo{{hasNextPage endCursor}}}}}}}} "
        );
        interaction.request.body =
            Body::Json(json!({"query":query.trim_end(),"variables":{"o0":"example","n0":"spec"}}));
        let Body::Json(ref mut value) = interaction.response.body else {
            unreachable!()
        };
        value["data"]["r0"] = value["data"]["repository"].take();
        value["data"].as_object_mut().unwrap().remove("repository");
        interaction
    }
    #[tokio::test]
    async fn changed_release_head_refreshes_once_and_warm_counters_do_not_fetch_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("simulated.json");
        let cassette = Cassette {
            schema_version: 1,
            provenance: "Simulated from GitHub connection specification; independently written"
                .into(),
            interactions: vec![
                head(100, &["v3"], Some("one")),
                page(Some("one"), &["v2"], Some("two")),
                page(Some("two"), &["v1"], None),
                warm_head("v3", None, "a", 200),
                warm_head("v3", Some("a"), "changed-counters", 200),
                warm_head("v4", Some("changed-counters"), "b", 200),
                page(None, &["v4", "v3"], Some("unused-history")),
                warm_head("v4", Some("b"), "b", 304),
            ],
        };
        patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
        let replay = Arc::new(Replay::open(&path, Redactor::default()).unwrap());
        let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
            .await
            .unwrap();
        let github = patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            replay.clone(),
        )
        .unwrap();
        let client = Client::new(
            github.clone(),
            crate::cached(cache.clone(), replay.clone(), 4).unwrap(),
            cache,
        );
        assert_eq!(
            client
                .lookup(&patchula_config::PackageId::public(
                    Source::GithubReleases,
                    "example/spec"
                ))
                .await
                .unwrap()
                .versions
                .len(),
            3
        );
        let repeated = client
            .lookup(&patchula_config::PackageId::public(
                Source::GithubReleases,
                "example/spec",
            ))
            .await
            .unwrap();
        assert_eq!(repeated.versions.len(), 3);
        assert_eq!(
            github.stats().await.requests,
            4,
            "an unchanged semantic head must not fetch history"
        );
        assert_eq!(
            client
                .lookup(&patchula_config::PackageId::public(
                    Source::GithubReleases,
                    "example/spec"
                ))
                .await
                .unwrap()
                .versions
                .len(),
            3
        );
        assert_eq!(
            github.stats().await.requests,
            5,
            "changed download counters must not fetch history"
        );
        assert_eq!(
            client
                .lookup(&patchula_config::PackageId::public(
                    Source::GithubReleases,
                    "example/spec"
                ))
                .await
                .unwrap()
                .versions
                .len(),
            4
        );
        assert_eq!(
            client
                .lookup(&patchula_config::PackageId::public(
                    Source::GithubReleases,
                    "example/spec"
                ))
                .await
                .unwrap()
                .versions
                .len(),
            4
        );
        assert_eq!(github.stats().await.requests, 8);
        assert_eq!(github.stats().await.not_modified, 1);
        replay.assert_finished().unwrap();
    }

    /// The flat 64-key chunking the repository chunking replaced answers the
    /// same digest map for every key: ten repositories of tags spread one
    /// query into several without changing what each key resolves to.
    #[test]
    fn tag_documents_stay_within_the_repository_and_tag_limits() {
        let key = |r: usize, t: usize| (format!("o/r{r}"), format!("v{t}"));
        // One repository with 100 tags splits; ten small ones share documents.
        let mut keys: BTreeSet<_> = (0..100).map(|t| key(0, t)).collect();
        keys.extend((1..=10).flat_map(|r| (0..2).map(move |t| key(r, t))));
        for concurrency in [1, 4, 16, 64] {
            let (tags, repositories_per_query) = tag_limits(&keys, concurrency);
            let groups = tag_groups(&keys, tags, repositories_per_query);
            for group in &groups {
                let repositories: BTreeSet<_> = group.iter().map(|(r, _)| r).collect();
                assert!(
                    repositories.len() <= repositories_per_query && group.len() <= tags,
                    "{group:?}"
                );
            }
            let all: Vec<_> = groups.into_iter().flatten().collect();
            assert_eq!(all.len(), keys.len(), "no key in two documents");
            assert_eq!(all.into_iter().collect::<BTreeSet<_>>(), keys);
        }
    }

    /// Documents shrink only as far as the governor's slots can send them
    /// side by side: a server's four slots get the large documents back.
    #[test]
    fn tag_documents_are_sized_to_the_github_concurrency() {
        let keys = |tags: usize, repositories: usize| -> BTreeSet<_> {
            (0..tags)
                .map(|t| (format!("o/r{}", t % repositories), format!("v{t}")))
                .collect()
        };
        assert_eq!(tag_limits(&keys(73, 10), 4), (19, 4));
        assert_eq!(tag_limits(&keys(73, 10), 16), (8, 2));
        assert_eq!(tag_limits(&keys(500, 10), 4), (32, 8));
        assert_eq!(tag_limits(&keys(3, 1), 16), (8, 2));
        assert_eq!(tag_limits(&keys(73, 10), 0), (32, 10));
        // More repositories than a quarter of the refs allows for would
        // take a second wave.
        assert_eq!(tag_limits(&keys(73, 45), 12), (8, 4));
    }

    #[tokio::test]
    async fn tag_digest_chunks_by_repository_match_the_flat_chunking() {
        use patchula_testkit::github::{FakeGitHub, Hosts};
        let github = Arc::new(FakeGitHub::new("demo/app"));
        let mut keys = BTreeSet::new();
        for r in 0..10 {
            let package = format!("upstream/r{r}");
            github.add_repository(&package, false);
            for t in 0..3 {
                let sha = format!("{r:02x}{t:02x}{}", "0".repeat(36));
                let mut state = github.state();
                let repo = state.repositories.get_mut(&package).unwrap();
                repo.refs.insert(format!("refs/tags/v{t}"), sha.clone());
                repo.commits.insert(sha.clone(), json!({"sha": sha}));
                drop(state);
                keys.insert((package.clone(), format!("v{t}")));
            }
        }
        {
            let mut state = github.state();
            let repo = state.repositories.get_mut("upstream/r0").unwrap();
            repo.refs
                .insert("refs/heads/branch-only".into(), "f".repeat(40));
            repo.commits
                .insert("f".repeat(40), json!({"sha": "f".repeat(40)}));
        }
        keys.insert(("upstream/r0".into(), "branch-only".into()));
        keys.insert(("upstream/r0".into(), "gone".into()));
        let hosts = Arc::new(Hosts::new(github.clone()));
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let client = Client::new(
            patchula_github::Client::with_transport(
                "offline",
                cache.clone(),
                Default::default(),
                hosts.clone(),
            )
            .unwrap(),
            crate::cached(cache.clone(), hosts.clone(), 4).unwrap(),
            cache,
        );
        // The flat chunking this replaced: every key in one query.
        let mut flat = TagDigests::new();
        for chunk in keys.iter().cloned().collect::<Vec<_>>().chunks(64) {
            flat.extend(client.fresh_tag_chunk(chunk).await);
        }
        let chunked = client.fresh_tag_digests(&keys).await;
        assert_eq!(flat, chunked);
        let queries = github
            .log()
            .iter()
            .filter(|(_, _, body)| {
                body["query"]
                    .as_str()
                    .is_some_and(|query| query.contains("FreshTagDigests"))
            })
            .count();
        assert_eq!(
            queries, 6,
            "one flat document plus the same tags split across five"
        );
        patchula_testkit::transcripts::check(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv"),
        );
    }
}
