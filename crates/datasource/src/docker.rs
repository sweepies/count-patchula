use super::*;
use crate::{
    images::HashRead,
    rules::{DOCKER_HUB, DOCKER_HUB_MIRROR},
};
use patchula_cache::{HttpEntry, HttpKey};
use patchula_http::conditional;
use reqwest::Url;
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

/// A registry pull token and the moment it stops being usable.
pub(super) struct Pull {
    bearer: String,
    expiry: Instant,
}
type Token = Arc<Mutex<Option<Pull>>>;
/// The token in `slot`, unless it has expired.
fn live(slot: &Option<Pull>) -> Option<&str> {
    slot.as_ref()
        .filter(|pull| pull.expiry > Instant::now())
        .map(|pull| pull.bearer.as_str())
}
pub(super) type Tokens = Arc<Mutex<BTreeMap<String, Token>>>;
const MANIFEST: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

pub(crate) fn validate_digest(digest: &str) -> Result<()> {
    if digest
        .strip_prefix("sha256:")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}
/// A tag or digest reference: nonempty, and only characters a registry
/// path segment carries.
fn validate_tag(tag: &str) -> Result<()> {
    if !tag.is_empty()
        && tag
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b"._-+:".contains(&v))
    {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}
/// What release notes read from a config blob: an image's source and version
/// labels, and a Helm chart's `sources`, `home` and Artifact Hub changes, with the
/// blob's SHA-256 so a read by digest can be checked.
fn compact_config(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    let mut read = HashRead::new(body);
    let value: Value = patchula_http::conditional::json_document(&mut read)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let labels = &value["config"]["Labels"];
    serde_json::to_vec(&serde_json::json!({
        "sha256": read.digest(),
        "org.opencontainers.image.source": labels["org.opencontainers.image.source"],
        "org.opencontainers.image.version": labels["org.opencontainers.image.version"],
        "chart": upstream::ChartNotes::from_metadata(&value),
    }))
    .map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const OCI_CONFIG_NOTES: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("oci-config-notes", 17, compact_config);

/// The config of one image or chart version, as release notes read it.
struct ImageConfig {
    /// The compact config blob from `compact_config`.
    config: Value,
    /// The manifest's `org.opencontainers.image.source` annotation.
    annotated_source: Option<String>,
    /// Whether the manifest's config is a Helm chart's.
    chart: bool,
}
impl ImageConfig {
    fn chart_notes(&self) -> upstream::ChartNotes {
        serde_json::from_value(self.config["chart"].clone()).unwrap_or_default()
    }
}

/// How far a registry trusts the token realm its challenge names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RealmTrust {
    /// Not a token service of this registry: no request goes to it.
    Refused,
    /// A token service on a sibling host of the registry, under the same
    /// registrable domain (`docker-auth.elastic.co` for `docker.elastic.co`).
    /// It is asked for anonymous tokens only: no credentials go to it, not
    /// even from an operator entry of its own.
    Anonymous,
    /// A token service of this registry. It gets only credentials from an
    /// operator entry of its own.
    Tokens,
    /// The registry's own token service: the registry entry's credentials
    /// may go to it too.
    Credentials,
}

