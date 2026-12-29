//! GitHub App JWTs and per-installation access tokens. No credentials reach SQLite.
use crate::{
    Credentials, Error, Invalidation, Permissions, RepositoryId, Response, Result, Token,
    Transport, base_headers,
    governor::Governor,
    join_api,
    pagination::{walk, walk_capped},
};
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{
    Method, Request, Url,
    header::{self, HeaderValue},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Mutex;

/// How far a JWT's issue time is set back, for clock drift with GitHub.
const JWT_BACKDATE: i64 = 60;
/// How long a JWT is valid after now; GitHub allows ten minutes.
const JWT_LIFETIME: i64 = 540;
/// A cached installation token is renewed this long before it expires.
const TOKEN_MARGIN: i64 = 120;

/// Whether `id` is a GitHub id the Count accepts: positive and within
/// `i64`, the bound configuration and the cache keep ids to.
pub(crate) fn valid_id(id: u64) -> bool {
    id > 0 && i64::try_from(id).is_ok()
}

/// Whether `repo` is an `owner/name` pair of plain path segments.
fn valid_repo(repo: &str) -> bool {
    repo.split_once('/')
        .is_some_and(|(owner, name)| valid_segment(owner) && valid_segment(name))
}

#[derive(Serialize)]
struct Claims {
    iat: i64,
    exp: i64,
    iss: String,
}
struct CachedToken {
    minted: Minted,
    expires: i64,
}
/// A minted token, and for a scoped mint the `full_name` of the repository
/// GitHub narrowed it to.
#[derive(Clone)]
struct Minted {
    value: String,
    repository: Option<String>,
}

/// What a cached installation token covers: the whole installation, or one
/// repository id with one permission set — a token never answers a mint
/// narrower or wider than its own.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Mint {
    installation: u64,
    /// `None` is the full installation token; `Some` is the `repository_ids`
    /// + `permissions` mint GitHub narrows the token to.
    scope: Option<MintScope>,
}
/// A scoped mint's `repository_ids` and `permissions`: the fields GitHub
/// binds the answer to, so both belong to the cache key.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct MintScope {
    repository: u64,
    permissions: Permissions,
}
impl MintScope {
    /// The request body this scope mints with.
    fn body(&self) -> Value {
        let permissions = match self.permissions {
            Permissions::MetadataRead => json!({"metadata": "read"}),
            Permissions::ContentsRead => json!({"contents": "read", "metadata": "read"}),
        };
        json!({"repository_ids": [self.repository], "permissions": permissions})
    }
}

/// One attempt at a webhook delivery, as `GET /app/hook/deliveries` lists
/// it.
#[derive(serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HookDelivery {
    /// The attempt's id, which a redelivery request names.
    pub id: u64,
    /// The delivery's `X-GitHub-Delivery` value, shared by every attempt.
    pub guid: String,
    /// When the attempt was made, in Unix seconds.
    #[serde(deserialize_with = "unix_seconds")]
    pub delivered_at: i64,
    /// Whether the attempt is a redelivery.
    pub redelivery: bool,
    /// The HTTP status the receiver answered; 0 when it gave none.
    pub status_code: u16,
}
impl HookDelivery {
    /// Whether the receiver answered this attempt with a 2xx.
    pub fn succeeded(&self) -> bool {
        (200..300).contains(&self.status_code)
    }
    /// Whether a redelivery could succeed where this attempt failed: the
    /// receiver gave no answer, a 5xx, or a 408 or 429, which a proxy, CDN
    /// or firewall in front of it may answer while it is fine minutes
    /// later. Any other 4xx is the receiver refusing the delivery itself (a
    /// bad signature, a malformed or oversized body), which a redelivery
    /// would only repeat.
    pub fn retryable(&self) -> bool {
        matches!(self.status_code, 0 | 408 | 429) || self.status_code >= 500
    }
}
/// What [`App::hook_deliveries`] read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookDeliveries {
    /// The attempts read, newest first.
    pub attempts: Vec<HookDelivery>,
    /// Whether the page cap ended the listing before it reached back as
    /// far as asked: older attempts went unread.
    pub truncated: bool,
}
/// An RFC 3339 timestamp as Unix seconds.
fn unix_seconds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<i64, D::Error> {
    let text = <std::borrow::Cow<'de, str> as serde::Deserialize>::deserialize(deserializer)?;
    DateTime::parse_from_rfc3339(&text)
        .map(|at| at.timestamp())
        .map_err(serde::de::Error::custom)
}

/// One mint's cached token, locked while it is minted.
type MintSlot = Arc<Mutex<Option<CachedToken>>>;
/// One repository's cached id, locked while it is read.
type IdSlot = Arc<Mutex<Option<u64>>>;

enum Auth {
    Sign(EncodingKey),
    File {
        installation: u64,
        path: std::path::PathBuf,
    },
}

