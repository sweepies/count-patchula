use super::*;
use crate::{
    images::HashRead,
    rules::{DOCKER_HUB, DOCKER_HUB_MIRROR},
};
use patchula_cache::{HttpEntry, HttpKey};
use patchula_http::conditional;
use reqwest::Url;
use std::{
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
/// labels, and a Helm chart's `sources` and Artifact Hub changes, with the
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
    patchula_http::Derived::new("oci-config-notes", 8, compact_config);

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
/// its own entry for credentials. Every realm is HTTPS with no userinfo, and
/// every realm off the registry's origin is on port 443.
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
    } else {
        RealmTrust::Refused
    }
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
/// even its largest repositories in one page of `n=50000`; GHCR answers 100
/// without `n`, ECR Public rejects `n=10000` and Quay caps pages at 100, so
/// every other registry asks for 1000. Either way `Link` names the next page.
fn tags_url(host: &str, path: &str) -> Result<Url> {
    let n = if host == "registry-1.docker.io" {
        50_000
    } else {
        1000
    };
    Url::parse(&format!("https://{host}/v2/{path}/tags/list?n={n}")).map_err(|_| Error::Invalid)
}
fn catalog(tags: Vec<String>) -> Catalog {
    Catalog {
        versions: tags.into_iter().map(Version::new).collect(),
        dist_tags: BTreeMap::new(),
    }
}
/// An OCI catalog is semver tags: the `_` a tag cannot write as `+` reads
/// back as build metadata, and versions order as npm's do.
fn oci_catalog(tags: Vec<String>) -> Catalog {
    let mut catalog = catalog(tags.into_iter().map(|tag| tag.replace('_', "+")).collect());
    sort(&mut catalog.versions, Ecosystem::Npm);
    catalog
}
/// The persisted anonymous pull token: the code that picks and expires the
/// bearer out of a token answer is its compaction, so it carries its own
/// version like a `Derived` and `tests/derived-versions.tsv` guards it.
pub(crate) const PULL_TOKEN_REPRESENTATION: (&str, u32) = ("anonymous-registry-pull-token", 8);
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
fn compact_tags(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    #[derive(Deserialize, Serialize)]
    struct Page {
        tags: Option<Vec<String>>,
    }
    let page: Page = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    serde_json::to_vec(&page).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const OCI_TAGS: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("oci-tags", 8, compact_tags);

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
        Read::Head | Read::Referrers | Read::Tags => return false,
    };
    digest
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.eq_ignore_ascii_case(&sha256))
}

/// The URL an image tag's digest is read from, before any operator mirror
/// stands in: what decides whether an operator entry covers the read.
pub fn manifest_url(package: &str, tag: &str) -> Option<String> {
    validate_tag(tag).ok()?;
    let (host, path) = identity(package).ok()?;
    Some(format!(
        "https://{host}/v2/{path}/manifests/{}",
        oci_tag(tag)
    ))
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
    /// One page of `tags/list`.
    Tags,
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
            Self::Tags => "application/json",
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
                    .expires_at
                    .filter(|expiry| *expiry > conditional::unix_now())
                && let Ok(bearer) = String::from_utf8(entry.body)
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
            Read::Head | Read::Referrers | Read::Tags => return Err(Error::Invalid),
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
            return Err(Error::Invalid);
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
        let realm_entry = self.http.credential(realm.as_str()).cloned();
        let source =
            entry.and_then(|entry| realm_entry.as_ref().or(trusted_realm.then_some(entry)));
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
                    &HttpEntry {
                        status: 200,
                        etag: None,
                        last_modified: None,
                        headers: BTreeMap::new(),
                        body: bearer.as_bytes().to_vec(),
                        fetched_at: requested_at,
                        expires_at: Some(expires_at),
                        cache_control: None,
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
            Read::Tags => (reqwest::Method::GET, Some(OCI_TAGS)),
            Read::Blob { derived, .. } => (reqwest::Method::GET, Some(derived)),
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
            Read::Tags => {
                self.http
                    .registry_get_derived(url, accept, token, &OCI_TAGS)
                    .await?
            }
            Read::Blob { derived, .. } => {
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

    async fn image_config(&self, host: &str, path: &str, version: &str) -> Result<ImageConfig> {
        validate_tag(version)?;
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
    /// `tags/list` leaves behind.
    async fn tags(&self, package: &str) -> Result<Vec<String>> {
        let (host, path) = identity(package)?;
        let mut url = tags_url(&host, &path)?;
        let origin = url.origin();
        let mut pages = Pages::starting_at(10000, url.as_str());
        let mut tags = std::collections::BTreeSet::new();
        let mut stale_at: Option<i64> = None;
        loop {
            let response = self
                .registry(&host, &path, url.as_str(), Read::Tags)
                .await?;
            if let Some(provenance) = response.stale {
                stale_at = Some(
                    stale_at.map_or(provenance.fetched_at, |old| old.min(provenance.fetched_at)),
                );
            }
            #[derive(Deserialize)]
            struct Page {
                tags: Option<Vec<String>>,
            }
            let page: Page = serde_json::from_slice(&response.body)?;
            let before = tags.len();
            tags.extend(page.tags.unwrap_or_default());
            // A malformed registry Link header is an invalid payload, not a
            // GitHub pagination failure.
            let next = patchula_github::next_link(&response, &url).map_err(|_| Error::Invalid)?;
            let Some(next) = next else {
                break;
            };
            if tags.len() == before {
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
        // Lexical pages cannot stop at a known tag: new tags may appear anywhere.
        let mut stale = self.stale_registry.lock().await;
        let entries = stale.entry(format!("{host}/{path}")).or_default();
        if let Some(time) = stale_at {
            entries.insert(StaleKey::CATALOG, time);
        } else {
            entries.remove(&StaleKey::CATALOG);
        }
        Ok(tags.into_iter().collect())
    }

    pub(super) async fn docker(&self, package: &str) -> Result<Catalog> {
        let mut catalog = catalog(self.tags(package).await?);
        sort(&mut catalog.versions, Ecosystem::Docker);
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
