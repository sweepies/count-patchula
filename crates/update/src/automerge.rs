//! Native auto-merge, or conservative later-run merging backed by write receipts.
use crate::error::Error;
use crate::{
    Inventory, Plan,
    pr::body::body_hash,
    pull_requests::{MergeNote, Tracked, body, merge_requested, owned_pr},
};
use chrono::{DateTime, Utc};
use patchula_cache::{Cache, State};
use patchula_config::Config;
use patchula_github::{Client, GraphqlPage, model};
use patchula_report::{BranchStatus, PullRequestAction, PullRequestStatus, Repository};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One auto-merge history row: the fields the dashboard's merged section,
/// the server's public page and [`merged`] read, persisted under
/// `auto-merge-history` v1. Every field is `Option` so a row missing any
/// of them still decodes; a row that is not an object at all is dropped
/// at decode.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergedPr {
    /// `number` — rows dedupe and sort by it.
    pub number: Option<u64>,
    /// `title`.
    pub title: Option<String>,
    /// `html_url`.
    pub html_url: Option<String>,
    /// `merged_at` — `date-time` verbatim; absent rows are invisible.
    pub merged_at: Option<String>,
    /// The Count's merge note, under its persisted `patchula_merge` key.
    #[serde(rename = "patchula_merge")]
    pub merge_note: Option<String>,
}
impl MergedPr {
    /// Project a lifecycle PR down to its history row.
    pub(crate) fn from_tracked(tracked: &Tracked) -> Self {
        Self {
            number: Some(tracked.pr.number),
            title: Some(tracked.pr.title.clone()),
            html_url: Some(tracked.pr.html_url.clone()),
            merged_at: tracked.pr.merged_at.clone(),
            merge_note: tracked.merge_note().map(str::to_owned),
        }
    }
}
/// What the dashboard renders beside the live PR list: the tracked PRs
/// and the merge rows [`dashboard_history`] computes for them.
pub struct DashboardPrs {
    /// Live PRs — open ones, plus merged ones whose note keeps them
    /// rendered.
    pub open: Vec<Tracked>,
    /// The merged section's rows: live merged PRs, recorded history and
    /// cached merges, in that order.
    pub merged: Vec<MergedPr>,
}
#[derive(Default, Serialize, Deserialize)]
struct History {
    actor: String,
    #[serde(default, deserialize_with = "merged_prs")]
    prs: Vec<MergedPr>,
}
/// Element-wise row decode: a row that fails is invisible, never fatal to
/// the rest.
fn merged_prs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<MergedPr>, D::Error> {
    Ok(Vec::<Value>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|row| MergedPr::deserialize(row).ok())
        .collect())
}
impl State for History {
    const NAMESPACE: &'static str = "auto-merge-history";
    const VERSION: u32 = 1;
    type Scope = patchula_cache::RepositoryScope;
}
/// The PRs `actor` last recorded merging in `repo`, oldest first, at most
/// 20. History another actor recorded is none of `actor`'s.
pub async fn merged(cache: &Cache, repo: &str, actor: &str) -> Result<Vec<MergedPr>, Error> {
    Ok(cache
        .state::<History>(&crate::repository_scope(repo))
        .await?
        .filter(|h| h.actor == actor)
        .map(|h| h.prs)
        .unwrap_or_default())
}
async fn save_history(
    cache: &Cache,
    repo: &str,
    inventory: &Inventory,
    plans: &[Plan],
) -> Result<(), Error> {
    let merged: Vec<_> = plans
        .iter()
        .filter(|p| p.action().status == BranchStatus::Merged)
        .filter_map(|p| p.restored_pr().cloned())
        .collect();
    if merged.is_empty() {
        return Ok(());
    }
    let mut prs = inventory.merged_prs.clone();
    for tracked in merged {
        let row = MergedPr::from_tracked(&tracked);
        prs.retain(|p| p.number != row.number);
        prs.push(row);
    }
    prs.sort_by_key(|p| p.number);
    if prs.len() > 20 {
        prs.drain(..prs.len() - 20);
    }
    Ok(cache
        .set_state(
            &crate::repository_scope(repo),
            &History {
                actor: inventory.actor.clone(),
                prs,
            },
        )
        .await?)
}

#[allow(dead_code)]
mod checks {
    use graphql_client::GraphQLQuery;

    /// `GitObjectID` scalar the generated variables resolve as
    /// `super::GitObjectID`.
    type GitObjectID = String;

    /// `checks.graphql`, checked against the vendored GitHub schema.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "../github/graphql/schema.docs.graphql",
        query_path = "src/checks.graphql",
        response_derives = "Debug"
    )]
    pub struct ChecksQuery;
}
use checks::checks_query::{
    ChecksQueryRepositoryObject as ChecksObject,
    ChecksQueryRepositoryObjectOnCommitStatusCheckRollupContextsNodes as ChecksContext,
};

