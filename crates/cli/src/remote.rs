//! `patchula remote`: hand a lookup, run or TUI to a Count Patchula server. The
//! user signs in once with the server's GitHub App through GitHub's device flow;
//! the resulting user access token is stored per server and refreshed as it
//! expires. Without `--server` or `PATCHULA_SERVER`, a repository can find its
//! server from the hidden advertisement the Count writes in his PRs and
//! dashboard, and remember its URL and App client ID for later remote runs.
use crate::Services;
use patchula_http::Transport;
use patchula_server::remote::protocol::{self, Accepted, AuthInfo, JobStatus, RejectBody, Start};
use reqwest::{Method, Url, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

pub const SERVER_VAR: &str = "PATCHULA_SERVER";
const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const LOGINS: &str = "servers.json";
const REMOTES: &str = "remotes.json";
/// Open issues and PRs read while looking for the server, 100 a page.
const DISCOVERY_PAGES: u32 = 5;
/// Maximum distinct advertised server URLs contacted during one discovery scan.
const DISCOVERY_SERVER_LIMIT: usize = 5;

type Result<T> = std::result::Result<T, (u8, miette::Report)>;
use crate::{fail, usage};

/// A server to run on. `app` is the client ID of the GitHub App that wrote
/// the advertisement discovery found it by: sign-in then uses that App only,
/// and a server that later names another App is refused. A server the user
/// names (`PATCHULA_SERVER`, `--server`) has none; the user vouches for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub url: String,
    app: Option<String>,
    remembered: bool,
}
impl Server {
    /// A server the user named.
    pub fn named(url: String) -> Self {
        Self {
            url,
            app: None,
            remembered: false,
        }
    }
}

/// The server named by `PATCHULA_SERVER`, if it is set.
pub fn configured(services: &Services) -> Result<Option<String>> {
    #[cfg(test)]
    if let Some(server) = &services.server {
        return parse(server).map(Some);
    }
    let _ = services;
    match std::env::var(SERVER_VAR) {
        Ok(value) if !value.is_empty() => parse(&value).map(Some),
        _ => Ok(None),
    }
}

/// Whether `repository` is a plain `owner/name` GitHub slug, with no dot
/// segments or URL metacharacters that could shift a GitHub API path.
pub fn valid_repository(repository: &str) -> bool {
    let Some((owner, name)) = repository.split_once('/') else {
        return false;
    };
    let segment = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    segment(owner) && segment(name)
}