/// One rule for the realm a registry at `host` names. The registry entry's
/// credentials go to a token service on the registry's own origin, Docker
/// Hub's auth.docker.io, or gitlab.com for its registry. A self-hosted
/// GitLab's registry at `registry.<instance>`, or on a port of the instance
/// (`<instance>:5050`), takes tokens from `<instance>/jwt/auth`, which needs
/// its own entry for credentials. Any other realm on a host under the
/// registry's registrable domain (its eTLD+1 by the Public Suffix List) is
/// asked for anonymous tokens only. Every realm is HTTPS with no userinfo,
/// and every realm off the registry's origin is on port 443.
fn realm_trust(host: &str, realm: &Url) -> RealmTrust {
    if realm.scheme() != "https" || !realm.username().is_empty() || realm.password().is_some() {
        return RealmTrust::Refused;
    }
    let Ok(registry) = Url::parse(&format!("https://{host}/")) else {
        return RealmTrust::Refused;
    };
    if registry.origin() == realm.origin() {
        return RealmTrust::Credentials;
    }
    if realm.port_or_known_default() != Some(443) {
        return RealmTrust::Refused;
    }
    let (realm_host, path) = (realm.host_str(), realm.path());
    if (host == "registry-1.docker.io" && realm_host == Some("auth.docker.io") && path == "/token")
        || (host == "registry.gitlab.com"
            && realm_host == Some("gitlab.com")
            && path == "/jwt/auth")
    {
        RealmTrust::Credentials
    } else if realm_host.is_some()
        && (realm_host == host.strip_prefix("registry.") || realm_host == registry.host_str())
        && path == "/jwt/auth"
    {
        RealmTrust::Tokens
    } else if registrable(&registry).is_some() && registrable(&registry) == registrable(realm) {
        RealmTrust::Anonymous
    } else {
        RealmTrust::Refused
    }
}
/// The registrable domain of `url`'s host by the Public Suffix List: none
/// for an IP address or a host that is itself a public suffix.
fn registrable(url: &Url) -> Option<&str> {
    psl::domain_str(url.domain()?)
}
/// The token service and `service` a registry's 401 always names, for the
/// registries whose anonymous tokens are minted before the first read.
fn known_realm(host: &str) -> Option<(&'static str, &'static str)> {
    match host {
        "registry-1.docker.io" => Some(("https://auth.docker.io/token", "registry.docker.io")),
        "ghcr.io" => Some(("https://ghcr.io/token", "ghcr.io")),
        _ => None,
    }
}
/// Whether two token service URLs name the same endpoint, ignoring any query.
fn same_realm(a: &Url, b: &Url) -> bool {
    let (mut a, mut b) = (a.clone(), b.clone());
    a.set_query(None);
    b.set_query(None);
    a == b
}
/// The token service a 401's `WWW-Authenticate: Bearer` challenge names, and
/// its `service`.
fn challenge(response: &patchula_http::Response) -> Result<(Url, Option<String>)> {
    let challenge = response
        .headers
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .ok_or(Error::Invalid)?;
    let raw = challenge
        .strip_prefix("Bearer ")
        .or_else(|| challenge.strip_prefix("bearer "))
        .ok_or(Error::Invalid)?;
    let fields: BTreeMap<_, _> = raw
        .split(',')
        .filter_map(|v| v.trim().split_once('='))
        .map(|(k, v)| (k, v.trim_matches('"')))
        .collect();
    let realm =
        Url::parse(fields.get("realm").ok_or(Error::Invalid)?).map_err(|_| Error::Invalid)?;
    Ok((realm, fields.get("service").map(|v| (*v).to_owned())))
}
/// The first `tags/list` page of an image. Docker Hub returns every tag of
/// even its largest repositories in one page of `n=50000`. docker.elastic.co
/// takes about 13 seconds for any page, whatever its size, and lists tens of
/// thousands of snapshot tags per image (50,774 for elasticsearch in
/// December 2026), so it is asked for `n=100000`, which it answers in full.
/// GHCR answers 100 without `n`, ECR Public rejects `n=10000` and Quay caps
/// pages at 100, so every other registry asks for 1000. Either way `Link`
/// names the next page.
fn tags_url(host: &str, path: &str) -> Result<Url> {
    let n = match host {
        "registry-1.docker.io" => 50_000,
        "docker.elastic.co" => 100_000,
        _ => 1000,
    };
    Url::parse(&format!("https://{host}/v2/{path}/tags/list?n={n}")).map_err(|_| Error::Invalid)
}
fn catalog(tags: Vec<String>) -> Catalog {
    Catalog {
        versions: tags.into_iter().map(Version::new).collect(),
        dist_tags: BTreeMap::new(),
        ..Default::default()
    }
}
/// An OCI catalog is semver tags: the `_` a tag cannot write as `+` reads
/// back as build metadata, and versions order as npm's do.
fn oci_catalog(tags: Vec<String>) -> Catalog {
    let mut catalog = catalog(tags.into_iter().map(|tag| tag.replace('_', "+")).collect());
    catalog.sort(Ecosystem::Npm);
    catalog
}
/// The persisted anonymous pull token: the code that picks and expires the
/// bearer out of a token answer is its compaction, so it carries its own
/// version like a `Derived` and `tests/derived-versions.tsv` guards it.
pub(crate) const PULL_TOKEN_REPRESENTATION: (&str, u32) = ("anonymous-registry-pull-token", 16);
fn token_key(host: &str, path: &str) -> Result<HttpKey> {
    Ok(HttpKey::new(
        "GET",
        &format!("https://{host}/v2/{path}/"),
        BTreeMap::new(),
    )?
    .representation(&patchula_cache::representation(
        PULL_TOKEN_REPRESENTATION.0,
        PULL_TOKEN_REPRESENTATION.1,
    )))
}
/// Whether some version scheme could read `tag`: past the leading
/// whitespace and `v`s the schemes strip (Hashicorp trims both, more than
/// once; PEP 440 and Composer take one `V`), it starts with a digit. No
/// scheme reads anything else, so a tag such as `latest`, `main` or
/// `commit-<sha>` is no version under any scheme a dependency can name,
/// and only an `extract` pattern makes one of it.
pub(crate) fn versionlike(tag: &str) -> bool {
    tag.trim_start_matches(|c: char| c == 'v' || c == 'V' || c.is_whitespace())
        .starts_with(|c: char| c.is_ascii_digit())
}
/// One `tags/list` page as a derive keeps it: the tags its filter kept,
/// and, kept or not, the first tag the page listed, the last one, which
/// names the page's end, and the one listed just before the last.
#[derive(Deserialize, Serialize)]
struct Page {
    tags: Vec<String>,
    first: Option<String>,
    prev: Option<String>,
    last: Option<String>,
}
/// Which tags a `tags/list` derive keeps.
trait Keep {
    fn keep(tag: &str) -> bool;
}
/// Every tag.
struct Every;
impl Keep for Every {
    fn keep(_: &str) -> bool {
        true
    }
}
/// The tags some version scheme could read.
struct Versions;
impl Keep for Versions {
    fn keep(tag: &str) -> bool {
        versionlike(tag)
    }
}
/// A raw `tags/list` page decoded into a [`Page`], filtering each tag as it
/// is read, so a dropped tag is never collected.
struct Listed<K>(Page, std::marker::PhantomData<K>);
impl<'de, K: Keep> Deserialize<'de> for Listed<K> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
        use std::{fmt, marker::PhantomData};
        struct Tags<K>(PhantomData<K>);
        impl<'de, K: Keep> DeserializeSeed<'de> for Tags<K> {
            type Value = Page;
            fn deserialize<D: serde::Deserializer<'de>>(
                self,
                d: D,
            ) -> std::result::Result<Page, D::Error> {
                d.deserialize_option(self)
            }
        }
        impl<'de, K: Keep> Visitor<'de> for Tags<K> {
            type Value = Page;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a list of tags or null")
            }
            fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Page, E> {
                Ok(Page {
                    tags: Vec::new(),
                    first: None,
                    prev: None,
                    last: None,
                })
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Page, E> {
                self.visit_none()
            }
            fn visit_some<D: serde::Deserializer<'de>>(
                self,
                d: D,
            ) -> std::result::Result<Page, D::Error> {
                d.deserialize_seq(self)
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Page, A::Error> {
                let mut tags = Vec::new();
                let mut first: Option<String> = None;
                let mut prev: Option<String> = None;
                let mut last: Option<String> = None;
                while let Some(tag) = seq.next_element::<String>()? {
                    if K::keep(&tag) {
                        tags.push(tag.clone());
                    }
                    if first.is_none() {
                        first = Some(tag.clone());
                    }
                    prev = last.replace(tag);
                }
                Ok(Page {
                    tags,
                    first,
                    prev,
                    last,
                })
            }
        }
        struct Document<K>(PhantomData<K>);
        impl<'de, K: Keep> Visitor<'de> for Document<K> {
            type Value = Page;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a tags/list page")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Page, A::Error> {
                let mut page = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "tags" {
                        if page.is_some() {
                            return Err(serde::de::Error::duplicate_field("tags"));
                        }
                        page = Some(map.next_value_seed(Tags::<K>(PhantomData))?);
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(page.unwrap_or(Page {
                    tags: Vec::new(),
                    first: None,
                    prev: None,
                    last: None,
                }))
            }
        }
        deserializer
            .deserialize_map(Document::<K>(PhantomData))
            .map(|page| Self(page, PhantomData))
    }
}
fn compact_tags<K: Keep>(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    let Listed::<K>(page, _) = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    serde_json::to_vec(&page).map_err(|_| patchula_http::CacheError::Document)
}
/// Every tag of a `tags/list` page, for a lookup whose `extract` pattern
/// may read any of them. Public: tests read the cache key from it.
pub const OCI_TAGS: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("oci-tags", 16, compact_tags::<Every>);
/// The tags of a `tags/list` page some version scheme could read
/// ([`versionlike`]), for every other lookup.
pub(crate) const OCI_VERSION_TAGS: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("oci-version-tags", 8, compact_tags::<Versions>);

