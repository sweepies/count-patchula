//! The read-only API behind a web dashboard: what the Count last saw of each
//! public repository he runs. It needs no sign-in, so it never shows a private
//! repository or one the settings no longer allow. The server records a
//! repository after each run that writes, and discovery keeps the list and
//! each repository's visibility current. A webhook payload or a run of a
//! recorded repository can make it private, never public, since either may
//! be older than the repository's last change: a webhook leads to a live
//! read of GitHub instead. A discovery listing or live read saying public
//! applies only when it started after the newest evidence of private
//! (`patchula_cache::repositories` states the rule).
use crate::reload::Reload;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use patchula_cache::{
    Cache,
    repositories::{Row, Run},
};
use patchula_engine::OpenPulls;
use patchula_github::{Client, model};
use patchula_report::{
    BranchStatus, LookupFailure, PackageFile, PullRequestAction, Report, Status,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone)]
pub(crate) struct Public {
    pub cache: Cache,
    pub settings: Reload,
}

pub(crate) fn routes(public: Public) -> Router {
    Router::new()
        .route("/api/v1/repositories", get(list))
        .route("/api/v1/repositories/{owner}/{repo}", get(show))
        // A dashboard on another origin reads this without credentials.
        .layer(axum::middleware::map_response(
            |mut response: Response| async {
                response.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_ORIGIN,
                    HeaderValue::from_static("*"),
                );
                response
            },
        ))
        .with_state(public)
}