/// A server's base URL: https, or http only on loopback.
pub fn parse(value: &str) -> Result<String> {
    let url = Url::parse(value).map_err(|_| usage(format!("{value} is not a server URL")))?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || (url.scheme() == "http" && local)) {
        return Err(usage(
            "the server URL must use https (http only for localhost)",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() || !url.username().is_empty() {
        return Err(usage(
            "the server URL must not have a query, fragment or user",
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// What a run request asks for; the wire shape is the server's
/// `remote::protocol::Mode`.
pub use patchula_server::remote::protocol::Mode;

/// Runs `repositories` on the server and returns its report.
pub async fn report(
    services: &Services,
    target: &Server,
    repositories: Vec<String>,
    mode: Mode,
    spinner_color: Option<crate::cli::Color>,
) -> Result<patchula_report::Report> {
    report_inner(services, target, repositories, mode, spinner_color)
        .await
        .map_err(|error| unreachable_hint(target, error))
}

async fn report_inner(
    services: &Services,
    target: &Server,
    repositories: Vec<String>,
    mode: Mode,
    spinner_color: Option<crate::cli::Color>,
) -> Result<patchula_report::Report> {
    let server = target.url.as_str();
    let announce = spinner_color.is_some();
    let transport = services.remote_transport().map_err(fail)?;
    let body = serde_json::to_value(Start { mode, repositories })
        .map_err(|_| fail("cannot encode the run request"))?;
    let mut token = token(services, &*transport, target, announce).await?;
    let mut response = send(
        &*transport,
        Method::POST,
        &format!("{server}/api/v1/runs"),
        Some(&token),
        Some(&body),
    )
    .await?;
    if response.0 == 401 {
        // GitHub revoked the stored token; sign in again once.
        forget_login(services, server)?;
        token = login(services, &*transport, target, announce).await?;
        response = send(
            &*transport,
            Method::POST,
            &format!("{server}/api/v1/runs"),
            Some(&token),
            Some(&body),
        )
        .await?;
    }
    let (status, value) = response;
    if status != 202 {
        return Err(rejected(server, status, &value));
    }
    let id = serde_json::from_value::<Accepted>(value)
        .map_err(|_| fail("the server did not return a run ID"))?
        .id;
    let verb = match mode {
        Mode::Lookup => "Looking up",
        Mode::DryRun | Mode::Run => "Running",
    };
    let _spinner = spinner_color.and_then(|color| {
        crate::progress::Spinner::start_with(color, &format!("{verb} on {server}…"))
    });
    // A finished report lives JOB_TTL_SECONDS; the run itself is bounded by
    // RUN_LIMIT_SECONDS. Past the deadline the job is gone or hung.
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(protocol::DEADLINE_SECONDS as u64);
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        if tokio::time::Instant::now() >= deadline {
            return Err(fail(format!(
                "{server}: the run did not finish within {} hours; it may still be running there",
                protocol::RUN_LIMIT_SECONDS / 3600
            )));
        }
        let (status, value) = send(
            &*transport,
            Method::GET,
            &format!("{server}/api/v1/runs/{id}"),
            Some(&token),
            None,
        )
        .await?;
        if status != 200 {
            return Err(rejected(server, status, &value));
        }
        match JobStatus::decode(&value).map_err(|error| match error {
            protocol::StatusError::Report(patchula_report::Error::Version(version)) => fail(
                format!(
                    "{server} sends report schema {version}; this CLI reads {}; use the same release on both",
                    patchula_report::SCHEMA_VERSION
                ),
            ),
            protocol::StatusError::Unknown => {
                fail("the server returned an unknown run status")
            }
            _ => fail(format!(
                "{server}: the server returned a report this CLI cannot read: {error}"
            )),
        })? {
            JobStatus::Running => continue,
            JobStatus::Complete { report } => return Ok(std::sync::Arc::unwrap_or_clone(report)),
            JobStatus::Failed { error } => {
                return Err(fail(format!("{server}: {error}")));
            }
        }
    }
}

fn rejected(server: &str, status: u16, value: &Value) -> (u8, miette::Report) {
    // A finished job's report lives JOB_TTL_SECONDS; a restart loses every
    // job. Say which, rather than the server's generic wording.
    if status == 404
        && serde_json::from_value::<RejectBody>(value.clone())
            .is_ok_and(|body| body.error_kind == "unknown-run")
    {
        return fail(format!(
            "{server}: the run is gone; a finished report lives {} minutes, and a server restart clears active runs",
            protocol::JOB_TTL_SECONDS / 60
        ));
    }
    match value["error"].as_str() {
        Some(error) => fail(format!("{server}: {error}")),
        None => fail(format!(
            "{server} answered HTTP {status}; is it a Count Patchula server?"
        )),
    }
}

/// `patchula remote login`: sign in now, replacing any stored token.
pub async fn sign_in(services: &Services, target: &Server) -> Result<String> {
    let transport = services.remote_transport().map_err(fail)?;
    login(services, &*transport, target, false)
        .await
        .map_err(|error| unreachable_hint(target, error))
}

/// When a remembered server can no longer be reached, tell the user how to
/// clear the pin.
fn unreachable_hint(target: &Server, error: (u8, miette::Report)) -> (u8, miette::Report) {
    if target.remembered && error.0 == crate::FAILED {
        let host = Url::parse(&target.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        let message = error.1.to_string();
        if host.is_some_and(|host| message.starts_with(&format!("cannot reach {host}"))) {
            return (
                error.0,
                miette::miette!(
                    help = format!(
                        "if this server moved, run `patchula remote logout --server {}` to forget it",
                        target.url
                    ),
                    "{message}"
                ),
            );
        }
    }
    error
}

/// `patchula remote logout`: forget the server's token, and which repositories
/// remembered it, so they discover it again. GitHub keeps the App
/// authorization; revoke it under Settings → Applications.
pub fn forget(services: &Services, server: &str) -> Result<bool> {
    let remembered = update(
        services,
        REMOTES,
        |entries: &mut BTreeMap<String, Remembered>| {
            let before = entries.len();
            entries.retain(|_, entry| entry.server != server);
            entries.len() != before
        },
    )?;
    Ok(forget_login(services, server)? || remembered)
}
fn forget_login(services: &Services, server: &str) -> Result<bool> {
    update(services, LOGINS, |logins: &mut BTreeMap<String, Login>| {
        logins.remove(server).is_some()
    })
}

/// A discovered server remembered for a repository. `app` is the client ID
/// discovery verified, so a later sign-in uses the same App.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Remembered {
    server: String,
    app: String,
}
impl Remembered {
    fn target(self) -> Server {
        Server {
            url: self.server,
            app: Some(self.app),
            remembered: true,
        }
    }
}

/// The server remembered for `repository`, without touching the network.
pub fn remembered(services: &Services, repository: &str) -> Result<Option<Server>> {
    Ok(load::<Remembered>(services, REMOTES)?
        .remove(repository)
        .map(Remembered::target))
}

/// The server for `repository`: the one remembered for it (`discovered = false`),
/// or one the Count advertises (`discovered = true`), without writing the pin
/// yet so a cancelled or failed run leaves nothing behind.
pub async fn find(services: &Services, repository: &str) -> Result<Option<(Server, bool)>> {
    if let Some(target) = remembered(services, repository)? {
        return Ok(Some((target, false)));
    }
    let Some((server, app)) = discover(services, repository).await else {
        return Ok(None);
    };
    Ok(Some((
        Server {
            url: server,
            app: Some(app),
            remembered: false,
        },
        true,
    )))
}

/// Remember a newly discovered server for `repository` and note it on stderr
/// when `announce` is true.
pub fn remember(
    services: &Services,
    repository: &str,
    target: &Server,
    announce: bool,
) -> Result<()> {
    let Some(app) = &target.app else {
        return Ok(());
    };
    update(
        services,
        REMOTES,
        |entries: &mut BTreeMap<String, Remembered>| {
            entries.insert(
                repository.to_owned(),
                Remembered {
                    server: target.url.clone(),
                    app: app.clone(),
                },
            );
            true
        },
    )?;
    if announce {
        eprintln!(
            "patchula: remembered {} (App {app}) for {repository}; run `patchula remote logout --server {}` to forget it",
            target.url, target.url
        );
    }
    Ok(())
}

/// `GET /repos/{owner}/{repo}/issues` — the `issue` schema trimmed to the
/// advertisement scan. One element that cannot decode abandons the page
/// rather than act on a partially read list.
#[derive(Deserialize)]
struct DiscoveryIssue {
    /// `user` — the issue's author, `Option` because a deleted account
    /// arrives as null.
    user: Option<DiscoveryAuthor>,
    /// `body` — nullable by schema.
    body: Option<String>,
}
/// `issue.user`, trimmed: `type` says "Bot" for an App's writes and
/// `login` names the account.
#[derive(Deserialize)]
struct DiscoveryAuthor {
    login: String,
    #[serde(rename = "type")]
    kind: String,
}

/// The server URL, and the client ID of its App, from the newest open issue
/// or PR whose author is the GitHub App the server signs in with. Anyone can
/// paste the marker, any installed App can write as a bot, and the advertised
/// server answers whatever it likes, so only GitHub can tie the two: the
/// author's App, as `GET /apps/{slug}` describes it, is resolved first (never
/// contacting an advertised URL for an unknown bot), and must match the client
/// ID and bot login the server hands out. Distinct servers contacted per scan
/// are capped at `DISCOVERY_SERVER_LIMIT`. Anything that cannot be checked is
/// skipped.
async fn discover(services: &Services, repository: &str) -> Option<(String, String)> {
    if !valid_repository(repository) {
        return None;
    }
    let transport = services.transport().ok()?;
    // Public repositories answer without a token.
    let token = services.token().await;
    let mut apps: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut probed_servers: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
    let mut checked = std::collections::BTreeSet::new();
    for page in 1..=DISCOVERY_PAGES {
        let url = format!(
            "https://api.github.com/repos/{repository}/issues?state=open&sort=updated&direction=desc&per_page=100&page={page}"
        );
        let (status, value) = send(&*transport, Method::GET, &url, token.as_deref(), None)
            .await
            .ok()?;
        let items: Vec<DiscoveryIssue> = (status == 200)
            .then(|| serde_json::from_value(value).ok())
            .flatten()?;
        for item in &items {
            let (Some(author), Some(body)) = (&item.user, &item.body) else {
                continue;
            };
            if author.kind != "Bot" {
                continue;
            }
            let Some(server) = patchula_update::advertise::find(body)
                .filter(|url| url.starts_with("https://"))
                .and_then(|url| parse(url).ok())
            else {
                continue;
            };
            if !checked.insert((server.clone(), author.login.clone())) {
                continue;
            }
            let app = match apps.get(&author.login) {
                Some(cached) => cached.clone(),
                None => {
                    let resolved =
                        app_client_id(&*transport, token.as_deref(), &author.login).await;
                    apps.insert(author.login.clone(), resolved.clone());
                    resolved
                }
            };
            let Some(app_id) = app else {
                continue;
            };
            let info = match probed_servers.get(&server) {
                Some(cached) => cached.clone(),
                None => {
                    if probed_servers.len() >= DISCOVERY_SERVER_LIMIT {
                        continue;
                    }
                    let fetched = auth_info(services, &server)
                        .await
                        .map(|info| (info.bot, info.client_id));
                    probed_servers.insert(server.clone(), fetched.clone());
                    fetched
                }
            };
            let Some((bot, client_id)) = info else {
                continue;
            };
            if bot == author.login && client_id == app_id {
                return Some((server, app_id));
            }
        }
        if items.len() < 100 {
            break;
        }
    }
    None
}
/// `GET /apps/{app_slug}` — the `integration` schema trimmed to its client ID.
#[derive(Deserialize)]
struct DiscoveryApp {
    client_id: String,
}
/// The client ID of the App a bot login (`{slug}[bot]`) writes for, as GitHub
/// describes it.
async fn app_client_id(
    transport: &dyn Transport,
    token: Option<&str>,
    login: &str,
) -> Option<String> {
    let slug = login
        .strip_suffix("[bot]")
        .filter(|slug| !slug.is_empty())
        .filter(|slug| slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))?;
    let (status, value) = send(
        transport,
        Method::GET,
        &format!("https://api.github.com/apps/{slug}"),
        token,
        None,
    )
    .await
    .ok()?;
    (status == 200)
        .then(|| serde_json::from_value::<DiscoveryApp>(value).ok())
        .flatten()
        .map(|app| app.client_id)
        .filter(|id| !id.is_empty())
}
/// What the server says about its App: the bot it writes as and its client ID.
async fn auth_info(services: &Services, server: &str) -> Option<AuthInfo> {
    let transport = services.remote_transport().ok()?;
    fetch_auth_info(&*transport, server).await.ok()
}
/// `GET /api/v1/auth` on `server`.
async fn fetch_auth_info(transport: &dyn Transport, server: &str) -> Result<AuthInfo> {
    let (status, value) = send(
        transport,
        Method::GET,
        &format!("{server}/api/v1/auth"),
        None,
        None,
    )
    .await?;
    if status != 200 {
        return Err(rejected(server, status, &value));
    }
    serde_json::from_value::<AuthInfo>(value)
        .map_err(|_| fail(format!("{server} did not name its GitHub App")))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Login {
    access_token: String,
    expires_at: Option<i64>,
    refresh_token: Option<String>,
    refresh_expires_at: Option<i64>,
}

fn path(services: &Services, name: &str) -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = &services.config_dir {
        return Ok(dir.join(name));
    }
    let _ = services;
    crate::user::file(name)
        .ok_or_else(|| fail("cannot find a config directory; set XDG_CONFIG_HOME or HOME"))
}
fn load<T: DeserializeOwned>(services: &Services, name: &str) -> Result<BTreeMap<String, T>> {
    let path = path(services, name)?;
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
            fail(format!(
                "{} is not valid; delete it to start over",
                path.display()
            ))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(fail(format!("cannot read {}: {error}", path.display()))),
    }
}
/// Changes a store under a lock, so two CLIs signing in at once keep both
/// tokens. `change` says whether it changed anything.
fn update<T: DeserializeOwned + Serialize>(
    services: &Services,
    name: &str,
    change: impl FnOnce(&mut BTreeMap<String, T>) -> bool,
) -> Result<bool> {
    let path = path(services, name)?;
    let dir = path.parent().expect("store path has a parent");
    std::fs::create_dir_all(dir)
        .map_err(|e| fail(format!("cannot create {}: {e}", dir.display())))?;
    // Held until this function returns; the OS releases it with the file.
    let _lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("json.lock"))
        .and_then(|file| file.lock().map(|()| file))
        .map_err(|e| fail(format!("cannot lock {}: {e}", path.display())))?;
    let mut entries = load(services, name)?;
    let changed = change(&mut entries);
    if changed {
        save(&path, &entries)?;
    }
    Ok(changed)
}
fn save<T: Serialize>(path: &std::path::Path, entries: &BTreeMap<String, T>) -> Result<()> {
    use std::io::Write;
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut options = std::fs::File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let write = || -> std::io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(entries)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    };
    write().map_err(|e| fail(format!("cannot write {}: {e}", path.display())))
}

/// A usable token for the server: the stored one, a refreshed one, or a new sign-in.
async fn token(
    services: &Services,
    transport: &dyn Transport,
    target: &Server,
    announce: bool,
) -> Result<String> {
    let now = chrono::Utc::now().timestamp();
    let Some(stored) = load::<Login>(services, LOGINS)?.remove(&target.url) else {
        return login(services, transport, target, announce).await;
    };
    if stored.expires_at.is_none_or(|at| at > now + 60) {
        return Ok(stored.access_token);
    }
    if let Some(refresh) = stored
        .refresh_token
        .filter(|_| stored.refresh_expires_at.is_none_or(|at| at > now + 60))
    {
        let client_id = client_id(transport, target).await?;
        let (_, value) = send_form(
            transport,
            ACCESS_TOKEN_URL,
            &[
                ("client_id", &client_id),
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
            ],
        )
        .await?;
        if let Some(login) = granted(&value, now) {
            store(services, &target.url, login.clone())?;
            return Ok(login.access_token);
        }
    }
    login(services, transport, target, announce).await
}

fn granted(value: &Value, now: i64) -> Option<Login> {
    let access_token = value["access_token"].as_str().filter(|t| !t.is_empty())?;
    Some(Login {
        access_token: access_token.to_owned(),
        expires_at: value["expires_in"].as_i64().map(|s| now + s),
        refresh_token: value["refresh_token"].as_str().map(str::to_owned),
        refresh_expires_at: value["refresh_token_expires_in"].as_i64().map(|s| now + s),
    })
}
fn store(services: &Services, server: &str, login: Login) -> Result<()> {
    update(services, LOGINS, |logins: &mut BTreeMap<String, Login>| {
        logins.insert(server.to_owned(), login);
        true
    })
    .map(|_| ())
}

/// The client ID of the App to sign in with, as the server names it. A
/// discovered server must still name the App that advertised it.
async fn client_id(transport: &dyn Transport, target: &Server) -> Result<String> {
    let server = target.url.as_str();
    let client_id = fetch_auth_info(transport, server).await?.client_id;
    match &target.app {
        Some(app) if *app != client_id => Err(fail(format!(
            "{server} now names a different GitHub App than the one that advertised it; patchula remote logout --server {server} forgets it"
        ))),
        _ => Ok(client_id),
    }
}

/// GitHub's device flow for the server's App.
async fn login(
    services: &Services,
    transport: &dyn Transport,
    target: &Server,
    announce: bool,
) -> Result<String> {
    let server = target.url.as_str();
    let client_id = client_id(transport, target).await?;
    let (_, device) = send_form(transport, DEVICE_CODE_URL, &[("client_id", &client_id)]).await?;
    if device["error"] == "device_flow_disabled" {
        return Err(disabled(server));
    }
    let (Some(device_code), Some(user_code), Some(uri)) = (
        device["device_code"].as_str(),
        device["user_code"].as_str(),
        device["verification_uri"].as_str(),
    ) else {
        return Err(fail("GitHub did not start the sign-in"));
    };
    let mut interval = device["interval"].as_u64().unwrap_or(5);
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(device["expires_in"].as_u64().unwrap_or(900));
    eprintln!("patchula: to sign in to {server}, open {uri} and enter {user_code}");
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if tokio::time::Instant::now() >= deadline {
            return Err(fail("the sign-in code expired; run the command again"));
        }
        let (_, value) = send_form(
            transport,
            ACCESS_TOKEN_URL,
            &[
                ("client_id", &client_id),
                ("device_code", device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
        )
        .await?;
        if let Some(login) = granted(&value, chrono::Utc::now().timestamp()) {
            store(services, server, login.clone())?;
            if announce {
                eprintln!("patchula: signed in to {server}");
            }
            return Ok(login.access_token);
        }
        match value["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval = value["interval"].as_u64().unwrap_or(interval + 5),
            Some("expired_token" | "token_expired") => {
                return Err(fail("the sign-in code expired; run the command again"));
            }
            Some("access_denied") => return Err(fail("the sign-in was cancelled")),
            Some("device_flow_disabled") => return Err(disabled(server)),
            _ => return Err(fail("GitHub refused the sign-in")),
        }
    }
}
fn disabled(server: &str) -> (u8, miette::Report) {
    fail(format!(
        "{server}'s GitHub App does not allow device sign-in; its operator can turn on \"Enable Device Flow\" in the App settings"
    ))
}

async fn send(
    transport: &dyn Transport,
    method: Method,
    url: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Result<(u16, Value)> {
    let url = Url::parse(url).map_err(|_| fail(format!("{url} is not a URL")))?;
    let mut request = reqwest::Request::new(method, url);
    let headers = request.headers_mut();
    headers.insert(
        header::ACCEPT,
        header::HeaderValue::from_static("application/json"),
    );
    if let Some(token) = token {
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| fail("the stored token is not valid"))?;
        auth.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, auth);
    }
    if let Some(body) = body {
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        *request.body_mut() = Some(body.to_string().into());
    }
    exchange(transport, request).await
}
async fn send_form(
    transport: &dyn Transport,
    url: &str,
    params: &[(&str, &str)],
) -> Result<(u16, Value)> {
    // A form body, so the refresh token never sits in a URL.
    let mut form = Url::parse("form:").expect("static URL");
    form.query_pairs_mut().extend_pairs(params);
    let url = Url::parse(url).expect("static GitHub URL");
    let mut request = reqwest::Request::new(Method::POST, url);
    let headers = request.headers_mut();
    headers.insert(
        header::ACCEPT,
        header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    *request.body_mut() = Some(form.query().unwrap_or_default().to_owned().into());
    exchange(transport, request).await
}
async fn exchange(transport: &dyn Transport, request: reqwest::Request) -> Result<(u16, Value)> {
    let host = request.url().host_str().unwrap_or_default().to_owned();
    let response = transport
        .send(request)
        .await
        .map_err(|_| fail(format!("cannot reach {host}")))?;
    let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    Ok((response.status.as_u16(), value))
}

#[cfg(test)]
mod tests;
