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

#[derive(Serialize, Deserialize)]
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
    patchula_http::Derived::new("github-release-head", 26, compact_release_head);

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
    const VERSION: u32 = 27;
    // Code-versioned: the stored fingerprint holds the newest release's
    // fields as this build picks them, an entry built by code that picked
    // differently must not compare equal.
    const CODE_VERSIONED: bool = true;
    type Scope = SourceHeadScope;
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
    const VERSION: u32 = 27;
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
    const VERSION: u32 = 27;
    // Code-versioned: the stored version is this build's decode of the
    // object the scope's sha names.
    const CODE_VERSIONED: bool = true;
    type Scope = TagObjectScope;
}

impl Client {
    pub(super) async fn github_versions(&self, source: Source, package: &str) -> Result<Catalog> {
        if source == Source::GithubTags {
            if let Some(catalog) = self.mirror_catalog(source, package).await? {
                return Ok(catalog);
            }
            return self.github_tags(package).await;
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
            if !package
                .split_once('/')
                .is_some_and(|(o, n)| !o.is_empty() && !n.is_empty() && !n.contains('/'))
            {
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
            fields.push(format!("r{i}:repository(owner:$o{i},name:$n{i}){{releases(first:100,orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{tagName publishedAt isDraft isPrerelease}}pageInfo{{hasNextPage endCursor}}}}}}"));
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

    async fn github_tags(&self, package: &str) -> Result<Catalog> {
        // Releases can be published after their tags. Revalidate release history
        // independently of the immutable object/namespace caches on every run.
        // Release dates are merged only at the end, so the release read goes
        // out beside the tag namespace read.
        let releases = async {
            self.api_release_catalogs(&[package.to_owned()])
                .await?
                .remove(package)
                .ok_or(Error::Invalid)?
        };
        let refs = async {
            // Unlike a cursor connection, matching-refs returns the namespace
            // in one read. Hydrate new/retargeted refs through bounded
            // parallel object queries. This also notices changes below the
            // newest tag.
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
            // while the tags API exposes version tags. Do not cache that
            // partial view as a complete version catalog. Both APIs supply
            // immutable object SHAs.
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
                .collect::<Result<Vec<Value>>>()
        };
        // A failed release read is reported ahead of a failed tag read, as
        // when the two ran in turn.
        let (releases, refs) = tokio::join!(releases, refs);
        let releases = releases?;
        let refs = refs?;
        let identity: Vec<_> = refs
            .iter()
            .map(|reference| (&reference["ref"], &reference["object"]["sha"]))
            .collect();
        let fingerprint = sha256_hex(&serde_json::to_vec(&identity)?);
        let catalog_scope = TagCatalogScope {
            package: package.into(),
            fingerprint,
        };
        if let Some(saved) = self.cache.state::<TagCatalog>(&catalog_scope).await? {
            return Ok(with_release_dates(saved.0, &releases));
        }
        let mut versions = Vec::with_capacity(refs.len());
        let mut targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for reference in refs {
            let name = reference["ref"]
                .as_str()
                .and_then(|name| name.strip_prefix("refs/tags/"))
                .ok_or(Error::Invalid)?;
            let sha = reference["object"]["sha"].as_str().ok_or(Error::Invalid)?;
            // A lightweight tag names its commit, and has no tagger date to
            // read: nothing to hydrate.
            if reference["object"]["type"] == "commit" {
                versions.push(Version {
                    digest: Some(sha.into()),
                    ..Version::new(name.into())
                });
                continue;
            }
            targets.entry(sha.into()).or_default().push(name.into());
        }
        // The stored tag objects are read across the cache's readers at once.
        let saved: Vec<(String, Vec<String>, TagObjectScope, Option<TagObject>)> =
            stream::iter(targets)
                .map(|(sha, names)| async move {
                    let scope = TagObjectScope {
                        package: package.into(),
                        object_sha: sha.clone(),
                    };
                    let saved = self.cache.state::<TagObject>(&scope).await?;
                    Ok::<_, Error>((sha, names, scope, saved))
                })
                .buffered(TAG_OBJECT_READ_FAN_OUT)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect::<Result<_>>()?;
        let mut missing = Vec::new();
        for (sha, names, scope, saved) in saved {
            match saved {
                Some(saved) => versions.extend(names.into_iter().map(|version| Version {
                    version,
                    ..saved.0.clone()
                })),
                None => missing.push((sha, names, scope)),
            }
        }
        let (owner, name) = package.split_once('/').ok_or(Error::Invalid)?;
        let pages = stream::iter(missing.chunks(100).map(<[_]>::to_vec))
            .map(|chunk| async move {
                // Resolve immutable Git objects under one repository, rather than
                // global Ref nodes which repeat repository access/resolution work.
                let mut variables = serde_json::Map::from_iter([
                    ("owner".into(), json!(owner)),
                    ("name".into(), json!(name)),
                ]);
                let mut declarations = vec!["$owner:String!,$name:String!".to_owned()];
                let mut fields = Vec::new();
                for (i, (sha, _, _)) in chunk.iter().enumerate() {
                    declarations.push(format!("$s{i}:GitObjectID!"));
                    variables.insert(format!("s{i}"), json!(sha));
                    fields.push(format!("t{i}:object(oid:$s{i}){{{GIT_OBJECT_FIELDS}}}"));
                }
                let query = format!(
                    "query({}){{repository(owner:$owner,name:$name){{{}}}}}",
                    declarations.join(","),
                    fields.join(" ")
                );
                let data = self
                    .github
                    .graphql::<Value>(&query, Value::Object(variables))
                    .await?;
                let mut result = Vec::new();
                let mut learned = Vec::with_capacity(chunk.len());
                for (i, (sha, names, scope)) in chunk.iter().enumerate() {
                    let node = &data["repository"][format!("t{i}")];
                    if node["oid"] != *sha {
                        return Err(Error::Invalid);
                    }
                    let commit = peel(node).ok_or(Error::Invalid)?;
                    let target = Version::from(Release {
                        version: String::new(),
                        published_at: node["tagger"]["date"].as_str().map(str::to_owned),
                        digest: commit["oid"].as_str().map(str::to_owned),
                    });
                    result.extend(names.iter().map(|version| Version {
                        version: version.clone(),
                        ..target.clone()
                    }));
                    learned.push((scope.clone(), TagObject(target)));
                }
                // One writer transaction per page of objects.
                self.cache.set_states(&learned).await?;
                Ok::<_, Error>(result)
            })
            .buffer_unordered(self.github.concurrency())
            .collect::<Vec<_>>()
            .await;
        for page in pages {
            versions.extend(page?);
        }
        versions.sort_by(|a, b| (&b.published_at, &b.version).cmp(&(&a.published_at, &a.version)));
        let catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        let saved = TagCatalog(catalog);
        self.cache.set_state(&catalog_scope, &saved).await?;
        Ok(with_release_dates(saved.0, &releases))
    }
    /// Refresh only requested mutable tag targets while version lists are reused.
    /// One missing/inaccessible object falls back to its ordinary ref lookup.
    /// Chunks and fallbacks run concurrently under the GitHub governor; a
    /// set keeps each key in one chunk, so the result never depends on
    /// which finishes first.
    pub async fn fresh_tag_digests(&self, keys: &BTreeSet<(String, String)>) -> TagDigests {
        let (tags, repositories) = tag_limits(keys.len(), self.github.concurrency());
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
        let response = match self.github.get(url.as_str()).await {
            Err(patchula_github::Error::Status(422)) => {
                return Err(Error::RefNotFound(reference.to_owned()));
            }
            response => response?,
        };
        let json: Value = serde_json::from_slice(&response.body)?;
        json["sha"]
            .as_str()
            .map(str::to_owned)
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(Error::Invalid)
    }
}
/// `tags` dated by the releases of the same name. A release whose date did
/// not parse leaves its tag unchecked too.
fn with_release_dates(mut tags: Catalog, releases: &Catalog) -> Catalog {
    let dates: BTreeMap<&str, _> = releases
        .versions
        .iter()
        .map(|v| (&*v.version, (v.published_at, v.unchecked)))
        .collect();
    for tag in &mut tags.versions {
        if let Some(&(published_at, unchecked)) = dates.get(&*tag.version) {
            tag.published_at = published_at;
            tag.unchecked |= unchecked;
        }
    }
    tags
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
/// most a quarter as many repositories as refs.
const TAGS_PER_REPOSITORY: usize = 4;

/// The refs and repositories one document may ask about when `keys` refs are
/// sent through `concurrency` slots: as many documents as slots, within
/// [`MIN_TAGS_PER_QUERY`] and [`MAX_TAGS_PER_QUERY`].
fn tag_limits(keys: usize, concurrency: usize) -> (usize, usize) {
    let tags = keys
        .div_ceil(concurrency.max(1))
        .clamp(MIN_TAGS_PER_QUERY, MAX_TAGS_PER_QUERY);
    (tags, tags / TAGS_PER_REPOSITORY)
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
                    let released = if phase == 0 {
                        vec![]
                    } else {
                        vec![
                            json!({"tag_name":"v1.0.0","published_at":if phase == 1 {"2026-10-14T00:00:00Z"}else{"2026-10-15T00:00:00Z"},"draft":false,"prerelease":false}),
                        ]
                    };
                    let connection = || json!({"nodes":released.iter().map(|r|json!({"tagName":r["tag_name"],"publishedAt":r["published_at"],"isDraft":false,"isPrerelease":false})).collect::<Vec<_>>(),"pageInfo":{"hasNextPage":false,"endCursor":null}});
                    let body = if request.url().path().ends_with("/releases") {
                        json!(released)
                    } else if request.url().path().contains("matching-refs") {
                        json!((0..3).map(|i|json!({"ref":format!("refs/tags/v{}.0.0",i+1),"object":{"sha":format!("{i:040x}")}})).collect::<Vec<_>>())
                    } else {
                        let body: Value =
                            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                                .unwrap();
                        let query = body["query"].as_str().unwrap();
                        if query.contains("r0:repository") {
                            json!({"data":{"r0":{"releases":connection()}}})
                        } else if query.contains("releases(") {
                            json!({"data":{"repository":{"releases":connection()}}})
                        } else {
                            assert!(!query.contains("committedDate"));
                            assert!(query.contains("tagger{date}"));
                            self.hydrations.fetch_add(1, Ordering::SeqCst);
                            json!({"data":{"repository":{
                                "t0":{"oid":format!("{:040x}",0),"__typename":"Tag","tagger":{"date":"2026-10-10T00:00:00Z"},"target":{"__typename":"Commit","oid":"a".repeat(40),"committedDate":"2000-01-01T00:00:00Z"}},
                                "t1":{"oid":format!("{:040x}",1),"__typename":"Tag","tagger":{"date":"2026-10-11T00:00:00Z"},"target":{"__typename":"Tag","target":{"__typename":"Commit","oid":"b".repeat(40)}}},
                                "t2":{"oid":format!("{:040x}",2),"__typename":"Commit","committedDate":"2000-01-01T00:00:00Z"}
                            }}})
                        }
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
                    let body = if request.url().path().ends_with("/releases") {
                        json!([])
                    } else if request.url().path().contains("matching-refs") {
                        json!([
                            {"ref":"refs/tags/v1.0.0","object":{"sha":sha(1),"type":"tag"}},
                            {"ref":"refs/tags/v2.0.0","object":{"sha":sha(2),"type":"commit"}},
                            {"ref":"refs/tags/v2.1.0","object":{"sha":sha(3),"type":"tag"}},
                        ])
                    } else {
                        let body: Value =
                            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                                .unwrap();
                        let query = body["query"].as_str().unwrap();
                        if query.contains("releases(") {
                            let empty = json!({"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}});
                            if query.contains("r0:repository") {
                                json!({"data":{"r0":{"releases":empty}}})
                            } else {
                                json!({"data":{"repository":{"releases":empty}}})
                            }
                        } else {
                            let mut objects = serde_json::Map::new();
                            for (name, oid) in body["variables"].as_object().unwrap() {
                                let Some(i) = name.strip_prefix('s') else {
                                    continue;
                                };
                                let oid = oid.as_str().unwrap().to_owned();
                                self.hydrated.lock().unwrap().push(oid.clone());
                                objects.insert(format!("t{i}"), json!({"oid":oid,"__typename":"Tag","tagger":{"date":"2026-10-10T00:00:00Z"},"target":{"__typename":"Commit","oid":format!("c{}", &oid[1..])}}));
                            }
                            json!({"data":{"repository":objects}})
                        }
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
                        "/repos/example/empty/releases" => json!([]),
                        "/graphql"
                            if serde_json::from_slice::<Value>(
                                request.body().unwrap().as_bytes().unwrap(),
                            )
                            .unwrap()["query"]
                                .as_str()
                                .unwrap()
                                .contains("releases(") =>
                        {
                            json!({"data":{"r0":{"releases":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}})
                        }
                        "/graphql" => {
                            json!({"data":{"repository":{"t0":{"__typename":"Commit","oid":"a".repeat(40),"committedDate":"2026-10-01T00:00:00Z"}}}})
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
                    let body = if request.url().path().ends_with("/releases") {
                        json!([])
                    } else if request.method() == reqwest::Method::GET {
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
                        if body["query"].as_str().unwrap().contains("releases(") {
                            return Ok(Response { status: reqwest::StatusCode::OK, headers: Default::default(), body: serde_json::to_vec(&json!({"data":{"r0":{"releases":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}})).unwrap().into(), stale: None });
                        }
                        assert!(body["query"].as_str().unwrap().contains("object(oid:$s0)"));
                        let targets: Vec<_> = body["variables"]
                            .as_object()
                            .unwrap()
                            .iter()
                            .filter(|(name, _)| name.starts_with('s'))
                            .collect();
                        assert!(targets.len() <= 100);
                        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                        self.peak.fetch_max(active, Ordering::SeqCst);
                        self.queries.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        self.active.fetch_sub(1, Ordering::SeqCst);
                        json!({"data":{"repository":targets.into_iter().map(|(name, oid)| {
                            (format!("t{}", name.strip_prefix('s').unwrap()), json!({"__typename":"Commit","oid":oid,"committedDate":"2026-10-01T00:00:00Z"}))
                        }).collect::<serde_json::Map<_,_>>()}})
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
            let (tags, repositories_per_query) = tag_limits(keys.len(), concurrency);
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
        assert_eq!(tag_limits(73, 4), (19, 4));
        assert_eq!(tag_limits(73, 16), (8, 2));
        assert_eq!(tag_limits(500, 4), (32, 8));
        assert_eq!(tag_limits(3, 16), (8, 2));
        assert_eq!(tag_limits(73, 0), (32, 8));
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