/// What a run leaves of one repository. Branch diffs stay out: they can be
/// large, and the pull request shows them.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a> {
    repository: &'a str,
    ran_at: String,
    status: Status,
    reason: Option<&'a str>,
    warnings: &'a [patchula_report::Warning],
    lookup_failures: &'a [LookupFailure],
    default_branch: Option<&'a str>,
    commit: Option<&'a str>,
    package_files: &'a [PackageFile],
    branches: Vec<Branch<'a>>,
    /// null when GitHub would not list them.
    pull_requests: Option<Vec<PullRequest<'a>>>,
    dashboard: Option<u64>,
    merged: Vec<Merged>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Branch<'a> {
    branch: &'a str,
    status: BranchStatus,
    reason: Option<&'a str>,
    message: &'a str,
    base_commit: &'a str,
    commit: Option<&'a str>,
    lockfile_pending: bool,
    files: Vec<&'a str>,
}
/// One of the Count's open PRs as GitHub showed it after the run.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest<'a> {
    number: u64,
    url: Option<String>,
    branch: Option<String>,
    title: Option<String>,
    body: Option<String>,
    draft: bool,
    labels: Vec<String>,
    head_sha: Option<String>,
    base: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    /// GitHub computes these in the background, so either may be null.
    mergeable: Option<bool>,
    mergeable_state: Option<String>,
    auto_merge: bool,
    /// What the run did to the PR, when it acted on it.
    action: Option<Action<'a>>,
}
#[derive(Serialize)]
struct Action<'a> {
    status: patchula_report::PullRequestStatus,
    reason: Option<&'a str>,
}
/// The one repository field record() reads.
#[derive(Deserialize)]
struct RepoVisibility {
    private: Option<bool>,
}
impl<'a> PullRequest<'a> {
    fn new(pr: &model::PullRequest, actions: &[&'a PullRequestAction]) -> Self {
        Self {
            number: pr.number,
            url: Some(pr.html_url.clone()),
            branch: Some(pr.head.branch.clone()),
            title: Some(pr.title.clone()),
            body: pr.body.clone(),
            draft: pr.draft.unwrap_or(false),
            labels: pr.labels.iter().map(|label| label.name.clone()).collect(),
            head_sha: Some(pr.head.sha.clone()),
            base: Some(pr.base.branch.clone()),
            created_at: pr.created_at.clone(),
            updated_at: pr.updated_at.clone(),
            mergeable: pr.mergeable,
            mergeable_state: pr.mergeable_state.clone(),
            auto_merge: pr.auto_merge.is_some(),
            action: actions
                .iter()
                .find(|action| action.number == Some(pr.number))
                .map(|action| Action {
                    status: action.status,
                    reason: action.reason.as_deref(),
                }),
        }
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Merged {
    number: u64,
    title: Option<String>,
    url: Option<String>,
    merged_at: Option<String>,
}
/// The counts the repository list shows.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary<'a> {
    status: Status,
    reason: Option<&'a str>,
    default_branch: Option<&'a str>,
    dependencies: usize,
    updates: usize,
    pull_requests: Option<usize>,
    dashboard: Option<u64>,
}

/// Whether GitHub says a repository is in the run's installation.
pub(crate) type Member =
    dyn Fn(String) -> futures_util::future::BoxFuture<'static, bool> + Send + Sync;

/// `repo` without what lookups made with registry credentials found: how a
/// repository that is private when it runs is stored, so it never shows them
/// if it later becomes public. A public one shows them, as its dependency
/// dashboard does. Such a dependency keeps what the repository declares, but
/// loses its updates, the version its range resolved to, held-back releases,
/// lookup evidence, tag digests and image checks. Whether a lookup carried
/// credentials was recorded in its metadata as its requests were made.
pub(crate) fn withheld(repo: &patchula_report::Repository) -> patchula_report::Repository {
    let mut repo = repo.clone();
    // Warnings and lookup failures about a dependency found with
    // credentials can quote what the registry answered.
    let names: Vec<String> = repo
        .package_files
        .iter()
        .flat_map(|file| &file.dependencies)
        .filter(|dep| dep.metadata.as_ref().is_some_and(|meta| meta.credentialed))
        .flat_map(|dep| [dep.name.clone(), dep.package.clone()])
        .collect();
    repo.warnings.retain(|warning| {
        !names
            .iter()
            .any(|name| warning.message.contains(name.as_str()))
    });
    repo.lookup_failures
        .retain(|failure| !names.contains(&failure.package) && !names.contains(&failure.name));
    for dep in repo
        .package_files
        .iter_mut()
        .flat_map(|file| &mut file.dependencies)
    {
        let Some(meta) = dep.metadata.as_mut() else {
            continue;
        };
        if !meta.credentialed {
            continue;
        }
        // Rebuild the metadata field by field, every field named: a field a
        // credentialed lookup could have filled must be classified here —
        // kept as declared, or dropped — or this stops compiling.
        let patchula_report::DependencyMetadata {
            tag_digests: _,
            source,
            kinds,
            locations,
            via,
            held_back: _,
            stale: _,
            lookup: _,
            resolution: _,
            advisories: _,
            image: _,
            credentialed,
            deprecated,
        } = meta.clone();
        // Image advisories came from SBOMs read with the same credentials.
        *meta = patchula_report::DependencyMetadata {
            tag_digests: Default::default(),
            source,
            kinds,
            locations,
            // Read from the lockfile, not from a lookup.
            via,
            held_back: Vec::new(),
            stale: Default::default(),
            lookup: None,
            resolution: None,
            advisories: Vec::new(),
            image: None,
            credentialed,
            // Read from mise's own registry, which no credential reaches.
            deprecated,
        };
        dep.updates.clear();
        // The version a range resolves to came from the lookup too; every
        // field of the current declaration is classified the same way.
        let patchula_report::Current {
            value,
            version: _,
            digest,
        } = dep.current.clone();
        dep.current = patchula_report::Current {
            value,
            version: None,
            digest,
        };
    }
    repo
}

/// Most open PRs listed for one repository the run left no view of.
const PULL_PAGES: u32 = 10;
/// Repositories recorded at once, and each repository's pull request reads
/// in flight at once: the record only reads GitHub, so it fans out within
/// bounds.
const RECORD_FANOUT: usize = 4;

/// Records every repository in a run's report, for a run that started at
/// `started`. Its open PRs are the ones the run left (`open`); only a
/// repository the run left no view of lists them from GitHub. A repository
/// the run saw private (`visibility`) is recorded private without a read;
/// any other is read live, since it may have been made private during the
/// run, and one whose visibility cannot be read is recorded as private, so
/// it stays hidden. One the server has not listed yet is added if `member` confirms
/// it belongs to the installation, so a run before the first discovery
/// still shows.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record(
    cache: &Cache,
    client: &Client,
    bot: &str,
    installation: u64,
    report: &Report,
    open: &OpenPulls,
    visibility: &BTreeMap<String, bool>,
    started: DateTime<Utc>,
    member: &Member,
) {
    futures_util::stream::iter(&report.repositories)
        .for_each_concurrent(RECORD_FANOUT, |repo| {
            record_repository(
                cache,
                client,
                bot,
                installation,
                report.actions.as_ref(),
                repo,
                open.get(&repo.repository).map(Vec::as_slice),
                visibility.get(&repo.repository).copied(),
                started,
                member,
            )
        })
        .await;
}

/// Records one repository of a writing run's report.
#[allow(clippy::too_many_arguments)]
async fn record_repository(
    cache: &Cache,
    client: &Client,
    bot: &str,
    installation: u64,
    actions: Option<&patchula_report::Actions>,
    repo: &patchula_report::Repository,
    open: Option<&[model::PullRequest]>,
    private: Option<bool>,
    started: DateTime<Utc>,
    member: &Member,
) {
    let name = repo.repository.as_str();
    let private = match private {
        Some(true) => true,
        _ => match client.get(&format!("repos/{name}")).await {
            Ok(response) => serde_json::from_slice::<RepoVisibility>(&response.body)
                .ok()
                .and_then(|repo| repo.private)
                .unwrap_or(true),
            Err(_) => true,
        },
    };
    let pull_actions: Vec<_> = actions
        .map(|a| a.pull_requests.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|pr| pr.repository == name)
        .collect();
    let pulls = match open {
        Some(open) => Some(open.to_vec()),
        None => listed(client, bot, name).await,
    };
    let pull_requests: Option<Vec<_>> = pulls.map(|pulls| {
        newest_first(pulls)
            .iter()
            .map(|pr| PullRequest::new(pr, &pull_actions))
            .collect()
    });
    let branches = actions
        .map(|a| a.branches.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|b| b.repository == name)
        .map(|b| Branch {
            branch: &b.branch,
            status: b.status,
            reason: b.reason.as_deref(),
            message: &b.message,
            base_commit: &b.base_commit,
            commit: b.commit.as_deref(),
            lockfile_pending: b.lockfile_pending,
            files: b.files.iter().map(|f| f.path.as_str()).collect(),
        })
        .collect();
    let dashboard = patchula_update::dashboard::issue_number(cache, name).await;
    let merged = patchula_update::automerge::merged(cache, name, bot)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(repository = name, %error, "cannot read the auto-merge history");
            Vec::new()
        })
        .iter()
        .filter_map(|pr| {
            Some(Merged {
                number: pr.number?,
                title: pr.title.clone(),
                url: pr.html_url.clone(),
                // A merge the Count made himself has no recorded time.
                merged_at: pr
                    .merged_at
                    .clone()
                    .filter(|at| DateTime::parse_from_rfc3339(at).is_ok()),
            })
        })
        .collect();
    // A private repository's run is stored without what credentials
    // found, its warnings and lookup failures included.
    let withheld;
    let shown = if private {
        withheld = self::withheld(repo);
        &withheld
    } else {
        repo
    };
    let package_files = &shown.package_files;
    let dependencies = package_files.iter().flat_map(|f| &f.dependencies);
    let summary = Summary {
        status: repo.status,
        reason: repo.reason.as_deref(),
        default_branch: repo.default_branch.as_deref(),
        dependencies: dependencies.clone().count(),
        updates: dependencies.filter(|d| !d.updates.is_empty()).count(),
        pull_requests: pull_requests.as_ref().map(Vec::len),
        dashboard,
    };
    let snapshot = Snapshot {
        repository: name,
        ran_at: started.to_rfc3339(),
        status: repo.status,
        reason: repo.reason.as_deref(),
        warnings: &shown.warnings,
        lookup_failures: &shown.lookup_failures,
        default_branch: repo.default_branch.as_deref(),
        commit: repo.commit.as_deref(),
        package_files,
        branches,
        pull_requests,
        dashboard,
        merged,
    };
    let (Ok(summary), Ok(snapshot)) = (serde_json::to_vec(&summary), serde_json::to_vec(&snapshot))
    else {
        return;
    };
    let run = Run {
        installation,
        repo: name.to_owned(),
        private,
        ran_at: started.timestamp(),
        summary,
        snapshot,
    };
    let known = match cache.repository(name).await {
        Ok(row) => row.is_some_and(|row| row.installation == installation),
        Err(_) => false,
    };
    if !known
        && member(name.to_owned()).await
        && let Err(error) = cache
            .repositories_added(
                installation,
                vec![(name.to_owned(), private)],
                started.timestamp_millis(),
            )
            .await
    {
        tracing::warn!(target: "patchula_server", repository = name, error_kind = error.kind(),
            "cannot add the repository to the public API");
    }
    if let Err(error) = cache.repository_ran(run).await {
        tracing::warn!(target: "patchula_server", repository = name, error_kind = error.kind(),
            "cannot record the repository for the public API");
    }
}

