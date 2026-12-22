//! The `lockfile` update: a refresh plan over the lockfiles the enabled
//! ecosystems claim, run once a day or in the repository's own windows.
use crate::error::{Error, PlanError};
use crate::{Hold, Plan, Planning, branch_name};
use chrono::{DateTime, Utc};
use patchula_cache::State;
use patchula_lockfiles::{Ecosystem, directory, refresh_jobs};
use patchula_manager::hash;
use patchula_report::{BranchAction, BranchStatus, FileAction, Repository};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What one lockfile refresh plan needs beyond its jobs.
#[derive(Debug, Default)]
pub(crate) struct Upkeep {
    /// The day of the refresh the plan's PR carries: a PR its owner closed
    /// stays closed until the next one.
    pub period: String,
    /// Whether the Count merges the PR once its checks pass.
    pub merge: bool,
    pub labels: BTreeSet<String>,
    /// The base branch's blob at each file beside a refreshed lockfile.
    pub blobs: BTreeMap<String, String>,
}
impl Upkeep {
    /// Whether the base branch still holds what `files` were written over.
    pub fn at_base(&self, files: &[FileAction]) -> bool {
        files
            .iter()
            .all(|file| self.blobs.get(&file.path) == Some(&file.blob_sha))
    }
}

/// The `lockfile` update: one plan that refreshes every lockfile the rules
/// leave active. It runs when each of its windows opened since `last`, the
/// last refresh, and at most once a day. In between, the plan stands only for
/// its PR, when its branch is among the `open` ones, so ordinary runs keep,
/// merge or rebuild that one, and for a refusal, so its reason stays reported.
pub fn maintenance(
    repository: &Repository,
    planning: &Planning<'_>,
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    last: Option<&LastRefresh>,
    open: &BTreeSet<String>,
) -> Result<Option<Plan>, PlanError> {
    let evaluator = &planning.evaluator;
    let config = evaluator.config();
    let dependencies = planning.dependencies;
    let mut jobs = Vec::new();
    let mut policies = Vec::new();
    let mut wait_error = None;
    for (mut job, locks) in refresh_jobs(config, &planning.snapshot.paths) {
        let policy = evaluator.lockfile_policy(|select| locks.selected(select));
        if !policy.active {
            continue;
        }
        // `mise lock` relocks every tool, so each mise job names the tools
        // whose lookups failed closed, as an update's job does, for the run
        // to leave them as locked.
        if job.ecosystem == Ecosystem::Mise {
            job.redirected = dependencies
                .iter()
                .filter(|dep| dep.registry.is_some())
                .filter(|dep| patchula_lockfiles::mise_locks(dep).contains(&job.mise_lock()))
                .map(|dep| dep.name.clone())
                .collect();
        }
        // The job moves packages no update names, so it waits the strictest
        // wait the rules give the repository's dependencies in its
        // ecosystem. A rule error holds the plan with the error, so no tool
        // relocks under a wait of 0.
        if patchula_lockfiles::waits(job.ecosystem) {
            let deps = dependencies
                .iter()
                .copied()
                .filter(|dep| patchula_lockfiles::ecosystem(dep.manager) == Some(job.ecosystem));
            match evaluator.lockfile_wait_hours(deps) {
                Ok(wait) => job.wait_hours = wait.unwrap_or(0).max(policy.wait_hours),
                Err(error) => wait_error = Some(error),
            }
        }
        jobs.push(job);
        policies.push(policy);
    }
    let Some(first) = policies.first() else {
        return Ok(None);
    };
    let refreshed = last.and_then(LastRefresh::at);
    let due = refreshed.is_none_or(|last| last.date_naive() != now.date_naive())
        && policies.iter().all(|policy| {
            if policy.windows.is_empty() {
                true
            } else {
                patchula_config::due(&policy.windows, refreshed.or(since), now)
            }
        });
    let branch = branch_name(&config.prs.branch, crate::plan::MAINTENANCE_LABEL)?;
    let open = open.contains(&branch);
    let refusal = match last.map(|last| &last.outcome) {
        _ if due => None,
        // Without a plan, a PR the base branch caught up with closes as
        // obsolete.
        Some(Outcome::Current) => return Ok(None),
        _ if open => None,
        Some(Outcome::Refused(reason)) => Some(reason.clone()),
        Some(Outcome::Published) | None => return Ok(None),
    };
    let period = if due { now } else { refreshed.unwrap_or(now) };
    let fingerprint = hash(
        serde_json::to_string(&(&jobs, &config.lockfiles))
            .unwrap()
            .as_bytes(),
    );
    let snapshot = planning.snapshot;
    let blobs = snapshot
        .files
        .iter()
        .map(|(path, file)| (path, &file.sha))
        .chain(snapshot.blobs.iter().map(|(path, blob)| (path, &blob.sha)))
        .filter(|(path, _)| jobs.iter().any(|job| job.directory == directory(path)))
        .map(|(path, sha)| (path.clone(), sha.clone()))
        .collect();
    let mut plan = Plan::maintenance(
        BranchAction {
            repository: repository.repository.clone(),
            branch,
            base_commit: repository
                .commit
                .clone()
                .ok_or(PlanError::MissingExtractionCommit)?,
            status: BranchStatus::Planned,
            reason: None,
            message: format!("{} lock file maintenance", first.commit_prefix),
            previous_commit: None,
            commit: None,
            verified: None,
            lockfile_pending: false,
            files: Vec::new(),
        },
        jobs,
        fingerprint,
        Upkeep {
            period: period.date_naive().to_string(),
            merge: policies.iter().all(|policy| policy.merge),
            labels: policies
                .iter()
                .flat_map(|policy| policy.labels.iter().cloned())
                .collect(),
            blobs,
        },
    );
    if let Some(error) = wait_error {
        plan.hold(Hold::Blocked(error));
    }
    if let Some(reason) = refusal {
        plan.hold(Hold::Refused(reason));
    }
    if due && open {
        // A receipt proves the PR holds the last refresh, not this one.
        plan.request_retry();
    }
    Ok(Some(plan))
}