/// What a walk of `tags/list` pages read.
#[derive(Default)]
struct Walked {
    /// The tags the pages' derive kept.
    tags: BTreeSet<String>,
    /// The last tag the last page that listed any named.
    last: Option<String>,
    /// The tag listed just before `last`, on its page or the one before.
    prev: Option<String>,
    /// When the oldest page a rate limit answered from the cache was read.
    stale_at: Option<i64>,
    /// Whether the listing is not the append-only continuation a resume
    /// expects: its first tag is not the anchor the walk was given, or a
    /// page listed a tag the walk was told it already knew.
    moved: bool,
}

/// GHCR, the one registry whose listings resume from a cursor.
const GHCR: &str = "ghcr.io";
/// Where a GHCR listing resumes: the last tag the last full or resumed
/// listing named, the tag listed just before it, and the tags some version
/// scheme could read among every tag listed up to it.
#[derive(Serialize, Deserialize)]
pub(crate) struct Cursor {
    last: String,
    prev: String,
    tags: Vec<String>,
}
#[derive(Serialize)]
pub(crate) struct CursorScope {
    /// `ghcr.io/<path>`.
    image: String,
    share: CursorShare,
}
/// Whom a stored cursor serves, by the rule catalog views follow.
#[derive(Serialize)]
pub(crate) enum CursorShare {
    /// Every run whose operator entries cover no URL of the image's tag
    /// list: read with no credential, through no entry.
    Public,
    /// The runs of one credential scope whose tag list reads go through
    /// one operator entry.
    Scoped {
        credential_scope: String,
        entry: Option<String>,
    },
}
impl State for Cursor {
    const NAMESPACE: &'static str = "ghcr-tag-cursor";
    const VERSION: u32 = 8;
    // Code-versioned: the stored tags are the ones this build's
    // `versionlike` keeps.
    const CODE_VERSIONED: bool = true;
    // An image can have tens of thousands of version tags.
    const COMPRESSED: bool = true;
    type Scope = CursorScope;
}

/// Whether `response` is the content `digest` addresses: a manifest's bytes
/// hash to it, and a blob's derived body names it as its `sha256`.
fn holds(response: &patchula_http::Response, read: Read, digest: &str) -> bool {
    let sha256 = match read {
        Read::Manifest => sha256_hex(&response.body),
        Read::Blob { .. } => {
            match serde_json::from_slice::<Value>(&response.body)
                .ok()
                .and_then(|body| body["sha256"].as_str().map(str::to_owned))
            {
                Some(sha256) => sha256,
                None => return false,
            }
        }
        Read::Head | Read::Referrers | Read::Tags { .. } => return false,
    };
    digest
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.eq_ignore_ascii_case(&sha256))
}

pub(crate) fn identity(package: &str) -> Result<(String, String)> {
    let package = package.strip_prefix("oci://").unwrap_or(package);
    let (first, rest) = package.split_once('/').unwrap_or((package, ""));
    let (host, path) = if first.contains('.') || first.contains(':') {
        (first.to_owned(), rest.to_owned())
    } else {
        (
            "registry-1.docker.io".into(),
            if rest.is_empty() {
                format!("library/{package}")
            } else {
                package.into()
            },
        )
    };
    let (host, path) = if matches!(host.as_str(), "docker.io" | "index.docker.io") {
        // `docker.io/busybox` is the official image `library/busybox`.
        let path = if path.contains('/') {
            path
        } else {
            format!("library/{path}")
        };
        ("registry-1.docker.io".to_string(), path)
    } else {
        (host, path)
    };
    if path.is_empty()
        || !path
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"/._-".contains(&c))
        || path.split('/').any(str::is_empty)
    {
        return Err(Error::Invalid);
    }
    let url = Url::parse(&format!("https://{host}/")).map_err(|_| Error::Invalid)?;
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Invalid);
    }
    Ok((host, path))
}

/// What a registry request reads, which decides its method, its Accept
/// header and how its body is kept.
#[derive(Clone, Copy)]
pub(crate) enum Read {
    /// A manifest's headers, for its digest.
    Head,
    /// A manifest or index, kept whole.
    Manifest,
    /// One page of OCI 1.1 `referrers/<digest>`.
    Referrers,
    /// One page of `tags/list`, kept as `derived` makes of it: every tag
    /// ([`OCI_TAGS`]) or only those a version scheme could read
    /// ([`OCI_VERSION_TAGS`]).
    Tags {
        derived: patchula_http::Derived<patchula_http::CacheError>,
    },
    /// A blob, kept as `derived` makes of it.
    Blob {
        accept: &'static str,
        derived: patchula_http::Derived<patchula_http::CacheError>,
    },
}
impl Read {
    fn accept(self) -> &'static str {
        match self {
            Self::Head | Self::Manifest => MANIFEST,
            Self::Referrers => "application/vnd.oci.image.index.v1+json",
            Self::Tags { .. } => "application/json",
            Self::Blob { accept, .. } => accept,
        }
    }
}