/// Open PRs newest first, as GitHub lists them.
fn newest_first(mut pulls: Vec<model::PullRequest>) -> Vec<model::PullRequest> {
    pulls.sort_by_key(|pr| std::cmp::Reverse(pr.number));
    pulls
}

/// The Count's open PRs in `repo` as GitHub lists them, each read on its
/// own for its merge state: for a repository the run left no view of. None
/// when GitHub would not list them.
async fn listed(client: &Client, bot: &str, repo: &str) -> Option<Vec<model::PullRequest>> {
    let mut owned = Vec::new();
    for page in 1..=PULL_PAGES {
        let response = client
            .get(&format!(
                "repos/{repo}/pulls?state=open&per_page=100&page={page}"
            ))
            .await
            .ok()?;
        let pulls: Vec<Value> = serde_json::from_slice(&response.body).ok()?;
        let full = pulls.len() == 100;
        owned.extend(pulls.into_iter().filter_map(|pr| {
            let pull = model::PullRequest::deserialize(&pr).ok()?;
            patchula_update::pull_requests::owned_pr(&pull, bot, repo).then_some(pull)
        }));
        if !full {
            break;
        }
    }
    let owned = futures_util::stream::iter(owned)
        .map(|listed| async move {
            client
                .get(&format!("repos/{repo}/pulls/{}", listed.number))
                .await
                .ok()
                .and_then(|response| serde_json::from_slice(&response.body).ok())
                .unwrap_or(listed)
        })
        .buffered(RECORD_FANOUT)
        .collect::<Vec<_>>()
        .await;
    Some(owned)
}

