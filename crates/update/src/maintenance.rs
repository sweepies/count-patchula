//! The `lockfile` update: a refresh plan over the lockfiles the enabled
//! ecosystems claim, run once a day or in the repository's own windows, and
//! a plan that creates the ones its projects lack.
use crate::error::{Error, PlanError};
use crate::{Hold, Plan, Planning, branch_name};
use chrono::{DateTime, Utc};
use patchula_cache::State;
use patchula_config::Policy;
use patchula_lockfiles::{Ecosystem, Job, Locks, create_jobs, refresh_jobs};
use patchula_manager::hash;
use patchula_report::{BranchAction, BranchStatus, FileAction, Repository};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// What a lockfile-maintenance plan does.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Task {
    /// Refresh the committed lockfiles. `period` is the day of the refresh
    /// the plan's PR carries: a PR its owner closed stays closed until the
    /// next one.
    Refresh { period: String },
    /// Create the missing ones.
    Create,
}
impl Default for Task {
    fn default() -> Self {
        Self::Refresh {
            period: String::new(),
        }
    }
}
impl Task {
    /// The label of the plan's branch.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Refresh { .. } => crate::plan::MAINTENANCE_LABEL,
            Self::Create => crate::plan::CREATION_LABEL,
        }
    }
}
/// What one lockfile-maintenance plan needs beyond its jobs.
#[derive(Debug, Default)]
pub(crate) struct Upkeep {
    pub task: Task,
    /// Whether the Count merges the PR once its checks pass.
    pub merge: bool,
    pub labels: BTreeSet<String>,
    /// The base branch's blob at each path, once [`Plan::read_base`] gave
    /// them.
    pub base: Option<HashMap<String, String>>,
}
impl Upkeep {
    /// Whether the base branch still holds what `files` were written over.
    pub fn at_base(&self, files: &[FileAction]) -> bool {
        self.base.as_ref().is_some_and(|base| {
            files.iter().all(|file| {
                // An added file has no blob to be written over.
                base.get(&file.path).map_or("", String::as_str) == file.blob_sha
            })
        })
    }
}

/// The jobs the rules leave active, each with its policy.
struct Active {
    jobs: Vec<Job>,
    policies: Vec<Policy>,
    /// Why the release-age wait of a job is unknown.
    wait_error: Option<String>,
}
impl Active {
    fn of(jobs: BTreeMap<Job, Locks>, planning: &Planning<'_>) -> Self {
        let evaluator = &planning.evaluator;
        let dependencies = planning.dependencies;
        let mut active = Self {
            jobs: Vec::new(),
            policies: Vec::new(),
            wait_error: None,
        };
        for (mut job, locks) in jobs {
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
                let deps = dependencies.iter().copied().filter(|dep| {
                    patchula_lockfiles::ecosystem(dep.manager) == Some(job.ecosystem)
                });
                match evaluator.lockfile_wait_hours(deps) {
                    Ok(wait) => job.wait_hours = wait.unwrap_or(0).max(policy.wait_hours),
                    Err(error) => active.wait_error = Some(error),
                }
            }
            active.jobs.push(job);
            active.policies.push(policy);
        }
        active
    }
    /// Whether every job's windows opened between `since` and `now`.
    fn open(&self, since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        self.policies.iter().all(|policy| {
            policy.windows.is_empty() || patchula_config::due(&policy.windows, since, now)
        })
    }
    /// The plan that does `task`, named `title` after the commit prefix.
    fn plan(
        self,
        repository: &Repository,
        branch: String,
        title: &str,
        fingerprint: String,
        task: Task,
    ) -> Result<Plan, PlanError> {
        let policies = self.policies;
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
                message: format!("{} {title}", policies[0].commit_prefix),
                previous_commit: None,
                commit: None,
                verified: None,
                lockfile_pending: false,
                files: Vec::new(),
            },
            self.jobs,
            fingerprint,
            Upkeep {
                // Merging the PR is how the owner takes the new lockfiles.
                merge: task != Task::Create && policies.iter().all(|policy| policy.merge),
                task,
                labels: policies
                    .iter()
                    .flat_map(|policy| policy.labels.iter().cloned())
                    .collect(),
                base: None,
            },
        );
        if let Some(error) = self.wait_error {
            plan.hold(Hold::Blocked(error));
        }
        Ok(plan)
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
    let config = planning.evaluator.config();
    let active = Active::of(refresh_jobs(config, &planning.snapshot.paths), planning);
    if active.jobs.is_empty() {
        return Ok(None);
    }
    let refreshed = last.and_then(LastRefresh::at);
    let due = refreshed.is_none_or(|last| last.date_naive() != now.date_naive())
        && active.open(refreshed.or(since), now);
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
        serde_json::to_string(&(&active.jobs, &config.lockfiles))
            .unwrap()
            .as_bytes(),
    );
    let task = Task::Refresh {
        period: period.date_naive().to_string(),
    };
    let mut plan = active.plan(
        repository,
        branch,
        "lock file maintenance",
        fingerprint,
        task,
    )?;
    if let Some(reason) = refusal {
        plan.hold(Hold::Refused(reason));
    }
    if due && open {
        // A receipt proves the PR holds the last refresh, not this one.
        plan.request_retry();
    }
    Ok(Some(plan))
}