impl Client {
    pub(crate) async fn registry(
        &self,
        host: &str,
        path: &str,
        url: &str,
        read: Read,
    ) -> Result<patchula_http::Response> {
        // An operator entry covering the registry makes every token an account's:
        // kept in memory only, never in the shared cache, and per entry.
        let entry = self
            .http
            .credential(url)
            .filter(|entry| entry.auth != patchula_http::Auth::Anonymous)
            .cloned();
        let scope = format!(
            "{host}/{path}#{}",
            entry.as_ref().map_or("", patchula_http::Credential::scope)
        );
        let authenticated = entry.is_some();
        // A token is an account's only when the entry sends credentials for
        // it; a withheld entry's is fetched without any.
        let account = entry.as_ref().is_some_and(|entry| entry.auth.sends());
        let token = self.tokens.lock().await.entry(scope).or_default().clone();
        // Only an anonymous token is kept in the shared cache, under a key with
        // no credential scope, so only an anonymous scope may read or clear it.
        let persisted = (!authenticated)
            .then(|| token_key(host, path))
            .transpose()?;
        let mut saved = token.lock().await;
        if live(&saved).is_none() {
            *saved = None;
            if let Some(key) = &persisted
                && let Some(entry) = self.cache.http_get(key).await?
                && let Some(expiry) = entry
                    .meta
                    .expires_at
                    .filter(|expiry| *expiry > conditional::unix_now())
                && let Ok(bearer) = String::from_utf8(entry.body.into())
            {
                *saved = Some(Pull {
                    bearer,
                    expiry: Instant::now()
                        + Duration::from_secs((expiry - conditional::unix_now()).max(0) as u64),
                });
            }
        }
        // A registry whose token service is known gets an anonymous token
        // before its first read instead of after the 401 that would name the
        // service, unless the cache answers the read without the registry.
        // Minting under the scope's lock makes concurrent reads share one
        // token. No operator mirror stands in for a registry, so the read reaches `url`
        // and the token service is the one that registry's own 401 names. A
        // failed mint fails the read, as it would after that 401.
        let mut bearer = live(&saved).map(str::to_owned);
        // The service this call minted a fresh token from before its read, if
        // it did.
        let mut minted = None;
        if bearer.is_none()
            && !authenticated
            && let Some((realm, service)) = known_realm(host)
            && Url::parse(url).is_ok_and(|url| url.host_str() == Some(host) && url.port().is_none())
        {
            if let Some(response) = self.registry_fresh(url, read).await? {
                drop(saved);
                return self.answered(host, path, url, read, response).await;
            }
            let realm = Url::parse(realm).map_err(|_| Error::Invalid)?;
            let pull = self
                .mint(
                    host,
                    path,
                    realm.clone(),
                    Some(service),
                    None,
                    persisted.as_ref(),
                )
                .await?;
            bearer = Some(pull.bearer.clone());
            *saved = Some(pull);
            minted = Some((realm, service));
        }
        drop(saved);
        let mut response = self
            .registry_read(url, read, bearer.as_deref(), account)
            .await?;
        if response.status == 401 {
            let mut saved_token = token.lock().await;
            let refreshed = live(&saved_token)
                .filter(|v| Some(*v) != bearer.as_deref())
                .map(str::to_owned);
            let next = if let Some(refreshed) = refreshed {
                refreshed
            } else {
                if let Some(key) = &persisted {
                    self.cache.http_remove(key).await?;
                }
                *saved_token = None;
                let (realm, service) = challenge(&response)?;
                // A token this call just minted from the very service the 401
                // names is as good as a second one would be: the image is
                // missing or private, so the refusal is the answer.
                if let Some((minted_realm, minted_service)) = &minted
                    && same_realm(&realm, minted_realm)
                    && service.as_deref() == Some(*minted_service)
                {
                    drop(saved_token);
                    return self.answered(host, path, url, read, response).await;
                }
                let pull = self
                    .mint(
                        host,
                        path,
                        realm,
                        service.as_deref(),
                        entry.as_ref(),
                        persisted.as_ref(),
                    )
                    .await?;
                let bearer = pull.bearer.clone();
                *saved_token = Some(pull);
                bearer
            };
            drop(saved_token);
            response = self.registry_read(url, read, Some(&next), account).await?;
            if response.status == 401 {
                *token.lock().await = None;
                if let Some(key) = &persisted {
                    self.cache.http_remove(key).await?;
                }
            }
        }
        self.answered(host, path, url, read, response).await
    }

    /// The manifest (`Read::Manifest`) or blob (`Read::Blob`) that `digest`
    /// addresses. Public Docker Hub content is read from mirror.gcr.io first,
    /// unless Docker Hub's own answer is already fresh in the cache, and from
    /// Docker Hub when the mirror answers anything but bytes that hash to
    /// `digest`. A blob's `derived` body must carry the blob's `sha256` for
    /// that check. The mirror is never asked about an image any operator
    /// entry covers, so it never learns the names of images read under one.
    pub(crate) async fn content(
        &self,
        host: &str,
        path: &str,
        digest: &str,
        read: Read,
    ) -> Result<patchula_http::Response> {
        validate_digest(digest)?;
        let kind = match read {
            Read::Manifest => "manifests",
            Read::Blob { .. } => "blobs",
            Read::Head | Read::Referrers | Read::Tags { .. } => return Err(Error::Invalid),
        };
        let url = format!("https://{host}/v2/{path}/{kind}/{digest}");
        let mirror = format!("https://{DOCKER_HUB_MIRROR}/v2/{path}/{kind}/{digest}");
        if host == DOCKER_HUB
            && !self.http.operator_covers(&url)
            && !self.http.operator_covers(&mirror)
            && matches!(self.registry_fresh(&url, read).await, Ok(None))
            && let Ok(response) = self.registry(DOCKER_HUB_MIRROR, path, &mirror, read).await
            && holds(&response, read, digest)
        {
            return Ok(response);
        }
        self.registry(host, path, &url, read).await
    }