/// Test builds' differential: the open PRs a run left must be what listing
/// and reading every PR right after it shows, field for field. `client`
/// sends uncounted reads. Returns each repository that differs, with both
/// views.
#[cfg(feature = "testing")]
pub(crate) async fn differences(
    client: &Client,
    bot: &str,
    report: &Report,
    open: &OpenPulls,
) -> Vec<String> {
    let mut found = Vec::new();
    for (repo, pulls) in open {
        let view = |pulls: Vec<model::PullRequest>| {
            serde_json::to_value(
                newest_first(pulls)
                    .iter()
                    .map(|pr| PullRequest::new(pr, &[]))
                    .collect::<Vec<_>>(),
            )
            .expect("serializable pull requests")
        };
        let run = view(pulls.clone());
        let listed = listed(client, bot, repo).await.map(view);
        if listed.as_ref() != Some(&run) {
            let actions = report.actions.as_ref().map(|actions| {
                let branches: Vec<_> = actions
                    .branches
                    .iter()
                    .filter(|b| &b.repository == repo)
                    .map(|b| format!("{} {}", b.branch, b.status))
                    .collect();
                let pulls: Vec<_> = actions
                    .pull_requests
                    .iter()
                    .filter(|p| &p.repository == repo)
                    .map(|p| format!("{} #{:?} {}", p.branch, p.number, p.status))
                    .collect();
                (branches, pulls)
            });
            found.push(format!(
                "{repo}: the run left {run}, a listing shows {}; the run's actions: {actions:?}",
                listed.unwrap_or(Value::Null)
            ));
        }
    }
    found
}

