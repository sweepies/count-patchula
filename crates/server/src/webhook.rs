//! Verify the raw, bounded body before any JSON decoding or delivery processing.
use crate::reload::Reload;
use axum::{
    Json,
    body::Bytes,
    extract::{Request, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures_util::future::BoxFuture;
use hmac::{Hmac, KeyInit, Mac};
use patchula_cache::{
    Cache,
    queue::{Priority, Work},
};
use patchula_config::settings::{Settings, Triggers};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub const BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The fields of a webhook payload the server reads, typed. Everything else
/// is ignored, and a missing field reads as `None`, the same as the key
/// being absent.
#[derive(Deserialize)]
pub(crate) struct Payload {
    pub action: Option<String>,
    pub installation: Option<Installation>,
    pub repository: Option<Repository>,
    pub sender: Option<Actor>,
    pub organization: Option<Actor>,
    pub issue: Option<Issue>,
    /// `None` too when the object is not a whole pull request: such a PR
    /// is never the Count's.
    #[serde(default, deserialize_with = "lenient")]
    pub pull_request: Option<patchula_github::model::PullRequest>,
    pub changes: Option<Changes>,
    pub check_suite: Option<Checks>,
    pub check_run: Option<Checks>,
    pub repositories: Option<Vec<Repository>>,
    pub repositories_added: Option<Vec<Repository>>,
    pub repositories_removed: Option<Vec<Repository>>,
    pub deleted: Option<bool>,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    /// The package of a `registry_package` event, which an App receives.
    #[serde(default, deserialize_with = "lenient")]
    pub registry_package: Option<Package>,
    /// The package of a `package` event, which a repository or organisation
    /// webhook receives.
    #[serde(default, deserialize_with = "lenient")]
    pub package: Option<Package>,
}
impl Payload {
    /// Whether the bot itself sent the event; logins compare without case.
    fn from(&self, bot: &str) -> bool {
        self.sender
            .as_ref()
            .and_then(|sender| sender.login.as_deref())
            .is_some_and(|login| login.eq_ignore_ascii_case(bot))
    }
    /// The event's installation, when the settings allow it.
    fn allowed_installation(&self, settings: &Settings) -> Option<u64> {
        self.installation
            .as_ref()
            .and_then(|installation| installation.id)
            .filter(|id| settings.installation_allowed(*id))
    }
    /// The repositories `event`'s `action` gives the App — a new
    /// installation's, or those added to one — or `None` when it gives none.
    /// An addition that lists no repositories gives an empty list.
    fn added(&self, event: &str, action: &str) -> Option<&[Repository]> {
        let repos = match (event, action) {
            ("installation", "created") => &self.repositories,
            ("installation_repositories", "added") => &self.repositories_added,
            _ => return None,
        };
        Some(repos.as_deref().unwrap_or(&[]))
    }
    /// The container image a publish `event` moved a tag of, as a
    /// dependency names it: `ghcr.io/<owner>/<package>`, in lower case. A
    /// version with no tag, such as one platform's manifest of an image
    /// index, changes nothing a tag's reader reads.
    fn published(&self, event: &str, action: &str) -> Option<String> {
        let package = match event {
            "registry_package" => &self.registry_package,
            "package" => &self.package,
            _ => return None,
        }
        .as_ref()?;
        let tagged = package
            .package_version
            .as_ref()
            .and_then(|version| version.container_metadata.as_ref())
            .and_then(|metadata| metadata.tag.as_ref())
            .and_then(|tag| tag.name.as_deref())
            .is_some_and(|tag| !tag.is_empty());
        let container = package
            .package_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("container"));
        let owner = package.owner.as_ref()?.login.as_deref()?;
        let name = package.name.as_deref()?;
        (matches!(action, "published" | "updated")
            && container
            && tagged
            && !owner.is_empty()
            && !name.is_empty())
        .then(|| format!("ghcr.io/{owner}/{name}").to_ascii_lowercase())
    }
}
/// A payload's object, or `None` when it does not decode: one this server
/// reads nothing from.
fn lenient<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Ok(Option::<Value>::deserialize(deserializer)?
        .and_then(|value| serde_json::from_value(value).ok()))
}
#[derive(Deserialize)]
pub(crate) struct Installation {
    pub id: Option<u64>,
}
#[derive(Deserialize)]
pub(crate) struct Actor {
    pub login: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct Repository {
    pub full_name: Option<String>,
    pub private: Option<bool>,
    pub id: Option<u64>,
    pub default_branch: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct Issue {
    pub body: Option<String>,
    pub user: Option<Actor>,
}
#[derive(Deserialize)]
pub(crate) struct Changes {
    pub body: Option<BodyChange>,
    pub repository: Option<RepositoryChange>,
    pub owner: Option<OwnerChange>,
}
#[derive(Deserialize)]
pub(crate) struct BodyChange {
    pub from: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct RepositoryChange {
    pub name: Option<NameChange>,
}
#[derive(Deserialize)]
pub(crate) struct OwnerChange {
    pub from: Option<OwnerFrom>,
}
#[derive(Deserialize)]
pub(crate) struct OwnerFrom {
    pub user: Option<Login>,
    pub organization: Option<Login>,
}
#[derive(Deserialize)]
pub(crate) struct Login {
    pub login: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct NameChange {
    pub from: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct Package {
    pub name: Option<String>,
    pub package_type: Option<String>,
    pub owner: Option<Actor>,
    pub package_version: Option<PackageVersion>,
}
#[derive(Deserialize)]
pub(crate) struct PackageVersion {
    pub container_metadata: Option<ContainerMetadata>,
}
#[derive(Deserialize)]
pub(crate) struct ContainerMetadata {
    pub tag: Option<ContainerTag>,
}
#[derive(Deserialize)]
pub(crate) struct ContainerTag {
    pub name: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct Checks {
    pub pull_requests: Option<Vec<CheckPull>>,
}
#[derive(Deserialize)]
pub(crate) struct CheckPull {
    pub number: Option<u64>,
    pub head: Option<CheckSide>,
    pub base: Option<CheckSide>,
}
#[derive(Deserialize)]
pub(crate) struct CheckSide {
    pub repo: Option<CheckRepo>,
}
#[derive(Deserialize)]
pub(crate) struct CheckRepo {
    pub full_name: Option<String>,
    pub id: Option<u64>,
}

#[derive(Clone)]
struct Failure {
    kind: &'static str,
    event: Option<String>,
    delivery: Option<String>,
    installation: Option<u64>,
    repository: Option<String>,
}
impl Failure {
    fn new(kind: &'static str) -> Self {
        Self {
            kind,
            event: None,
            delivery: None,
            installation: None,
            repository: None,
        }
    }
    fn delivery(mut self, event: &str, delivery: &str, payload: &Payload) -> Self {
        self.event = Some(event.into());
        self.delivery = Some(delivery.into());
        self.installation = payload.installation.as_ref().and_then(|i| i.id);
        self.repository = payload
            .repository
            .as_ref()
            .and_then(|repo| repo.full_name.as_deref())
            .filter(|repo| patchula_config::settings::valid_repo(repo))
            .map(str::to_owned);
        self
    }
    fn response(self, status: StatusCode) -> Response {
        let mut response = (status, Json(json!({"error_kind": self.kind}))).into_response();
        response.extensions_mut().insert(self);
        response
    }
}

/// Observe the final response, including framework routing/rejection paths that
/// never reach `receive`. Only allowlisted diagnostics cross this boundary.
pub(crate) async fn observe(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    let status = response.status();
    if status.is_success() {
        return response;
    }
    let failure = response
        .extensions()
        .get::<Failure>()
        .cloned()
        .unwrap_or_else(|| {
            Failure::new(match status {
                StatusCode::NOT_FOUND => "route-not-found",
                StatusCode::METHOD_NOT_ALLOWED => "method-not-allowed",
                StatusCode::INTERNAL_SERVER_ERROR => "internal-error",
                StatusCode::SERVICE_UNAVAILABLE => "not-ready",
                _ => "http-rejection",
            })
        });
    tracing::warn!(target: "patchula_server", status = status.as_u16(), error_kind = failure.kind,
        event = failure.event.as_deref(), delivery_id = failure.delivery.as_deref(),
        installation = failure.installation, repository = failure.repository.as_deref(),
        outcome = "rejected", "request rejected");
    let mut rejected = failure.response(status);
    if let Some(allow) = response.headers().get(axum::http::header::ALLOW) {
        rejected
            .headers_mut()
            .insert(axum::http::header::ALLOW, allow.clone());
    }
    rejected
}
#[derive(Clone)]
pub struct Webhook {
    pub cache: Cache,
    pub settings: Reload,
    pub bot_login: String,
    pub accepting: Arc<AtomicBool>,
    secret: Arc<Vec<u8>>,
    resolver: Option<Arc<crate::installations::Resolver>>,
    pub(crate) api: Option<crate::remote::Api>,
    acknowledger: Option<Arc<dyn Acknowledge>>,
    pub(crate) acknowledgements: Acknowledgements,
    visibility: Option<Arc<dyn ReadVisibility>>,
}
/// Reads a repository's visibility live, as its installation: the only
/// way a delivery leads to a repository becoming public.
pub(crate) trait ReadVisibility: Send + Sync + 'static {
    /// Whether `repo` is private now.
    fn private<'a>(
        &'a self,
        installation: u64,
        repo: &'a str,
        settings: &'a Settings,
    ) -> BoxFuture<'a, Result<bool, crate::runtime::Error>>;
}
/// Writes the server's acknowledgement of a ticked re-check box: the
/// rebasing banner, through the installation's own paced client.
pub(crate) trait Acknowledge: Send + Sync + 'static {
    fn acknowledge<'a>(
        &'a self,
        installation: u64,
        repo: &'a str,
        number: u64,
        settings: &'a Settings,
    ) -> BoxFuture<'a, ()>;
}
impl Webhook {
    pub fn new(cache: Cache, settings: Reload, bot_login: String, secret: Vec<u8>) -> Self {
        Self {
            cache,
            settings,
            bot_login,
            secret: Arc::new(secret),
            accepting: Arc::new(AtomicBool::new(true)),
            resolver: None,
            api: None,
            acknowledger: None,
            acknowledgements: Acknowledgements::default(),
            visibility: None,
        }
    }
    pub(crate) fn with_visibility(mut self, visibility: Arc<dyn ReadVisibility>) -> Self {
        self.visibility = Some(visibility);
        self
    }
    pub(crate) fn with_acknowledger(mut self, acknowledger: Arc<dyn Acknowledge>) -> Self {
        self.acknowledger = Some(acknowledger);
        self
    }
    pub(crate) fn with_api(mut self, api: crate::remote::Api) -> Self {
        self.api = Some(api);
        self
    }
    pub fn with_app(mut self, app: Arc<patchula_github::app::App>) -> Self {
        self.resolver = Some(Arc::new(crate::installations::Resolver::new(
            app,
            self.cache.clone(),
        )));
        self
    }
}
pub fn verify(secret: &[u8], signature: &str, body: &[u8]) -> bool {
    let Some(hex) = signature.strip_prefix("sha256=").filter(|s| s.len() == 64) else {
        return false;
    };
    let mut expected = [0u8; 32];
    for (index, pair) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        };
        let (Some(hi), Some(lo)) = (digit(pair[0]), digit(pair[1])) else {
            return false;
        };
        expected[index] = (hi << 4) | lo;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}
fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}
pub async fn receive(
    State(state): State<Webhook>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(error) => {
            return Failure::new(if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                "body-too-large"
            } else {
                "body-read-failed"
            })
            .response(error.status());
        }
    };
    if !state.accepting.load(Ordering::Acquire) {
        return Failure::new("draining").response(StatusCode::SERVICE_UNAVAILABLE);
    }
    if !header(&headers, "x-hub-signature-256")
        .is_some_and(|signature| verify(&state.secret, signature, &body))
    {
        return Failure::new("bad-signature").response(StatusCode::UNAUTHORIZED);
    }
    let Some(delivery) = header(&headers, "x-github-delivery").filter(|s| {
        !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) else {
        return Failure::new("invalid-delivery-id").response(StatusCode::BAD_REQUEST);
    };
    let Some(event) = header(&headers, "x-github-event").filter(|s| metadata_word(s)) else {
        return Failure::new("invalid-event").response(StatusCode::BAD_REQUEST);
    };
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return Failure::new("invalid-json").response(StatusCode::BAD_REQUEST);
    };
    if !value.is_object() {
        return Failure::new("invalid-payload").response(StatusCode::BAD_REQUEST);
    }
    let Ok(mut payload) = serde_json::from_value::<Payload>(value) else {
        return Failure::new("invalid-payload").response(StatusCode::BAD_REQUEST);
    };
    if event == "ping" {
        log_delivery(event, delivery, &payload, "accepted", "ping", None);
        return StatusCode::OK.into_response();
    }
    let mut resolution = None;
    if payload.installation.is_none() && !payload.from(&state.bot_login) {
        let resolved = match &state.resolver {
            Some(resolver) => resolver.resolve(&payload).await,
            None => Ok(None),
        };
        match resolved {
            Ok(Some(id)) => {
                payload.installation = Some(Installation { id: Some(id) });
                resolution = Some("installation-resolved");
            }
            Ok(None) => resolution = Some("installation-not-found"),
            Err(kind) => {
                return Failure::new(kind)
                    .delivery(event, delivery, &payload)
                    .response(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
    }
    let settings = state.settings.current();
    let (work, reason) = match classify(event, &payload, &settings, &state.bot_login) {
        Ok(Triggered::Work(work)) => {
            let reason = if resolution.is_some() {
                "installation-resolved"
            } else if work.iter().any(|w| w.repo.is_empty()) {
                "installation discovery"
            } else {
                "repository trigger"
            };
            (work, reason)
        }
        Ok(Triggered::Published(package)) => {
            match readers(&state.cache, package, &settings).await {
                Ok(work) if work.is_empty() => (work, "no repository reads the package"),
                Ok(work) if resolution.is_some() => (work, "installation-resolved"),
                Ok(work) => (work, "package published"),
                Err(error) => {
                    return Failure::new(error.kind())
                        .delivery(event, delivery, &payload)
                        .response(StatusCode::SERVICE_UNAVAILABLE);
                }
            }
        }
        Err(_) if resolution == Some("installation-not-found") => {
            (Vec::new(), "installation-not-found")
        }
        Err(reason) => (Vec::new(), reason),
    };
    let unread = match track(&state.cache, event, &payload, &settings).await {
        Ok(unread) => unread,
        Err(error) => {
            return Failure::new(error.kind())
                .delivery(event, delivery, &payload)
                .response(StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    let enqueued = !work.is_empty();
    // A pull request edit enqueues one repository's work, which names the
    // installation and repository an acknowledgement writes to.
    let work_target = match work.as_slice() {
        [one] if !one.repo.is_empty() => Some((one.installation, one.repo.clone())),
        _ => None,
    };
    let result = state
        .cache
        .enqueue(
            Some(delivery.into()),
            work,
            patchula_cache::clock::unix_ms(),
            settings.server.coalescing_ms as i64,
        )
        .await;
    let outcome = match result {
        Ok(false) => "duplicate delivery ignored",
        Ok(true) if enqueued => "accepted/enqueued",
        Ok(true) => "accepted/ignored",
        Err(error) => {
            return Failure::new(error.kind())
                .delivery(event, delivery, &payload)
                .response(StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    log_delivery(event, delivery, &payload, outcome, reason, resolution);
    if let Some((installation, repos)) = unread
        && let Some(visibility) = state.visibility.clone()
    {
        // The repositories stay private until the read, which runs after
        // the answer so it never holds up GitHub's ten-second delivery
        // timeout.
        let (cache, settings) = (state.cache.clone(), settings.clone());
        state
            .acknowledgements
            .spawn(async move {
                for repo in repos {
                    read_visibility(&cache, visibility.as_ref(), installation, &repo, &settings)
                        .await;
                }
            })
            .await;
    }
    if outcome == "accepted/enqueued"
        && let Some(acknowledger) = state.acknowledger.clone()
        && let Some((installation, repo, number)) = recheck_tick(event, &payload, &work_target)
    {
        // The delivery is answered now; the banner follows on its own
        // task, which shutdown drains.
        state
            .acknowledgements
            .spawn(async move {
                acknowledger
                    .acknowledge(installation, &repo, number, &settings)
                    .await;
            })
            .await;
    }
    StatusCode::ACCEPTED.into_response()
}
/// The work a publish of `package` starts: a run of each repository the
/// settings allow whose last settled run read the package, which reads its
/// catalog live. They run after what people asked for and before the sweep.
async fn readers(
    cache: &Cache,
    package: String,
    settings: &Settings,
) -> patchula_cache::Result<Vec<Work>> {
    let readers = cache
        .published(package, patchula_cache::clock::unix_ms())
        .await?;
    Ok(readers
        .into_iter()
        .filter(|(installation, repo)| settings.allows(*installation, repo))
        .map(|(installation, repo)| Work {
            priority: Priority::Check,
            ..Work::repository(installation, repo)
        })
        .collect())
}
/// The acknowledgement tasks in flight. Finished ones are reaped as new
/// ones start; shutdown waits a bounded time for the rest, then aborts and
/// joins them, so none outlives the server. The set stays behind its lock
/// while it drains, so a drain cut short leaves every task for the next
/// one to abort.
#[derive(Clone, Default)]
pub(crate) struct Acknowledgements(Arc<tokio::sync::Mutex<tokio::task::JoinSet<()>>>);
impl Acknowledgements {
    pub(crate) async fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut tasks = self.0.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task);
    }
    /// Waits up to `bound` for the tasks in flight, then aborts and joins
    /// the rest.
    pub(crate) async fn drain(&self, bound: std::time::Duration) {
        let mut tasks = self.0.lock().await;
        let finished =
            tokio::time::timeout(bound, async { while tasks.join_next().await.is_some() {} })
                .await
                .is_ok();
        if !finished {
            tracing::warn!(target: "patchula_server", "shutdown deadline left re-check acknowledgements running; aborting them");
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        }
    }
}
/// The PR whose re-check box this delivery newly ticked, with the
/// installation and repository its enqueued work names: the tick the
/// server acknowledges as it arrives. Ownership was settled when the
/// delivery was classified; a closed PR, or one already showing the
/// banner, needs no acknowledgement and costs no read.
fn recheck_tick(
    event: &str,
    payload: &Payload,
    target: &Option<(u64, String)>,
) -> Option<(u64, String, u64)> {
    let (installation, repo) = target.clone()?;
    let pr = payload.pull_request.as_ref()?;
    let before = payload.changes.as_ref()?.body.as_ref()?.from.as_deref()?;
    (event == "pull_request"
        && payload.action.as_deref() == Some("edited")
        && patchula_update::pull_requests::acknowledgeable(before, pr))
    .then_some((installation, repo, pr.number))
}
/// Keeps the repositories behind the public API current, whether or not the
/// delivery starts a batch: installations add and remove them, and every
/// repository payload carries the repository's visibility. A payload can
/// make a repository private but never public, since GitHub may send it
/// late or out of order; returns the installation and the repositories it
/// says are public that are stored private, which only a live read makes
/// public.
async fn track(
    cache: &Cache,
    event: &str,
    payload: &Payload,
    settings: &Settings,
) -> patchula_cache::Result<Option<(u64, Vec<String>)>> {
    let Some(id) = payload.allowed_installation(settings) else {
        return Ok(None);
    };
    let mut unread = Vec::new();
    let name = |repo: &Repository| repo.full_name.as_deref().map(str::to_ascii_lowercase);
    let action = payload.action.as_deref().unwrap_or("");
    let listed = |repos: &[Repository]| -> Vec<(String, bool)> {
        repos
            .iter()
            // Unknown visibility counts as private, which the public API hides.
            .filter_map(|repo| Some((name(repo)?, repo.private.unwrap_or(true))))
            .filter(|(repo, _)| settings.allows(id, repo))
            .collect()
    };
    let repository = payload.repository.as_ref();
    if let Some(added) = payload.added(event, action) {
        unread.extend(cache.repositories_delivered(id, listed(added)).await?);
    }
    match (event, action) {
        ("installation_repositories", "removed") => {
            let removed = payload
                .repositories_removed
                .iter()
                .flatten()
                .filter_map(name)
                .collect();
            cache.repositories_removed(removed).await?
        }
        // The payload names the repository as it is now, and the old name
        // too: a rename gives the old repository name, a transfer the old
        // owner. The old row goes at once, so a private repository's record
        // is never left public under the name it had.
        ("repository", action @ ("renamed" | "transferred")) => {
            let changes = payload.changes.as_ref();
            let old = repository.and_then(name).and_then(|repo| {
                let (owner, short) = repo.split_once('/')?;
                let old = if action == "renamed" {
                    let from = changes?
                        .repository
                        .as_ref()?
                        .name
                        .as_ref()?
                        .from
                        .as_deref()?;
                    // A change of case only is the same repository.
                    (!short.eq_ignore_ascii_case(from)).then(|| format!("{owner}/{from}"))?
                } else {
                    let from = changes?.owner.as_ref()?.from.as_ref()?;
                    let login = from
                        .organization
                        .as_ref()
                        .or(from.user.as_ref())?
                        .login
                        .as_deref()?;
                    (!owner.eq_ignore_ascii_case(login)).then(|| format!("{login}/{short}"))?
                };
                Some(old)
            });
            if let Some(old) = old {
                cache
                    .repositories_removed(vec![old.to_ascii_lowercase()])
                    .await?;
            }
            if let Some(repo) = repository
                .and_then(name)
                .filter(|repo| settings.allows(id, repo))
            {
                let private = payload
                    .repository
                    .as_ref()
                    .and_then(|repo| repo.private)
                    .unwrap_or(true);
                unread.extend(
                    cache
                        .repositories_delivered(id, vec![(repo, private)])
                        .await?,
                );
            }
        }
        _ => {}
    }
    if let (Some(repo), Some(private)) = (
        repository
            .and_then(name)
            .filter(|repo| settings.allows(id, repo)),
        repository.and_then(|repo| repo.private),
    ) && cache.repository_delivered(id, &repo, private).await?
    {
        unread.push(repo);
    }
    unread.sort();
    unread.dedup();
    Ok((!unread.is_empty()).then_some((id, unread)))
}
/// Stores `repo`'s visibility as a live read finds it, in one write that
/// carries when the read started: private evidence newer than that, such as
/// a delivery that lands while the read runs, keeps the repository private.
/// A failed read writes nothing, so it stays private.
async fn read_visibility(
    cache: &Cache,
    visibility: &dyn ReadVisibility,
    installation: u64,
    repo: &str,
    settings: &Settings,
) {
    let observed_at = patchula_cache::repositories::now_ms();
    match visibility.private(installation, repo, settings).await {
        Err(error) => {
            tracing::warn!(target: "patchula_server", installation, repository = repo, %error,
                "cannot read the repository's visibility; it stays private until the next discovery")
        }
        Ok(private) => match cache
            .repository_visibility(repo, private, observed_at)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(target: "patchula_server", installation, repository = repo,
                    "the repository was made private after its visibility read started; it stays private")
            }
            Err(error) => {
                tracing::warn!(target: "patchula_server", installation, repository = repo, error_kind = error.kind(),
                    "cannot store the repository's visibility")
            }
        },
    }
}
fn log_delivery(
    event: &str,
    delivery: &str,
    payload: &Payload,
    outcome: &str,
    reason: &str,
    resolution: Option<&str>,
) {
    tracing::info!(target: "patchula_server", event, action = payload.action.as_deref().filter(|s| metadata_word(s)).unwrap_or(""), delivery_id = delivery, installation = payload.installation.as_ref().and_then(|i| i.id), repository = payload.repository.as_ref().and_then(|repo| repo.full_name.as_deref()).filter(|s| patchula_config::settings::valid_repo(s)), outcome, reason, installation_resolution = resolution, "webhook received");
}
fn metadata_word(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
/// The configured switch a delivery's event and action answer to.
/// `classify` answers every delivery through this table, so the work it
/// enqueues and the reason it ignores a delivery follow the same switch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Push,
    Dashboard,
    PullRequestEdited,
    PullRequestClosed,
    Installation,
    Checks,
    Packages,
}

impl Trigger {
    /// The switch `event`/`action` belongs to, or `None` for a delivery no
    /// trigger claims. The mapping is deliberately coarse: `classify` still
    /// checks the finer conditions — a completed check, an edited issue, an
    /// owned pull request — before it enqueues work.
    fn of(event: &str, action: &str) -> Option<Self> {
        Some(match (event, action) {
            ("push", _) => Self::Push,
            ("issues", _) => Self::Dashboard,
            ("pull_request", "closed") => Self::PullRequestClosed,
            ("pull_request", _) => Self::PullRequestEdited,
            ("installation", _) | ("installation_repositories", _) => Self::Installation,
            ("check_suite", _) | ("check_run", _) => Self::Checks,
            ("registry_package", _) | ("package", _) => Self::Packages,
            _ => return None,
        })
    }

    fn enabled(self, triggers: &Triggers) -> bool {
        match self {
            Self::Push => triggers.push,
            Self::Dashboard => triggers.dashboard,
            Self::PullRequestEdited => triggers.pull_request_edited,
            Self::PullRequestClosed => triggers.pull_request_closed,
            Self::Installation => triggers.installation,
            Self::Checks => triggers.checks,
            Self::Packages => triggers.packages,
        }
    }
}

/// What a delivery starts.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Triggered {
    /// Work for the repositories the delivery names, never empty.
    Work(Vec<Work>),
    /// A container image was published: the repositories that read it run
    /// ([`readers`]).
    Published(String),
}

/// What a delivery starts, or why it starts nothing.
/// GitHub names whoever pushed the commit as the sender of its check suites,
/// so completed checks on the Count's own branches arrive as his own events
/// and are the one kind of those he acts on.
/// The gates run in a fixed order — the bot's own delivery, the
/// installation allowlist, the trigger, the repository allowlist — and the
/// first that fails names the reason. A published package passes the
/// repository allowlist later, once for each repository that reads it: the
/// repository it was published from is not the one that runs.
pub(crate) fn classify(
    event: &str,
    payload: &Payload,
    settings: &Settings,
    bot: &str,
) -> Result<Triggered, &'static str> {
    const UNRELATED: &str = "unrelated event or action";
    const NOT_ALLOWLISTED: &str = "not allowlisted";
    let action = payload.action.as_deref().unwrap_or("");
    let trigger = Trigger::of(event, action);
    if payload.from(bot) && trigger != Some(Trigger::Checks) {
        return Err("own-bot ignored");
    }
    let Some(id) = payload.allowed_installation(settings) else {
        return Err(NOT_ALLOWLISTED);
    };
    let Some(trigger) = trigger else {
        return Err(UNRELATED);
    };
    if !trigger.enabled(&settings.server.triggers) {
        return Err("trigger disabled");
    }
    if trigger == Trigger::Installation {
        let Some(repos) = payload.added(event, action) else {
            return Err(UNRELATED);
        };
        if repos.is_empty() {
            // Discovery is durable too; repository enumeration runs in the worker.
            return Ok(Triggered::Work(vec![Work::repository(id, String::new())]));
        }
        let work: Vec<_> = repos
            .iter()
            .filter_map(|r| r.full_name.as_deref())
            .filter(|repo| settings.allows(id, repo))
            .map(|repo| Work::repository(id, repo.to_ascii_lowercase()))
            .collect();
        return if work.is_empty() {
            Err(NOT_ALLOWLISTED)
        } else {
            Ok(Triggered::Work(work))
        };
    }
    if trigger == Trigger::Packages {
        return payload
            .published(event, action)
            .map(Triggered::Published)
            .ok_or(UNRELATED);
    }
    let repository = payload.repository.as_ref();
    let Some(repo) = repository
        .and_then(|repo| repo.full_name.as_deref())
        .filter(|repo| settings.allows(id, repo))
    else {
        return Err(NOT_ALLOWLISTED);
    };
    if trigger == Trigger::Checks {
        if action != "completed" {
            return Err(UNRELATED);
        }
        let checks = if event == "check_suite" {
            &payload.check_suite
        } else {
            &payload.check_run
        };
        // Abbreviated GitHub check records omit author/body and may use a custom
        // configured branch prefix. Persist candidates; ownership is checked by
        // the worker without delaying the delivery response.
        let same = |side: Option<&CheckSide>| {
            side.and_then(|side| side.repo.as_ref())
                .is_some_and(|side| {
                    side.full_name
                        .as_deref()
                        .is_some_and(|r| patchula_update::pull_requests::same_repository(r, repo))
                        || (side.id.is_some() && side.id == repository.and_then(|repo| repo.id))
                })
        };
        let checks = checks
            .as_ref()
            .and_then(|checks| checks.pull_requests.as_deref())
            .unwrap_or(&[])
            .iter()
            .filter(|pr| same(pr.head.as_ref()) && same(pr.base.as_ref()))
            .filter_map(|pr| pr.number.filter(|number| *number > 0))
            .collect::<std::collections::BTreeSet<_>>();
        return if checks.is_empty() {
            Err(UNRELATED)
        } else {
            Ok(Triggered::Work(vec![Work {
                installation: id,
                repo: repo.to_ascii_lowercase(),
                check_prs: Some(checks),
                priority: Priority::Check,
            }]))
        };
    }
    let before = payload
        .changes
        .as_ref()
        .and_then(|changes| changes.body.as_ref())
        .and_then(|body| body.from.as_deref());
    let issue = payload.issue.as_ref();
    let pr = payload.pull_request.as_ref();
    let owned = pr.is_some_and(|pr| patchula_update::pull_requests::owned_pr(pr, bot, repo));
    let fires = match trigger {
        Trigger::Push => {
            let branch = repository.and_then(|repo| repo.default_branch.as_deref());
            !payload.deleted.unwrap_or(false)
                && branch.is_some_and(|b| {
                    payload.reference.as_deref() == Some(format!("refs/heads/{b}").as_str())
                })
        }
        Trigger::Dashboard => {
            let after = issue.and_then(|issue| issue.body.as_deref()).unwrap_or("");
            action == "edited"
                && issue
                    .and_then(|issue| issue.user.as_ref())
                    .and_then(|user| user.login.as_deref())
                    .is_some_and(|login| login.eq_ignore_ascii_case(bot))
                && patchula_update::markers::dashboard(after)
                && before.is_some_and(|before| {
                    patchula_update::dashboard::Controls::checkbox_edited(before, after)
                })
        }
        Trigger::PullRequestClosed => owned && action == "closed",
        Trigger::PullRequestEdited => {
            owned
                && action == "edited"
                && before.is_some_and(|before| {
                    patchula_update::pull_requests::controls_edited(
                        before,
                        pr.and_then(|pr| pr.body.as_deref()).unwrap_or(""),
                    )
                })
        }
        // Answered above.
        Trigger::Installation | Trigger::Checks | Trigger::Packages => false,
    };
    if fires {
        Ok(Triggered::Work(vec![Work::person(
            id,
            repo.to_ascii_lowercase(),
        )]))
    } else {
        Err(UNRELATED)
    }
}