/// The checks document, exported for tests that compare request bodies.
pub const CHECKS_QUERY: &str = checks::checks_query::QUERY;

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub repository_id: String,
    pub native: bool,
    pub method: Option<String>,
    pub delete_branch: bool,
}
impl Settings {
    /// The inventory `repository`'s merge settings — every flag is a
    /// schema `Boolean!`/`ID!`.
    pub(crate) fn from_graphql(repo: &crate::receipts::InventoryRepository) -> Self {
        Self {
            repository_id: repo.id.clone(),
            native: repo.auto_merge_allowed,
            method: [
                (repo.squash_merge_allowed, "squash"),
                (repo.merge_commit_allowed, "merge"),
                (repo.rebase_merge_allowed, "rebase"),
            ]
            .into_iter()
            .find_map(|(allowed, method)| allowed.then(|| method.into())),
            delete_branch: repo.delete_branch_on_merge,
        }
    }
}
/// The proof that `plan` may merge: what it depends on is certain, and
/// its policy allows it.
fn policy_allows(
    repo: &Repository,
    plan: &Plan,
    evidence: &crate::Evidence,
    now: DateTime<Utc>,
) -> Option<crate::Certain> {
    let proof = evidence.certain(&plan.depends())?;
    // Windows decide when updates are proposed, not when they merge: a PR whose
    // checks pass after its window still merges.
    if plan.is_maintenance() {
        return Some(proof);
    }
    let allowed = plan.changes().iter().all(|c| {
        let mut updates = repo
            .package_files
            .iter()
            .flat_map(|f| f.dependencies.iter().map(move |d| (f.path.as_str(), d)))
            .filter(|&(path, d)| {
                d.metadata
                    .as_ref()
                    .is_some_and(|m| c.touches(path, m.source, &d.package, d.registry.as_deref()))
            })
            .flat_map(|(_, d)| &d.updates)
            .filter(|u| c.same_target(u))
            .peekable();
        updates.peek().is_some()
            && updates.all(|u| {
                u.policy.as_ref().is_some_and(|p| {
                    p.merge
                        && u.release_age.as_ref().is_none_or(|age| {
                            DateTime::parse_from_rfc3339(&age.published_at).is_ok_and(|published| {
                                patchula_lookup::eligible_at(
                                    published.with_timezone(&Utc),
                                    p.wait_hours,
                                ) <= now
                            })
                        })
                })
            })
    });
    allowed.then_some(proof)
}
pub(crate) async fn green(client: &Client, repo: &str, head: &str) -> Result<bool, Error> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or(Error::Refused("invalid repository".into()))?;
    let checks: Vec<Option<ChecksContext>> = client
        .graphql_pages(
            CHECKS_QUERY,
            json!({"owner":owner,"name":name,"oid":head}),
            |data| {
                let object: Option<ChecksObject> =
                    serde_json::from_value(data["repository"]["object"].clone())
                        .map_err(|_| patchula_github::Error::Json)?;
                let Some(ChecksObject::Commit(commit)) = object else {
                    return Err(patchula_github::Error::Json);
                };
                if commit.oid != head {
                    return Err(patchula_github::Error::Json);
                }
                let Some(rollup) = commit.status_check_rollup else {
                    return Ok(GraphqlPage {
                        nodes: Vec::new(),
                        has_next_page: false,
                        end_cursor: None,
                    });
                };
                let contexts = rollup.contexts;
                Ok(GraphqlPage {
                    nodes: contexts.nodes.unwrap_or_default(),
                    has_next_page: contexts.page_info.has_next_page,
                    end_cursor: contexts.page_info.end_cursor,
                })
            },
            |_| false,
        )
        .await?;
    // A null or unreadable context node reads as not-green.
    Ok(!checks.is_empty()
        && checks.iter().all(|c| match c {
            Some(ChecksContext::CheckRun(run)) => {
                matches!(
                    run.status,
                    checks::checks_query::CheckStatusState::COMPLETED
                ) && matches!(
                    run.conclusion,
                    Some(
                        checks::checks_query::CheckConclusionState::SUCCESS
                            | checks::checks_query::CheckConclusionState::NEUTRAL
                            | checks::checks_query::CheckConclusionState::SKIPPED
                    )
                )
            }
            Some(ChecksContext::StatusContext(context)) => {
                matches!(context.state, checks::checks_query::StatusState::SUCCESS)
            }
            _ => false,
        }))
}
/// Whether a fresh REST read still is the PR a verified receipt saw:
/// every compared field is required, so a PR missing one cannot reach
/// this comparison — the decode failed it first.
fn same_head(
    fresh: &model::PullRequest,
    proof: &model::PullRequest,
    actor: &str,
    repo: &str,
) -> bool {
    owned_pr(fresh, actor, repo)
        && fresh.state == "open"
        && fresh.merged_at.is_none()
        && fresh.node_id == proof.node_id
        && fresh.head.sha == proof.head.sha
        && fresh.head.branch == proof.head.branch
        && fresh.base.branch == proof.base.branch
        && body_hash(body(fresh)) == body_hash(body(proof))
}
/// Whether a fresh REST read confirms `proof` is still the same owned, open,
/// non-draft, mergeable, clean pull request.
fn clean_head(
    fresh: &model::PullRequest,
    proof: &model::PullRequest,
    actor: &str,
    repo: &str,
) -> bool {
    same_head(fresh, proof, actor, repo)
        && fresh.draft == Some(false)
        && fresh.mergeable == Some(true)
        && fresh.mergeable_state.as_deref() == Some("clean")
}
/// Whether `pr` passes the full auto-merge green gate right now: a fresh REST
/// read is clean on the same head, every check/status on that head passes (with
/// at least one present), and a second fresh read confirms nothing changed
/// while checks were paginated.
pub(crate) async fn clean_and_green(
    client: &Client,
    actor: &str,
    repo: &str,
    pr: &model::PullRequest,
) -> Result<bool, Error> {
    let path = format!("repos/{repo}/pulls/{}", pr.number);
    let fresh = client.get_fresh::<model::PullRequest>(&path).await?;
    if !clean_head(&fresh, pr, actor, repo) {
        return Ok(false);
    }
    if !green(client, repo, &pr.head.sha).await? {
        return Ok(false);
    }
    let fresh = client.get_fresh::<model::PullRequest>(&path).await?;
    Ok(clean_head(&fresh, pr, actor, repo))
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Native {
    Enabled,
    /// GitHub refused because nothing blocks the merge: no required check or
    /// review stands in the way, so there is nothing for auto-merge to wait for.
    AlreadyMergeable,
}
/// Whether GitHub's refusal says the PR is already mergeable. It names the PR's
/// `MergeStateStatus` ("Pull request is in unstable status"). CLEAN (checks
/// pass), UNSTABLE (only non-required checks fail or are pending) and HAS_HOOKS
/// (pre-receive hooks) all mean nothing required stands in the way, which is
/// what `gh pr merge --auto` also takes for mergeable now. BLOCKED, BEHIND and
/// DIRTY are other states: auto-merge can wait for the first two, and the last
/// is a real refusal.
fn already_mergeable(message: &str) -> bool {
    message.match_indices(" is in ").any(|(at, found)| {
        let rest = &message[at + found.len()..];
        rest.split_once(" status").is_some_and(|(state, _)| {
            ["clean", "unstable", "has_hooks"].contains(&state.to_ascii_lowercase().as_str())
        })
    })
}
/// Turns on GitHub's auto-merge for a PR, pinned to its head commit. GitHub
/// offers auto-merge only on a PR that cannot be merged yet, and refuses one
/// that is mergeable now. That refusal is not a failure, and does not entitle
/// anything to merge: the caller's own merge rules apply.
pub(crate) async fn enable_native(
    client: &Client,
    id: &str,
    method: &str,
    head: &Value,
) -> Result<Native, Error> {
    let input = json!({"input":{"pullRequestId":id,"mergeMethod":method.to_uppercase(),"expectedHeadOid":head}});
    match client
        .graphql::<crate::pull_requests::EnableAutoMergeData>(
            crate::pull_requests::ENABLE_AUTO_MERGE,
            input,
        )
        .await
    {
        Ok(result)
            if result
                .enable_pull_request_auto_merge
                .as_ref()
                .is_some_and(|payload| payload.pull_request.is_some()) =>
        {
            Ok(Native::Enabled)
        }
        Ok(_) => Err(Error::Refused(
            "GitHub did not acknowledge native auto-merge".into(),
        )),
        Err(patchula_github::Error::Graphql(message)) if already_mergeable(&message) => {
            Ok(Native::AlreadyMergeable)
        }
        Err(error) => Err(error.into()),
    }
}
async fn one(
    client: &Client,
    inventory: &Inventory,
    repo: &Repository,
    pr: &mut Tracked,
    proof: &crate::Certain,
) -> Result<(PullRequestStatus, MergeNote), Error> {
    let head_oid = json!(pr.pr.head.sha);
    if pr.pr.base.branch != repo.default_branch.as_deref().unwrap_or_default() {
        return Ok((
            PullRequestStatus::Protected,
            MergeNote::Reason("auto-merge blocked: PR no longer targets the default branch".into()),
        ));
    }
    let settings = &inventory.merge_settings;
    let method = settings.method.as_deref().ok_or(Error::Refused(
        "repository has no enabled merge method".into(),
    ))?;
    // A PR that GitHub already finds mergeable cannot take native auto-merge;
    // it falls through to the Count's own merge, behind the same gate.
    if settings.native {
        if pr.pr.auto_merge.is_none()
            && enable_native(client, &pr.pr.node_id, method, &head_oid).await? == Native::Enabled
        {
            pr.set_auto_merge(true);
        }
        if pr.pr.auto_merge.is_some() {
            return Ok((PullRequestStatus::Unchanged, MergeNote::Native));
        }
    }
    let number = pr.pr.number;
    let head = pr.pr.head.sha.clone();
    let path = format!("repos/{}/pulls/{number}", repo.repository);
    let fresh = client.get_fresh::<model::PullRequest>(&path).await?;
    if !same_head(&fresh, &pr.pr, &inventory.actor, &repo.repository) {
        return Ok((
            PullRequestStatus::Protected,
            MergeNote::Reason("auto-merge blocked: ownership or receipt head changed".into()),
        ));
    }
    if fresh.draft != Some(false)
        || fresh.mergeable != Some(true)
        || fresh.mergeable_state.as_deref() != Some("clean")
    {
        return Ok((
            PullRequestStatus::Skipped,
            MergeNote::Reason(
                "auto-merge waiting: GitHub mergeability/protection is not clean".into(),
            ),
        ));
    }
    if !green(client, &repo.repository, &head).await? {
        return Ok((
            PullRequestStatus::Skipped,
            MergeNote::Reason("auto-merge waiting: at least one check is required and all checks/statuses must pass"
                .into()),
        ));
    }
    // Recheck ownership/protections after pagination, then use a head lease on the
    // normal merge API. No admin/bypass option, direct base write or force merge.
    let fresh = client.get_fresh::<model::PullRequest>(&path).await?;
    if !clean_head(&fresh, &pr.pr, &inventory.actor, &repo.repository) {
        return Ok((
            PullRequestStatus::Protected,
            MergeNote::Reason("auto-merge blocked: PR changed during check inspection".into()),
        ));
    }
    let result = client
        .put::<model::MergeResult>(
            &format!("{path}/merge"),
            json!({"sha":head,"merge_method":method}),
        )
        .await?;
    if !result.merged {
        return Ok((
            PullRequestStatus::Skipped,
            MergeNote::Reason("auto-merge refused by GitHub; retry on a later run".into()),
        ));
    }
    let mut reason = format!("merged by patchula ({method}); all current-head checks passed");
    if !settings.delete_branch {
        let cleanup = async {
            if settings.repository_id.is_empty() {
                return Err(Error::Refused("missing repository ID".into()));
            }
            crate::delete_owned(
                client,
                &settings.repository_id,
                repo.default_branch
                    .as_deref()
                    .ok_or(Error::Refused("missing default branch".into()))?,
                &pr.pr.head.branch,
                &head,
                proof,
            )
            .await
        }
        .await;
        if let Err(error) = cleanup {
            reason.push_str(&format!("; branch cleanup deferred: {error}"));
        }
    }
    // The cached PR keeps GitHub's shape: merged_at is when it merged.
    pr.mark_merged(
        chrono::DateTime::<Utc>::from(patchula_cache::clock::now())
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    );
    Ok((PullRequestStatus::Merged, MergeNote::Reason(reason)))
}

/// Only `cached_pr` restored from a prior verified receipt is eligible. A newly
/// written head must wait for another run, even if checks finish immediately.
#[allow(clippy::too_many_arguments)]
pub async fn reconcile(
    client: &Client,
    cache: &Cache,
    repo: &Repository,
    config: &Config,
    inventory: &Inventory,
    plans: &mut [Plan],
    evidence: &crate::Evidence,
    now: DateTime<Utc>,
) -> Vec<PullRequestAction> {
    let mut actions = Vec::new();
    for plan in plans.iter_mut() {
        if !merge_requested(plan, &config.defaults)
            || plan.action().status != BranchStatus::Unchanged
        {
            continue;
        }
        let Some(pr) = plan.restored_pr_mut() else {
            continue;
        };
        let (number, url) = (pr.pr.number, pr.pr.html_url.clone());
        // Check policy independently of manual create/schedule/age permits.
        let allowed = policy_allows(repo, plan, evidence, now);
        let pr = plan.restored_pr_mut().expect("restored receipt");
        let (status, note) = if let Some(proof) = allowed {
            one(client, inventory, repo, pr, &proof)
                .await
                .unwrap_or_else(|e| {
                    (
                        crate::pull_requests::failure_status(&e),
                        MergeNote::Reason(format!("auto-merge: {e}")),
                    )
                })
        } else {
            (PullRequestStatus::Skipped, MergeNote::Reason("auto-merge waiting: release age, schedule or lookup evidence does not permit merging".into()))
        };
        let reason = note.text().to_owned();
        pr.set_merge_note(Some(note));
        if status == PullRequestStatus::Merged {
            plan.merged();
        }
        actions.push(PullRequestAction {
            repository: repo.repository.clone(),
            branch: plan.action().branch.clone(),
            number: Some(number),
            url: Some(url),
            status,
            reason: Some(reason),
        });
    }
    if !actions.is_empty()
        && let Err(error) = crate::receipts::save_merge_states(cache, repo, config, plans).await
    {
        for action in &mut actions {
            action
                .reason
                .get_or_insert_default()
                .push_str(&format!("; merge receipt cache: {error}"));
        }
    }
    if let Err(error) = save_history(cache, &repo.repository, inventory, plans).await {
        for action in &mut actions {
            if action.status == PullRequestStatus::Merged {
                action
                    .reason
                    .get_or_insert_default()
                    .push_str(&format!("; merge history cache: {error}"));
            }
        }
    }
    actions
}

/// The dashboard's PR lists: the live pulls it renders, and the merged
/// rows beside them — live merged PRs, recorded history and cached
/// merges, deduplicated by number.
pub fn dashboard_history(inventory: &Inventory, prs: Vec<Tracked>, plans: &[Plan]) -> DashboardPrs {
    // Untracked historical/native merges are not presented as fallback outcomes.
    let mut open: Vec<_> = prs
        .into_iter()
        .filter(|t| t.pr.merged_at.is_none() || t.merge_note().is_some())
        .collect();
    let mut merged: Vec<MergedPr> = open
        .iter()
        .filter(|t| t.pr.merged_at.is_some())
        .map(MergedPr::from_tracked)
        .collect();
    for row in &inventory.merged_prs {
        if !open.iter().any(|t| row.number == Some(t.pr.number))
            && !merged.iter().any(|m| m.number == row.number)
        {
            merged.push(row.clone());
        }
    }
    for tracked in plans.iter().filter_map(|p| p.restored_pr()) {
        // A cached PR is the freshest picture of its number on either list.
        if let Some(old) = open.iter_mut().find(|t| t.pr.number == tracked.pr.number) {
            old.clone_from(tracked);
        }
        let row = MergedPr::from_tracked(tracked);
        if let Some(old) = merged.iter_mut().find(|m| m.number == row.number) {
            *old = row;
        } else if tracked.pr.merged_at.is_some() {
            merged.push(row);
        }
    }
    DashboardPrs { open, merged }
}

#[cfg(test)]
mod tests {
    use super::{already_mergeable, *};
    use patchula_cache::State;

    fn pull_request_json(number: u64) -> Value {
        json!({
            "node_id": format!("N{number}"), "number": number,
            "html_url": format!("https://github.com/o/r/pull/{number}"),
            "state": "open", "title": "chore(deps): bump serde",
            "body": format!("Bumps.\n\n<!-- patchula:{{\"version\":1,\"identity\":\"{}\",\"update\":\"{}\"}} -->",
                "a".repeat(64), "b".repeat(64)),
            "labels": [], "user": {"login": "patchula[bot]"},
            "head": {"ref": "patchula/serde-2.x", "sha": "s", "repo": {"full_name": "o/r"}},
            "base": {"ref": "main", "repo": {"full_name": "o/r"}}
        })
    }
    fn pull_request(number: u64) -> model::PullRequest {
        serde_json::from_value(pull_request_json(number)).expect("a complete REST pull request")
    }

    /// A report where npm `a` in `package.json` has a 1.1.0 update its
    /// policy merges, beside `warnings` and lookup `failures`.
    fn merging_report(
        warnings: Vec<patchula_report::Warning>,
        failures: Vec<patchula_report::LookupFailure>,
    ) -> Repository {
        let mut repo: Repository = serde_json::from_value(json!({
            "repository": "o/r", "status": "complete", "reason": null,
            "packageFiles": [{"path": "package.json", "dependencies": [{
                "manager": "npm", "name": "a", "package": "a",
                "current": {"value": "1.0.0", "version": "1.0.0", "digest": null},
                "updates": [{"newValue": "1.1.0", "newVersion": "1.1.0", "newDigest": null,
                    "updateType": "minor", "group": null,
                    "policy": {"waitHours": 0, "windows": [], "merge": true, "labels": [],
                        "commitPrefix": "chore(deps):", "releaseNotes": false, "bodyNotes": []}}],
                "metadata": {"source": "npm", "kinds": [], "locations": []}}]}]
        }))
        .unwrap();
        repo.warnings = warnings;
        repo.lookup_failures = failures;
        repo
    }
    fn failure(package: &str) -> patchula_report::LookupFailure {
        patchula_report::LookupFailure {
            manager: patchula_words::Manager::Compose,
            path: "deploy/compose.yaml".into(),
            name: package.into(),
            package: package.into(),
            datasource: patchula_words::Source::Docker,
            kind: patchula_words::LookupErrorKind::Auth,
            message: "401".into(),
        }
    }
    fn merging_plan() -> crate::plan::testing::Draft {
        crate::plan::testing::Draft::new(crate::plan::testing::action("patchula/a")).change(
            crate::Change {
                merge: true,
                ..crate::plan::testing::change("a")
            },
        )
    }
    fn allows(repo: &Repository, plan: &Plan) -> bool {
        policy_allows(repo, plan, &crate::Evidence::of(repo), Utc::now()).is_some()
    }

    /// Auto-merge waits only on what the plan depends on: an unrelated
    /// failed lookup does not hold it, one on its own package does, and a
    /// repository-wide warning such as an advisory outage holds everything.
    #[test]
    fn auto_merge_waits_only_on_what_the_plan_depends_on() {
        use patchula_report::{Scope, Warning};
        let plan = merging_plan().build();
        assert!(allows(&merging_report(vec![], vec![]), &plan));
        assert!(allows(
            &merging_report(vec![], vec![failure("private/image")]),
            &plan
        ));
        // A lockfile tool's warning is about the run, not the repository.
        assert!(allows(
            &merging_report(vec![Warning::new(Scope::Run, "cargo too old")], vec![]),
            &plan
        ));
        let own = Warning::new(
            Scope::Package {
                source: patchula_words::Source::Npm,
                package: "a".into(),
            },
            "a: stale cached registry lookup after rate limiting (catalog)",
        );
        assert!(!allows(&merging_report(vec![own], vec![]), &plan));
        let osv = Warning::new(Scope::Repository, "advisory lookup on OSV.dev failed: 503");
        assert!(!allows(&merging_report(vec![osv], vec![]), &plan));
        let file = Warning::new(
            Scope::File {
                path: "package-lock.json".into(),
            },
            "package-lock.json: skipped: unreadable",
        );
        assert!(!allows(&merging_report(vec![file], vec![]), &plan));
    }

    /// A grouped plan waits while any package its group rule takes is
    /// uncertain, a member planned out after its lookup failed included,
    /// but not for failures outside the group.
    #[test]
    fn a_grouped_plan_waits_on_its_whole_membership() {
        let members = |packages: &[&str]| crate::Depends::Targets {
            targets: packages
                .iter()
                .map(|package| crate::evidence::Target {
                    file: "deploy/compose.yaml".into(),
                    source: patchula_words::Source::Docker,
                    package: (*package).into(),
                })
                .collect(),
            files: Default::default(),
            whole_extraction: true,
        };
        let grouped = merging_plan()
            .members(members(&["private/image", "public/image"]))
            .build();
        assert!(!allows(
            &merging_report(vec![], vec![failure("private/image")]),
            &grouped
        ));
        assert!(allows(
            &merging_report(vec![], vec![failure("elsewhere/image")]),
            &grouped
        ));
        // Membership that cannot be told waits on anything uncertain.
        let unknown = merging_plan().members(crate::Depends::Everything).build();
        assert!(!allows(
            &merging_report(vec![], vec![failure("elsewhere/image")]),
            &unknown
        ));
        assert!(allows(&merging_report(vec![], vec![]), &unknown));
    }

    /// A grouped plan made while another member's manifest failed to parse
    /// lists only the members the extraction found, so it waits on every
    /// file and source warning anywhere; a failed lookup outside the group
    /// still holds nothing.
    #[test]
    fn a_grouped_plan_waits_while_a_member_may_be_missing() {
        use patchula_report::{Scope, Warning};
        let grouped = merging_plan()
            .members(crate::Depends::changes(&[crate::plan::testing::change("a")]).grouped())
            .build();
        let malformed = Warning::new(
            Scope::File {
                path: "services/b/package.json".into(),
            },
            "services/b/package.json: skipped: expected value",
        );
        assert!(!allows(
            &merging_report(vec![malformed.clone()], vec![]),
            &grouped
        ));
        let source = Warning::new(
            Scope::Source {
                source: patchula_words::Source::Maven,
            },
            "gradle.properties, which the Count cannot read",
        );
        assert!(!allows(
            &merging_report(vec![source.clone()], vec![]),
            &grouped
        ));
        assert!(allows(
            &merging_report(vec![], vec![failure("elsewhere/image")]),
            &grouped
        ));
        // An ungrouped plan is not held by a file in another directory.
        let plan = merging_plan().build();
        assert!(allows(
            &merging_report(vec![malformed, source], vec![]),
            &plan
        ));
    }

    /// A batch PR holding a group PR's update waits, as the group PR would,
    /// while a file elsewhere failed to parse: a member it hid may be
    /// missing from the batched targets. An unrelated failed lookup still
    /// holds nothing, and an ungrouped item is not held by that file.
    #[test]
    fn a_batch_with_a_grouped_item_waits_while_a_member_may_be_missing() {
        use patchula_report::{Scope, Warning};
        let item = |grouped| crate::batch::Item {
            origin: "o".repeat(64),
            number: Some(2),
            title: "group".into(),
            targets: vec![crate::plan::testing::change("a")],
            grouped,
            green: None,
        };
        let batch = |grouped| merging_plan().batch(vec![item(grouped)]).build();
        let malformed = Warning::new(
            Scope::File {
                path: "services/b/package.json".into(),
            },
            "services/b/package.json: skipped: expected value",
        );
        assert!(!allows(
            &merging_report(vec![malformed.clone()], vec![]),
            &batch(true)
        ));
        assert!(allows(
            &merging_report(vec![], vec![failure("elsewhere/image")]),
            &batch(true)
        ));
        assert!(allows(
            &merging_report(vec![malformed], vec![]),
            &batch(false)
        ));
    }

    /// A plan a write receipt restored depends on every file the receipt
    /// says it publishes, not only the manifests it edits: a lockfile it
    /// regenerated in another directory that no longer reads holds it.
    #[test]
    fn a_restored_plan_waits_on_every_file_its_receipt_writes() {
        use patchula_report::{FileAction, Scope, Warning};
        let file = |path: &str| FileAction {
            path: path.into(),
            blob_sha: "s".into(),
            diff: String::new(),
        };
        let mut plan = merging_plan()
            .edit("package.json", "{}", file("package.json"))
            .build();
        let mut pr = pull_request_json(1);
        let marker = pr["body"].as_str().unwrap().to_owned();
        pr["body"] = json!(format!(
            "{}\n{marker}",
            crate::markers::hidden(crate::markers::TARGETS, &plan.changes())
        ));
        let pr: model::PullRequest = serde_json::from_value(pr).unwrap();
        plan.restored(
            "c",
            "t",
            "fingerprint",
            vec![file("package.json"), file("app/package-lock.json")],
            pr.into(),
        );
        assert!(allows(&merging_report(vec![], vec![]), &plan));
        let lock = Warning::new(
            Scope::File {
                path: "app/package-lock.json".into(),
            },
            "app/package-lock.json: skipped: the Count could not read it",
        );
        assert!(!allows(&merging_report(vec![lock], vec![]), &plan));
    }

    /// An update whose image comparison could not be read, because an SBOM
    /// or OSV.dev failed, waits: what the rebuild fixes or brings in is
    /// unknown.
    #[test]
    fn an_unreadable_image_comparison_holds_the_update() {
        let plan = merging_plan().build();
        let mut repo = merging_report(vec![], vec![]);
        repo.package_files[0].dependencies[0].updates[0].image =
            Some(Box::new(patchula_report::ImageCheck {
                state: patchula_report::ImageState::Unreadable,
                detail: Some("OSV.dev failed: 503".into()),
                ..Default::default()
            }));
        assert!(!allows(&repo, &plan));
    }

    /// Lockfile maintenance depends on extraction alone: a failed lookup
    /// does not hold it, a file that did not parse does.
    #[test]
    fn maintenance_waits_only_on_extraction() {
        use patchula_report::{Scope, Warning};
        let plan = crate::plan::testing::Draft::new(crate::plan::testing::action(
            "patchula/lock-file-maintenance",
        ))
        .maintenance()
        .build();
        assert!(allows(
            &merging_report(vec![], vec![failure("private/image")]),
            &plan
        ));
        let file = Warning::new(
            Scope::File {
                path: "deploy/compose.yaml".into(),
            },
            "deploy/compose.yaml: skipped: bad",
        );
        assert!(!allows(&merging_report(vec![file], vec![]), &plan));
    }

    /// A row stored as a whole REST pull object with a `patchula_merge` key
    /// decodes into the same row.
    #[tokio::test]
    async fn history_rows_written_as_rest_pulls_still_decode() {
        #[derive(Serialize, Deserialize)]
        struct OldHistory {
            actor: String,
            prs: Vec<Value>,
        }
        impl State for OldHistory {
            const NAMESPACE: &'static str = "auto-merge-history";
            const VERSION: u32 = 1;
            type Scope = patchula_cache::RepositoryScope;
        }
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        cache
            .set_state(
                &crate::repository_scope("o/r"),
                &OldHistory {
                    actor: "patchula[bot]".into(),
                    prs: vec![
                        json!({"number":42,"node_id":"N42",
                            "html_url":"https://github.com/o/r/pull/42",
                            "state":"closed","title":"chore(deps): bump serde",
                            "merged_at":"2026-01-01T00:00:00Z",
                            "patchula_merge":"merged by patchula (squash)",
                            "user":{"login":"patchula[bot]"},"labels":[],
                            "head":{"ref":"patchula/serde-2.x","sha":"s",
                                "repo":{"full_name":"o/r"}},
                            "base":{"ref":"main","repo":{"full_name":"o/r"}}}),
                        // A row that is not an object is invisible, never
                        // fatal.
                        json!("not a pull request"),
                    ],
                },
            )
            .await
            .unwrap();
        // Another actor's history is none of this one's.
        assert!(
            merged(&cache, "o/r", "renovate[bot]")
                .await
                .unwrap()
                .is_empty()
        );
        let rows = merged(&cache, "o/r", "patchula[bot]").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].number, Some(42));
        assert_eq!(rows[0].title.as_deref(), Some("chore(deps): bump serde"));
        assert_eq!(
            rows[0].merge_note.as_deref(),
            Some("merged by patchula (squash)")
        );
        // The dashboard's merged section renders the decoded row.
        let inventory = Inventory {
            merged_prs: rows,
            ..Default::default()
        };
        let history = dashboard_history(&inventory, Vec::new(), &[]);
        assert_eq!(history.merged.len(), 1);
        assert_eq!(history.merged[0].number, Some(42));
        let repo: Repository = serde_json::from_value(json!({
            "repository": "o/r", "status": "complete", "reason": null, "packageFiles": []
        }))
        .unwrap();
        let text = crate::dashboard::render(
            &repo,
            &[],
            &history.open,
            &history.merged,
            patchula_words::Recheck::NextRun,
            None,
        );
        // The merged section's row for this PR.
        assert!(
            text.contains("#42")
                && text.contains("chore(deps): bump serde")
                && text.contains("merged by patchula (squash)"),
            "{text}"
        );
    }

    /// Every field `same_head` compares is required in the type: a fresh
    /// read missing `node_id` never reaches the comparison — where two
    /// missing fields once compared equal, the decode now fails first.
    #[test]
    fn a_fresh_pr_missing_a_required_field_fails_closed() {
        let full = pull_request_json(7);
        for field in [
            "node_id", "number", "state", "title", "labels", "head", "base",
        ] {
            let mut pr = full.clone();
            pr.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<model::PullRequest>(pr).is_err(),
                "{field}"
            );
        }
    }

    /// The receipt comparison fails on any changed field, and a foreign or
    /// closed PR is never the one the receipt saw.
    #[test]
    fn same_head_compares_every_receipt_field() {
        let proof = pull_request(7);
        assert!(same_head(&proof, &proof, "patchula[bot]", "o/r"));
        let mut head_moved = pull_request(7);
        head_moved.head.sha = "other".into();
        assert!(!same_head(&head_moved, &proof, "patchula[bot]", "o/r"));
        let mut node_moved = pull_request(7);
        node_moved.node_id = "other".into();
        assert!(!same_head(&node_moved, &proof, "patchula[bot]", "o/r"));
        let mut base_moved = pull_request(7);
        base_moved.base.branch = "release".into();
        assert!(!same_head(&base_moved, &proof, "patchula[bot]", "o/r"));
        let mut closed = pull_request(7);
        closed.state = "closed".into();
        assert!(!same_head(&closed, &proof, "patchula[bot]", "o/r"));
        let mut merged = pull_request(7);
        merged.merged_at = Some("2026-01-01T00:00:00Z".into());
        assert!(!same_head(&merged, &proof, "patchula[bot]", "o/r"));
        let mut foreign = pull_request(7);
        foreign.head.repo = None;
        assert!(!same_head(&foreign, &proof, "patchula[bot]", "o/r"));
    }

    /// GitHub's refusal names the PR's merge state; only the states in which
    /// nothing required blocks the merge mean "mergeable now".
    #[test]
    fn a_refusal_naming_a_mergeable_state_is_not_an_error() {
        for state in [
            "clean",
            "unstable",
            "has_hooks",
            "CLEAN",
            "UNSTABLE",
            "HAS_HOOKS",
        ] {
            assert!(
                already_mergeable(&format!("Pull request Pull request is in {state} status")),
                "{state}"
            );
        }
        assert!(already_mergeable("one; Pull request is in unstable status"));
        for message in [
            "Pull request Pull request is in dirty status",
            "Pull request is in unknown status",
            "Pull request is in clean",
            "Auto merge is not allowed for this repository",
            "",
        ] {
            assert!(!already_mergeable(message), "{message}");
        }
    }
}