    /// A pull token for `path` from the token service at `realm`, asked
    /// with `service`. The registry entry's credentials go only to a realm
    /// `realm_trust` lets them reach, otherwise only the realm's own entry's.
    /// An anonymous token is persisted under `persisted`; an account's never.
    async fn mint(
        &self,
        host: &str,
        path: &str,
        mut realm: Url,
        service: Option<&str>,
        entry: Option<&patchula_http::Credential>,
        persisted: Option<&HttpKey>,
    ) -> Result<Pull> {
        let trust = realm_trust(host, &realm);
        if trust == RealmTrust::Refused {
            return Err(Error::RefusedRealm {
                registry: host.to_owned(),
                realm: realm.origin().ascii_serialization(),
            });
        }
        realm.set_query(None);
        if let Some(service) = service {
            realm.query_pairs_mut().append_pair("service", service);
        }
        realm
            .query_pairs_mut()
            .append_pair("scope", &format!("repository:{path}:pull"));
        let requested_at = conditional::unix_now();
        let trusted_realm = trust == RealmTrust::Credentials;
        // Only a registry with its own entry gets an account token, so its
        // answers are always cached under that entry, never anonymously.
        // A sibling host's token service gets no credentials at all.
        let realm_entry = (trust != RealmTrust::Anonymous)
            .then(|| self.http.credential(realm.as_str()).cloned())
            .flatten();
        let source = entry
            .filter(|_| trust != RealmTrust::Anonymous)
            .and_then(|entry| realm_entry.as_ref().or(trusted_realm.then_some(entry)));
        let credentials = match source.map(|entry| &entry.auth) {
            Some(patchula_http::Auth::Basic { username, password }) => {
                Some((username.as_str(), password.as_str()))
            }
            _ => None,
        };
        let auth = self.http.token_get(realm.as_str(), credentials).await?;
        if !auth.status.is_success() {
            return Err(patchula_http::CacheError::Status(auth.status.as_u16()).into());
        }
        let value: Value = serde_json::from_slice(&auth.body)?;
        let bearer = value["token"]
            .as_str()
            .or_else(|| value["access_token"].as_str())
            .ok_or(Error::Invalid)?
            .to_owned();
        // Anonymous pull-only credentials, scoped to this registry and image.
        // Honor issued_at and HTTP Age so a cached token cannot outlive issuance.
        let issued = value["issued_at"]
            .as_str()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
            .map_or(requested_at, |v| v.timestamp().min(requested_at));
        let age = auth
            .headers
            .get("age")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        let expires_at = issued
            .saturating_add(value["expires_in"].as_u64().unwrap_or(60).min(3600) as i64)
            .saturating_sub(age)
            .saturating_sub(10);
        let expiry = Instant::now()
            + Duration::from_secs(expires_at.saturating_sub(conditional::unix_now()).max(0) as u64);
        if let Some(key) = persisted
            && expires_at > conditional::unix_now()
            && !auth
                .headers
                .get("cache-control")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(',')
                        .any(|v| v.trim().eq_ignore_ascii_case("no-store"))
                })
        {
            self.cache
                .http_put(
                    key,
                    HttpEntry {
                        status: 200,
                        body: bearer.as_bytes().to_vec().into(),
                        meta: patchula_cache::HttpMeta {
                            etag: None,
                            last_modified: None,
                            headers: BTreeMap::new(),
                            fetched_at: requested_at,
                            expires_at: Some(expires_at),
                            cache_control: None,
                        },
                    },
                )
                .await?;
        }
        Ok(Pull { bearer, expiry })
    }

    /// What the registry's answer to `url` means: a throttle, a failure, or
    /// a response, with the stale-manifest bookkeeping a manifest read keeps.
    async fn answered(
        &self,
        host: &str,
        path: &str,
        url: &str,
        read: Read,
        response: patchula_http::Response,
    ) -> Result<patchula_http::Response> {
        if response.status == 429 {
            return Err(Error::RateLimit(
                response
                    .headers
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(60),
            ));
        }
        if !response.status.is_success() {
            return Err(patchula_http::CacheError::Status(response.status.as_u16()).into());
        }
        let (Read::Head | Read::Manifest) = read else {
            return Ok(response);
        };
        let (_, reference) = url.split_once("/manifests/").ok_or(Error::Invalid)?;
        let key = StaleKey::digest(reference);
        let mut stale = self.stale_registry.lock().await;
        let entries = stale.entry(format!("{host}/{path}")).or_default();
        if let Some(provenance) = response.stale {
            entries.insert(key, provenance.fetched_at);
        } else {
            entries.remove(&key);
        }
        Ok(response)
    }

    /// The answer the cache gives a registry read without the registry.
    async fn registry_fresh(
        &self,
        url: &str,
        read: Read,
    ) -> Result<Option<patchula_http::Response>> {
        let (method, derived) = match read {
            Read::Head => (reqwest::Method::HEAD, None),
            Read::Manifest | Read::Referrers => (reqwest::Method::GET, None),
            Read::Tags { derived } | Read::Blob { derived, .. } => {
                (reqwest::Method::GET, Some(derived))
            }
        };
        Ok(self
            .http
            .registry_fresh(url, read.accept(), derived.as_ref(), method)
            .await?)
    }

    async fn registry_read(
        &self,
        url: &str,
        read: Read,
        token: Option<&str>,
        account: bool,
    ) -> Result<patchula_http::Response> {
        let token = token.map(|token| patchula_http::Bearer { token, account });
        let accept = read.accept();
        Ok(match read {
            Read::Head => self.http.registry_head(url, accept, token).await?,
            Read::Manifest | Read::Referrers => self.http.registry_get(url, accept, token).await?,
            Read::Tags { derived } | Read::Blob { derived, .. } => {
                self.http
                    .registry_get_derived(url, accept, token, &derived)
                    .await?
            }
        })
    }

    pub async fn image_source(
        &self,
        package: &str,
        version: &str,
    ) -> Result<Option<upstream::Repository>> {
        let (host, path) = identity(package)?;
        let fallback = (host == "registry-1.docker.io")
            .then(|| {
                path.strip_prefix("library/")
                    .and_then(|name| upstream::mapped("docker-official", name))
            })
            .flatten();
        let image = match self.image_config(&host, &path, version).await {
            Ok(image) => image,
            Err(_) if fallback.is_some() => return Ok(fallback),
            Err(error) => return Err(error),
        };
        if image.chart {
            // `helm push` copies the chart's first `sources` entry into the
            // manifest annotation; the config holds the whole list.
            return Ok(image.chart_notes().repository().or_else(|| {
                image
                    .annotated_source
                    .as_deref()
                    .and_then(upstream::Repository::from_url)
                    .map(upstream::Repository::chart_sourced)
            }));
        }
        let labels = &image.config;
        // Official images annotate their Dockerfile repository, not the
        // project's; the table of official images comes first.
        let mut source = labels["org.opencontainers.image.source"]
            .as_str()
            .and_then(upstream::Repository::from_url)
            .or(fallback)
            .or_else(|| {
                image
                    .annotated_source
                    .as_deref()
                    .and_then(upstream::Repository::from_url)
            });
        if let Some(source) = &mut source {
            source.image_version = labels["org.opencontainers.image.version"]
                .as_str()
                .map(str::to_owned);
        }
        Ok(source)
    }

    /// A Helm chart version's notes metadata, or `None` when the artifact at
    /// that tag is not a Helm chart.
    pub async fn oci_chart(
        &self,
        package: &str,
        version: &str,
    ) -> Result<Option<upstream::ChartNotes>> {
        let (host, path) = identity(package)?;
        let image = self.image_config(&host, &path, version).await?;
        Ok(image.chart.then(|| image.chart_notes()))
    }

    /// The config of the image at `version`, a tag or a digest.
    async fn image_config(&self, host: &str, path: &str, version: &str) -> Result<ImageConfig> {
        if validate_digest(version).is_err() {
            validate_tag(version)?;
        }
        // OCI tags cannot hold `+`: `helm push` writes build metadata as `_`,
        // which a catalog of OCI versions reads back as `+`.
        let mut reference = oci_tag(version);
        // An index may carry the annotation for all its platforms; a
        // platform's own manifest overrides it.
        let mut annotated_source = None;
        for _ in 0..4 {
            let response = if validate_digest(&reference).is_ok() {
                self.content(host, path, &reference, Read::Manifest).await?
            } else {
                self.registry(
                    host,
                    path,
                    &format!("https://{host}/v2/{path}/manifests/{reference}"),
                    Read::Manifest,
                )
                .await?
            };
            let manifest: Value = serde_json::from_slice(&response.body)?;
            if let Some(source) =
                manifest["annotations"]["org.opencontainers.image.source"].as_str()
            {
                annotated_source = Some(source.to_owned());
            }
            if let Some(digest) = manifest["config"]["digest"].as_str() {
                let response = self
                    .content(
                        host,
                        path,
                        digest,
                        Read::Blob {
                            accept: "application/json",
                            derived: OCI_CONFIG_NOTES,
                        },
                    )
                    .await?;
                return Ok(ImageConfig {
                    config: serde_json::from_slice(&response.body)?,
                    annotated_source,
                    chart: manifest["config"]["mediaType"]
                        == "application/vnd.cncf.helm.config.v1+json",
                });
            }
            let manifests = manifest["manifests"].as_array().ok_or(Error::Invalid)?;
            let child = platform_manifest(manifests, "linux", "amd64", None)
                .or_else(|| {
                    manifests.iter().find(|m| {
                        m["platform"]["os"]
                            .as_str()
                            .is_some_and(|os| os != "unknown")
                    })
                })
                .ok_or(Error::Invalid)?;
            reference = child["digest"].as_str().ok_or(Error::Invalid)?.into();
            validate_digest(&reference)?;
        }
        Err(Error::Invalid)
    }

    /// The image's tags, with the catalog-stale bookkeeping a rate-limited
    /// `tags/list` leaves behind. A lookup that lists no names a version
    /// scheme cannot read keeps only the tags one could. GHCR resumes from
    /// the last listing's end ([`Client::ghcr_tags`]).
    async fn tags(&self, package: &str) -> Result<Vec<String>> {
        let (host, path) = identity(package)?;
        let first = tags_url(&host, &path)?;
        let walked = if host == GHCR {
            self.ghcr_tags(&host, &path, first).await?
        } else {
            self.walk(
                &host,
                &path,
                first,
                self.tags_derived(),
                None,
                &BTreeSet::new(),
            )
            .await?
        };
        let mut stale = self.stale_registry.lock().await;
        let entries = stale.entry(format!("{host}/{path}")).or_default();
        if let Some(time) = walked.stale_at {
            entries.insert(StaleKey::CATALOG, time);
        } else {
            entries.remove(&StaleKey::CATALOG);
        }
        Ok(walked.tags.into_iter().collect())
    }

    /// How this lookup keeps `tags/list` pages: every tag when it lists
    /// names no version scheme reads, else only the tags one could.
    fn tags_derived(&self) -> patchula_http::Derived<patchula_http::CacheError> {
        if self.candidates.unversioned() {
            OCI_TAGS
        } else {
            OCI_VERSION_TAGS
        }
    }

    /// A GHCR image's tags. GHCR lists tags in the order they were first
    /// pushed: pushing an existing tag again leaves it where it was, and a
    /// tag deleted and pushed again moves to the end. It takes `last` as a
    /// cursor naming a tag it lists, and answers no tags when `last` names
    /// one it no longer lists. None of this is documented; it was seen on
    /// images with hundreds of thousands of tags, whose floating tags,
    /// pushed many times a day, stay near the start. So a lookup that keeps
    /// only version tags resumes from the stored [`Cursor`]: it asks for the
    /// tags after the one listed just before the cursor's last tag, and the
    /// answer must start with that last tag, which shows both tags are where
    /// they were. It then keeps what follows. It reads every page when there
    /// is no cursor, the answer starts with another tag or none (either tag
    /// deleted, or deleted and pushed again, whatever its manifest), or a
    /// page lists a tag already known, which means the order is not
    /// append-only. A listing of one tag has no tag before its last and
    /// stores no cursor. A tag deleted before the cursor stays listed until
    /// a full read.
    async fn ghcr_tags(&self, host: &str, path: &str, first: Url) -> Result<Walked> {
        let scope = CursorScope {
            image: format!("{host}/{path}"),
            share: self.cursor_share(first.as_str()),
        };
        let resumed = if self.candidates.unversioned() {
            None
        } else {
            match self.cache.state::<Cursor>(&scope).await? {
                Some(cursor) => self.resume(host, path, &first, cursor).await?,
                None => None,
            }
        };
        let walked = match resumed {
            Some(walked) => walked,
            None => {
                self.walk(
                    host,
                    path,
                    first,
                    self.tags_derived(),
                    None,
                    &BTreeSet::new(),
                )
                .await?
            }
        };
        // Only a listing read fresh moves the cursor: a page a rate limit
        // answered from the cache may be older than the cursor it would set.
        if walked.stale_at.is_none()
            && let (Some(last), Some(prev)) = (&walked.last, &walked.prev)
        {
            let cursor = Cursor {
                last: last.clone(),
                prev: prev.clone(),
                tags: walked
                    .tags
                    .iter()
                    .filter(|tag| versionlike(tag))
                    .cloned()
                    .collect(),
            };
            self.cache.set_state(&scope, &cursor).await?;
        }
        Ok(walked)
    }

    /// Whom a cursor read from `url` serves: every run when no operator
    /// entry, with or without credentials, covers it, as a public catalog
    /// view; else the runs of this credential scope under the entry that
    /// covers it.
    fn cursor_share(&self, url: &str) -> CursorShare {
        if !self.http.operator_covers(url) {
            return CursorShare::Public;
        }
        CursorShare::Scoped {
            credential_scope: self.github.credential_scope().to_owned(),
            entry: self
                .http
                .credential(url)
                .map(|entry| entry.scope().to_owned()),
        }
    }

    /// The listing `cursor` resumes to: its version tags and every one
    /// listed after its last tag. `None` when it cannot resume: the page
    /// after its `prev` does not start with its `last`, or a page lists a
    /// tag already known.
    async fn resume(
        &self,
        host: &str,
        path: &str,
        first: &Url,
        cursor: Cursor,
    ) -> Result<Option<Walked>> {
        let Cursor { last, prev, tags } = cursor;
        if validate_tag(&last).is_err() || validate_tag(&prev).is_err() {
            return Ok(None);
        }
        let mut url = first.clone();
        url.query_pairs_mut().append_pair("last", &prev);
        // The anchor itself is listed first, so it is no repeat.
        let mut known: BTreeSet<String> = tags.into_iter().collect();
        known.remove(&last);
        let mut walked = self
            .walk(host, path, url, OCI_VERSION_TAGS, Some(&last), &known)
            .await?;
        if walked.moved {
            return Ok(None);
        }
        // A listing that is only the anchor has nothing before it to name.
        walked.prev = walked.prev.or(Some(prev));
        walked.tags.extend(known);
        Ok(Some(walked))
    }

    /// Every `tags/list` page from `url` on, as `derived` keeps them. A
    /// walk whose first page does not start with `anchor`, when there is
    /// one, or that meets a tag in `known` stops there, marked `moved`.
    async fn walk(
        &self,
        host: &str,
        path: &str,
        mut url: Url,
        derived: patchula_http::Derived<patchula_http::CacheError>,
        mut anchor: Option<&str>,
        known: &BTreeSet<String>,
    ) -> Result<Walked> {
        let origin = url.origin();
        let mut pages = Pages::starting_at(10000, url.as_str());
        let mut walked = Walked::default();
        loop {
            let response = self
                .registry(host, path, url.as_str(), Read::Tags { derived })
                .await?;
            if let Some(provenance) = response.stale {
                walked.stale_at = Some(
                    walked
                        .stale_at
                        .map_or(provenance.fetched_at, |old| old.min(provenance.fetched_at)),
                );
            }
            let page: Page = serde_json::from_slice(&response.body)?;
            if anchor
                .take()
                .is_some_and(|anchor| page.first.as_deref() != Some(anchor))
                || page.tags.iter().any(|tag| known.contains(tag))
            {
                walked.moved = true;
                return Ok(walked);
            }
            // A page that lists nothing, or ends where the last one did,
            // moves the walk nowhere.
            let progressed = page.last.is_some() && page.last != walked.last;
            walked.tags.extend(page.tags);
            if page.last.is_some() {
                // A page of one tag lists it just after the last page's end.
                walked.prev = page.prev.or(walked.last.take());
                walked.last = page.last;
            }
            // A malformed registry Link header is an invalid payload, not a
            // GitHub pagination failure.
            let next = patchula_github::next_link(&response, &url).map_err(|_| Error::Invalid)?;
            let Some(next) = next else {
                break;
            };
            if !progressed {
                return Err(Error::Invalid);
            }
            if next.origin() != origin
                || next.path() != url.path()
                || !next.username().is_empty()
                || next.password().is_some()
            {
                return Err(Error::Invalid);
            }
            pages.follow(next.as_str())?;
            url = next;
        }
        Ok(walked)
    }

    pub(super) async fn docker(&self, package: &str) -> Result<Catalog> {
        let mut catalog = catalog(self.tags(package).await?);
        catalog.sort(Ecosystem::Docker);
        Ok(catalog)
    }

    pub(super) async fn oci(&self, package: &str) -> Result<Catalog> {
        Ok(oci_catalog(self.tags(package).await?))
    }

    /// Retain the multi-arch index digest, never a child platform digest.
    pub async fn registry_digest(&self, package: &str, tag: &str) -> Result<String> {
        validate_tag(tag)?;
        let tag = oci_tag(tag);
        let (host, path) = identity(package)?;
        let url = format!("https://{host}/v2/{path}/manifests/{tag}");
        let response = match self.registry(&host, &path, &url, Read::Head).await {
            Ok(response) if response.headers.contains_key("docker-content-digest") => response,
            Ok(_) | Err(Error::Http(patchula_http::CacheError::Status(405 | 501))) => {
                self.registry(&host, &path, &url, Read::Manifest).await?
            }
            Err(error) => return Err(error),
        };
        let digest = response
            .headers
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("sha256:{}", sha256_hex(&response.body)));
        validate_digest(&digest)?;
        Ok(digest)
    }
}

