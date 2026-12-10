use crate::Plan;
use crate::error::Error;
use crate::markers;
use crate::pr::banner::{self, Rebuild};
use crate::pr::body::{
    Bodies, Closure, body_hash, closure, notes_key, same_owner, title, unticked, with_foreign,
};
use crate::pr::taint::{self, Taint};
use crate::pr::view;
use chrono::{DateTime, Duration, Utc};
use futures_util::FutureExt;
use futures_util::stream::{self, StreamExt};
use patchula_config::{Config, PackageId};
use patchula_github::{Client, model};
use patchula_report::{BranchStatus, PullRequestAction, PullRequestStatus};
use patchula_words::Recheck;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const BODY_LIMIT: usize = 32_000;
/// The most PRs whose rebasing banners are put up or taken down at once.
const PARALLEL_BANNERS: usize = 8;

#[allow(dead_code)]
mod auto_merge {
    use graphql_client::GraphQLQuery;

    /// `GitObjectID` scalar the generated variables resolve as
    /// `super::GitObjectID`.
    type GitObjectID = String;

    /// `enable-auto-merge.graphql`, checked against the vendored GitHub
    /// schema. One operation per document: a `query` body carries the whole
    /// file, so two operations here would ask GitHub to run both.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "../github/graphql/schema.docs.graphql",
        query_path = "src/enable-auto-merge.graphql",
        response_derives = "Debug"
    )]
    pub struct EnableAutoMerge;
    /// The sibling mutation in its own document.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "../github/graphql/schema.docs.graphql",
        query_path = "src/disable-auto-merge.graphql",
        response_derives = "Debug"
    )]
    pub struct DisableAutoMerge;
}
pub(crate) use auto_merge::disable_auto_merge::ResponseData as DisableAutoMergeData;
pub(crate) use auto_merge::enable_auto_merge::ResponseData as EnableAutoMergeData;

/// The enable-auto-merge document, exported for tests that compare request
/// bodies.
pub const ENABLE_AUTO_MERGE: &str = auto_merge::enable_auto_merge::QUERY;
const DISABLE_AUTO_MERGE: &str = auto_merge::disable_auto_merge::QUERY;

/// How the re-check timing reads in PR bodies and the dashboard.
pub(crate) fn recheck_timing(recheck: Recheck) -> &'static str {
    match recheck {
        Recheck::Now => "now",
        Recheck::NextRun => "on the next run",
    }
}
/// How `recheck` enters the body and receipt hashes. Open PR bodies carry
/// hashes over these spellings, so changing them rewrites every open PR body.
pub(crate) fn recheck_hashed(recheck: Recheck) -> &'static str {
    match recheck {
        Recheck::Now => "Now",
        Recheck::NextRun => "NextRun",
    }
}
/// Whether the Count should merge this plan itself once its checks pass:
/// never while a lockfile is pending; maintenance plans follow the default
/// policy, and every other plan merges only when all its changes opt in.
pub fn merge_requested(plan: &Plan, policy: &patchula_config::Policy) -> bool {
    !plan.action().lockfile_pending
        && if plan.is_maintenance() {
            policy.merge
        } else {
            !plan.changes().is_empty() && plan.changes().iter().all(|c| c.merge)
        }
}
/// The Count's note on a PR's merge state, carried on the PR object the
/// lifecycle, receipts and dashboard share.
#[derive(Clone, Debug)]
pub enum MergeNote {
    /// "auto-merge waiting for a later run with a verified receipt and passing checks"
    Waiting,
    /// "native auto-merge enabled"
    Native,
    /// Why the Count's merge did not happen, in its own words.
    Reason(String),
}
impl MergeNote {
    pub(crate) fn text(&self) -> &str {
        match self {
            Self::Waiting => {
                "auto-merge waiting for a later run with a verified receipt and passing checks"
            }
            Self::Native => "native auto-merge enabled",
            Self::Reason(reason) => reason,
        }
    }
}
/// Whether a branch with `status` holds a commit its PR publishes: the
/// write created, updated or rebased it, or it already held the plan.
pub(crate) fn published(status: BranchStatus) -> bool {
    matches!(
        status,
        BranchStatus::Created
            | BranchStatus::Updated
            | BranchStatus::Rebased
            | BranchStatus::Unchanged
    )
}
/// Whether a PR action with `status` left the PR open on the plan.
pub(crate) fn pr_published(status: patchula_report::PullRequestStatus) -> bool {
    use patchula_report::PullRequestStatus;
    matches!(
        status,
        PullRequestStatus::Created | PullRequestStatus::Updated | PullRequestStatus::Unchanged
    )
}
/// A pull request as the lifecycle carries it: the decoded REST object
/// plus the Count's own merge note, for which GitHub's object has no
/// place.
#[derive(Clone, Debug)]
pub struct Tracked {
    /// The pull request itself.
    pub pr: model::PullRequest,
    /// The Count's note on its merge state.
    pub(crate) merge_note: Option<MergeNote>,
}
impl Tracked {
    /// The note a PR carries, if any.
    pub(crate) fn merge_note(&self) -> Option<&str> {
        self.merge_note.as_ref().map(MergeNote::text)
    }
    /// Set the note; `None` leaves it unset.
    pub fn set_merge_note(&mut self, note: Option<MergeNote>) {
        self.merge_note = note;
    }
    /// Mark the PR closed with `text` as its body — the local edit applied
    /// after a closure PATCH, before GitHub's answer says anything.
    pub(crate) fn mark_closed(&mut self, body: String) {
        self.pr.state = "closed".into();
        self.pr.body = Some(body);
    }
    /// Mark the PR merged at `at` — the local edit applied after the
    /// Count's own merge answers.
    pub(crate) fn mark_merged(&mut self, at: String) {
        self.pr.state = "closed".into();
        self.pr.merged_at = Some(at);
    }
    /// Record whether auto-merge is enabled on the PR.
    pub(crate) fn set_auto_merge(&mut self, enabled: bool) {
        self.pr.auto_merge = enabled.then_some(model::AutoMerge {});
    }
    /// Record the PR as open — the local edit after it is created or
    /// updated.
    pub(crate) fn mark_open(&mut self) {
        self.pr.state = "open".into();
    }
    /// Record the PR's labels after a label write.
    pub(crate) fn set_labels(&mut self, labels: BTreeSet<String>) {
        self.pr.labels = labels
            .into_iter()
            .map(|name| model::Label { name })
            .collect();
    }
}
impl From<model::PullRequest> for Tracked {
    fn from(pr: model::PullRequest) -> Self {
        Self {
            pr,
            merge_note: None,
        }
    }
}
/// The fields an inventory `PullRequest` projects onto the lifecycle's
/// `Tracked`. `None` when the label page is incomplete: an unverified
/// pull must not settle.
pub(crate) fn tracked_pr(pr: &crate::receipts::InventoryPr) -> Option<Tracked> {
    let labels = pr.labels.as_ref()?;
    if !labels.complete {
        return None;
    }
    Some(Tracked::from(model::PullRequest {
        labels: labels
            .items
            .iter()
            .flatten()
            .map(|l| model::Label {
                name: l.name.clone(),
            })
            .collect(),
        auto_merge: pr
            .auto_merge_request
            .is_some()
            .then_some(model::AutoMerge {}),
        draft: pr.is_draft,
        created_at: pr.created_at.clone(),
        updated_at: pr.updated_at.clone(),
        // While GitHub computes mergeability, REST answers `null` where
        // GraphQL answers `UNKNOWN`; `mergeable_state` is the same enum in
        // lower case.
        mergeable: match pr.mergeable.as_deref() {
            Some("MERGEABLE") => Some(true),
            Some("CONFLICTING") => Some(false),
            _ => None,
        },
        mergeable_state: pr
            .merge_state_status
            .as_ref()
            .map(|s| s.to_ascii_lowercase()),
        ..projected(Projected {
            id: pr.id.clone(),
            number: pr.number as u64,
            url: pr.url.clone(),
            state: "open".into(),
            title: pr.title.clone(),
            body: pr.body.clone(),
            author: pr.author.as_ref(),
            head_ref_name: pr.head_ref_name.clone(),
            head_ref_oid: pr.head_ref_oid.clone(),
            head_repository: pr
                .head_repository
                .as_ref()
                .map(|r| r.name_with_owner.clone()),
            base_ref_name: pr.base_ref_name.clone(),
            base_repository: pr
                .base_repository
                .as_ref()
                .map(|r| r.name_with_owner.clone()),
        })
    }))
}
/// The fields both GraphQL pull request reads select, as `projected`
/// takes them.
struct Projected<'a> {
    id: String,
    number: u64,
    url: String,
    state: String,
    title: String,
    body: String,
    author: Option<&'a crate::receipts::Actor>,
    head_ref_name: String,
    head_ref_oid: String,
    head_repository: Option<String>,
    base_ref_name: String,
    base_repository: Option<String>,
}
/// A GraphQL pull request as the REST object the lifecycle reads; fields
/// the reads do not select stay unset.
fn projected(pr: Projected<'_>) -> model::PullRequest {
    let repository = |full_name| model::PullRequestRepository { full_name };
    model::PullRequest {
        node_id: pr.id,
        number: pr.number,
        html_url: pr.url,
        state: pr.state,
        title: pr.title,
        body: Some(pr.body),
        user: pr.author.map(|actor| model::Actor {
            login: crate::receipts::actor_login(actor),
        }),
        draft: None,
        labels: Vec::new(),
        merged_at: None,
        auto_merge: None,
        mergeable: None,
        mergeable_state: None,
        created_at: None,
        updated_at: None,
        head: model::PullRequestHead {
            branch: pr.head_ref_name,
            sha: pr.head_ref_oid,
            repo: pr.head_repository.map(repository),
        },
        base: model::PullRequestBase {
            branch: pr.base_ref_name,
            repo: pr.base_repository.map(repository),
        },
    }
}
/// `ClosedPulls.nodes[]` element — the `PullRequest` fields the closed
/// read selects. Non-null unless the schema marks them nullable (`author`,
/// the repositories); `createdAt` is `DateTime!` and stays verbatim.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosedPull {
    /// `PullRequest.id` — `ID!`; the `node_id` the closed receipt stores.
    id: String,
    /// `PullRequest.number` — `Int!`.
    number: u64,
    /// `PullRequest.url` — `URI!`.
    url: String,
    /// `PullRequest.title` — `String!`.
    title: String,
    /// `PullRequest.body` — `String!`.
    body: String,
    /// `PullRequest.state` — `PullRequestState!`; re-filtered on `CLOSED`.
    state: String,
    /// `PullRequest.merged` — `Boolean!`; re-filtered on `false`.
    merged: bool,
    /// `PullRequest.createdAt` — `DateTime!`.
    created_at: String,
    /// `PullRequest.headRefName` — `String!`; re-filtered on the branch.
    head_ref_name: String,
    /// `PullRequest.headRefOid` — `GitObjectID!`.
    head_ref_oid: String,
    /// `PullRequest.baseRefName` — `String!`.
    base_ref_name: String,
    /// `PullRequest.author` — `Actor`, nullable.
    author: Option<crate::receipts::Actor>,
    /// `PullRequest.headRepository` — `Repository`, nullable.
    head_repository: Option<crate::receipts::NamedRepository>,
    /// `PullRequest.baseRepository` — `Repository`, nullable.
    base_repository: Option<crate::receipts::NamedRepository>,
}
impl ClosedPull {
    /// The node projected onto `Tracked`: fields this read does not select
    /// stay unset.
    fn tracked(self) -> Tracked {
        Tracked::from(model::PullRequest {
            created_at: Some(self.created_at),
            ..projected(Projected {
                id: self.id,
                number: self.number,
                url: self.url,
                state: self.state.to_ascii_lowercase(),
                title: self.title,
                body: self.body,
                author: self.author.as_ref(),
                head_ref_name: self.head_ref_name,
                head_ref_oid: self.head_ref_oid,
                head_repository: self.head_repository.map(|r| r.name_with_owner),
                base_ref_name: self.base_ref_name,
                base_repository: self.base_repository.map(|r| r.name_with_owner),
            })
        })
    }
}
/// The branches one `ClosedPulls` document asks about, one alias each.
const CLOSED_BRANCHES: usize = 25;
/// The closed PRs one alias' page holds: GitHub's most.
const CLOSED_PAGE: usize = 100;
/// How often the PR head is re-read while it lags the published commit,
/// the wait doubling from [`HEAD_RETRY_MS`] each time.
const HEAD_RETRIES: u32 = 6;
const HEAD_RETRY_MS: u64 = 100;
/// The node selection every `ClosedPulls` alias carries.
const CLOSED_NODE: &str = "id number url title body state merged createdAt \
    headRefName headRefOid baseRefName \
    author { __typename login } \
    headRepository { nameWithOwner } baseRepository { nameWithOwner }";