/// Deliberately no Debug implementation: contains the signing key and access tokens.
pub struct App {
    id: u64,
    auth: Auth,
    api_url: Url,
    transport: Arc<dyn Transport>,
    /// One slot per mint, so a mint for one installation never waits on
    /// another's.
    tokens: std::sync::Mutex<BTreeMap<Mint, MintSlot>>,
    /// Repository ids by installation and lowercased `owner/name`, read
    /// once for scoped mints: one slot per repository, so simultaneous
    /// mints for it read the id once.
    repository_ids: std::sync::Mutex<BTreeMap<(u64, String), IdSlot>>,
    /// Paces the App's own writes, redelivery requests, with the client's
    /// write budget and rate-limit handling. The App's JWT has its own rate
    /// limits, apart from any installation's.
    governor: Governor,
}
impl App {
    /// An App reaching `options.api_url`, pacing its own requests by the
    /// same `options` its installation clients use (`github.writeBurst`
    /// among them).
    pub fn new(
        id: u64,
        pem: &[u8],
        transport: Arc<dyn Transport>,
        options: &crate::Options,
    ) -> Result<Arc<Self>> {
        let key = EncodingKey::from_rsa_pem(pem).map_err(|_| Error::Configuration)?;
        Self::build(id, Auth::Sign(key), transport, options)
    }
    pub fn from_token_file(
        id: u64,
        installation: u64,
        path: std::path::PathBuf,
        transport: Arc<dyn Transport>,
        options: &crate::Options,
    ) -> Result<Arc<Self>> {
        if !valid_id(installation) {
            return Err(Error::Configuration);
        }
        Self::build(id, Auth::File { installation, path }, transport, options)
    }
    pub fn can_sign(&self) -> bool {
        matches!(self.auth, Auth::Sign(_))
    }
    fn build(
        id: u64,
        auth: Auth,
        transport: Arc<dyn Transport>,
        options: &crate::Options,
    ) -> Result<Arc<Self>> {
        if id == 0 {
            return Err(Error::Configuration);
        }
        crate::Client::check_options(options)?;
        Ok(Arc::new(Self {
            id,
            auth,
            api_url: crate::api_root(&options.api_url),
            transport,
            tokens: Default::default(),
            repository_ids: Default::default(),
            governor: Governor::new(
                options.concurrency,
                options.max_rate_wait,
                options.write_burst,
            ),
        }))
    }
    pub fn installation(self: &Arc<Self>, id: u64) -> Arc<dyn Credentials> {
        Arc::new(Installation {
            app: self.clone(),
            id,
            scope: format!("github-app:{}/installation:{id}", self.id),
        })
    }
    pub fn id(&self) -> u64 {
        self.id
    }
    /// Resolve membership through the App JWT or the leased token's repository list.
    pub async fn repository_installation(&self, repo: &str) -> Result<Option<u64>> {
        if !valid_repo(repo) {
            return Err(Error::Configuration);
        }
        if let Auth::File { installation, .. } = self.auth {
            // A successful GET /repos/... alone would admit any public repository.
            let mut found = false;
            walk(
                self.url("installation/repositories?per_page=100")?,
                1000,
                |target| self.url(target),
                |url| async move {
                    let token = self.token_at(installation, Utc::now().timestamp()).await?;
                    self.request_as(Method::GET, url, &token, None).await
                },
                |response| {
                    let page: crate::model::InstallationRepositories =
                        serde_json::from_slice(&response.body).map_err(|_| Error::Json)?;
                    found = page
                        .repositories
                        .iter()
                        .any(|r| r.full_name.eq_ignore_ascii_case(repo));
                    Ok(found)
                },
            )
            .await?;
            return Ok(found.then_some(installation));
        }
        self.lookup_installation(&format!("repos/{repo}/installation"))
            .await
    }
    pub async fn organization_installation(&self, org: &str) -> Result<Option<u64>> {
        if !valid_segment(org) {
            return Err(Error::Configuration);
        }
        self.lookup_installation(&format!("orgs/{org}/installation"))
            .await
    }
    async fn lookup_installation(&self, path: &str) -> Result<Option<u64>> {
        let value = match self
            .request_json(Method::GET, path, Utc::now().timestamp())
            .await
        {
            Ok(value) => value,
            Err(Error::Status(404)) => return Ok(None),
            Err(error) => return Err(error),
        };
        value["id"]
            .as_u64()
            .filter(|id| valid_id(*id))
            .map(Some)
            .ok_or(Error::Json)
    }
    fn jwt(&self, now: i64) -> Result<String> {
        let Auth::Sign(key) = &self.auth else {
            return Err(Error::Configuration);
        };
        jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &Claims {
                iat: now - JWT_BACKDATE,
                exp: now + JWT_LIFETIME,
                iss: self.id.to_string(),
            },
            key,
        )
        .map_err(|_| Error::Configuration)
    }
    fn url(&self, path: &str) -> Result<Url> {
        join_api(&self.api_url, path)
    }
    async fn request(&self, method: Method, url: Url, now: i64) -> Result<Response> {
        self.request_as(method, url, &self.jwt(now)?, None).await
    }
    /// The App surface's one request shape: a bearer — the JWT, or a minted
    /// installation token for the reads a scoped mint needs — plus an
    /// optional JSON body. `None` sends no body, as the full-installation
    /// mint requires.
    async fn request_as(
        &self,
        method: Method,
        url: Url,
        bearer: &str,
        body: Option<Value>,
    ) -> Result<Response> {
        let response = self.send_as(method, url, bearer, body).await?;
        if !response.status.is_success() {
            return Err(Error::Status(response.status.as_u16()));
        }
        Ok(response)
    }
    /// [`App::request_as`], returning whatever GitHub answered.
    async fn send_as(
        &self,
        method: Method,
        url: Url,
        bearer: &str,
        body: Option<Value>,
    ) -> Result<Response> {
        let mut request = Request::new(method, url);
        let mut auth =
            HeaderValue::from_str(&format!("Bearer {bearer}")).map_err(|_| Error::Configuration)?;
        auth.set_sensitive(true);
        request.headers_mut().insert(header::AUTHORIZATION, auth);
        base_headers(request.headers_mut());
        if let Some(body) = body {
            request.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            *request.body_mut() = Some(serde_json::to_vec(&body).map_err(|_| Error::Json)?.into());
        }
        self.transport.send(request).await.map_err(Error::Transport)
    }
    async fn request_json(&self, method: Method, path: &str, now: i64) -> Result<Value> {
        self.request_json_as(method, path, &self.jwt(now)?, None)
            .await
    }
    /// A request authenticating as `bearer` — an installation token for the
    /// metadata reads a scoped mint needs — with an optional JSON body.
    async fn request_json_as(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let response = self
            .request_as(method, self.url(path)?, bearer, body)
            .await?;
        serde_json::from_slice(&response.body).map_err(|_| Error::Json)
    }
    /// Authenticates the credentials with GitHub and returns the app's canonical bot login.
    pub async fn bot_login(&self) -> Result<String> {
        if let Auth::File { installation, .. } = self.auth {
            let token = self.token_at(installation, Utc::now().timestamp()).await?;
            let value = self
                .request_json_as(
                    Method::POST,
                    "graphql",
                    &token,
                    Some(json!({"query":"query { viewer { login } }"})),
                )
                .await?;
            return value["data"]["viewer"]["login"]
                .as_str()
                .filter(|login| login.ends_with("[bot]"))
                .map(str::to_owned)
                .ok_or(Error::Json);
        }
        let value = self
            .request_json(Method::GET, "app", Utc::now().timestamp())
            .await?;
        value["slug"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| format!("{s}[bot]"))
            .ok_or(Error::Json)
    }
    /// The App's OAuth client ID, which the CLI's device flow needs. It is public.
    pub async fn client_id(&self) -> Result<String> {
        let value = self
            .request_json(Method::GET, "app", Utc::now().timestamp())
            .await?;
        value["client_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(Error::Json)
    }
    /// The webhook URL in the App's settings, where GitHub delivers events.
    pub async fn webhook_url(&self) -> Result<String> {
        let value = self
            .request_json(Method::GET, "app/hook/config", Utc::now().timestamp())
            .await?;
        value["url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(Error::Json)
    }
    pub async fn installations(&self) -> Result<Vec<u64>> {
        if let Auth::File { installation, .. } = self.auth {
            return Ok(vec![installation]);
        }
        let mut ids = Vec::new();
        walk(
            self.url("app/installations?per_page=100")?,
            1000,
            |target| self.url(target),
            |url| self.request(Method::GET, url, Utc::now().timestamp()),
            |response| {
                let value: Value =
                    serde_json::from_slice(&response.body).map_err(|_| Error::Json)?;
                for entry in value.as_array().ok_or(Error::Json)? {
                    if !entry["suspended_at"].is_null() {
                        continue;
                    }
                    ids.push(
                        entry["id"]
                            .as_u64()
                            .filter(|id| valid_id(*id))
                            .ok_or(Error::Json)?,
                    );
                }
                Ok(false)
            },
        )
        .await?;
        Ok(ids)
    }
    /// The App's webhook deliveries, newest first: one entry per attempt,
    /// the original and every redelivery, sharing the delivery's `guid`.
    /// Pages are read until one reaches back past `since` (Unix seconds),
    /// and entries older than it are left out; `None` reads all GitHub
    /// keeps. At most `max_pages` pages are read: past that, what was read
    /// is returned, marked truncated.
    pub async fn hook_deliveries(
        &self,
        since: Option<i64>,
        max_pages: usize,
    ) -> Result<HookDeliveries> {
        let mut attempts = Vec::new();
        let complete =
            walk_capped(
                self.url("app/hook/deliveries?per_page=100")?,
                max_pages,
                |target| self.url(target),
                |url| self.request(Method::GET, url, Utc::now().timestamp()),
                |response| {
                    let page: Vec<HookDelivery> =
                        serde_json::from_slice(&response.body).map_err(|_| Error::Json)?;
                    let reached = since.is_some_and(|since| {
                        page.last()
                            .is_some_and(|oldest| oldest.delivered_at < since)
                    });
                    attempts.extend(page.into_iter().filter(|delivery| {
                        since.is_none_or(|since| delivery.delivered_at >= since)
                    }));
                    Ok(reached)
                },
            )
            .await?;
        Ok(HookDeliveries {
            attempts,
            truncated: !complete,
        })
    }
    /// Asks GitHub to send delivery attempt `id` again. The new attempt
    /// carries the same `X-GitHub-Delivery` guid and shows up in
    /// [`App::hook_deliveries`] as its own entry once it has been made.
    ///
    /// The request is a write, paced by the client's write budget. A
    /// rate-limit answer (a 403 or 429 the client reads as one) is
    /// `Error::RateLimit`, as is a 422, GitHub's answer when redeliveries
    /// come too fast; neither is retried, so the caller can stop.
    pub async fn redeliver(&self, id: u64) -> Result<()> {
        if !valid_id(id) {
            return Err(Error::Configuration);
        }
        let url = self.url(&format!("app/hook/deliveries/{id}/attempts"))?;
        let _content = self.governor.content().await?;
        let _permit = self.governor.acquire("core").await?;
        self.governor.request();
        let response = self
            .send_as(Method::POST, url, &self.jwt(Utc::now().timestamp())?, None)
            .await?;
        self.governor.observe("core", &response).await;
        if self.governor.rate_limited("core", &response, 0).await?
            || response.status == reqwest::StatusCode::UNPROCESSABLE_ENTITY
        {
            return Err(Error::RateLimit);
        }
        if !response.status.is_success() {
            return Err(Error::Status(response.status.as_u16()));
        }
        Ok(())
    }
    async fn token_at(&self, id: u64, now: i64) -> Result<String> {
        if !valid_id(id) {
            return Err(Error::Configuration);
        }
        if let Auth::File { installation, path } = &self.auth {
            if *installation != id {
                return Err(Error::Configuration);
            }
            // Open the path anew so replacing a mounted secret takes effect immediately.
            let mut token = tokio::fs::read_to_string(path)
                .await
                .map_err(|_| Error::TokenFile)?;
            token.truncate(token.trim_end_matches(['\r', '\n']).len());
            if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(Error::TokenFile);
            }
            return Ok(token);
        }
        Ok(self
            .mint(
                Mint {
                    installation: id,
                    scope: None,
                },
                now,
            )
            .await?
            .value)
    }
    /// `repository`'s numeric id, read with `installation`'s token: the
    /// `repository_ids` a scoped mint must name.
    async fn repository_id(&self, installation: u64, repository: &str, now: i64) -> Result<u64> {
        if !valid_repo(repository) {
            return Err(Error::Configuration);
        }
        let key = (installation, repository.to_ascii_lowercase());
        // Single flight per repository: a failed read leaves the slot empty
        // for the next caller.
        let slot = lock(&self.repository_ids).entry(key).or_default().clone();
        let mut saved = slot.lock().await;
        if let Some(id) = *saved {
            return Ok(id);
        }
        let token = self.token_at(installation, now).await?;
        let value = self
            .request_json_as(Method::GET, &format!("repos/{repository}"), &token, None)
            .await?;
        // A token mints only for the repository the caller named: after a
        // rename, GitHub may answer the old name with another repository.
        if !value["full_name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(repository))
        {
            return Err(Error::Json);
        }
        let id = value["id"]
            .as_u64()
            .filter(|id| valid_id(*id))
            .ok_or(Error::Json)?;
        *saved = Some(id);
        Ok(id)
    }
    /// Forget `repository`'s cached id, after a scoped mint for it failed.
    fn forget_repository(&self, installation: u64, repository: &str) {
        lock(&self.repository_ids).remove(&(installation, repository.to_ascii_lowercase()));
    }
    /// `installation`'s token narrowed to `repository`'s numeric id and
    /// `permissions`. Beyond them the token reads public repositories, as
    /// any authenticated caller does.
    async fn scoped_token_at(
        &self,
        installation: u64,
        repository: u64,
        permissions: Permissions,
        now: i64,
    ) -> Result<Minted> {
        if !valid_id(installation) || !valid_id(repository) {
            return Err(Error::Configuration);
        }
        self.mint(
            Mint {
                installation,
                scope: Some(MintScope {
                    repository,
                    permissions,
                }),
            },
            now,
        )
        .await
    }
    /// `installation`'s token narrowed to the repository named `repository`.
    /// The mint must come back narrowed to that name: a cached id a rename
    /// and recreate left stale names another repository, so on a mismatch
    /// the id is read again and minted once more, and a second mismatch is
    /// an error rather than a token for the wrong repository.
    async fn scoped_token_for(
        &self,
        installation: u64,
        repository: &str,
        permissions: Permissions,
        now: i64,
    ) -> Result<String> {
        for _ in 0..2 {
            let id = self.repository_id(installation, repository, now).await?;
            let minted = self
                .scoped_token_at(installation, id, permissions, now)
                .await;
            let minted = match minted {
                Ok(minted) => minted,
                Err(error) => {
                    self.forget_repository(installation, repository);
                    return Err(error);
                }
            };
            if minted
                .repository
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(repository))
            {
                return Ok(minted.value);
            }
            self.forget_repository(installation, repository);
        }
        Err(Error::Json)
    }
    /// Forget installation `id`'s full token if it is still `rejected`. A
    /// token another request minted after the rejection stays cached.
    async fn invalidate(&self, id: u64, rejected: &str) {
        let key = Mint {
            installation: id,
            scope: None,
        };
        let Some(slot) = lock(&self.tokens).get(&key).cloned() else {
            return;
        };
        let mut saved = slot.lock().await;
        if saved
            .as_ref()
            .is_some_and(|token| token.minted.value == rejected)
        {
            *saved = None;
        }
    }
    async fn mint(&self, key: Mint, now: i64) -> Result<Minted> {
        // Single flight per mint: simultaneous readiness, Git and API
        // requests cannot mint the same token twice.
        let path = format!("app/installations/{}/access_tokens", key.installation);
        let body = key.scope.as_ref().map(MintScope::body);
        let slot = lock(&self.tokens).entry(key).or_default().clone();
        let mut saved = slot.lock().await;
        if let Some(token) = saved
            .as_ref()
            .filter(|token| token.expires > now + TOKEN_MARGIN)
        {
            return Ok(token.minted.clone());
        }
        let jwt = self.jwt(now)?;
        let value = self
            .request_json_as(Method::POST, &path, &jwt, body)
            .await?;
        let token = value["token"]
            .as_str()
            .filter(|token| !token.is_empty() && !token.chars().any(char::is_whitespace))
            .ok_or(Error::Json)?;
        let expires =
            DateTime::parse_from_rfc3339(value["expires_at"].as_str().ok_or(Error::Json)?)
                .map_err(|_| Error::Json)?
                .timestamp();
        if expires <= now + TOKEN_MARGIN {
            return Err(Error::Configuration);
        }
        let minted = Minted {
            value: token.into(),
            repository: value["repositories"][0]["full_name"]
                .as_str()
                .map(str::to_owned),
        };
        *saved = Some(CachedToken {
            minted: minted.clone(),
            expires,
        });
        Ok(minted)
    }
}
/// A map lock; a panicking holder cannot leave a map entry half-written.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn valid_segment(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
struct Installation {
    app: Arc<App>,
    id: u64,
    scope: String,
}
impl Credentials for Installation {
    fn scope(&self) -> &str {
        &self.scope
    }
    fn token(&self) -> Token<'_> {
        Box::pin(self.app.token_at(self.id, Utc::now().timestamp()))
    }
    fn invalidate<'a>(&'a self, rejected: &'a str) -> Option<Invalidation<'a>> {
        Some(Box::pin(self.app.invalidate(self.id, rejected)))
    }
    fn allows_run_token_for_tools(&self) -> bool {
        false
    }
    fn mints_scoped_tokens(&self) -> bool {
        self.app.can_sign()
    }
    fn repository_id(&self, repository: &str) -> Option<RepositoryId<'_>> {
        if !self.app.can_sign() {
            return None;
        }
        let repository = repository.to_owned();
        Some(Box::pin(async move {
            self.app
                .repository_id(self.id, &repository, Utc::now().timestamp())
                .await
        }))
    }
    fn scoped_token(&self, repository: &str, permissions: Permissions) -> Option<Token<'_>> {
        if !self.app.can_sign() {
            return None;
        }
        let app = self.app.clone();
        let installation = self.id;
        let repository = repository.to_owned();
        Some(Box::pin(async move {
            app.scoped_token_for(
                installation,
                &repository,
                permissions,
                Utc::now().timestamp(),
            )
            .await
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchula_http::{Exchange, Response};
    use patchula_testkit::app_key::AppKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[tokio::test]
    async fn token_file_follows_replacement_and_stays_with_one_installation() {
        struct Leased;
        impl Transport for Leased {
            fn send(&self, request: Request) -> Exchange<'_> {
                let (expected, body) = match request.url().path() {
                    "/graphql" => (
                        "Bearer first",
                        json!({"data":{"viewer":{"login":"count[bot]"}}}),
                    ),
                    "/installation/repositories" => (
                        "Bearer second",
                        json!({"repositories":[{"full_name":"Demo/App"}]}),
                    ),
                    _ => panic!("unexpected App endpoint"),
                };
                assert_eq!(request.headers()[header::AUTHORIZATION], expected);
                Box::pin(async move {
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
        let path = dir.path().join("lease");
        std::fs::write(&path, "first\r\n").unwrap();
        let app = App::from_token_file(
            1,
            42,
            path.clone(),
            Arc::new(Leased),
            &crate::Options::default(),
        )
        .unwrap();
        let credentials = app.installation(42);
        assert_eq!(app.installations().await.unwrap(), [42]);
        assert_eq!(app.bot_login().await.unwrap(), "count[bot]");
        assert_eq!(credentials.token().await.unwrap(), "first");
        assert!(app.installation(43).token().await.is_err());
        assert!(!credentials.allows_run_token_for_tools());
        assert!(!credentials.mints_scoped_tokens());
        assert!(
            credentials
                .scoped_token("demo/app", Permissions::MetadataRead)
                .is_none()
        );
        let next = dir.path().join("next");
        std::fs::write(&next, "second").unwrap();
        std::fs::rename(next, &path).unwrap();
        assert_eq!(credentials.token().await.unwrap(), "second");
        assert_eq!(
            app.repository_installation("demo/app").await.unwrap(),
            Some(42)
        );
        assert_eq!(
            app.repository_installation("demo/other").await.unwrap(),
            None
        );
        for invalid in ["\n", "invalid\ntoken", " "] {
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(credentials.token().await, Err(Error::TokenFile));
        }
        std::fs::remove_file(path).unwrap();
        assert_eq!(credentials.token().await, Err(Error::TokenFile));
    }
    struct Offline(AtomicUsize, Vec<u8>);
    impl Transport for Offline {
        fn send(&self, request: Request) -> Exchange<'_> {
            let mint = self.0.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.method(), Method::POST);
            let jwt = request.headers()[header::AUTHORIZATION]
                .to_str()
                .unwrap()
                .strip_prefix("Bearer ")
                .unwrap();
            let claims = jsonwebtoken::decode::<Value>(
                jwt,
                &jsonwebtoken::DecodingKey::from_rsa_der(&self.1),
                &{
                    let mut validation = jsonwebtoken::Validation::new(Algorithm::RS256);
                    validation.validate_exp = false;
                    validation
                },
            )
            .unwrap()
            .claims;
            assert_eq!(claims["iss"], "1");
            assert_eq!(
                claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
                600
            );
            let expires = DateTime::from_timestamp(claims["iat"].as_i64().unwrap() + 60 + 3600, 0)
                .unwrap()
                .to_rfc3339();
            Box::pin(async move {
                Ok(Response { status: reqwest::StatusCode::CREATED, headers: Default::default(), body: serde_json::to_vec(&serde_json::json!({"token":format!("offline-installation-token-{mint}"), "expires_at":expires})).unwrap().into(), stale: None })
            })
        }
    }
    /// The App's JWT is RS256 over the same header and claims, from a PKCS#1
    /// or PKCS#8 PEM key, and verifies with the public key independently of
    /// jsonwebtoken.
    #[test]
    fn jwt_signs_rs256_with_the_app_key_and_verifies_with_its_public_key() {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let key = AppKey::generate();
        for pem in [key.pkcs1_pem(), key.pkcs8_pem()] {
            let app = App::new(
                1,
                pem.as_bytes(),
                Arc::new(CyclingReads),
                &crate::Options {
                    api_url: Url::parse("https://api.github.com").unwrap(),
                    ..Default::default()
                },
            )
            .unwrap();
            let jwt = app.jwt(1_700_000_000).unwrap();
            let (signed, signature) = jwt.rsplit_once('.').unwrap();
            let (header, claims) = signed.split_once('.').unwrap();
            let json = |part: &str| -> Value {
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
            };
            assert_eq!(json(header), json!({"typ": "JWT", "alg": "RS256"}));
            assert_eq!(
                json(claims),
                json!({"iat": 1_699_999_940, "exp": 1_700_000_540, "iss": "1"})
            );
            aws_lc_rs::signature::UnparsedPublicKey::new(
                &aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256,
                key.public_der(),
            )
            .verify(
                signed.as_bytes(),
                &URL_SAFE_NO_PAD.decode(signature).unwrap(),
            )
            .unwrap();
        }
    }

    /// A key that is not PEM is a configuration error. Which PEMs load is
    /// jsonwebtoken's backend-independent decoder: PKCS#1 and PKCS#8.
    #[test]
    fn a_key_that_is_not_pem_is_rejected() {
        assert!(matches!(
            App::new(
                1,
                b"not a key",
                Arc::new(CyclingReads),
                &crate::Options {
                    api_url: Url::parse("https://api.github.com").unwrap(),
                    ..Default::default()
                },
            ),
            Err(Error::Configuration)
        ));
    }

    #[tokio::test]
    async fn signed_jwt_cached_per_installation_and_renewed_before_expiry() {
        let key = AppKey::generate();
        let transport = Arc::new(Offline(AtomicUsize::new(0), key.public_der().to_vec()));
        let pem = key.pkcs1_pem();
        let app = App::new(
            1,
            pem.as_bytes(),
            transport.clone(),
            &crate::Options {
                api_url: Url::parse("https://api.github.com/").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-15T00:00:00Z")
            .unwrap()
            .timestamp();
        let first = app.token_at(10, now).await.unwrap();
        assert_eq!(app.token_at(10, now + 3479).await.unwrap(), first);
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
        assert_ne!(app.token_at(20, now).await.unwrap(), first);
        assert_ne!(app.token_at(10, now + 3480).await.unwrap(), first);
        assert_eq!(transport.0.load(Ordering::SeqCst), 3);
        assert_ne!(app.installation(10).scope(), app.installation(20).scope());
    }

    /// A scoped mint is cached per (installation, repository, permission
    /// set): a different repository mints its own token, the full
    /// installation token stays a separate mint, and the window two
    /// minutes before expiry mints again.
    #[tokio::test]
    async fn scoped_mints_cache_per_repository_and_renew_before_expiry() {
        let key = AppKey::generate();
        let transport = Arc::new(Offline(AtomicUsize::new(0), key.public_der().to_vec()));
        let pem = key.pkcs1_pem();
        let app = App::new(
            1,
            pem.as_bytes(),
            transport.clone(),
            &crate::Options {
                api_url: Url::parse("https://api.github.com/").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-15T00:00:00Z")
            .unwrap()
            .timestamp();
        let first = app
            .scoped_token_at(10, 42, Permissions::MetadataRead, now)
            .await
            .unwrap()
            .value;
        assert_eq!(
            app.scoped_token_at(10, 42, Permissions::MetadataRead, now + 3479)
                .await
                .unwrap()
                .value,
            first
        );
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
        assert_ne!(
            app.scoped_token_at(10, 43, Permissions::MetadataRead, now)
                .await
                .unwrap()
                .value,
            first
        );
        // The same repository with another permission set is its own mint.
        assert_ne!(
            app.scoped_token_at(10, 42, Permissions::ContentsRead, now)
                .await
                .unwrap()
                .value,
            first
        );
        assert_ne!(app.token_at(10, now).await.unwrap(), first);
        assert_ne!(
            app.scoped_token_at(10, 42, Permissions::MetadataRead, now + 3480)
                .await
                .unwrap()
                .value,
            first
        );
        assert_eq!(transport.0.load(Ordering::SeqCst), 5);
    }

    /// Answers the App metadata and installations endpoints; the second
    /// installations page arrives through the Link header.
    struct AppReads(AtomicUsize);
    impl Transport for AppReads {
        fn send(&self, request: Request) -> Exchange<'_> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let path = request.url().path().to_owned();
            let page_two = request
                .url()
                .query()
                .is_some_and(|query| query.contains("page=2"));
            Box::pin(async move {
                let (body, link) = if path.ends_with("/app/hook/config") {
                    (
                        serde_json::json!({"url": "https://patchula.example.com/hook"}),
                        None,
                    )
                } else if path.ends_with("/app/installations") {
                    if page_two {
                        (serde_json::json!([{"id": 30}]), None)
                    } else {
                        (
                            serde_json::json!([
                                {"id": 10},
                                {"id": 20, "suspended_at": "2026-01-01T00:00:00Z"}
                            ]),
                            Some(
                                "<https://api.github.com/app/installations?per_page=100&page=2>; rel=\"next\"",
                            ),
                        )
                    }
                } else {
                    (
                        serde_json::json!({"slug": "count-patchula", "client_id": "Iv1.client"}),
                        None,
                    )
                };
                let mut headers = header::HeaderMap::new();
                if let Some(link) = link {
                    headers.insert(header::LINK, HeaderValue::from_static(link));
                }
                Ok(Response {
                    status: reqwest::StatusCode::OK,
                    headers,
                    body: serde_json::to_vec(&body).unwrap().into(),
                    stale: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn app_metadata_and_installations_paginate() {
        let pem = AppKey::generate().pkcs1_pem();
        let app = App::new(
            1,
            pem.as_bytes(),
            Arc::new(AppReads(AtomicUsize::new(0))),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(app.bot_login().await.unwrap(), "count-patchula[bot]");
        assert_eq!(app.client_id().await.unwrap(), "Iv1.client");
        assert_eq!(
            app.webhook_url().await.unwrap(),
            "https://patchula.example.com/hook"
        );
        // The suspended installation is skipped and the Link header's second
        // page is followed.
        assert_eq!(app.installations().await.unwrap(), vec![10, 30]);
    }

    /// An installation whose `acme/app` id and per-id names a test steers:
    /// `GET repos/acme/app` reads the current id, and a scoped mint names
    /// the repository its id has now.
    struct Renames {
        current: std::sync::Mutex<u64>,
        names: std::sync::Mutex<BTreeMap<u64, String>>,
    }
    impl Transport for Renames {
        fn send(&self, request: Request) -> Exchange<'_> {
            let path = request.url().path().to_ascii_lowercase();
            let body: Value = request
                .body()
                .and_then(|body| body.as_bytes())
                .map_or(Value::Null, |body| serde_json::from_slice(body).unwrap());
            let answer = if path.ends_with("/repos/acme/app") {
                json!({"full_name": "acme/app", "id": *self.current.lock().unwrap()})
            } else {
                let expires = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
                match body["repository_ids"][0].as_u64() {
                    Some(id) => {
                        let name = self.names.lock().unwrap()[&id].clone();
                        json!({"token": format!("scoped-{id}"), "expires_at": expires,
                               "repositories": [{"id": id, "full_name": name}]})
                    }
                    None => json!({"token": "full", "expires_at": expires}),
                }
            };
            Box::pin(async move {
                Ok(Response {
                    status: reqwest::StatusCode::OK,
                    headers: header::HeaderMap::new(),
                    body: serde_json::to_vec(&answer).unwrap().into(),
                    stale: None,
                })
            })
        }
    }

    /// After a rename and recreate, the cached id names the renamed
    /// repository: the mint comes back narrowed to another name, so the id
    /// is read again and the token is minted for the repository asked for.
    /// A mint that still names another repository is an error.
    #[tokio::test]
    async fn a_stale_repository_id_is_read_again_and_a_mismatch_fails_closed() {
        let pem = AppKey::generate().pkcs1_pem();
        let transport = Arc::new(Renames {
            current: std::sync::Mutex::new(1),
            names: std::sync::Mutex::new(BTreeMap::from([(1, "acme/app".to_owned())])),
        });
        let app = App::new(
            1,
            pem.as_bytes(),
            transport.clone(),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let now = Utc::now().timestamp();
        assert_eq!(app.repository_id(10, "acme/app", now).await.unwrap(), 1);
        // `acme/app` is renamed to `acme/old` and a new `acme/app` created.
        *transport.current.lock().unwrap() = 2;
        transport
            .names
            .lock()
            .unwrap()
            .extend([(1, "acme/old".to_owned()), (2, "acme/app".to_owned())]);
        assert_eq!(
            app.scoped_token_for(10, "Acme/App", Permissions::MetadataRead, now)
                .await
                .unwrap(),
            "scoped-2"
        );
        // A repository whose mint never names it is refused.
        transport
            .names
            .lock()
            .unwrap()
            .insert(2, "acme/elsewhere".to_owned());
        *transport.current.lock().unwrap() = 2;
        let fresh = App::new(
            1,
            pem.as_bytes(),
            transport.clone(),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(
            fresh
                .scoped_token_for(10, "acme/app", Permissions::MetadataRead, now)
                .await,
            Err(Error::Json)
        ));
    }

    /// Counts `GET repos/acme/app` reads, each answered after a pause so
    /// simultaneous callers overlap.
    struct SlowRepository(AtomicUsize);
    impl Transport for SlowRepository {
        fn send(&self, request: Request) -> Exchange<'_> {
            let read = request
                .url()
                .path()
                .to_ascii_lowercase()
                .ends_with("/repos/acme/app");
            if read {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            let expires = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
            let answer = if read {
                json!({"full_name": "acme/app", "id": 7})
            } else {
                json!({"token": "full", "expires_at": expires})
            };
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                Ok(Response {
                    status: reqwest::StatusCode::OK,
                    headers: header::HeaderMap::new(),
                    body: serde_json::to_vec(&answer).unwrap().into(),
                    stale: None,
                })
            })
        }
    }

    /// Simultaneous scoped mints for one repository read its id once.
    #[tokio::test]
    async fn simultaneous_repository_id_reads_share_one_request() {
        let pem = AppKey::generate().pkcs1_pem();
        let transport = Arc::new(SlowRepository(AtomicUsize::new(0)));
        let app = App::new(
            1,
            pem.as_bytes(),
            transport.clone(),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let now = Utc::now().timestamp();
        let ids = futures_util::future::join_all(
            ["acme/app", "Acme/App", "acme/app", "ACME/app"]
                .map(|name| app.repository_id(10, name, now)),
        )
        .await;
        assert!(ids.into_iter().all(|id| id.unwrap() == 7));
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
        // A forgotten id is read again.
        app.forget_repository(10, "acme/app");
        assert_eq!(app.repository_id(10, "acme/app", now).await.unwrap(), 7);
        assert_eq!(transport.0.load(Ordering::SeqCst), 2);
    }

    /// Answers every request with one JSON body.
    struct Answer(Value);
    impl Transport for Answer {
        fn send(&self, _: Request) -> Exchange<'_> {
            let body = serde_json::to_vec(&self.0).unwrap();
            Box::pin(async move {
                Ok(Response {
                    status: reqwest::StatusCode::OK,
                    headers: header::HeaderMap::new(),
                    body: body.into(),
                    stale: None,
                })
            })
        }
    }

    /// An installation id past `i64` is refused like every other GitHub id
    /// the App reads, not handed on to configuration and the cache.
    #[tokio::test]
    async fn an_installation_id_past_i64_is_invalid() {
        let pem = AppKey::generate().pkcs1_pem();
        let app = App::new(
            1,
            pem.as_bytes(),
            Arc::new(Answer(serde_json::json!([{"id": 1_u64 << 63}]))),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(app.installations().await, Err(Error::Json)));
    }

    /// Every installations page links back to itself: pagination must stop
    /// rather than loop forever.
    struct CyclingReads;
    impl Transport for CyclingReads {
        fn send(&self, request: Request) -> Exchange<'_> {
            let next = request.url().to_string();
            Box::pin(async move {
                let (body, link) = if request.url().path().ends_with("/app/installations") {
                    (
                        serde_json::json!([{"id": 10}]),
                        Some(format!("<{next}>; rel=\"next\"")),
                    )
                } else {
                    (serde_json::json!({}), None)
                };
                let mut headers = header::HeaderMap::new();
                if let Some(link) = link {
                    headers.insert(header::LINK, HeaderValue::from_str(&link).unwrap());
                }
                Ok(Response {
                    status: reqwest::StatusCode::OK,
                    headers,
                    body: serde_json::to_vec(&body).unwrap().into(),
                    stale: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn a_page_that_links_to_itself_is_a_pagination_error() {
        let pem = AppKey::generate().pkcs1_pem();
        let app = App::new(
            1,
            pem.as_bytes(),
            Arc::new(CyclingReads),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(app.installations().await, Err(Error::Pagination)));
    }

    /// Mints `token-0`, `token-1`, … valid for an hour, and refuses with 401
    /// every API request whose token is in `revoked`.
    struct Revoking {
        mints: AtomicUsize,
        writes: AtomicUsize,
        revoked: &'static [&'static str],
    }
    impl Transport for Revoking {
        fn send(&self, request: Request) -> Exchange<'_> {
            let path = request.url().path().to_owned();
            let (status, body) = if path == "/app/installations/10/access_tokens" {
                let mint = self.mints.fetch_add(1, Ordering::SeqCst);
                let expires = DateTime::from_timestamp(Utc::now().timestamp() + 3600, 0)
                    .unwrap()
                    .to_rfc3339();
                (
                    reqwest::StatusCode::CREATED,
                    json!({"token": format!("token-{mint}"), "expires_at": expires}),
                )
            } else {
                assert_eq!(path, "/repos/o/r/issues");
                self.writes.fetch_add(1, Ordering::SeqCst);
                let token = request.headers()[header::AUTHORIZATION]
                    .to_str()
                    .unwrap()
                    .strip_prefix("Bearer ")
                    .unwrap()
                    .to_owned();
                if self.revoked.contains(&token.as_str()) {
                    (
                        reqwest::StatusCode::UNAUTHORIZED,
                        json!({"message": "Bad credentials"}),
                    )
                } else {
                    (reqwest::StatusCode::CREATED, json!({"number": 1}))
                }
            };
            Box::pin(async move {
                Ok(Response {
                    status,
                    headers: Default::default(),
                    body: serde_json::to_vec(&body).unwrap().into(),
                    stale: None,
                })
            })
        }
    }

    async fn revoking_client(revoked: &'static [&'static str]) -> (Arc<Revoking>, crate::Client) {
        let transport = Arc::new(Revoking {
            mints: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            revoked,
        });
        let pem = AppKey::generate().pkcs1_pem();
        let app = App::new(
            1,
            pem.as_bytes(),
            transport.clone(),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let cache = patchula_cache::Cache::open(":memory:", Default::default())
            .await
            .unwrap();
        let client = crate::Client::with_credentials(
            app.installation(10),
            cache,
            crate::Options::default(),
            transport.clone(),
        )
        .unwrap();
        (transport, client)
    }

    /// A cached installation token GitHub refuses with 401 (revoked, or
    /// minted before new permissions) is dropped and the request sent once
    /// more with a fresh one — a write too, since GitHub ran nothing it
    /// refused with 401. Later requests keep the fresh token.
    #[tokio::test]
    async fn a_refused_installation_token_is_minted_again_and_the_request_retried() {
        let (transport, client) = revoking_client(&["token-0"]).await;
        let created: Value = client
            .post("repos/o/r/issues", json!({"title": "t"}))
            .await
            .unwrap();
        assert_eq!(created["number"], 1);
        assert_eq!(transport.mints.load(Ordering::SeqCst), 2);
        assert_eq!(transport.writes.load(Ordering::SeqCst), 2);
        let _: Value = client
            .post("repos/o/r/issues", json!({"title": "t"}))
            .await
            .unwrap();
        assert_eq!(transport.mints.load(Ordering::SeqCst), 2);
        assert_eq!(transport.writes.load(Ordering::SeqCst), 3);
    }

    /// A fresh token that is refused too is an error after one retry, not
    /// a loop of mints.
    #[tokio::test]
    async fn a_refused_fresh_token_fails_after_one_retry() {
        let (transport, client) = revoking_client(&["token-0", "token-1"]).await;
        let refused = client
            .post::<Value>("repos/o/r/issues", json!({"title": "t"}))
            .await;
        assert!(matches!(refused, Err(Error::Status(401))));
        assert_eq!(transport.mints.load(Ordering::SeqCst), 2);
        assert_eq!(transport.writes.load(Ordering::SeqCst), 2);
    }

    /// Invalidating a token another request already replaced keeps the
    /// replacement.
    #[tokio::test]
    async fn invalidating_a_replaced_token_keeps_the_new_one() {
        let (transport, _client) = revoking_client(&[]).await;
        let pem = AppKey::generate().pkcs1_pem();
        let app = App::new(
            1,
            pem.as_bytes(),
            transport.clone(),
            &crate::Options {
                api_url: Url::parse("https://api.github.com").unwrap(),
                ..Default::default()
            },
        )
        .unwrap();
        let now = Utc::now().timestamp();
        let first = app.token_at(10, now).await.unwrap();
        app.invalidate(10, &first).await;
        let second = app.token_at(10, now).await.unwrap();
        assert_ne!(second, first);
        app.invalidate(10, &first).await;
        assert_eq!(app.token_at(10, now).await.unwrap(), second);
        assert_eq!(transport.mints.load(Ordering::SeqCst), 2);
    }
}