#[cfg(test)]
mod identity_tests {
    use patchula_versioning::Ecosystem;
    #[test]
    fn oci_orders_semver_tags_where_docker_cannot_parse_them() {
        // `10.0.0_a` is the catalog form of `10.0.0+a`: Docker's parser
        // rejects the `_` suffix and sorts it last, while npm reads the
        // `+` as build metadata and keeps semver order.
        let mut docker = super::catalog(vec!["10.0.0_a".into(), "2.0.0".into()]);
        crate::sort(&mut docker.versions, patchula_versioning::Ecosystem::Docker);
        assert_eq!(docker.versions[0].version, "2.0.0");
        assert_eq!(docker.versions[1].version, "10.0.0_a");
        let oci = super::oci_catalog(vec!["10.0.0_a".into(), "2.0.0".into()]);
        assert_eq!(oci.versions[0].version, "10.0.0+a");
        assert_eq!(oci.versions[1].version, "2.0.0");
    }

    /// Every scheme a dependency can name, an image's included: a custom
    /// extractor may give a Docker or OCI dependency any of them.
    fn every_scheme() -> [Ecosystem; 12] {
        // A new ecosystem fails to compile here until it is listed.
        let listed = |ecosystem: Ecosystem| match ecosystem {
            Ecosystem::Npm
            | Ecosystem::Cargo
            | Ecosystem::Loose
            | Ecosystem::Go
            | Ecosystem::Docker
            | Ecosystem::Pep440
            | Ecosystem::Poetry
            | Ecosystem::Maven
            | Ecosystem::Nuget
            | Ecosystem::Rubygems
            | Ecosystem::Composer
            | Ecosystem::Hashicorp => ecosystem,
        };
        [
            Ecosystem::Npm,
            Ecosystem::Cargo,
            Ecosystem::Loose,
            Ecosystem::Go,
            Ecosystem::Docker,
            Ecosystem::Pep440,
            Ecosystem::Poetry,
            Ecosystem::Maven,
            Ecosystem::Nuget,
            Ecosystem::Rubygems,
            Ecosystem::Composer,
            Ecosystem::Hashicorp,
        ]
        .map(listed)
    }