/// One alias' `pullRequests` connection decoded: the closed unmerged PRs
/// that pass the client-side re-filter plus the next page's cursor.
struct ClosedPage {
    pulls: Vec<Tracked>,
    next: Option<String>,
}
/// Decode `data.repository[alias]` — `None` when the alias is missing, the
/// connection is malformed or a node is null or unreadable: the caller's
/// `Err(Unread)`. Nodes decode element-wise; the `headRefName`/`CLOSED`/
/// `!merged` re-filter drops a node the server should never have sent —
/// the filter is trusted not to drop, never trusted to narrow.
fn closed_page(data: &Value, alias: &str, head: &str) -> Option<ClosedPage> {
    let connection = data.get("repository")?.get(alias)?;
    let nodes = connection.get("nodes")?.as_array()?;
    let mut pulls = Vec::with_capacity(nodes.len());
    for node in nodes {
        let pr = serde_json::from_value::<ClosedPull>(node.clone()).ok()?;
        if pr.state == "CLOSED" && !pr.merged && pr.head_ref_name == head {
            pulls.push(pr.tracked());
        }
    }
    let info = connection.get("pageInfo")?;
    let next = if info.get("hasNextPage")?.as_bool()? {
        Some(info.get("endCursor")?.as_str()?.to_owned())
    } else {
        None
    };
    Some(ClosedPage { pulls, next })
}
/// Page `head`'s closed connection on its own from `cursor` until it is
/// finished. `Ok(false)` marks the branch `Unread` — a missing alias, a
/// null node or the page cap reached; a request error fails the whole
/// repository as a listing failure does.
async fn page_closed_branch(
    client: &Client,
    owner: &str,
    name: &str,
    head: &str,
    mut cursor: String,
    pulls: &mut Vec<Tracked>,
) -> Result<bool, Error> {
    let query = format!(
        "query ClosedPulls($owner: String!, $name: String!, $b0: String!, $after: String) {{ \
            repository(owner: $owner, name: $name) {{ \
                b0: pullRequests(headRefName: $b0, states: [CLOSED], first: {CLOSED_PAGE}, after: $after, \
                                 orderBy: {{field: CREATED_AT, direction: DESC}}) {{ \
                    pageInfo {{ hasNextPage endCursor }} nodes {{ {CLOSED_NODE} }} }} }} }}"
    );
    for _ in 0..client.max_pages() {
        let data = client
            .graphql::<Value>(
                &query,
                json!({"owner":owner,"name":name,"b0":head,"after":cursor}),
            )
            .await?;
        let Some(page) = closed_page(&data, "b0", head) else {
            return Ok(false);
        };
        pulls.extend(page.pulls);
        match page.next {
            Some(next) => cursor = next,
            None => return Ok(true),
        }
    }
    Ok(false)
}
/// The closed unmerged PRs of each branch in `branches` — one `ClosedPulls`
/// document per up to [`CLOSED_BRANCHES`] of them, each alias a `pullRequests` connection
/// filtered server-side on `headRefName`/`CLOSED` and paged on its own.
/// A branch ends `Err(Unread)` on a null or unreadable node, a missing
/// alias or an unfinished page — `admit` protects its plan — while a
/// request failure propagates as a listing failure does.
async fn closed_pulls(
    client: &Client,
    repo: &str,
    branches: &[String],
) -> Result<BTreeMap<String, Result<Vec<Tracked>, view::Unread>>, Error> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or(Error::Refused("invalid repository".into()))?;
    let mut out = BTreeMap::new();
    for chunk in branches.chunks(CLOSED_BRANCHES) {
        let parameters: String = (0..chunk.len())
            .map(|i| format!(", $b{i}: String!"))
            .collect();
        let fields: String = (0..chunk.len())
            .map(|i| {
                format!(
                    "b{i}: pullRequests(headRefName: $b{i}, states: [CLOSED], first: {CLOSED_PAGE}, \
                     orderBy: {{field: CREATED_AT, direction: DESC}}) {{ \
                     pageInfo {{ hasNextPage endCursor }} nodes {{ {CLOSED_NODE} }} }}"
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        let query = format!(
            "query ClosedPulls($owner: String!, $name: String!{parameters}) {{ \
                repository(owner: $owner, name: $name) {{ {fields} }} }}"
        );
        let mut variables = json!({"owner":owner, "name":name});
        for (i, head) in chunk.iter().enumerate() {
            variables[format!("b{i}")] = head.clone().into();
        }
        let data = client.graphql::<Value>(&query, variables).await?;
        for (i, head) in chunk.iter().enumerate() {
            let result = match closed_page(&data, &format!("b{i}"), head) {
                Some(page) => {
                    let mut pulls = page.pulls;
                    match page.next {
                        Some(cursor) => {
                            if page_closed_branch(client, owner, name, head, cursor, &mut pulls)
                                .await?
                            {
                                Ok(pulls)
                            } else {
                                Err(view::Unread)
                            }
                        }
                        None => Ok(pulls),
                    }
                }
                None => Err(view::Unread),
            };
            out.insert(head.clone(), result);
        }
    }
    Ok(out)
}
/// The body text of a pull request; `None` reads as empty, as indexing a
/// missing or null `body` did.
pub(crate) fn body(pr: &model::PullRequest) -> &str {
    pr.body.as_deref().unwrap_or("")
}
pub(crate) fn branch(pr: &model::PullRequest) -> &str {
    &pr.head.branch
}
/// Whether two GitHub repository names name the same repository: repository
/// names are case-insensitive.
pub fn same_repository(name: &str, other: &str) -> bool {
    name.eq_ignore_ascii_case(other)
}
pub(crate) fn same_repo(pr: &model::PullRequest, repo: &str) -> bool {
    pr.head
        .repo
        .as_ref()
        .is_some_and(|r| same_repository(&r.full_name, repo))
        && pr
            .base
            .repo
            .as_ref()
            .is_some_and(|r| same_repository(&r.full_name, repo))
}
pub fn owned_pr(pr: &model::PullRequest, actor: &str, repo: &str) -> bool {
    pr.user.as_ref().is_some_and(|u| u.login == actor)
        && same_repo(pr, repo)
        && marker_update(body(pr)).is_some()
}
/// The action a plan whose PR already says everything records: the PR is
/// left exactly as it is.
pub fn unchanged(repo: &str, branch: &str, pr: &model::PullRequest) -> PullRequestAction {
    action(repo, branch, Some(pr), PullRequestStatus::Unchanged, None)
}
fn action(
    repo: &str,
    name: &str,
    pr: Option<&model::PullRequest>,
    status: PullRequestStatus,
    reason: Option<String>,
) -> PullRequestAction {
    PullRequestAction {
        repository: repo.into(),
        branch: name.into(),
        number: pr.map(|p| p.number),
        url: pr.map(|p| p.html_url.clone()),
        status,
        reason,
    }
}
/// The pull request status an error leaves on an action: a race — the
/// repository changed under the run — goes stale so a rerun retries it, and
/// anything else is the request's error. Publishing and auto-merge report a
/// race the same way.
pub(crate) fn failure_status(error: &Error) -> PullRequestStatus {
    match error {
        Error::Raced(_) => PullRequestStatus::Stale,
        _ => PullRequestStatus::Error,
    }
}
/// The update key recorded by a patchula PR's ownership marker.
pub(crate) fn marker_update(text: &str) -> Option<String> {
    markers::ownership_marker(text).map(|m| m.update)
}
/// Whether an edit ticked a patchula control: re-check, add to batch,
/// remove from batch or take a tainted branch back.
pub fn controls_edited(before: &str, after: &str) -> bool {
    let controls = |text| -> BTreeSet<String> {
        markers::ticked_lines(text)
            .into_iter()
            .filter(|l| {
                l.ends_with(markers::RECHECK)
                    || l.ends_with(markers::ADD)
                    || l.contains(markers::REMOVE)
                    || l.ends_with(markers::TAKE_BACK)
            })
            .map(str::to_owned)
            .collect()
    };
    let (before, after) = (controls(before), controls(after));
    after.difference(&before).next().is_some()
}
/// Whether an edit to `pr`, whose body read `before`, is one the server
/// acknowledges with the rebasing banner as it arrives: it newly ticked
/// the re-check box of an open PR that shows no banner yet.
pub fn acknowledgeable(before: &str, pr: &model::PullRequest) -> bool {
    pr.state == "open" && !ticked(before) && ticked(body(pr)) && !banner::shown(body(pr))
}
/// Batched closures and batch PRs never suppress an update.
pub(crate) fn suppresses(pr: &model::PullRequest) -> bool {
    let body = body(pr);
    !markers::closed(body, markers::OBSOLETE)
        && !markers::closed(body, markers::BATCHED)
        && markers::section_json::<Vec<crate::batch::Item>>(body, markers::ITEMS, markers::PAYLOAD)
            .is_none()
}
pub fn checked(pr: &model::PullRequest) -> bool {
    ticked(body(pr))
}
/// Whether `text`'s one re-check box is ticked.
fn ticked(text: &str) -> bool {
    text.matches(markers::RECHECK).count() == 1
        && markers::ticked_lines(text)
            .iter()
            .any(|line| line.ends_with(markers::RECHECK))
}
/// Close an obsolete PR with its closure body; `_proof` is what makes the
/// closure certain.
async fn close_obsolete(
    client: &Client,
    repo: &str,
    number: u64,
    text: &str,
    _proof: &crate::Certain,
) -> Result<(), Error> {
    client
        .patch::<serde::de::IgnoredAny>(
            &format!("repos/{repo}/pulls/{number}"),
            json!({"state":"closed","body":text}),
        )
        .await?;
    Ok(())
}
/// What publishing one plan's PR came to: the body's settlement, when a
/// fresh body was drafted, and the PR written or the error.
struct Publication {
    unsettled: Option<bool>,
    result: Result<Published, Error>,
}
/// A PR one plan's publication left: its action, the PR as written, and
/// whether its body no longer shows a rebasing banner.
struct Published {
    action: PullRequestAction,
    pr: Tracked,
    unbannered: bool,
}
pub struct Lifecycle {
    repo: String,
    actor: String,
    base: String,
    /// The pull requests the reads supplied: the open ones, plus each
    /// planned branch's closed unmerged PRs the `ClosedPulls` read
    /// returned — enough for [`Self::closed_for`] to name a suppressor.
    pub(crate) prs: Vec<Tracked>,
    /// `branch → pull number` for each plan `admit` held `ClosedByOwner`:
    /// the suppressor the view's `closed_for` named, recorded at admission
    /// so the closed receipt's PR is that decision, not another search's.
    suppressors: BTreeMap<String, u64>,
    /// Every element of the reads decoded. `false` when one was
    /// unreadable: the set is then incomplete and every decision that
    /// depends on the whole set is blocked — per-plan decisions protect
    /// instead of creating, closing or holding, and `close_batched`
    /// refuses its set-wide target list. Per-element reads still apply:
    /// an unreadable PR is simply never the one acted on.
    complete: bool,
    pub actions: Vec<PullRequestAction>,
    /// Branches whose body this run holds a retryable fetch failure: no
    /// write receipt may settle them, so the next run renders them again.
    unsettled: BTreeSet<String>,
    pub(crate) recheck: Recheck,
    /// The inventory's merge settings, which the engine sets once the
    /// lifecycle is prepared.
    merge_settings: Option<crate::automerge::Settings>,
    maintenance_policy: patchula_config::Policy,
    maintenance_group: String,
    branch_permits: BTreeMap<String, BTreeSet<String>>,
    /// Update keys now carried by the batch PR; their PRs close as batched.
    batched: BTreeSet<String>,
    /// The server URL to advertise to the CLI, if any.
    pub(crate) server: Option<String>,
    /// The oldest `created_at` among the owned PRs the `prs.perHour` count
    /// covers — `None` when that read did not run or counted none. A
    /// `PerHour` hold first decays an hour after this instant, or an hour
    /// after the run when every counted PR is the run's own.
    pub per_hour_oldest: Option<DateTime<Utc>>,
    /// The run's evidence, folded once after lookup and before any write.
    /// Obsolete-PR closure and branch cleanup both decide on this one
    /// snapshot, so they never disagree about what is obsolete.
    evidence: crate::Evidence,
    /// What each PR this run closed as obsolete depended on, by head
    /// branch: cleanup decides its branch on the same answer.
    closed_obsolete: BTreeMap<String, crate::Depends>,
    /// The open PRs of his showing a rebasing banner: those carrying one
    /// when the lifecycle was prepared — the server's acknowledgement, or a
    /// run that stopped — and those this run's announcement wrote. A PR
    /// leaves the set once a body without a banner is written to it. The
    /// acknowledgement and withdrawal passes take the banner down even
    /// when someone closed or merged the PR since.
    bannered: BTreeSet<u64>,
    /// The PRs whose body this run wrote only to put up or change the
    /// tainted callout: writes no `updated` action records.
    marked: BTreeSet<u64>,
}
impl Lifecycle {
    /// What deleting `branch` depends on: the open PR of his on it, or
    /// the PR this run closed as obsolete there. A branch with neither is
    /// known by nothing and depends on everything.
    pub fn depends_of(&self, branch: &str) -> crate::Depends {
        if let Some(depends) = self.closed_obsolete.get(branch) {
            return depends.clone();
        }
        let owner = view::Owner {
            actor: &self.actor,
            repo: &self.repo,
        };
        let open: Vec<_> = self
            .prs
            .iter()
            .filter(|t| t.pr.state == "open" && owned_pr(&t.pr, owner.actor, owner.repo))
            .filter(|t| self::branch(&t.pr) == branch)
            .collect();
        match open.as_slice() {
            [one] => crate::Depends::of_tracked(one),
            _ => crate::Depends::Everything,
        }
    }
    /// Whether any branch deletion could be certain this run: a branch
    /// with no PR of his depends on everything, any other on its PR. When
    /// none could, cleanup does not even list the branches.
    pub fn may_clean_up(&self) -> bool {
        self.evidence.certain(&crate::Depends::Everything).is_some()
            || self
                .closed_obsolete
                .values()
                .any(|depends| self.evidence.certain(depends).is_some())
            || self
                .prs
                .iter()
                .filter(|t| t.pr.state == "open" && owned_pr(&t.pr, &self.actor, &self.repo))
                .any(|t| {
                    self.evidence
                        .certain(&crate::Depends::of_tracked(t))
                        .is_some()
                })
    }
    /// The proof that deleting `branch` is certain, from the evidence the
    /// lifecycle decided obsolescence on.
    pub fn certain_branch(&self, branch: &str) -> Option<crate::Certain> {
        self.evidence.certain(&self.depends_of(branch))
    }
    /// The run's one viewer login.
    pub(crate) fn actor(&self) -> &str {
        &self.actor
    }
    pub fn set_advertised_server(&mut self, url: Option<String>) {
        self.server = url;
    }
    pub fn set_merge_settings(&mut self, settings: crate::automerge::Settings) {
        self.merge_settings = Some(settings);
    }
    pub fn record_merges(&mut self, plans: &[Plan], actions: Vec<PullRequestAction>) {
        for plan in plans {
            if let Some(pr) = plan.restored_pr()
                && let Some(old) = self.prs.iter_mut().find(|p| p.pr.number == pr.pr.number)
            {
                old.clone_from(pr);
            }
        }
        self.actions
            .retain(|a| !actions.iter().any(|m| m.branch == a.branch));
        self.actions.extend(actions);
    }
    /// The open PRs of his the reads and writes left, or `None` when an
    /// element of the reads was unreadable.
    pub fn open_pulls(&self) -> Option<Vec<model::PullRequest>> {
        self.complete.then(|| {
            self.prs
                .iter()
                .filter(|p| p.pr.state == "open" && owned_pr(&p.pr, &self.actor, &self.repo))
                .map(|p| p.pr.clone())
                .collect()
        })
    }
    /// The repository the lifecycle runs on.
    pub fn repository(&self) -> &str {
        &self.repo
    }
    pub fn dashboard_prs(&self) -> Vec<Tracked> {
        self.prs
            .iter()
            .filter(|p| owned_pr(&p.pr, &self.actor, &self.repo))
            .cloned()
            .collect()
    }
    /// The closed unmerged PR `admit` held `plan` on — the same `Tracked`
    /// the view's `closed_for` returned, so the closed receipt names the
    /// PR the decision was made on.
    pub(crate) fn closed_for(&self, plan: &Plan) -> Option<&Tracked> {
        let number = self.suppressors.get(plan.action().branch.as_str())?;
        self.prs.iter().find(|t| t.pr.number == *number)
    }
    /// Authoritative inventory includes closed history and all pages. No cached
    /// decisions can suppress a newly closed PR or permit an over-budget create.
    /// The open pull requests come from `inventory` when the receipts path
    /// found it [`Listing::Inventory`], and from the REST listing otherwise.
    /// `inventory.actor` is the run's one viewer login.
    ///
    /// [`Listing::Inventory`]: crate::Listing::Inventory
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_with_controls(
        client: &Client,
        repository: &patchula_report::Repository,
        plans: &mut [Plan],
        config: &Config,
        now: DateTime<Utc>,
        recheck: Recheck,
        controls: &crate::dashboard::Controls,
        inventory: &crate::Inventory,
        listing: crate::Listing,
        evidence: &crate::Evidence,
    ) -> Result<Self, Error> {
        let actor = inventory.actor.as_str();
        let repo = repository.repository.as_str();
        let base = repository
            .commit
            .as_deref()
            .ok_or(Error::Refused("missing repository commit".into()))?;
        let default_branch = repository
            .default_branch
            .as_deref()
            .ok_or(Error::Refused("missing default branch".into()))?;
        let (prs, complete) = match listing {
            // Every ref decoded, every open PR and label read in full: the
            // inventory already holds what the listing would act on.
            crate::Listing::Inventory => (inventory.listed_pulls(), true),
            // The open listing decodes element-wise: a PR that fails stays
            // out of `items` and marks the set incomplete — see `complete`.
            crate::Listing::Rest => {
                let page = model::Page::<model::PullRequest>::decode(
                    client
                        .rest_pages(
                            &format!(
                                "repos/{repo}/pulls?state=open&sort=created&direction=desc&per_page=100"
                            ),
                            |_| false,
                        )
                        .await?,
                );
                (
                    page.items.into_iter().map(Tracked::from).collect(),
                    page.complete,
                )
            }
        };
        let mut state = Self {
            repo: repo.into(),
            actor: actor.into(),
            base: default_branch.into(),
            prs,
            suppressors: BTreeMap::new(),
            complete,
            actions: Vec::new(),
            unsettled: BTreeSet::new(),
            recheck,
            merge_settings: None,
            maintenance_policy: config.defaults.clone(),
            maintenance_group: config.lockfiles.group.clone(),
            branch_permits: controls.branch_permits.clone(),
            batched: controls.batched.clone(),
            server: None,
            per_hour_oldest: None,
            evidence: evidence.clone(),
            closed_obsolete: BTreeMap::new(),
            bannered: BTreeSet::new(),
            marked: BTreeSet::new(),
        };
        // Every open PR of his showing a banner, read off the listing
        // before any fresh read can see it closed: one someone closes
        // during preparation still loses its banner at the end of the run.
        state.bannered = state
            .prs
            .iter()
            .filter(|t| owned_pr(&t.pr, &state.actor, &state.repo) && banner::shown(body(&t.pr)))
            .map(|t| t.pr.number)
            .collect();
        let owner = view::Owner { actor, repo };
        // The hourly count only exists when `prs.perHour` is set: the pull
        // listing, walked only until a page ends with a PR created before
        // the last hour — an element
        // without a readable `created_at` never stops the walk.
        let mut recent = None;
        if state.complete && config.prs.per_hour.is_some() {
            let page = model::Page::<model::PullRequest>::decode(
                client
                    .rest_pages(
                        &format!(
                            "repos/{repo}/pulls?state=all&sort=created&direction=desc&per_page=100"
                        ),
                        |page: &[Value]| {
                            page.last()
                                .and_then(|pr| pr["created_at"].as_str())
                                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                                .is_some_and(|at| at < now - Duration::hours(1))
                        },
                    )
                    .await?,
            );
            state.complete &= page.complete;
            let recent_prs: Vec<Tracked> = page.items.into_iter().map(Tracked::from).collect();
            recent = Some(view::recent(&recent_prs, owner, now));
            state.per_hour_oldest = view::recent_oldest(&recent_prs, owner, now);
        }
        // Which branches `admit` will ask closed PRs about, and which open
        // owned PRs are obsolete, are decisions and live in the view; an
        // obsolete PR closes only when what it depends on is certain.
        let desired: BTreeSet<String> = plans.iter().map(|p| p.action().branch.clone()).collect();
        let (closed_branches, obsolete) = {
            let pulls = view::Pulls::from_open(state.prs.iter().collect(), recent, state.complete);
            let branches = if state.complete {
                view::closed_reads(&pulls, plans, controls, owner)
            } else {
                Vec::new()
            };
            let obsolete: BTreeMap<u64, (crate::Depends, crate::Certain)> =
                view::obsolete(&pulls, &desired, controls, owner)
                    .into_iter()
                    .filter_map(|tracked| {
                        let depends = crate::Depends::of_tracked(tracked);
                        let proof = state.evidence.certain(&depends)?;
                        Some((tracked.pr.number, (depends, proof)))
                    })
                    .collect();
            (branches, obsolete)
        };
        // The closed read supplies only the branches `closed_reads` named;
        // its PRs join `prs` so the receipt path's `closed_for` still finds
        // a held plan's suppressor.
        let closed = if closed_branches.is_empty() {
            BTreeMap::new()
        } else {
            closed_pulls(client, repo, &closed_branches).await?
        };
        for prs in closed.values().flatten() {
            state.prs.extend(prs.iter().cloned());
        }
        // The repository metadata does not change between pulls, so it is
        // fetched once for all obsolete PRs, on the first that needs it.
        let mut meta = None;
        for pr in &mut state.prs {
            let Some((depends, proof)) = obsolete.get(&pr.pr.number) else {
                continue;
            };
            let name = branch(&pr.pr).to_owned();
            let sha = pr.pr.head.sha.clone();
            // A branch with history that is not his is tainted: the PR
            // stays open and says so, once, until someone ticks the
            // callout's box for this very head to have him close it anyway.
            // The branch and the commits on it stay either way: cleanup
            // deletes only a branch that is wholly his.
            let ours =
                patchula_http::site::scope("obsolete", crate::owned(client, repo, &sha, actor))
                    .await?;
            let tainted =
                || Some("obsolete PR branch has unowned history; left open and untouched".into());
            let shown = taint::shown(body(&pr.pr));
            if !ours
                && shown.is_some_and(|shown| {
                    shown.taint == Taint::Obsolete && shown.head == sha && !shown.ticked
                })
            {
                state.actions.push(action(
                    repo,
                    &name,
                    Some(&pr.pr),
                    PullRequestStatus::Tainted,
                    tainted(),
                ));
                continue;
            }
            // Refresh the pull immediately before editing to catch user changes.
            let number = pr.pr.number;
            let fresh = patchula_http::site::scope(
                "obsolete",
                client.get_fresh::<model::PullRequest>(&format!("repos/{repo}/pulls/{number}")),
            )
            .await?;
            if !owned_pr(&fresh, actor, repo) || fresh.head.sha != sha {
                return Err(Error::Raced("obsolete PR changed during inspection; rerun"));
            }
            if fresh.state != "open" {
                state.actions.push(action(
                    repo,
                    &name,
                    Some(&fresh),
                    PullRequestStatus::Skipped,
                    Some("closed-by-owner: PR closed during this run; left closed".into()),
                ));
                *pr = Tracked::from(fresh);
                continue;
            }
            if !ours && taint::close_anyway(body(&fresh)).as_deref() != Some(sha.as_str()) {
                let fresh = match taint::with_callout(body(&fresh), Taint::Obsolete, &sha) {
                    Some(text) => {
                        let marked = patchula_http::site::scope(
                            "obsolete",
                            client.patch::<model::PullRequest>(
                                &format!("repos/{repo}/pulls/{number}"),
                                json!({"body":text}),
                            ),
                        )
                        .await?;
                        state.marked.insert(number);
                        marked
                    }
                    None => fresh,
                };
                state.actions.push(action(
                    repo,
                    &name,
                    Some(&fresh),
                    PullRequestStatus::Tainted,
                    tainted(),
                ));
                *pr = Tracked::from(fresh);
                continue;
            }
            // The base lease on deletion remains authoritative; don't close on
            // a stale extraction either. The repository's metadata does not
            // change between pulls, so it is fetched once for them all.
            if meta.is_none() {
                meta = Some(
                    patchula_http::site::scope(
                        "obsolete",
                        client.get_fresh::<model::Repository>(&format!("repos/{repo}")),
                    )
                    .await?,
                );
            }
            let meta = meta.as_ref().unwrap();
            if meta.default_branch != default_branch {
                return Err(Error::Raced(
                    "default branch changed before PR closure; rerun",
                ));
            }
            // The default branch's head is a lease on each closure: a base
            // that moved while earlier PRs closed must stop the next one.
            let head = patchula_http::site::scope(
                "obsolete",
                client.get_fresh::<model::BranchHead>(&format!(
                    "repos/{repo}/branches/{default_branch}"
                )),
            )
            .await?;
            if head.commit.sha != base {
                return Err(Error::Raced("base moved before obsolete PR closure; rerun"));
            }
            let text = closure(body(&fresh), Closure::Obsolete);
            patchula_http::site::scope(
                "obsolete",
                close_obsolete(client, repo, number, &text, proof),
            )
            .await?;
            state.closed_obsolete.insert(name.clone(), depends.clone());
            pr.mark_closed(text);
            // The closure body carries no banner.
            state.bannered.remove(&number);
            state.actions.push(action(
                repo,
                &name,
                Some(&pr.pr),
                PullRequestStatus::Closed,
                Some("superseded or already satisfied update".into()),
            ));
        }
        let mut pulls = view::Pulls::from_open(
            state.prs.iter().filter(|t| t.pr.state == "open").collect(),
            recent,
            state.complete,
        );
        for (head, result) in &closed {
            pulls.read_closed(
                head.clone(),
                result.as_ref().map_err(|_| view::Unread).map(|_| {
                    state
                        .prs
                        .iter()
                        .filter(|t| {
                            t.pr.state == "closed"
                                && t.pr.merged_at.is_none()
                                && branch(&t.pr) == head.as_str()
                        })
                        .collect()
                }),
            );
        }
        view::admit(&pulls, plans, controls, config, owner);
        // Record which PR `admit`'s `closed_for` held each `ClosedByOwner`
        // plan on: the receipt path's `closed_for` resolves by that number
        // so it names the same PR the decision read.
        for plan in plans.iter() {
            if plan.held(&crate::plan::Hold::ClosedByOwner)
                && let Ok(Some(suppressor)) = pulls.closed_for(plan, owner)
            {
                state
                    .suppressors
                    .insert(plan.action().branch.clone(), suppressor.pr.number);
            }
        }
        Ok(state)
    }

    /// The release-notes ranges `publish_with_sources` will fetch for these
    /// plans once publication settles their statuses — the same selection,
    /// read over `Planned`, the status every publish outcome is written
    /// over. It only fills the notes client's caches: a range a publish
    /// never asks for costs reads, not a different body; a range it asks
    /// for that this missed is fetched when the body renders.
    pub fn note_ranges(&self, plans: &[Plan]) -> Vec<(PackageId, String, String)> {
        self.ranges(
            plans.iter().filter(|p| {
                p.restored_pr().is_none() && p.action().status == BranchStatus::Planned
            }),
        )
    }
    /// The union of each filtered plan's release-notes ranges, bounded to
    /// eight keys a plan and skipping bodies the existing PR can reuse.
    fn ranges<'a>(
        &self,
        plans: impl Iterator<Item = &'a Plan>,
    ) -> Vec<(PackageId, String, String)> {
        let mut ranges = BTreeSet::new();
        let bodies = self.bodies();
        for plan in plans {
            let existing = self.open_pr(plan);
            let (_, marker) = bodies.intent(plan);
            if bodies.reusable(plan, existing.map(|t| &t.pr), &marker) {
                continue;
            }
            let mut plan_ranges = BTreeSet::new();
            for key in plan.changes().iter().filter_map(notes_key) {
                plan_ranges.insert(key);
                if plan_ranges.len() == crate::pr::body::RELEASES_PER_BODY {
                    break;
                }
            }
            ranges.extend(plan_ranges);
        }
        ranges.into_iter().collect()
    }
    pub async fn publish_with_sources(
        &mut self,
        client: &Client,
        sources: &patchula_notes::Client,
        plans: &mut [Plan],
    ) {
        let ranges = self.ranges(
            plans
                .iter()
                .filter(|p| p.restored_pr().is_none() && published(p.action().status)),
        );
        // The notes every body reads, read together first; what the run's
        // earlier prefetch already read comes from memory.
        sources.prefetch_release_notes(&ranges).await;
        // Each plan's PR is its own: its fresh read, head retries and body
        // overlap the others', while the client's write governor still
        // paces the mutations. The outcomes fold back in plan order.
        // The futures are built before the stream is awaited, which keeps
        // a spawned caller's future Send.
        let this = &*self;
        let publications: Vec<_> = plans
            .iter()
            .enumerate()
            .filter(|(_, p)| p.restored_pr().is_none() && published(p.action().status))
            .map(|(at, plan)| {
                async move { (at, this.publish_one(client, sources, plan).await) }.boxed()
            })
            .collect();
        let mut outcomes: BTreeMap<usize, Publication> = stream::iter(publications)
            .buffer_unordered(client.concurrency())
            .collect()
            .await;
        for (at, plan) in plans.iter().enumerate() {
            if let Some(pr) = plan.restored_pr() {
                self.actions
                    .push(unchanged(&self.repo, &plan.action().branch, &pr.pr));
                continue;
            }
            let Some(outcome) = outcomes.remove(&at) else {
                continue;
            };
            match outcome.unsettled {
                Some(true) => {
                    self.unsettled.insert(plan.action().branch.clone());
                }
                Some(false) => {
                    self.unsettled.remove(&plan.action().branch);
                }
                None => {}
            }
            match outcome.result {
                Ok(published) => {
                    self.actions.push(published.action);
                    if published.unbannered {
                        self.bannered.remove(&published.pr.pr.number);
                    }
                    let number = published.pr.pr.number;
                    if let Some(old) = self.prs.iter_mut().find(|p| p.pr.number == number) {
                        *old = published.pr;
                    } else {
                        self.prs.push(published.pr);
                    }
                }
                Err(error) => self.actions.push(action(
                    &self.repo,
                    &plan.action().branch,
                    None,
                    failure_status(&error),
                    Some(error.to_string()),
                )),
            }
        }
        self.mark_tainted(client, plans).await;
    }
    /// Marks the open PR of his on each tainted plan's branch with the
    /// callout for its taint and head, once. A PR the listing already shows
    /// with that callout is neither read again nor written; a callout for
    /// another head, ticked or not, is written over with a clear box. Otherwise the PR is
    /// read fresh and written only while it is still his, open, on the
    /// branch and at the head the write found tainted; the rest of his
    /// section stays as it is on GitHub, since the branch no longer holds
    /// what his plan would render. A plan with no open PR has nothing to
    /// mark.
    async fn mark_tainted(&mut self, client: &Client, plans: &[Plan]) {
        for plan in plans {
            let Some(taint) = plan.tainted() else {
                continue;
            };
            let name = plan.action().branch.as_str();
            let reason = plan.action().reason.clone();
            let Some(open) = self
                .open_pr(plan)
                .filter(|t| owned_pr(&t.pr, &self.actor, &self.repo))
                .cloned()
            else {
                continue;
            };
            let head = plan.action().previous_commit.as_deref().unwrap_or("");
            if taint::shown(body(&open.pr))
                .is_some_and(|shown| shown.taint == taint && shown.head == head)
            {
                self.actions.push(action(
                    &self.repo,
                    name,
                    Some(&open.pr),
                    PullRequestStatus::Tainted,
                    reason,
                ));
                continue;
            }
            let number = open.pr.number;
            let path = format!("repos/{}/pulls/{number}", self.repo);
            let result: Result<(model::PullRequest, bool), Error> = async {
                let fresh = patchula_http::site::scope(
                    "pr-fresh",
                    client.get_fresh::<model::PullRequest>(&path),
                )
                .await?;
                if !owned_pr(&fresh, &self.actor, &self.repo)
                    || branch(&fresh) != name
                    || !same_owner(body(&fresh), body(&open.pr))
                {
                    return Err(Error::Refused(
                        "PR ownership marker or repository changed during this run; left untouched"
                            .into(),
                    ));
                }
                if fresh.state != "open" {
                    return Ok((fresh, false));
                }
                if fresh.head.sha != head {
                    return Err(Error::Raced(
                        "PR head moved after its branch was found tainted; rerun",
                    ));
                }
                let Some(text) = taint::with_callout(body(&fresh), taint, head) else {
                    return Ok((fresh, false));
                };
                let marked = client
                    .patch::<model::PullRequest>(&path, json!({"body":text}))
                    .await?;
                Ok((marked, true))
            }
            .await;
            match result {
                Ok((pr, wrote)) => {
                    let (status, reason) = if pr.state == "open" {
                        (PullRequestStatus::Tainted, reason)
                    } else {
                        (
                            PullRequestStatus::Skipped,
                            Some("closed-by-owner: PR closed during this run; left closed".into()),
                        )
                    };
                    self.actions
                        .push(action(&self.repo, name, Some(&pr), status, reason));
                    if wrote {
                        self.marked.insert(number);
                    }
                    if let Some(old) = self.prs.iter_mut().find(|p| p.pr.number == number) {
                        *old = Tracked::from(pr);
                    }
                }
                Err(error) => self.actions.push(action(
                    &self.repo,
                    name,
                    Some(&open.pr),
                    failure_status(&error),
                    Some(error.to_string()),
                )),
            }
        }
    }
    /// Whether this run wrote a PR body only to put up or change a tainted
    /// callout: a write no `updated` action records.
    pub fn marked_tainted(&self) -> bool {
        !self.marked.is_empty()
    }
    /// Close each open update PR the batch now carries, once the batch PR is
    /// published. The batched marker keeps the closure from suppressing the
    /// update, so removing it from the batch brings back an individual PR.
    pub async fn close_batched(&mut self, client: &Client, plans: &[Plan]) -> Result<(), Error> {
        if !self.complete {
            // The target list is read off the whole listing; an unreadable
            // PR could be a batch member or the batch PR itself.
            return Err(Error::Refused(
                "repository pull request list is incomplete".into(),
            ));
        }
        let Some(plan) = plans.iter().find(|p| p.batch_items().is_some()) else {
            return Ok(());
        };
        if !published(plan.action().status) {
            return Ok(());
        }
        let Some(number) = self.open_pr(plan).map(|p| p.pr.number) else {
            return Ok(());
        };
        let targets: Vec<_> = self
            .prs
            .iter()
            .filter(|p| {
                p.pr.state == "open"
                    && branch(&p.pr) != plan.action().branch
                    && owned_pr(&p.pr, &self.actor, &self.repo)
                    && marker_update(body(&p.pr)).is_some_and(|u| self.batched.contains(&u))
            })
            .map(|p| p.pr.number)
            .collect();
        for target in targets {
            let path = format!("repos/{}/pulls/{target}", self.repo);
            let fresh = client.get_fresh::<model::PullRequest>(&path).await?;
            if fresh.state != "open"
                || !owned_pr(&fresh, &self.actor, &self.repo)
                || !marker_update(body(&fresh)).is_some_and(|u| self.batched.contains(&u))
            {
                continue;
            }
            // Note the batch PR in the body as we close so no separate
            // comment (and extra notification) is posted.
            let text = closure(body(&fresh), Closure::Batched(number));
            let closed = client
                .patch::<model::PullRequest>(&path, json!({"state":"closed","body":text}))
                .await?;
            let reason = format!("moved to the batch PR #{number}");
            self.actions.push(action(
                &self.repo,
                branch(&closed),
                Some(&closed),
                PullRequestStatus::Closed,
                Some(reason),
            ));
            // The closure body carries no banner.
            self.bannered.remove(&target);
            if let Some(old) = self.prs.iter_mut().find(|p| p.pr.number == target) {
                *old = Tracked::from(closed);
            }
        }
        Ok(())
    }
    /// Shows the rebasing banner on the open PR of each plan this run
    /// rebuilds where the wait is real: one whose lockfiles are
    /// regenerated, or one whose re-check box is ticked. A PR already
    /// showing one, from the server's acknowledgement or a run that
    /// stopped mid-rebuild, is left as it is. The banner is a courtesy:
    /// a failed write is logged and the rebuild goes on.
    pub async fn announce(&mut self, client: &Client, plans: &[Plan]) {
        let (repo, actor) = (self.repo.as_str(), self.actor.as_str());
        // Each banner is its own PR's read and write, so they overlap; the
        // results are applied in the announcements' order.
        // The futures are collected before they are streamed: a stream that
        // maps through a closure trips the compiler's `Send` check.
        let writes: Vec<_> = self
            .announcements(plans)
            .into_iter()
            .map(|(open, rebuild)| async move {
                let number = open.pr.number;
                let expected = body(&open.pr);
                let result =
                    show_banner(client, repo, number, actor, Some(expected), rebuild).await;
                (number, result)
            })
            .collect();
        let shown: Vec<_> = stream::iter(writes)
            .buffered(client.concurrency().clamp(1, PARALLEL_BANNERS))
            .collect()
            .await;
        for (number, result) in shown {
            match result {
                Ok(Some(shown)) => {
                    self.bannered.insert(number);
                    if let Some(old) = self.prs.iter_mut().find(|p| p.pr.number == number) {
                        *old = Tracked::from(shown);
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(repo = %self.repo, pr = number, %error,
                    "rebasing banner not shown"),
            }
        }
    }
    /// Whether this run's PRs carry a rebasing banner, or `announce` would
    /// put one up for `plans`: a run that may stop with a banner up first
    /// forgets its repository's stored answer for the sweep.
    pub fn may_leave_banners(&self, plans: &[Plan]) -> bool {
        !self.bannered.is_empty() || !self.announcements(plans).is_empty()
    }
    /// The open PRs `announce` puts a banner on for `plans`, with why.
    fn announcements(&self, plans: &[Plan]) -> Vec<(Tracked, Rebuild)> {
        plans
            .iter()
            .filter(|p| p.restored_pr().is_none() && p.action().status == BranchStatus::Planned)
            .filter_map(|plan| {
                let open = self.open_pr(plan).filter(|t| {
                    owned_pr(&t.pr, &self.actor, &self.repo) && !banner::shown(body(&t.pr))
                })?;
                let rebuild = if plan.owes_lockfiles() {
                    Rebuild::Lockfiles
                } else if plan.retry() && checked(&open.pr) {
                    Rebuild::Recheck
                } else {
                    return None;
                };
                Some((open.clone(), rebuild))
            })
            .collect()
    }
    /// Unticks the re-check box and takes the rebasing banner down on every
    /// open PR of his that still carries either: the PRs this run did not
    /// rewrite, a failed or held branch attempt's included. Its diagnostic
    /// remains in the report and the operator can explicitly request
    /// another attempt. A PR still showing a banner that someone closed or
    /// merged since loses its banner too, in a body-only write. Every PR is
    /// tried; the first failure is returned after the rest.
    pub async fn acknowledge(&mut self, client: &Client) -> Result<(), Error> {
        self.clear(client, true).await
    }
    /// Takes down the rebasing banners and leaves every ticked re-check box
    /// ticked: for a run that stops after announcing and before its
    /// rebuilds, whose ticks the next run must still honour.
    pub async fn withdraw(&mut self, client: &Client) -> Result<(), Error> {
        self.clear(client, false).await
    }
    /// [`Self::acknowledge`], unticking the boxes when `untick` is set.
    async fn clear(&mut self, client: &Client, untick: bool) -> Result<(), Error> {
        let pending = |pr: &model::PullRequest| untick && checked(pr) || banner::shown(body(pr));
        let (repo, actor) = (self.repo.as_str(), self.actor.as_str());
        // A bannered PR this run's own rewrite already cleared has left
        // the set; one last seen closed still needs its banner down.
        let targets: Vec<(usize, u64, bool)> = self
            .prs
            .iter()
            .enumerate()
            .filter_map(|(index, pr)| {
                let number = pr.pr.number;
                let bannered = self.bannered.contains(&number);
                (owned_pr(&pr.pr, actor, repo)
                    && (pr.pr.state == "open" && pending(&pr.pr)
                        || bannered && pr.pr.state != "open"))
                    .then_some((index, number, bannered))
            })
            .collect();
        // Each PR is its own read and write, so they overlap; every one is
        // tried, and the results are applied in the listing's order.
        let writes: Vec<_> = targets
            .into_iter()
            .map(|(index, number, bannered)| async move {
                let path = format!("repos/{repo}/pulls/{number}");
                let result = async {
                    let fresh = client.get_fresh::<model::PullRequest>(&path).await?;
                    if !owned_pr(&fresh, actor, repo) {
                        return Ok(None);
                    }
                    let text = if fresh.state == "open" && pending(&fresh) {
                        if untick {
                            banner::without_banner(&unticked(body(&fresh))).into_owned()
                        } else {
                            banner::without_banner(body(&fresh)).into_owned()
                        }
                    } else if bannered && banner::shown(body(&fresh)) {
                        banner::without_banner(body(&fresh)).into_owned()
                    } else {
                        return Ok(None);
                    };
                    client
                        .patch::<model::PullRequest>(&path, json!({"body":text}))
                        .await
                        .map(Some)
                }
                .await;
                (index, number, result)
            })
            .collect();
        let results: Vec<_> = stream::iter(writes)
            .buffered(client.concurrency().clamp(1, PARALLEL_BANNERS))
            .collect()
            .await;
        let mut first = None;
        for (index, number, result) in results {
            match result {
                Ok(Some(written)) => {
                    if !banner::shown(body(&written)) {
                        self.bannered.remove(&number);
                    }
                    self.prs[index] = Tracked::from(written);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(repo = %self.repo, pr = number, %error,
                        "PR checkbox or banner not acknowledged");
                    first.get_or_insert(Error::from(error));
                }
            }
        }
        first.map_or(Ok(()), Err)
    }
    /// Publish `plan`'s PR, reading the lifecycle only: what changed comes
    /// back for [`Self::publish_with_sources`] to fold in.
    async fn publish_one(
        &self,
        client: &Client,
        sources: &patchula_notes::Client,
        plan: &Plan,
    ) -> Publication {
        if self.bodies().reserved(plan) > BODY_LIMIT {
            // Name what fills the fixed part of the body: the permits, the
            // batch's items, or the markers of a large group.
            let why = if self.branch_permits.contains_key(&plan.action().branch) {
                "manual release-age evidence exceeds the PR body budget; split this update group"
            } else if plan.batch_items().is_some() {
                "the batch PR's items exceed the PR body budget; take some updates out of the batch"
            } else {
                "the PR body's markers exceed its budget; split this update group"
            };
            return Publication {
                unsettled: None,
                result: Err(Error::Refused(why.into())),
            };
        }
        let existing = self.open_pr(plan);
        let (text, unsettled) = self.render(sources, plan, existing.map(|t| &t.pr)).await;
        Publication {
            unsettled,
            result: self.write_pr(client, plan, existing, text).await,
        }
    }
    /// Create or update `plan`'s PR with body `text`, then its labels and
    /// auto-merge.
    async fn write_pr(
        &self,
        client: &Client,
        plan: &Plan,
        existing: Option<&Tracked>,
        text: String,
    ) -> Result<Published, Error> {
        let title = title(plan);
        let path = format!("repos/{}/pulls", self.repo);
        let (mut pr, status) = if let Some(pr) = existing {
            // A user can close a PR while branches are being written. Never
            // reopen it; the next inventory applies closed-target suppression.
            let number = pr.pr.number;
            let mut attempt = 0;
            let fresh = loop {
                let fresh = patchula_http::site::scope(
                    "pr-fresh",
                    client.get_fresh::<model::PullRequest>(&format!("{path}/{number}")),
                )
                .await?;
                if !owned_pr(&fresh, &self.actor, &self.repo)
                    || branch(&fresh) != plan.action().branch
                    || !same_owner(body(&fresh), body(&pr.pr))
                {
                    return Err(Error::Refused(
                        "PR ownership marker or repository changed during this run; left untouched"
                            .into(),
                    ));
                }
                if fresh.state != "open" {
                    return Ok(Published {
                        action: action(
                            &self.repo,
                            &plan.action().branch,
                            Some(&fresh),
                            PullRequestStatus::Skipped,
                            Some("closed-by-owner: PR closed during this run; left closed".into()),
                        ),
                        pr: Tracked::from(fresh),
                        unbannered: false,
                    });
                }
                if fresh.head.sha == plan.action().commit.as_deref().unwrap_or("") {
                    break fresh;
                }
                // Only the exact head verified before our publication is an
                // expected stale value. Never retry an unfamiliar commit.
                if fresh.head.sha != plan.action().previous_commit.as_deref().unwrap_or("") {
                    return Err(Error::Raced(
                        "PR head moved after branch publication to an unexpected commit; rerun",
                    ));
                }
                if attempt == HEAD_RETRIES {
                    return Err(Error::Raced(
                        "PR head has not reflected our published commit after bounded retries; rerun",
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(HEAD_RETRY_MS << attempt))
                    .await;
                attempt += 1;
            };
            // Keep what others wrote as of this read, not the inventory's.
            let text = with_foreign(text, body(&fresh));
            if fresh.title == title
                && body_hash(body(&fresh)) == body_hash(&text)
                && fresh.base.branch == self.base
            {
                (Tracked::from(fresh), PullRequestStatus::Unchanged)
            } else {
                let updated = client
                    .patch::<model::PullRequest>(
                        &format!("{path}/{number}"),
                        json!({"title":title,"body":text,"base":self.base}),
                    )
                    .await?;
                (Tracked::from(updated), PullRequestStatus::Updated)
            }
        } else {
            let created = client.post::<model::PullRequest>(&path,json!({"title":title,"body":text,"head":plan.action().branch,"base":self.base,"maintainer_can_modify":false})).await?;
            (Tracked::from(created), PullRequestStatus::Created)
        };
        let number = pr.pr.number;
        let labels: BTreeSet<_> = plan
            .changes()
            .iter()
            .flat_map(|c| c.labels.iter().cloned())
            .chain(
                plan.is_maintenance()
                    .then_some(&self.maintenance_policy.labels)
                    .into_iter()
                    .flatten()
                    .cloned(),
            )
            .collect();
        let existing: BTreeSet<_> = pr.pr.labels.iter().map(|l| l.name.clone()).collect();
        if !labels.is_subset(&existing) {
            let labels: BTreeSet<_> = labels.union(&existing).cloned().collect();
            client
                .put::<serde::de::IgnoredAny>(
                    &format!("repos/{}/issues/{number}/labels", self.repo),
                    json!({"labels":labels}),
                )
                .await?;
            pr.set_labels(labels);
        }
        let merge = merge_requested(plan, &self.maintenance_policy);
        let enabled = pr.pr.auto_merge.is_some();
        let mut native = enabled;
        if merge && !enabled {
            // The inventory read them; a lifecycle without them is a broken
            // invariant, refused rather than read another way.
            let settings = self.merge_settings.as_ref().ok_or(Error::Refused(
                "repository merge settings missing from the inventory".into(),
            ))?;
            if settings.native {
                let method = settings.method.as_ref().ok_or(Error::Refused(
                    "repository has no enabled merge method".into(),
                ))?;
                // A PR that is already mergeable cannot take auto-merge; the
                // Count's own merge handles it on a later run.
                native = crate::automerge::enable_native(
                    client,
                    &pr.pr.node_id,
                    method,
                    &json!(plan.action().commit),
                )
                .await?
                    == crate::automerge::Native::Enabled;
            }
        } else if !merge && enabled {
            client
                .graphql::<DisableAutoMergeData>(
                    DISABLE_AUTO_MERGE,
                    json!({"input":{"pullRequestId":pr.pr.node_id}}),
                )
                .await?;
        }
        pr.set_auto_merge(merge && native);
        if merge && !native {
            pr.set_merge_note(Some(MergeNote::Waiting));
        } else if merge && pr.pr.auto_merge.is_some() {
            pr.set_merge_note(Some(MergeNote::Native));
        }
        let action = action(
            &self.repo,
            &plan.action().branch,
            Some(&pr.pr),
            status,
            None,
        );
        pr.mark_open();
        Ok(Published {
            action,
            unbannered: !banner::shown(body(&pr.pr)),
            pr,
        })
    }

    /// The open PR on `plan`'s branch in this repository, if any.
    fn open_pr(&self, plan: &Plan) -> Option<&Tracked> {
        self.prs.iter().find(|p| {
            p.pr.state == "open"
                && branch(&p.pr) == plan.action().branch
                && same_repo(&p.pr, &self.repo)
        })
    }
    /// The fields body writing reads, as one value.
    fn bodies(&self) -> Bodies<'_> {
        Bodies {
            recheck: self.recheck,
            server: self.server.as_deref(),
            branch_permits: &self.branch_permits,
            maintenance_group: &self.maintenance_group,
        }
    }
    /// The body a plan's PR carries: the one it has, when nothing it
    /// records changed, or a fresh draft the run's fetches fill. With it,
    /// whether a fetch for a fresh draft failed in a way a later run may
    /// not repeat; `None` for a reused body.
    async fn render(
        &self,
        sources: &patchula_notes::Client,
        plan: &Plan,
        existing: Option<&model::PullRequest>,
    ) -> (String, Option<bool>) {
        let bodies = self.bodies();
        let (_, marker) = bodies.intent(plan);
        if let Some(pr) = existing.filter(|_| bodies.reusable(plan, existing, &marker)) {
            // Rebases, label reconciliation and receipt repair do not change
            // body inputs. Reuse their notes without metadata or network reads,
            // less any banner, which only the rebuild in progress needed.
            // A tainted callout goes too: the branch is his again.
            let text = banner::without_banner(body(pr));
            return (taint::without_callout(&text).into_owned(), None);
        }
        let mut draft = bodies.draft(plan);
        // The draft asks for each key once; the notes client keeps every
        // read the fetches share, across plans too.
        while let Some(key) = draft.next() {
            let note = {
                use crate::pr::body::Fetched;
                match sources.release_notes(&key.0, &key.1, &key.2).await {
                    Ok(note) => Fetched::Read(note),
                    Err(error) if !lasting(&error, &key.0) => {
                        tracing::warn!(
                            package = %key.0.name,
                            from = %key.1,
                            to = %key.2,
                            %error,
                            "release notes fetch failed; the next run retries it"
                        );
                        Fetched::Transient
                    }
                    // A lasting failure settles: another run would fail the
                    // same way. The source, when it resolved, keeps its link.
                    Err(error) => {
                        let source = sources
                            .source_repository(&key.0, &key.2)
                            .await
                            .ok()
                            .flatten();
                        tracing::debug!(
                            package = %key.0.name,
                            from = %key.1,
                            to = %key.2,
                            %error,
                            resolved = source.is_some(),
                            "release notes not read"
                        );
                        Fetched::Lasting(source)
                    }
                }
            };
            draft.push(&note);
        }
        let unsettled = draft.unsettled();
        (draft.finish(), Some(unsettled))
    }
    /// Whether `plan`'s body holds a fetch failure a later run may not
    /// repeat, so no receipt may settle it.
    pub(crate) fn unsettled(&self, plan: &Plan) -> bool {
        self.unsettled.contains(&plan.action().branch)
    }
}
/// Shows the rebasing banner for `rebuild` on PR `number`, read fresh so
/// what others wrote meanwhile is kept: only an open PR of his, whose
/// ownership marker still matches `expected`'s when given, and which shows
/// no banner yet. `None` when it took none.
async fn show_banner(
    client: &Client,
    repo: &str,
    number: u64,
    actor: &str,
    expected: Option<&str>,
    rebuild: Rebuild,
) -> Result<Option<model::PullRequest>, Error> {
    let path = format!("repos/{repo}/pulls/{number}");
    let fresh = client.get_fresh::<model::PullRequest>(&path).await?;
    if fresh.state != "open"
        || !owned_pr(&fresh, actor, repo)
        || expected.is_some_and(|expected| !same_owner(body(&fresh), expected))
        || (rebuild == Rebuild::Recheck && !checked(&fresh))
    {
        return Ok(None);
    }
    let Some(text) =
        banner::with_banner(body(&fresh), &banner::banner(rebuild, &fresh.base.branch))
    else {
        return Ok(None);
    };
    Ok(Some(
        client
            .patch::<model::PullRequest>(&path, json!({"body":text}))
            .await?,
    ))
}
/// The server's acknowledgement of a ticked re-check box: the rebasing
/// banner on PR `number`, written as the tick arrives rather than when the
/// queued run reaches the repository. The box stays ticked for that run to
/// pick up. Whether a banner was written.
pub async fn acknowledge_tick(
    client: &Client,
    repo: &str,
    number: u64,
    actor: &str,
) -> Result<bool, Error> {
    Ok(
        show_banner(client, repo, number, actor, None, Rebuild::Recheck)
            .await?
            .is_some(),
    )
}

/// Whether a release-notes fetch for `id` that failed with `error` would
/// fail the same way on every run: an unsafe package name or a tool name
/// mise's policy refuses, a package or
/// release the upstream does not know, an upstream answer the notes cannot
/// use. Anything else — the network, a server error, a rate limit, the
/// cache, a garbled answer, a refused credential — may pass, so it stays
/// unsettled. A memoised failure keeps only its kind, so of those only
/// `NotFound` reads as lasting.
pub(crate) fn lasting(error: &patchula_notes::Error, id: &PackageId) -> bool {
    use patchula_words::LookupErrorKind;
    if !patchula_datasource::package_name_safe(&id.name)
        || (id.source == patchula_words::Source::Mise && patchula_mise::check(&id.name).is_err())
    {
        return true;
    }
    match error {
        patchula_notes::Error::Upstream(_)
        | patchula_notes::Error::Source(patchula_datasource::Error::Invalid) => true,
        patchula_notes::Error::Source(error) => error.kind() == LookupErrorKind::NotFound,
        patchula_notes::Error::Earlier(failure) => failure.kind == LookupErrorKind::NotFound,
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    use crate::plan::testing::action;

    fn change(merge: bool) -> crate::Change {
        crate::Change {
            merge,
            release_notes: false,
            ..crate::plan::testing::change("a")
        }
    }

    /// Maintenance follows the repository's merge policy alone; other plans
    /// merge only when every change opts in, and never with a lockfile pending.
    #[test]
    fn merge_requests_follow_policy_opt_ins_and_lockfile_readiness() {
        let mut config = patchula_config::defaults().unwrap();
        let plan = crate::plan::testing::Draft::new(action("patchula/mise"))
            .maintenance()
            .build();
        config.defaults.merge = true;
        assert!(merge_requested(&plan, &config.defaults));
        config.defaults.merge = false;
        assert!(!merge_requested(&plan, &config.defaults));
        // An ordinary plan merges only when every change asks for it.
        let plan = crate::plan::testing::Draft::from(plan).update().build();
        config.defaults.merge = true;
        assert!(!merge_requested(&plan, &config.defaults));
        let plan = crate::plan::testing::Draft::from(plan)
            .changes(vec![change(true)])
            .build();
        assert!(merge_requested(&plan, &config.defaults));
        let plan = crate::plan::testing::Draft::from(plan)
            .change(change(false))
            .build();
        assert!(!merge_requested(&plan, &config.defaults));
        // A pending lockfile never merges, policy or opt-ins regardless.
        let mut pending_action = action("patchula/b");
        pending_action.lockfile_pending = true;
        let pending = crate::plan::testing::Draft::new(pending_action)
            .maintenance()
            .build();
        assert!(!merge_requested(&pending, &config.defaults));
    }
}

#[cfg(test)]
mod tracked_tests {
    use super::*;

    fn node(labels: serde_json::Value) -> crate::receipts::InventoryPr {
        serde_json::from_value(serde_json::json!({
            "number": 1, "id": "PR_node1",
            "url": "https://github.com/o/r/pull/1",
            "title": "chore(deps): bump serde", "body": "Bumps.",
            "headRefName": "patchula/serde-2.x", "headRefOid": "s",
            "baseRefName": "main",
            "isDraft": false, "createdAt": "2025-01-01T00:00:00Z", "updatedAt": "2025-01-01T00:00:00Z", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "author": {"__typename": "Bot", "login": "patchula"},
            "headRepository": {"nameWithOwner": "o/r"},
            "baseRepository": {"nameWithOwner": "o/r"},
            "labels": labels,
            "autoMergeRequest": null
        }))
        .expect("a complete inventory pull request")
    }

    /// A PR whose label page is missing or unreadable is not a lifecycle
    /// pull: it must not settle, restore, batch or render as though the
    /// labels were absent.
    #[test]
    fn an_inventory_pr_with_incomplete_labels_is_untracked() {
        assert!(tracked_pr(&node(serde_json::Value::Null)).is_none());
        assert!(
            tracked_pr(&node(serde_json::json!({
                "nodes": [{"name": "dependencies"}, null],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            })))
            .is_none()
        );
        assert!(
            tracked_pr(&node(serde_json::json!({
                "nodes": [{"name": "dependencies"}],
                "pageInfo": {"hasNextPage": true, "endCursor": "c"}
            })))
            .is_none()
        );
        let tracked = tracked_pr(&node(serde_json::json!({
            "nodes": [{"name": "dependencies"}],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        })))
        .unwrap();
        assert_eq!(tracked.pr.labels[0].name, "dependencies");
        assert_eq!(tracked.pr.user.unwrap().login, "patchula[bot]");
    }
}

#[cfg(test)]
mod closed_pulls_tests {
    use super::*;
    use patchula_github::Network;
    use std::path::Path;
    use std::sync::Arc;

    /// The recorded `sweepies/count-patchula` closed read: three real
    /// branches' `ClosedPulls` aliases replay through the production
    /// decoder and every returned pull projects onto `Tracked` — closed,
    /// unmerged, on the requested branch, its GraphQL `id` the `node_id`.
    /// Recording needs a `GITHUB_TOKEN`/`GH_TOKEN` and `PATCHULA_RECORD=1`.
    #[tokio::test]
    async fn closed_pulls_decode_the_recorded_repository() {
        let recording = patchula_testkit::recording();
        let token = if recording {
            std::env::var(patchula_testkit::GITHUB_TOKEN_VAR)
                .or_else(|_| std::env::var(patchula_testkit::GH_TOKEN_VAR))
                .expect("fixture recording requires an existing GITHUB_TOKEN or GH_TOKEN")
        } else {
            "offline-test-credential".into()
        };
        let cache = patchula_cache::Cache::open(":memory:", Default::default())
            .await
            .unwrap();
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/github/closed-pulls.json");
        let redactor = patchula_testkit::Redactor::default().with_literals([token.clone()]);
        let transport =
            patchula_testkit::from_env(&path, redactor, || Ok(Arc::new(Network::new()?))).unwrap();
        let client = Client::with_transport(&token, cache, Default::default(), transport).unwrap();
        let branches = [
            "patchula/uv-0.x".to_owned(),
            "patchula/node-24.x".to_owned(),
            "patchula/batch".to_owned(),
        ];
        let read = closed_pulls(&client, "sweepies/count-patchula", &branches)
            .await
            .unwrap();
        assert_eq!(read.len(), 3, "{read:?}");
        for branch in &branches {
            let pulls = read[branch]
                .as_ref()
                .unwrap_or_else(|_| panic!("{branch} unread"));
            for tracked in pulls {
                assert_eq!(tracked.pr.state, "closed");
                assert!(tracked.pr.merged_at.is_none());
                assert_eq!(tracked.pr.head.branch, *branch);
                assert!(!tracked.pr.node_id.is_empty());
            }
        }
        // The real repository keeps a closed unmerged pull on at least one
        // of these branches, so the projection was exercised.
        assert!(
            read.values()
                .any(|pulls| pulls.as_ref().is_ok_and(|p| !p.is_empty()))
        );
    }
}

#[cfg(test)]
mod notes_failure_tests {
    use super::lasting;
    use patchula_config::PackageId;
    use patchula_datasource::{Error, Failure};
    use patchula_github::Error as GithubError;
    use patchula_http::{CacheError, Error as HttpError};
    use patchula_notes::Error as NotesError;
    use patchula_words::{LookupErrorKind, Source};

    /// Only a condition every run would repeat settles; the network, the
    /// cache, a garbled answer and every other fault stay unsettled.
    #[test]
    fn only_lasting_notes_failures_settle() {
        let id = PackageId::public(Source::Npm, "left-pad");
        let source = |error| NotesError::Source(error);
        let earlier = |kind| {
            NotesError::Earlier(Failure {
                kind,
                message: String::new(),
            })
        };
        for passing in [
            source(Error::Http(CacheError::Transport(HttpError::Timeout))),
            source(Error::Http(CacheError::Status(503))),
            source(Error::Http(CacheError::Status(429))),
            source(Error::Http(CacheError::Status(403))),
            source(Error::RateLimit(60)),
            source(Error::Http(CacheError::Worker)),
            source(Error::Http(CacheError::Document)),
            source(Error::Cache(patchula_cache::Error::Io(
                std::io::Error::other("database is locked"),
            ))),
            source(Error::Github(GithubError::Pagination)),
            earlier(LookupErrorKind::Network),
            earlier(LookupErrorKind::Parse),
            earlier(LookupErrorKind::Other),
        ] {
            assert!(!lasting(&passing, &id), "{passing}");
        }
        for repeating in [
            source(Error::Http(CacheError::Status(404))),
            source(Error::Http(CacheError::Status(410))),
            source(Error::Invalid),
            earlier(LookupErrorKind::NotFound),
            NotesError::Upstream("missing release alias"),
        ] {
            assert!(lasting(&repeating, &id), "{repeating}");
        }
        // An unsafe name, or a tool name mise refuses, never resolves,
        // whatever the read said.
        let unsafe_name = PackageId::public(Source::Npm, "../etc");
        assert!(lasting(&earlier(LookupErrorKind::Other), &unsafe_name));
        let refused = PackageId::public(Source::Mise, "@scope/package");
        assert!(lasting(&earlier(LookupErrorKind::Other), &refused));
        assert!(!lasting(
            &earlier(LookupErrorKind::Other),
            &PackageId::public(Source::Mise, "node")
        ));
    }
}

#[cfg(test)]
mod acknowledgeable_tests {
    use super::*;

    fn pr(state: &str, body: &str) -> model::PullRequest {
        serde_json::from_value(json!({
            "number": 1, "node_id": "PR_node1", "html_url": "https://github.com/o/r/pull/1",
            "state": state, "title": "Update", "labels": [], "body": body,
            "user": {"login": "patchula[bot]"},
            "head": {"ref": "patchula/a-1.x", "sha": "a", "repo": {"full_name": "o/r"}},
            "base": {"ref": "main", "repo": {"full_name": "o/r"}}
        }))
        .unwrap()
    }

    /// Only a new tick on an open PR showing no banner yet is worth the
    /// server's read: a closed PR, a box already ticked and a PR whose
    /// banner is up are not.
    #[test]
    fn only_a_new_tick_on_an_open_unbannered_pr_is_acknowledged() {
        let ownership = format!(
            "{}{} -->",
            markers::OWNERSHIP,
            json!({"version":1,"identity":"a".repeat(64),"update":"b".repeat(64)})
        );
        let unticked = format!(
            "{}\n| Package |\n{ownership}\n- [ ] Tick {}\n",
            markers::START,
            markers::RECHECK
        );
        let ticked = unticked.replace("- [ ]", "- [x]");
        assert!(acknowledgeable(&unticked, &pr("open", &ticked)));
        assert!(!acknowledgeable(&unticked, &pr("closed", &ticked)));
        assert!(!acknowledgeable(&ticked, &pr("open", &ticked)));
        assert!(!acknowledgeable(&unticked, &pr("open", &unticked)));
        let bannered =
            banner::with_banner(&ticked, &banner::banner(Rebuild::Recheck, "main")).unwrap();
        assert!(!acknowledgeable(&unticked, &pr("open", &bannered)));
    }
}