/// The plan that creates every lockfile the repository's projects lack and
/// the rules leave active. It stands while one is missing, since the PR's
/// owner declines the lockfiles by closing it. `last` is what the last run of
/// its tools came to: a refusal, or nothing to create because the repository
/// ignores the lockfiles, stands for the day unless the manifests change. An
/// open PR is made again each day, for the lockfiles its last run could not
/// make and the ones the repository ignores since.
pub fn creation(
    repository: &Repository,
    planning: &Planning<'_>,
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    last: Option<&LastCreation>,
    open: &BTreeSet<String>,
) -> Result<Option<Plan>, PlanError> {
    let config = planning.evaluator.config();
    let snapshot = planning.snapshot;
    let active = Active::of(
        create_jobs(config, &snapshot.lockable, &snapshot.paths),
        planning,
    );
    if active.jobs.is_empty() {
        return Ok(None);
    }
    // A new lockfile is stale once a manifest it was made from changes.
    let manifests: BTreeSet<_> = planning
        .dependencies
        .iter()
        .filter(|dep| {
            patchula_lockfiles::ecosystem(dep.manager)
                .is_some_and(|ecosystem| active.jobs.iter().any(|job| job.ecosystem == ecosystem))
        })
        .map(|dep| (&dep.file, snapshot.sha(&dep.file)))
        .collect();
    let fingerprint = hash(
        serde_json::to_string(&(&active.jobs, manifests, &config.lockfiles))
            .unwrap()
            .as_bytes(),
    );
    let last = last.filter(|last| last.fingerprint == fingerprint && last.today(now));
    let refusal = match last.map(|last| &last.outcome) {
        Some(Outcome::Current) => return Ok(None),
        Some(Outcome::Refused(reason)) => Some(reason.clone()),
        Some(Outcome::Published) | None => None,
    };
    let branch = branch_name(&config.prs.branch, crate::plan::CREATION_LABEL)?;
    let open = open.contains(&branch);
    let waits = !open && !active.open(since, now);
    let mut plan = active.plan(
        repository,
        branch,
        "add missing lockfiles",
        fingerprint,
        Task::Create,
    )?;
    if waits {
        plan.hold(Hold::Window);
    }
    if let Some(reason) = refusal {
        plan.hold(Hold::Refused(reason));
    }
    if open && last.is_none() {
        plan.request_retry();
    }
    Ok(Some(plan))
}

/// When a refresh of the repository's lockfiles, or another try at creating
/// one, can next run: the first window to open after `now`, or the next day
/// without one. `None` when there is neither.
pub fn next_refresh(planning: &Planning<'_>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let evaluator = &planning.evaluator;
    let (config, snapshot) = (evaluator.config(), planning.snapshot);
    refresh_jobs(config, &snapshot.paths)
        .values()
        .chain(create_jobs(config, &snapshot.lockable, &snapshot.paths).values())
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
/// The last run of the tools that create a repository's missing lockfiles.
#[derive(Serialize, Deserialize)]
pub struct LastCreation {
    at: i64,
    /// The plan's input fingerprint: a changed manifest asks again.
    fingerprint: String,
    outcome: Outcome,
}
impl LastCreation {
    fn today(&self, now: DateTime<Utc>) -> bool {
        DateTime::from_timestamp(self.at, 0).is_some_and(|at| at.date_naive() == now.date_naive())
    }
}
impl State for LastCreation {
    const NAMESPACE: &'static str = "last-lockfile-creation";
    const VERSION: u32 = 1;
    type Scope = patchula_cache::RepositoryScope;
}
/// The scope [`LastRefresh`] and [`LastCreation`] are kept under.
pub fn refresh_scope(repo: &str) -> patchula_cache::RepositoryScope {
    crate::repository_scope(repo)
}
/// Record the refresh and the creation a run came to an answer on. One
/// restored from its receipt is an earlier run's.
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
        let at = now.timestamp();
        let scope = refresh_scope(&plan.action().repository);
        if plan.creates_lockfiles() {
            let last = LastCreation {
                at,
                fingerprint: plan.input_fingerprint().to_owned(),
                outcome,
            };
            cache.set_state(&scope, &last).await?;
        } else {
            cache
                .set_state(&scope, &LastRefresh { at, outcome })
                .await?;
        }
    }
    Ok(())
}