    /// No scheme reads a tag `versionlike` drops: every short string over
    /// the characters version syntax turns on, and tags registries list.
    #[test]
    fn a_dropped_tag_is_no_version_under_any_scheme() {
        let alphabet = [
            "", "v", "V", "0", "1", "9", ".", "-", "_", "+", "!", " ", "a", "c", "r", "=",
        ];
        let mut texts = vec![
            "latest",
            "main",
            "release",
            "commit-0570fae7",
            "pr-123",
            "pr-123-cuda",
            "v4-rc",
            "v1.36.0_55-dev",
            "V1.0",
            "vv1.0",
            "vV1",
            "Vv1",
            " 1.0",
            "1!2.0",
            "dev-master",
            "x1.0",
            "release-1.2.3",
            "sha256-abc",
            "2024.01.01",
            "1.0.0+build",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        for a in alphabet {
            for b in alphabet {
                for c in alphabet {
                    for d in alphabet {
                        texts.push(format!("{a}{b}{c}{d}"));
                    }
                }
            }
        }
        for text in &texts {
            if super::versionlike(text) {
                continue;
            }
            for scheme in every_scheme() {
                assert!(
                    scheme.parse(text).is_err(),
                    "{scheme:?} reads {text:?}, which versionlike drops"
                );
            }
        }
        for kept in [
            "1.0",
            "v1.0",
            "vvv2",
            "V1.0",
            "v 1",
            "v4-rc",
            "1.36.0_55-dev",
        ] {
            assert!(super::versionlike(kept), "{kept}");
        }
        for dropped in [
            "latest",
            "main",
            "commit-0570fae7",
            "pr-123",
            "release-1.2.3",
        ] {
            assert!(!super::versionlike(dropped), "{dropped}");
        }
    }

    /// A page keeps the tags its derive's filter keeps, and names its last
    /// listed tag either way; a page with no tags names none.
    #[test]
    fn a_version_page_drops_unversioned_tags_and_names_its_end() {
        let derive = |derived: patchula_http::Derived<patchula_http::CacheError>, body: &str| {
            let mut body = body.as_bytes();
            let page: super::Page =
                serde_json::from_slice(&(derived.derive)(&mut body).unwrap()).unwrap();
            (page.tags, page.last)
        };
        let body = r#"{"name":"a/b","tags":["v1.0","latest","1.1-alpine","commit-abc"]}"#;
        assert_eq!(
            derive(super::OCI_VERSION_TAGS, body),
            (
                vec!["v1.0".to_owned(), "1.1-alpine".to_owned()],
                Some("commit-abc".to_owned())
            )
        );
        assert_eq!(derive(super::OCI_TAGS, body).0.len(), 4);
        for empty in [r#"{"tags":null}"#, r#"{"tags":[]}"#, r#"{"name":"a/b"}"#] {
            assert_eq!(derive(super::OCI_VERSION_TAGS, empty), (Vec::new(), None));
        }
        let mut duplicate = br#"{"tags":["1.0"],"tags":["2.0"]}"#.as_slice();
        assert!((super::OCI_VERSION_TAGS.derive)(&mut duplicate).is_err());
    }

    #[test]
    fn only_docker_hub_asks_for_every_tag_in_one_page() {
        let first = |package: &str| {
            let (host, path) = super::identity(package).unwrap();
            super::tags_url(&host, &path).unwrap().to_string()
        };
        assert_eq!(
            first("grafana/loki"),
            "https://registry-1.docker.io/v2/grafana/loki/tags/list?n=50000"
        );
        for (package, url) in [
            (
                "ghcr.io/spec/image",
                "https://ghcr.io/v2/spec/image/tags/list?n=1000",
            ),
            (
                "public.ecr.aws/spec/image",
                "https://public.ecr.aws/v2/spec/image/tags/list?n=1000",
            ),
            (
                "quay.io/spec/image",
                "https://quay.io/v2/spec/image/tags/list?n=1000",
            ),
        ] {
            assert_eq!(first(package), url, "{package}");
        }
    }

    #[test]
    fn docker_hub_names_resolve_to_one_identity() {
        for name in [
            "busybox",
            "docker.io/busybox",
            "index.docker.io/library/busybox",
        ] {
            assert_eq!(
                super::identity(name).unwrap(),
                (
                    "registry-1.docker.io".to_string(),
                    "library/busybox".to_string()
                ),
                "{name}"
            );
        }
        assert_eq!(
            super::identity("docker.io/bitnami/redis").unwrap().1,
            "bitnami/redis"
        );
    }
}