struct Reject(StatusCode, &'static str, &'static str);
impl IntoResponse for Reject {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(crate::remote::protocol::RejectBody {
                error_kind: self.1.into(),
                error: self.2.into(),
            }),
        )
            .into_response()
    }
}
fn unknown() -> Reject {
    Reject(
        StatusCode::NOT_FOUND,
        "unknown-repository",
        "this server shows no such public repository",
    )
}
fn unavailable() -> Reject {
    Reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "cache-unavailable",
        "the server cannot read its records right now",
    )
}

impl Public {
    fn enabled(&self) -> Result<patchula_config::settings::Settings, Reject> {
        let settings = self.settings.current();
        if !settings.server.public_api {
            return Err(Reject(
                StatusCode::NOT_FOUND,
                "disabled",
                "this server does not publish repository state",
            ));
        }
        Ok(settings)
    }
}
fn shown(row: &Row, settings: &patchula_config::settings::Settings) -> bool {
    !row.private && settings.allows(row.installation, &row.repo)
}
/// The fields every view of a repository starts with.
fn base(row: &Row) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    fields.insert("repository".into(), json!(row.repo));
    fields.insert(
        "ranAt".into(),
        json!(
            row.ran_at
                .and_then(|at| DateTime::from_timestamp(at, 0))
                .map(|at| at.to_rfc3339())
        ),
    );
    fields.insert(
        "queued".into(),
        match row
            .queued_at
            .and_then(DateTime::<Utc>::from_timestamp_millis)
        {
            Some(at) => json!({"at": at.to_rfc3339(), "running": row.running}),
            None => Value::Null,
        },
    );
    fields
}
fn merge(mut fields: serde_json::Map<String, Value>, json: Option<&[u8]>) -> Value {
    if let Some(Value::Object(stored)) = json.and_then(|j| serde_json::from_slice(j).ok()) {
        for (key, value) in stored {
            fields.entry(key).or_insert(value);
        }
    }
    Value::Object(fields)
}

async fn list(State(public): State<Public>) -> Result<Json<Value>, Reject> {
    let settings = public.enabled()?;
    let rows = public
        .cache
        .repositories()
        .await
        .map_err(|_| unavailable())?;
    let repositories: Vec<_> = rows
        .iter()
        .filter(|row| shown(row, &settings))
        .map(|row| merge(base(row), row.summary.as_deref()))
        .collect();
    Ok(Json(json!({"repositories": repositories})))
}

async fn show(
    State(public): State<Public>,
    Path((owner, repo)): Path<(String, String)>,
) -> Result<Json<Value>, Reject> {
    let settings = public.enabled()?;
    let name = format!("{owner}/{repo}").to_ascii_lowercase();
    let row = public
        .cache
        .repository(&name)
        .await
        .map_err(|_| unavailable())?
        .filter(|row| shown(row, &settings))
        .ok_or_else(unknown)?;
    Ok(Json(merge(base(&row), row.snapshot.as_deref())))
}

#[cfg(test)]
mod tests;