/// When a refresh of `repository`'s lockfiles can next run: the first window
/// to open after `now`, or the next day without one. `None` when it has no
/// lockfile to refresh.
pub fn next_refresh(planning: &Planning<'_>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let evaluator = &planning.evaluator;
    refresh_jobs(evaluator.config(), &planning.snapshot.paths)
        .values()
        .map(|locks| evaluator.lockfile_policy(|select| locks.selected(select)))
        .filter(|policy| policy.active)
        .filter_map(|policy| {
            if policy.windows.is_empty() {
                let tomorrow = now.date_naive().succ_opt()?;
                return Some(tomorrow.and_time(chrono::NaiveTime::MIN).and_utc());
            }
            policy
                .windows
                .iter()
                .filter_map(|window| patchula_config::window_after(window, now))
                .min()
        })
        .min()
}

/// The last refresh of a repository's lockfiles that came to an answer.
#[derive(Serialize, Deserialize)]
pub struct LastRefresh {
    at: i64,
    outcome: Outcome,
}
#[derive(Serialize, Deserialize)]
enum Outcome {
    /// Its PR holds what it changed.
    Published,
    /// It changed nothing.
    Current,
    /// It was refused, as when a release was inside its wait.
    Refused(String),
}
impl LastRefresh {
    pub fn at(&self) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(self.at, 0)
    }
}
impl State for LastRefresh {
    const NAMESPACE: &'static str = "last-refresh";
    const VERSION: u32 = 1;
    type Scope = patchula_cache::RepositoryScope;
}
/// The scope [`LastRefresh`] is kept under.
pub fn refresh_scope(repo: &str) -> patchula_cache::RepositoryScope {
    crate::repository_scope(repo)
}
/// Record the refresh a run came to an answer on. One restored from its
/// receipt is an earlier run's.
pub async fn record_refresh(
    cache: &patchula_cache::Cache,
    plans: &[Plan],
    actions: &[patchula_report::PullRequestAction],
    now: DateTime<Utc>,
) -> Result<(), Error> {
    for plan in plans
        .iter()
        .filter(|p| p.is_maintenance() && p.restored_pr().is_none())
    {
        let published = || {
            plan.lockfiles_ready()
                && actions.iter().any(|a| {
                    a.branch == plan.action().branch && crate::pull_requests::pr_published(a.status)
                })
        };
        let outcome = if let Some(reason) = plan.refusal() {
            Outcome::Refused(reason.to_owned())
        } else if plan.held(&Hold::LockfilesCurrent) {
            Outcome::Current
        } else if published() {
            Outcome::Published
        } else {
            continue;
        };
        let last = LastRefresh {
            at: now.timestamp(),
            outcome,
        };
        cache
            .set_state(&refresh_scope(&plan.action().repository), &last)
            .await?;
    }
    Ok(())
}
