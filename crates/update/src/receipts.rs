//! Receipts are proof of previously verified writes, never proof from a marker alone.
use crate::error::Error;
use crate::{Lifecycle, Plan};
use patchula_cache::{Cache, RepositoryScope, State};
use patchula_config::{Config, Rebase};
use patchula_github::{Client, Error as GithubError, model};
use patchula_manager::hash;
use patchula_report::{BranchStatus, Repository};
use patchula_words::Recheck;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[allow(dead_code)]
mod inventory {
    use graphql_client::GraphQLQuery;

    /// Scalars the generated types resolve as `super::*`.
    type DateTime = String;
    type GitObjectID = String;
    /// graphql_client resolves the `URI` scalar as `super::URI`.
    #[allow(clippy::upper_case_acronyms)]
    type URI = String;

    /// `inventory.graphql`, checked against the vendored GitHub schema at
    /// build time. One parameterized document serves the first page,
    /// continuation pages, and the closing re-read via `@include` flags.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "../github/graphql/schema.docs.graphql",
        query_path = "src/inventory.graphql",
        response_derives = "Debug, PartialEq"
    )]
    pub struct InventoryQuery;
}

pub use inventory::inventory_query::{
    InventoryQueryRepositoryDefaultBranchRefRulesNodesParameters as RuleParameters, IssueState,
    PullRequestState, RepositoryRuleType,
};

/// The inventory document, exported for tests that compare request bodies.
pub const INVENTORY_QUERY: &str = inventory::inventory_query::QUERY;

/// `Connection.pageInfo` — `hasNextPage` is `Boolean!`, `endCursor` a
/// nullable `String` (schema: `PageInfo`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}
/// A connection envelope as the queries read it: `nodes` may be absent or
/// null even where the schema allows a list — an absent list proves
/// nothing, so the node array stays raw until [`Page`] reads it
/// element-wise.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Connection {
    nodes: Option<Vec<Option<Value>>>,
    page_info: Option<PageInfo>,
}

/// A connection read element by element. `items` holds every node in
/// order — `None` for null nodes (legal in `nodes` lists) and for elements
/// that failed to decode; `complete` distinguishes them: it is `true` only
/// when every element decoded and the connection did not report a further
/// page. Consumers must not trust an incomplete page.
#[derive(Debug)]
pub struct Page<T> {
    /// Elements in order; `None` is a null node or an unreadable one.
    pub items: Vec<Option<T>>,
    /// Every element decoded and no further page was reported.
    pub complete: bool,
}
impl<T> Default for Page<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            complete: false,
        }
    }
}
impl<T: DeserializeOwned> Page<T> {
    /// A nested connection (`labels`, `associatedPullRequests`, `rules`):
    /// `nodes` absent or null is unreadable, not empty, and `pageInfo` must
    /// explicitly report `hasNextPage: false`.
    fn connection(connection: Option<Connection>) -> Self {
        let Some(connection) = connection else {
            return Self::default();
        };
        let mut complete = connection
            .page_info
            .as_ref()
            .is_some_and(|p| !p.has_next_page);
        let items = match connection.nodes {
            Some(nodes) => Self::elements(&nodes, &mut complete, true),
            None => {
                complete = false;
                Vec::new()
            }
        };
        Self { items, complete }
    }
    /// A plain node list — top-level pagination is the caller's, so
    /// `complete` records only that every element decoded. `strict` marks a
    /// null element incomplete too: `nodes(ids:)` legitimately answers null
    /// for a deleted node, but a null `refs`/`issues` element hides data
    /// the walk cannot name.
    fn nodes(nodes: &[Option<Value>], strict: bool) -> Self {
        let mut complete = true;
        let items = Self::elements(nodes, &mut complete, strict);
        Self { items, complete }
    }
    /// A fully-populated page, for tests that construct one by hand.
    pub fn of(items: Vec<T>) -> Self {
        Self {
            items: items.into_iter().map(Some).collect(),
            complete: true,
        }
    }
    fn elements(nodes: &[Option<Value>], complete: &mut bool, strict: bool) -> Vec<Option<T>> {
        nodes
            .iter()
            .map(|node| {
                let Some(node) = node else {
                    if strict {
                        *complete = false;
                    }
                    return None;
                };
                match serde_json::from_value::<T>(node.clone()) {
                    Ok(decoded) => Some(decoded),
                    Err(_) => {
                        *complete = false;
                        None
                    }
                }
            })
            .collect()
    }
}
impl<'de, T: DeserializeOwned> Deserialize<'de> for Page<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::connection(Some(Connection::deserialize(
            deserializer,
        )?)))
    }
}

/// The inventory response's `data`: the envelope decodes strictly —
/// `Query.viewer` is `User!`, `Query.repository` a nullable `Repository`,
/// `Query.nodes` a non-null list — while every connection inside stays raw
/// until [`Page`] reads it element-wise.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InventoryData {
    /// `Query.viewer` — `User!`.
    viewer: Viewer,
    /// `Query.nodes` — `[Node]!`, decoded element-wise into `closed`.
    nodes: Option<Vec<Option<Value>>>,
    /// `Query.repository` — `Repository`, nullable.
    repository: Option<InventoryRepository>,
}
/// `Query.viewer` — `User`, the run's one actor.
#[derive(Debug, Deserialize)]
struct Viewer {
    /// `User.login` — `String!`.
    login: String,
}
/// `repository`'s fields across every page of the inventory walk; fields
/// omitted by `@include(if: false)` default cleanly. Its connections stay
/// [`Connection`]s until each list is read.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct InventoryRepository {
    /// `Repository.id` — `ID!`.
    pub id: String,
    /// `Repository.isPrivate` — `Boolean!`; only the first page asks.
    pub is_private: Option<bool>,
    /// `Repository.hasIssuesEnabled` is selected on the first page.
    pub has_issues_enabled: Option<bool>,
    /// `Repository.autoMergeAllowed` — `Boolean!`.
    pub auto_merge_allowed: bool,
    /// `Repository.squashMergeAllowed` — `Boolean!`.
    pub squash_merge_allowed: bool,
    /// `Repository.mergeCommitAllowed` — `Boolean!`.
    pub merge_commit_allowed: bool,
    /// `Repository.rebaseMergeAllowed` — `Boolean!`.
    pub rebase_merge_allowed: bool,
    /// `Repository.deleteBranchOnMerge` — `Boolean!`.
    pub delete_branch_on_merge: bool,
    /// `Repository.defaultBranchRef` — `Ref`, nullable.
    pub default_branch_ref: Option<DefaultBranchRef>,
    /// `Repository.issues` — `IssueConnection!`; pages that do not ask
    /// for it decode to an empty, unreadable connection.
    pub issues: Connection,
    /// `Repository.refs` — `RefConnection`, nullable.
    pub refs: Option<Connection>,
}
/// `defaultBranchRef` — the `Ref` fields tooling evidence reads.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DefaultBranchRef {
    /// `Ref.name` — `String!`.
    name: String,
    /// `Ref.target` — `GitObject`, nullable; `oid` is on the interface.
    target: Option<DefaultTarget>,
    /// `Ref.rules` — `RepositoryRuleConnection`, nullable.
    rules: Option<Page<Rule>>,
    /// `Ref.refUpdateRule` — `RefUpdateRule`, nullable.
    ref_update_rule: Option<RefUpdateRule>,
}
/// `defaultBranchRef.target` — `oid` lives on the `GitObject` interface, so
/// any target type carries it; `history` exists only on `Commit`.
#[derive(Debug, Deserialize)]
struct DefaultTarget {
    /// `GitObject.oid` — `GitObjectID!`.
    oid: String,
    /// `Commit.tree` — `Tree!` on commits; only the first page asks.
    tree: Option<TreeOid>,
    /// `Commit.history` — `CommitHistoryConnection!` on commits, absent on
    /// other target types.
    history: Option<Connection>,
}
/// `Commit.tree` — only its `oid`.
#[derive(Debug, Deserialize)]
struct TreeOid {
    /// `GitObject.oid` — `GitObjectID!`.
    oid: String,
}
/// `rules.nodes` element — `RepositoryRule`: `type` is required and
/// `parameters` a nullable `RuleParameters` union.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    /// `RepositoryRule.type` — `RepositoryRuleType!`.
    #[serde(rename = "type")]
    pub rule_type: RepositoryRuleType,
    /// `RepositoryRule.parameters` — `RuleParameters`, nullable.
    pub parameters: Option<RuleParameters>,
}
/// `refUpdateRule` — `requiredStatusCheckContexts` is a nullable list of
/// nullable strings, `requiredApprovingReviewCount` a nullable `Int`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefUpdateRule {
    pub required_status_check_contexts: Option<Vec<Option<String>>>,
    pub required_approving_review_count: Option<i64>,
}
/// `issues.nodes` element — `Issue`; `author` is a nullable `Actor`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    /// `Issue.id` — `ID!`.
    pub id: String,
    /// `Issue.number` — `Int!`.
    pub number: i64,
    /// `Issue.title` — `String!`.
    pub title: String,
    /// `Issue.body` — `String!`.
    pub body: String,
    /// `Issue.state` — `IssueState!`.
    pub state: IssueState,
    /// `Issue.author` — `Actor`, nullable.
    pub author: Option<Actor>,
    /// `Issue.updatedAt` — `DateTime!`, verbatim; the probe compares it.
    #[serde(default)]
    pub updated_at: Option<String>,
}
/// `nodes(ids:)` element — `PullRequest` on the `Node` interface; any
/// other node type is `Other`.
#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
pub enum ClosedNode {
    PullRequest(Box<ClosedPullRequest>),
    #[serde(other)]
    Other,
}
/// The `PullRequest` fragment's fields — all non-null except the nullable
/// `author`, `headRepository` and `baseRepository`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosedPullRequest {
    /// `PullRequest.id` — `ID!`.
    pub id: String,
    /// `PullRequest.number` — `Int!`.
    pub number: i64,
    /// `PullRequest.state` — `PullRequestState!`.
    pub state: PullRequestState,
    /// `PullRequest.merged` — `Boolean!`.
    pub merged: bool,
    /// `PullRequest.body` — `String!`.
    pub body: String,
    /// `PullRequest.headRefName` — `String!`.
    pub head_ref_name: String,
    /// `PullRequest.author` — `Actor`, nullable.
    pub author: Option<Actor>,
    /// `PullRequest.headRepository` — `Repository`, nullable.
    pub head_repository: Option<NamedRepository>,
    /// `PullRequest.baseRepository` — `Repository`, nullable.
    pub base_repository: Option<NamedRepository>,
}
/// `refs.nodes` element — `Ref`: `name` and `associatedPullRequests` are
/// required; `target` is the nullable `GitObject` interface.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryRef {
    /// `Ref.name` — `String!`.
    pub name: String,
    /// `Ref.target` — `GitObject`, nullable.
    pub target: Option<RefTarget>,
    /// `Ref.associatedPullRequests` — `PullRequestConnection!`.
    pub associated_pull_requests: Page<InventoryPr>,
}
/// `Ref.target` — the query reads `Commit` fields; every other `GitObject`
/// type is `Other`.
#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
pub enum RefTarget {
    Commit(RefCommit),
    #[serde(other)]
    Other,
}
/// The `Commit` fragment on a ref target.
#[derive(Debug, Deserialize)]
pub struct RefCommit {
    /// `Commit.oid` — `GitObjectID!`.
    pub oid: String,
    /// `Commit.message` — `String!`.
    pub message: String,
    /// `Commit.tree` — `Tree!`.
    pub tree: CommitTree,
    /// `Commit.author` — `GitActor`, nullable.
    pub author: Option<GitActor>,
    /// `Commit.committer` — `GitActor`, nullable.
    pub committer: Option<GitActor>,
    /// `Commit.signature` — `GitSignature`, nullable.
    pub signature: Option<Signature>,
}
/// `GitActor.user` — `User`, nullable.
#[derive(Debug, Deserialize)]
pub struct GitActor {
    pub user: Option<Login>,
}
/// `User.login` — `String!`.
#[derive(Debug, Deserialize)]
pub struct Login {
    pub login: String,
}
/// `Tree.oid` — `GitObjectID!`.
#[derive(Debug, Deserialize)]
pub struct CommitTree {
    pub oid: String,
}
/// `GitSignature.isValid` — `Boolean!`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Signature {
    pub is_valid: bool,
}
/// `associatedPullRequests.nodes` element — the `PullRequest` fields the
/// write path needs, all non-null unless the schema marks them nullable
/// (`author`, the repositories, `labels`, `autoMergeRequest`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryPr {
    /// `PullRequest.number` — `Int!`.
    pub number: i64,
    /// `PullRequest.id` — `ID!`.
    pub id: String,
    /// `PullRequest.url` — `URI!`.
    pub url: String,
    /// `PullRequest.title` — `String!`.
    pub title: String,
    /// `PullRequest.body` — `String!`.
    pub body: String,
    /// `PullRequest.headRefName` — `String!`.
    pub head_ref_name: String,
    /// `PullRequest.headRefOid` — `GitObjectID!`.
    pub head_ref_oid: String,
    /// `PullRequest.baseRefName` — `String!`.
    pub base_ref_name: String,
    // The five fields below feed only the server's public record, never
    // a write decision, so a node that lacks one still tracks: it reads as
    // REST's `null`.
    /// `PullRequest.isDraft` — `Boolean!`.
    #[serde(default)]
    pub is_draft: Option<bool>,
    /// `PullRequest.createdAt` — `DateTime!`, verbatim.
    #[serde(default)]
    pub created_at: Option<String>,
    /// `PullRequest.updatedAt` — `DateTime!`, verbatim.
    #[serde(default)]
    pub updated_at: Option<String>,
    /// `PullRequest.mergeable` — `MergeableState!`: `MERGEABLE`,
    /// `CONFLICTING`, or `UNKNOWN` while GitHub computes it.
    #[serde(default)]
    pub mergeable: Option<String>,
    /// `PullRequest.mergeStateStatus` — `MergeStateStatus!`, REST's
    /// `mergeable_state` in upper case.
    #[serde(default)]
    pub merge_state_status: Option<String>,
    /// `PullRequest.author` — `Actor`, nullable.
    pub author: Option<Actor>,
    /// `PullRequest.headRepository` — `Repository`, nullable.
    pub head_repository: Option<NamedRepository>,
    /// `PullRequest.baseRepository` — `Repository`, nullable.
    pub base_repository: Option<NamedRepository>,
    /// `PullRequest.labels` — `LabelConnection`, nullable.
    pub labels: Option<Page<Label>>,
    /// `PullRequest.autoMergeRequest` — `AutoMergeRequest`, nullable.
    pub auto_merge_request: Option<AutoMergeRequest>,
}
/// `Actor` — `__typename` separates Bots, whose REST shape carries a
/// `[bot]` suffix the GraphQL login omits; `login` is `String!`.
#[derive(Debug, Deserialize)]
pub struct Actor {
    #[serde(rename = "__typename")]
    pub typename: String,
    pub login: String,
}
/// `Repository.nameWithOwner` — `String!`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedRepository {
    pub name_with_owner: String,
}
/// `Label.name` — `String!`.
#[derive(Debug, Deserialize)]
pub struct Label {
    pub name: String,
}
/// `AutoMergeRequest.enabledAt` — `DateTime`, nullable.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoMergeRequest {
    pub enabled_at: Option<String>,
}
/// `history.nodes` element — `Commit.statusCheckRollup` is nullable; the
/// `state` inside stays verbatim since only its presence matters.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefaultCommit {
    pub status_check_rollup: Option<Value>,
}
impl DefaultCommit {
    /// Whether the commit reported a status check rollup at all.
    pub fn rollup(&self) -> bool {
        self.status_check_rollup.is_some()
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    actor: String,
    commit: String,
    tree: String,
    base: String,
    intent: String,
    pr: Value,
    fingerprint: String,
    files: Vec<patchula_report::FileAction>,
    /// The commit's tree at the plan's paths, for a later rewrite that
    /// decides from this receipt without reading the tree.
    tip: crate::write::TipTree,
}
#[derive(Default, Serialize, Deserialize)]
struct Receipts {
    writes: BTreeMap<String, Receipt>,
    closed: BTreeMap<String, ClosedReceipt>,
    held: BTreeMap<String, HeldReceipt>,
}
/// A plan the lifecycle held for `prs.concurrent`: no PR was open on its
/// branch, none of its owner's closed PRs suppressed it, and the limit was
/// reached. Nothing was written for it, so nothing else records it.
#[derive(Serialize, Deserialize)]
struct HeldReceipt {
    actor: String,
    intent: String,
    /// The branch's tip in the inventory of the run that held it, `None`
    /// when no branch had the name. A PR needs a commit on the branch, so
    /// one written and closed since — by another run as the same identity —
    /// moved or created the tip.
    tip: Option<String>,
}
/// The most closed receipts one read can check: `nodes(ids:)` takes at
/// most 100 IDs, and a set larger than that is unusable.
const CLOSED_RECEIPTS: usize = 100;
#[derive(Serialize, Deserialize)]
struct ClosedReceipt {
    actor: String,
    intent: String,
    pr: Value,
}
#[derive(Serialize)]
struct ReceiptsScope {
    repository: String,
    branch_prefix: String,
}
impl State for Receipts {
    const NAMESPACE: &'static str = "verified-write-receipts";
    const VERSION: u32 = 3;
    type Scope = ReceiptsScope;
}
/// The `viewer.login` an inventory's first page reported, remembered per
/// credential as soon as it is known — a walk that then fails still leaves
/// it for the next read, which asks `filterBy.createdBy` for it. The
/// answer's `viewer.login` proves or disproves the hint, so a wrong entry
/// only costs one request and never narrows the set wrongly.
#[derive(Serialize, Deserialize)]
struct ActorHint(String);
/// `ActorHint`'s scope: one entry per credential scope.
#[derive(Serialize)]
struct ActorScope {
    credential_scope: String,
}
impl State for ActorHint {
    const NAMESPACE: &'static str = "inventory-actor";
    const VERSION: u32 = 1;
    type Scope = ActorScope;
}
/// The prefix the repository's most recent write receipts were saved
/// under, and when. Receipts are scoped by repository and prefix both, so
/// a `prs.branch` flip away and back leaves an older prefix's entries in
/// place; they prove nothing about the branches written under the other
/// prefix since, and only this marker naming `config.prs.branch` lets the
/// inventory's refs walk narrow to the prefix.
#[derive(Serialize, Deserialize)]
struct ReceiptsPrefix {
    prefix: String,
    saved: i64,
}
impl State for ReceiptsPrefix {
    const NAMESPACE: &'static str = "receipts-prefix";
    const VERSION: u32 = 1;
    type Scope = RepositoryScope;
}
/// That a walk of every branch found nothing of the Count's outside
/// `prefix`: no open PR of his on another branch and no other branch whose
/// tip is one of his commits. Only while it names `config.prs.branch` may
/// the refs walk narrow to the prefix, so a narrowed walk holds every
/// branch and open PR of his that a REST listing would act on. The receipts
/// path writes it from a walk of every branch and clears it whenever a
/// narrowed walk cannot stand in, so the next read walks every branch and
/// checks again.
#[derive(Serialize, Deserialize, PartialEq)]
struct PrefixVerified {
    prefix: String,
    /// The viewer login the verdict is about: what lies outside the prefix
    /// is the Count's only for the identity that walked it. A run as
    /// another identity walks every branch.
    actor: String,
    /// The branches under the prefix walks have returned since: a closed
    /// receipt's branch among them that a narrowed walk no longer returns
    /// may have been renamed out of the prefix. One no walk returned was
    /// gone before this verdict, and its absence says nothing new.
    seen: BTreeSet<String>,
}
impl State for PrefixVerified {
    const NAMESPACE: &'static str = "receipts-prefix-verified";
    const VERSION: u32 = 1;
    type Scope = RepositoryScope;
}
fn receipts_scope(repo: &str, prefix: &str) -> ReceiptsScope {
    ReceiptsScope {
        repository: repo.into(),
        branch_prefix: prefix.into(),
    }
}
/// The bundled schema's `prs.branch`: the prefix a repository whose
/// config is not yet known most likely uses.
fn default_branch_prefix() -> &'static str {
    static PREFIX: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        patchula_config::defaults()
            .expect("bundled config")
            .prs
            .branch
    });
    &PREFIX
}
/// Record that the receipts under `receipts_scope(repo, prefix)` are the
/// repository's most recent: only while the marker names `prs.branch` may
/// the next read narrow the refs walk to the prefix.
async fn mark_prefix(cache: &Cache, repository: &str, prefix: &str) -> Result<(), Error> {
    cache
        .set_state(
            &crate::repository_scope(repository),
            &ReceiptsPrefix {
                prefix: prefix.into(),
                saved: patchula_cache::clock::unix_secs(),
            },
        )
        .await
        .map_err(Error::Cache)
}
/// `server` is the advertised URL, which the PR body carries. Only a server
/// joins the hash, so receipts written without one stay valid.
fn intent(plan: &Plan, config: &Config, recheck: Recheck, server: Option<&str>) -> String {
    let inputs = (
        "release-notes-v4",
        plan.identity(),
        plan.input_fingerprint(),
        plan.changes(),
        config,
        crate::pull_requests::recheck_hashed(recheck),
    );
    let batch_green: Option<Vec<(&str, Option<&crate::batch::GreenProof>)>> = plan
        .batch_items()
        .filter(|items| items.iter().any(|i| i.green.is_some()))
        .map(|items| {
            items
                .iter()
                .map(|i| (i.origin.as_str(), i.green.as_ref()))
                .collect()
        });
    // Tooling warnings and batch green proofs join only when present, so other
    // receipts stay valid.
    hash(
        match (server, plan.callouts().is_empty(), batch_green) {
            (None, true, None) => serde_json::to_string(&inputs),
            (Some(url), true, None) => serde_json::to_string(&(inputs, url)),
            (server, false, None) => serde_json::to_string(&(inputs, server, plan.callouts())),
            (server, _, Some(green)) => {
                serde_json::to_string(&(inputs, server, plan.callouts(), green))
            }
        }
        .expect("serializable intent")
        .as_bytes(),
    )
}
/// `Receipt.pr` — the frozen comparison state. The scalars that pass
/// through verbatim stay `Value` so the serialization matches what the
/// write path stored, whatever a REST object happened to hold; the computed
/// fields are typed.
#[derive(Serialize)]
struct PrState {
    number: Value,
    title: Value,
    body_hash: String,
    head: PrStateHead,
    base: PrStateBase,
    actor: Value,
    labels: BTreeSet<String>,
    merge: bool,
}
/// `PrState.head` — `{ref, sha, repo}`.
#[derive(Serialize)]
struct PrStateHead {
    #[serde(rename = "ref")]
    r#ref: Value,
    sha: Value,
    repo: Value,
}
/// `PrState.base` — `{ref, repo}`.
#[derive(Serialize)]
struct PrStateBase {
    #[serde(rename = "ref")]
    r#ref: Value,
    repo: Value,
}
impl PrState {
    /// From the REST view the write lifecycle stores, or the inventory's
    /// projection of one: every scalar the receipt compares passes through
    /// verbatim.
    fn from_rest(pr: &model::PullRequest) -> Self {
        Self {
            number: json!(pr.number),
            title: json!(pr.title),
            body_hash: crate::pr::body::body_hash(crate::pull_requests::body(pr)),
            head: PrStateHead {
                r#ref: json!(pr.head.branch),
                sha: json!(pr.head.sha),
                repo: pr
                    .head
                    .repo
                    .as_ref()
                    .map_or(Value::Null, |r| json!(r.full_name)),
            },
            base: PrStateBase {
                r#ref: json!(pr.base.branch),
                repo: pr
                    .base
                    .repo
                    .as_ref()
                    .map_or(Value::Null, |r| json!(r.full_name)),
            },
            actor: pr.user.as_ref().map_or(Value::Null, |u| json!(u.login)),
            labels: pr.labels.iter().map(|l| l.name.clone()).collect(),
            merge: pr.auto_merge.is_some(),
        }
    }
    fn value(&self) -> Value {
        serde_json::to_value(self).expect("serializable PR state")
    }
}
/// The REST-style login for a GraphQL `Actor`: `Actor.__typename == "Bot"`
/// carries REST's `[bot]` suffix the GraphQL login omits — stripping or
/// appending suffixes for arbitrary Users would conflate identities.
pub(crate) fn actor_login(actor: &Actor) -> String {
    if actor.typename == "Bot" && !actor.login.ends_with("[bot]") {
        format!("{}[bot]", actor.login)
    } else {
        actor.login.clone()
    }
}
fn fallback(repository: &Repository, plan: &Plan, reason: &str) {
    tracing::debug!(target: "patchula_update::receipts", repo = %repository.repository,
        branch = %plan.action().branch, reason, "write receipt verification fallback");
}
/// What settling from verified receipts concluded for a repository's plans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// Every plan settled, no owned branch is obsolete and the inventory
    /// stands in for the REST listings: nothing needs writing, and the
    /// shared tail reconciles from this inventory alone.
    Complete,
    /// Some plan or branch still needs the full write path, which reads
    /// its open pull requests and branches from the named source.
    Partial(Listing),
}
/// Where the full write path reads the repository's open pull requests
/// and branches from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    /// The run's inventory: every ref decoded, every ref's open pull
    /// requests and their labels read in full, and the walk covered every
    /// branch, or was narrowed to `prs.branch` after a walk of every branch
    /// found nothing of the Count's outside it and still returns every
    /// receipted branch that walk saw. It then holds every branch and open
    /// pull request of his a REST listing would act on.
    Inventory,
    /// The REST listings, read again.
    Rest,
}
/// Why an inventory cannot stand in for the REST listings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gap {
    /// A ref node did not decode: it could hide a branch and its PRs.
    IncompleteRefs,
    /// A narrowed walk did not return a write receipt's branch, or a
    /// closed receipt's branch the verifying walk still saw.
    ReceiptedBranchMissing,
    /// A ref's open pull requests or their labels did not fit their page
    /// (see [`Inventory::unsettled`]).
    Unsettled,
}

fn not_restored(
    repository: &Repository,
    plans: &[Plan],
    reason: &str,
    listing: Listing,
) -> RestoreOutcome {
    for plan in plans
        .iter()
        .filter(|p| p.action().status == BranchStatus::Planned)
    {
        fallback(repository, plan, reason);
    }
    tracing::debug!(target: "patchula_update::receipts", repo = %repository.repository,
        restored = 0, complete = false, reason, "write receipts restored");
    RestoreOutcome::Partial(listing)
}

/// The default branch's head as `inventory.graphql` returns it: the fields
/// the freshness check and tooling evidence read.
#[derive(Debug, Default)]
pub struct DefaultBranch {
    /// `defaultBranchRef.name`.
    pub name: Option<String>,
    /// `defaultBranchRef.target.oid`.
    pub oid: Option<String>,
    /// The head commit's tree, when the target is a commit.
    pub tree: Option<String>,
    /// `target.history` read element-wise; `None` when the response carried
    /// no list, so absent and empty stay distinct.
    pub history: Option<Page<DefaultCommit>>,
    /// `defaultBranchRef.rules` as a [`Page`]; `None` when absent.
    pub rules: Option<Page<Rule>>,
    /// `refUpdateRule`, as returned.
    pub ref_update_rule: Option<RefUpdateRule>,
}
impl DefaultBranch {
    /// Decode the query's `defaultBranchRef` node.
    fn read(head: Option<DefaultBranchRef>) -> Self {
        let Some(head) = head else {
            return Self::default();
        };
        Self {
            name: Some(head.name),
            oid: head.target.as_ref().map(|t| t.oid.clone()),
            tree: head
                .target
                .as_ref()
                .and_then(|t| t.tree.as_ref())
                .map(|tree| tree.oid.clone()),
            history: head
                .target
                .and_then(|t| t.history)
                .and_then(|h| h.nodes)
                .map(|nodes| Page::nodes(&nodes, true)),
            rules: head.rules,
            ref_update_rule: head.ref_update_rule,
        }
    }
}
/// The walked refs by name ([`Inventory::by_name`]), borrowed from the
/// inventory.
struct Refs<'a>(HashMap<&'a str, &'a InventoryRef>);
impl<'a> Refs<'a> {
    /// The walked ref named `branch`.
    fn get(&self, branch: &str) -> Option<&'a InventoryRef> {
        self.0.get(branch).copied()
    }
    /// Whether the walk returned a ref named `branch`.
    fn contains(&self, branch: &str) -> bool {
        self.0.contains_key(branch)
    }
    /// The commit the walked ref named `branch` points at.
    fn tip(&self, branch: &str) -> Option<&'a str> {
        match &self.get(branch)?.target {
            Some(RefTarget::Commit(commit)) => Some(commit.oid.as_str()),
            _ => None,
        }
    }
}
/// Fresh control and branch state shared by lookup, dashboard and write receipts.
#[derive(Default, Debug)]
pub struct Inventory {
    /// `viewer.login` — the run's one actor.
    pub actor: String,
    /// Every `refs/heads/` ref GitHub reported, read element-wise.
    pub refs: Page<InventoryRef>,
    /// The closed PRs the receipts still reference (`nodes(ids:$closed)`).
    pub closed: Page<ClosedNode>,
    /// The repository's open issues (`states: [OPEN]`).
    pub issues: Page<Issue>,
    /// Only an explicit `hasIssuesEnabled: false` disables the dashboard.
    pub issues_disabled: bool,
    /// The repository's merge settings.
    pub merge_settings: crate::automerge::Settings,
    /// The PRs this actor merged last, oldest first — the cached auto-merge
    /// history, not part of the GraphQL response.
    pub merged_prs: Vec<crate::automerge::MergedPr>,
    /// The default branch's head, for the freshness check and tooling. A
    /// server run's scan extracts at this head.
    pub default_branch: DefaultBranch,
    /// `Repository.isPrivate` as the first page answered; `None` when the
    /// response carried no repository.
    pub private: Option<bool>,
    /// The `refs(query:)` the walk ran with, if it narrowed the branch
    /// list to a prefix: `Some` means `refs` omits every branch whose name
    /// falls outside the prefix. A walk narrows only while a walk of every
    /// branch found nothing of the Count's outside it ([`PrefixVerified`]);
    /// a receipted branch it does not return may have been renamed out of
    /// the prefix since, which GitHub's rename does with an open pull
    /// request on it. `None` walked every branch.
    pub ref_filter: Option<String>,
    /// For a narrowed walk, the branches under the prefix walks have
    /// returned since the verifying walk of every branch (see
    /// `PrefixVerified`).
    pub seen: BTreeSet<String>,
    /// Branch names whose `associatedPullRequests` or their `labels` were
    /// not fully readable. Their PR view is incomplete, so the receipts
    /// fast path must not settle from this inventory.
    pub unsettled: BTreeSet<String>,
}
impl Inventory {
    /// The open, bot-owned pull requests across all refs — projected onto
    /// the lifecycle's [`Tracked`] (see [`pull_requests::tracked_pr`]).
    ///
    /// [`pull_requests::tracked_pr`]: crate::pull_requests::tracked_pr
    /// [`Tracked`]: crate::pull_requests::Tracked
    pub fn pull_requests(&self, repo: &str) -> Vec<crate::pull_requests::Tracked> {
        self.open_pulls()
            .filter(|p| crate::pull_requests::owned_pr(&p.pr, &self.actor, repo))
            .collect()
    }
    /// Every open pull request whose head is a walked ref, whoever opened
    /// it, projected onto [`Tracked`]. A pull request from a fork has its
    /// head in the fork, so none of these does.
    ///
    /// [`Tracked`]: crate::pull_requests::Tracked
    fn open_pulls(&self) -> impl Iterator<Item = crate::pull_requests::Tracked> + '_ {
        self.refs
            .items
            .iter()
            .flatten()
            .flat_map(|r| r.associated_pull_requests.items.iter().flatten())
            .filter_map(crate::pull_requests::tracked_pr)
    }
    /// What the REST listing of open pull requests would return, read off
    /// this inventory: every open pull request on a walked ref, newest
    /// first as the listing sorts them. Only meaningful when the inventory
    /// stands in for the listing ([`Listing::Inventory`]).
    pub(crate) fn listed_pulls(&self) -> Vec<crate::pull_requests::Tracked> {
        let mut pulls: Vec<_> = self.open_pulls().collect();
        pulls.sort_by_key(|p| std::cmp::Reverse(p.pr.number));
        pulls
    }
    /// The walked refs by name, built once for a pass that looks up many
    /// branches. A name the walk returned twice keeps its first ref.
    fn by_name(&self) -> Refs<'_> {
        let mut refs = HashMap::with_capacity(self.refs.items.len());
        for r in self.refs.items.iter().flatten() {
            refs.entry(r.name.as_str()).or_insert(r);
        }
        Refs(refs)
    }
    /// The write receipts' branches a narrowed walk did not return: renamed
    /// out of the prefix (GitHub's rename keeps an open pull request on it)
    /// or deleted. Always empty for a walk that covered every branch.
    fn missing_written<'a>(
        &'a self,
        refs: &'a Refs<'a>,
        receipts: &'a Receipts,
    ) -> impl Iterator<Item = &'a str> {
        receipts
            .writes
            .keys()
            .filter(|_| self.ref_filter.is_some())
            .filter(|branch| !refs.contains(branch))
            .map(String::as_str)
    }
    /// The closed receipts' branches a narrowed walk did not return that
    /// an earlier walk since the verdict did: they may have been renamed
    /// out of the prefix since.
    fn missing_closed<'a>(
        &'a self,
        refs: &'a Refs<'a>,
        receipts: &'a Receipts,
    ) -> impl Iterator<Item = &'a str> {
        receipts
            .closed
            .keys()
            .filter(|_| self.ref_filter.is_some())
            .filter(|branch| self.seen.contains(*branch) && !refs.contains(branch))
            .map(String::as_str)
    }
    /// The names of the walked refs under `prefix`.
    fn names_under<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = String> + 'a {
        self.refs
            .items
            .iter()
            .flatten()
            .filter(move |r| r.name.starts_with(prefix))
            .map(|r| r.name.clone())
    }
    /// What a walk of every branch proves about the prefix: `Some` with
    /// the branches it found under the prefix when nothing of the Count's
    /// lies outside `prefix` — no open PR of his on another branch, and no
    /// other branch but the default whose tip is a signed commit of his
    /// carrying the Count's trailer — and `None` when something does, or
    /// the walk was narrowed or cannot stand in.
    fn verify(
        &self,
        receipts: &Receipts,
        prefix: &str,
        default_branch: Option<&str>,
        repo: &str,
    ) -> Option<BTreeSet<String>> {
        if self.ref_filter.is_some() || self.gap(receipts).is_some() {
            return None;
        }
        let actor = self.actor.as_str();
        let outside = self.refs.items.iter().flatten().any(|r| {
            let name = r.name.as_str();
            if name.starts_with(prefix) || Some(name) == default_branch {
                return false;
            }
            let his_pr = r
                .associated_pull_requests
                .items
                .iter()
                .flatten()
                .filter_map(crate::pull_requests::tracked_pr)
                .any(|p| crate::pull_requests::owned_pr(&p.pr, actor, repo));
            let his_tip = matches!(&r.target, Some(RefTarget::Commit(c))
                if c.author.as_ref().and_then(|a| a.user.as_ref()).is_some_and(|u| u.login == actor)
                    && c.signature.as_ref().is_some_and(|s| s.is_valid)
                    && crate::trailers::version(&c.message));
            his_pr || his_tip
        });
        (!outside).then(|| self.names_under(prefix).collect())
    }
    /// Whether this inventory names every branch and open pull request of
    /// his a REST listing would act on ([`Listing::Inventory`]): the test
    /// the receipts path and the write path decide on, read against the
    /// receipts under the prefix a narrowed walk ran with.
    pub async fn covers(&self, cache: &Cache, repository: &str) -> Result<bool, Error> {
        let receipts = match &self.ref_filter {
            Some(prefix) => cache
                .state::<Receipts>(&receipts_scope(repository, prefix))
                .await?
                .unwrap_or_default(),
            None => Receipts::default(),
        };
        Ok(self.gap(&receipts).is_none())
    }
    /// Why this inventory cannot stand in for the REST listings of open
    /// pull requests and branches, or `None` when it can. The one
    /// definition both the receipts path and the full write path use.
    fn gap(&self, receipts: &Receipts) -> Option<Gap> {
        if !self.refs.complete {
            return Some(Gap::IncompleteRefs);
        }
        let refs = self.by_name();
        if self.missing_written(&refs, receipts).next().is_some()
            || self.missing_closed(&refs, receipts).next().is_some()
        {
            Some(Gap::ReceiptedBranchMissing)
        } else if !self.unsettled.is_empty() {
            Some(Gap::Unsettled)
        } else {
            None
        }
    }
    pub async fn read(
        client: &Client,
        cache: &Cache,
        repository: &Repository,
        config: &Config,
    ) -> Result<Self, Error> {
        let saved = cache
            .state::<ReceiptsPrefix>(&crate::repository_scope(&repository.repository))
            .await?;
        let head = Head::Scan {
            name: repository.default_branch.as_deref(),
            oid: repository.commit.as_deref(),
        };
        Prepared::look_up(
            client,
            cache,
            &repository.repository,
            &config.prs.branch,
            saved,
        )
        .await?
        .read(client, cache, head)
        .await
    }
    /// The read a server run's scan takes its head from: no head is known
    /// yet, so the first page's answer anchors the per-page race checks,
    /// and the scan extracts at [`DefaultBranch::oid`]. The branch prefix
    /// is `declared` (an override's `prs.branch`), else the prefix the
    /// repository's most recent write receipts were saved under, else the
    /// bundled schema's default; it is returned beside the inventory, and
    /// the caller must compare it with the scanned config's `prs.branch`
    /// before trusting the read. A mismatch reads again with
    /// [`Inventory::read`], anchored at the scanned head.
    pub async fn read_ahead(
        client: &Client,
        cache: &Cache,
        repository: &str,
        declared: Option<&str>,
    ) -> Result<(Self, String), Error> {
        let saved = cache
            .state::<ReceiptsPrefix>(&crate::repository_scope(repository))
            .await?;
        let prefix = match declared {
            Some(prefix) => prefix.to_owned(),
            None => saved.as_ref().map_or_else(
                || default_branch_prefix().into(),
                |saved| saved.prefix.clone(),
            ),
        };
        let inventory = Prepared::look_up(client, cache, repository, &prefix, saved)
            .await?
            .read(client, cache, Head::FirstPage)
            .await?;
        Ok((inventory, prefix))
    }
    async fn walk(
        client: &Client,
        cache: &Cache,
        scope: &ActorScope,
        head: Head<'_>,
        request: Request<'_>,
    ) -> Result<Self, ReadFailure> {
        let actor = request.actor;
        // `createdBy` takes the REST login, which is what `viewer.login`
        // reports; a null filter is no filter at all.
        let mut filter = actor.map_or(Value::Null, |login| json!({"createdBy":login}));
        let variables = |cursor: &Value,
                         issue_cursor: &Value,
                         filter: &Value,
                         first: bool,
                         summary: bool,
                         refs: bool,
                         issues: bool| {
            let mut variables = json!({
                "owner": request.owner,
                "name": request.name,
                "prefix": "refs/heads/",
                "closed": request.closed_ids,
                "cursor": cursor,
                "issueCursor": issue_cursor,
                "issueFilter": filter.clone(),
                "first": first,
                "summary": summary,
                "refs": refs,
                "issues": issues,
            });
            // A null variable is no filter; the key stays out entirely
            // when the walk covers every branch.
            if let Some(query) = request.ref_query {
                variables["refQuery"] = json!(query);
            }
            variables
        };
        let data: InventoryData = client
            .graphql(
                INVENTORY_QUERY,
                variables(&Value::Null, &Value::Null, &filter, true, true, true, true),
            )
            .await?;
        // `viewer.login` is the credential's proven actor, so store the
        // hint as soon as it is known: a walk that fails below leaves the
        // next read no colder than this one, and a repository near the
        // page budget cannot stay unfiltered forever.
        if actor != Some(data.viewer.login.as_str()) {
            cache
                .set_state(scope, &ActorHint(data.viewer.login.clone()))
                .await
                .map_err(Error::Cache)?;
        }
        if actor.is_some_and(|hint| hint != data.viewer.login) {
            return Err(ReadFailure::WrongActor);
        }
        let mut result = Self {
            actor: data.viewer.login,
            ..Self::default()
        };
        let repository_data = data.repository.unwrap_or_default();
        result.private = repository_data.is_private;
        result.issues_disabled = repository_data.has_issues_enabled == Some(false);
        result.merge_settings = crate::automerge::Settings::from_graphql(&repository_data);
        let branch = DefaultBranch::read(repository_data.default_branch_ref);
        if let Head::Scan { name, oid } = head {
            Self::head_check(name, oid, branch.name.as_deref(), branch.oid.as_deref())?;
        }
        result.default_branch = branch;
        result.closed = Page::nodes(
            &data
                .nodes
                .ok_or(Error::Refused("missing closed inventory".into()))?,
            false,
        );
        let mut refs = Walk::default();
        let mut issues = Walk::default();
        refs.page(repository_data.refs.as_ref())?;
        issues.page(Some(&repository_data.issues))?;
        // A first page read without a hint that left the issues connection
        // unfinished now knows the actor: what remains is its issues, and
        // cursors do not carry across filters, so the walk restarts on
        // `createdBy` and the gathered unfiltered nodes go with it.
        if actor.is_none() && !issues.done {
            filter = json!({"createdBy": result.actor});
            issues = Walk::default();
        }
        let mut pages = 1;
        while !(refs.done && issues.done) {
            pages += 1;
            if pages > client.max_pages() {
                return Err(Error::Refused("inventory page budget exceeded".into()).into());
            }
            let vars = variables(
                &refs.next,
                &issues.next,
                &filter,
                false,
                false,
                !refs.done,
                !issues.done,
            );
            let data: InventoryData = client.graphql(INVENTORY_QUERY, vars).await?;
            let repository_data = Self::check(&result, data)?;
            if !refs.done {
                refs.page(repository_data.refs.as_ref())?;
            }
            if !issues.done {
                issues.page(Some(&repository_data.issues))?;
            }
            if refs.nodes.len() + issues.nodes.len() > 100_000 {
                return Err(Error::Refused("inventory page budget exceeded".into()).into());
            }
        }
        // A walk that paged ends on the closing read: the fields only the
        // first page answered — `nodes(ids:$closed)`, the merge settings
        // and the default branch's rules, history and update rule — are
        // re-asked so the newest answer wins. The same actor and head
        // checks hold it honest.
        if pages > 1 {
            let data: InventoryData = client
                .graphql(
                    INVENTORY_QUERY,
                    variables(
                        &Value::Null,
                        &Value::Null,
                        &Value::Null,
                        false,
                        true,
                        false,
                        false,
                    ),
                )
                .await?;
            if result.actor != data.viewer.login {
                return Err(Error::Refused("inventory actor changed".into()).into());
            }
            let repository_data = data.repository.unwrap_or_default();
            result.merge_settings = crate::automerge::Settings::from_graphql(&repository_data);
            let mut branch = DefaultBranch::read(repository_data.default_branch_ref);
            Self::head_check(
                result.default_branch.name.as_deref(),
                result.default_branch.oid.as_deref(),
                branch.name.as_deref(),
                branch.oid.as_deref(),
            )?;
            // The same commit, so the same tree; only the first page asks.
            branch.tree = result.default_branch.tree.take();
            result.default_branch = branch;
            result.closed = Page::nodes(
                &data
                    .nodes
                    .ok_or(Error::Refused("missing closed inventory".into()))?,
                false,
            );
        }
        result.refs = Page::nodes(&refs.nodes, true);
        // `refs(query:)` is GitHub's case-insensitive substring match on
        // the ref name — `a/patchula/b` still arrives — while every
        // branch the Count writes starts with the prefix, so only those
        // keep. An undecoded node stays: it could hide an in-prefix
        // branch, and `complete` already counts it.
        if let Some(prefix) = request.ref_query {
            result
                .refs
                .items
                .retain(|item| item.as_ref().is_none_or(|r| r.name.starts_with(prefix)));
            result.ref_filter = Some(prefix.into());
        }
        result.issues = Page::nodes(&issues.nodes, true);
        Ok(result)
    }
    /// The race check every page makes: the default branch's name and head
    /// OID must still be the walk's anchor — the scan's answer, or the
    /// first page's when the read ran ahead of the scan.
    fn head_check(
        expected_name: Option<&str>,
        expected_oid: Option<&str>,
        name: Option<&str>,
        oid: Option<&str>,
    ) -> Result<(), Error> {
        if name != expected_name || oid != expected_oid {
            return Err(Error::Raced(
                "default branch changed since extraction; rerun",
            ));
        }
        Ok(())
    }
    /// The per-page checks a continuation repeats — the actor must stay the
    /// first page's actor and the default branch must not have moved —
    /// returning the page's repository data.
    fn check(result: &Inventory, data: InventoryData) -> Result<InventoryRepository, Error> {
        if result.actor != data.viewer.login {
            return Err(Error::Refused("inventory actor changed".into()));
        }
        let repository_data = data.repository.unwrap_or_default();
        let head = repository_data.default_branch_ref.as_ref();
        Self::head_check(
            result.default_branch.name.as_deref(),
            result.default_branch.oid.as_deref(),
            head.map(|h| h.name.as_str()),
            head.and_then(|h| h.target.as_ref()).map(|t| t.oid.as_str()),
        )?;
        Ok(repository_data)
    }
    /// `merged_prs` and `unsettled`, read once the walk gathered every page.
    async fn finish(&mut self, cache: &Cache, repo: &str) -> Result<(), Error> {
        self.merged_prs = crate::automerge::merged(cache, repo, &self.actor).await?;
        // Labels and associated pull requests come back only to their
        // first page; anything past it — or unreadable — is invisible
        // here, so the branch cannot settle from receipts.
        for r in self.refs.items.iter().flatten() {
            let prs = &r.associated_pull_requests;
            let partial = !prs.complete
                || prs.items.iter().any(Option::is_none)
                || prs
                    .items
                    .iter()
                    .flatten()
                    .any(|pr| pr.labels.as_ref().is_none_or(|l| !l.complete));
            if partial {
                self.unsettled.insert(r.name.clone());
            }
        }
        Ok(())
    }
}

/// A write receipt for `branch` under `prefix`, for tests that need a
/// receipted branch a narrowed walk may miss.
#[cfg(test)]
pub(crate) async fn seed_written(
    cache: &Cache,
    repository: &str,
    prefix: &str,
    branch: &str,
) -> Result<(), Error> {
    let mut receipts = Receipts::default();
    receipts.writes.insert(
        branch.into(),
        Receipt {
            actor: "patchula[bot]".into(),
            commit: "c".repeat(40),
            tree: "t".repeat(40),
            base: "b".repeat(40),
            intent: String::new(),
            pr: Value::Null,
            fingerprint: String::new(),
            files: Vec::new(),
            tip: serde_json::from_value(json!({"leaves":{},"whole":false}))
                .expect("an empty tip tree"),
        },
    );
    cache
        .set_state(&receipts_scope(repository, prefix), &receipts)
        .await
        .map_err(Error::Cache)
}
/// `walk`'s failure: an inventory error, or a login hint the answer's
/// `viewer.login` disproves.
enum ReadFailure {
    Error(Error),
    WrongActor,
}
/// A read's arguments with its cache lookups done. The credential's
/// remembered actor filters the issue walk; a missing or disproven hint
/// reads unfiltered instead and the answer's `viewer.login` is stored for
/// the next read.
struct Prepared {
    repository: String,
    owner: String,
    name: String,
    closed_ids: Vec<Value>,
    ref_query: Option<String>,
    /// The viewer login the prefix verdict is about.
    verified_actor: Option<String>,
    /// The branches under the prefix walks returned since the verdict.
    seen: BTreeSet<String>,
    scope: ActorScope,
    hint: Option<String>,
}
impl Prepared {
    /// `saved` is the repository's [`ReceiptsPrefix`], which the caller
    /// has already read.
    async fn look_up(
        client: &Client,
        cache: &Cache,
        repository: &str,
        branch_prefix: &str,
        saved: Option<ReceiptsPrefix>,
    ) -> Result<Self, Error> {
        let receipts = cache
            .state::<Receipts>(&receipts_scope(repository, branch_prefix))
            .await?;
        // Stored receipts prove every branch the Count wrote here shared
        // this prefix — while the marker says they are the repository's
        // most recent. A `prs.branch` flip away and back leaves the older
        // prefix's receipts in place beside newer ones, and they no
        // longer prove the walk may skip every other branch. Without
        // receipts, without the marker, or with a marker naming another
        // prefix — a first run, a cold cache, a changed prefix or a flip
        // back — the walk covers every branch: that run is a
        // full write whose cleanup lists every branch itself and whose
        // restore marks the prefix again.
        // And a walk of every branch must have found nothing of the
        // Count's outside the prefix since (`PrefixVerified`), or a
        // narrowed walk would hide an open PR or branch of his that a
        // REST listing acts on — an obsolete PR left from before a
        // `prs.branch` change, or a branch renamed out of the prefix.
        let scope = ActorScope {
            credential_scope: client.credential_scope().into(),
        };
        let hint = cache.state::<ActorHint>(&scope).await?.map(|hint| hint.0);
        let verified = cache
            .state::<PrefixVerified>(&crate::repository_scope(repository))
            .await?
            .filter(|verified| verified.prefix == branch_prefix);
        let ref_query = (receipts.is_some()
            && verified.is_some()
            && saved.is_some_and(|saved| saved.prefix == branch_prefix))
        .then(|| branch_prefix.to_owned());
        let (verified_actor, seen) = verified
            .map(|verified| (Some(verified.actor), verified.seen))
            .unwrap_or_default();
        let receipts = receipts.unwrap_or_default();
        let closed_ids: Vec<_> = receipts
            .closed
            .values()
            .map(|r| r.pr["node_id"].clone())
            .take(CLOSED_RECEIPTS)
            .collect();
        let (owner, name) = repository
            .split_once('/')
            .ok_or(Error::Refused("invalid repository".into()))?;
        Ok(Self {
            repository: repository.to_owned(),
            owner: owner.to_owned(),
            name: name.to_owned(),
            closed_ids,
            ref_query,
            verified_actor,
            seen,
            scope,
            hint,
        })
    }
    async fn read(
        &self,
        client: &Client,
        cache: &Cache,
        head: Head<'_>,
    ) -> Result<Inventory, Error> {
        let mut hint = self.hint.as_deref();
        let mut ref_query = self.ref_query.as_deref();
        for _ in 0..2 {
            match Inventory::walk(
                client,
                cache,
                &self.scope,
                head,
                Request {
                    owner: &self.owner,
                    name: &self.name,
                    closed_ids: &self.closed_ids,
                    actor: hint,
                    ref_query,
                },
            )
            .await
            {
                // The prefix verdict holds only for the identity that
                // earned it: what lies outside the prefix is the Count's
                // only for that viewer. A walk as another identity, which
                // its `viewer.login` proves, walks every branch again.
                Ok(inventory)
                    if inventory.ref_filter.is_some()
                        && self.verified_actor.as_deref() != Some(inventory.actor.as_str()) =>
                {
                    hint = None;
                    ref_query = None;
                }
                Ok(mut inventory) => {
                    if inventory.ref_filter.is_some() {
                        inventory.seen.clone_from(&self.seen);
                    }
                    inventory.finish(cache, &self.repository).await?;
                    return Ok(inventory);
                }
                // Another identity than the one the prefix verdict is
                // about: walk every branch.
                Err(ReadFailure::WrongActor) => {
                    hint = None;
                    ref_query = None;
                }
                Err(ReadFailure::Error(error)) => return Err(error),
            }
        }
        Err(Error::Refused("inventory actor changed".into()))
    }
}
/// What a walk's per-page head checks compare each page's default branch
/// with.
#[derive(Clone, Copy)]
enum Head<'a> {
    /// The scan's answer — the extraction's default branch name and
    /// commit — so a page reporting another raced the run.
    Scan {
        name: Option<&'a str>,
        oid: Option<&'a str>,
    },
    /// Whatever the first page answers: the read runs ahead of the scan,
    /// so nothing is known yet. The walk stays self-consistent and the
    /// scan extracts at the head it answered.
    FirstPage,
}
impl From<Error> for ReadFailure {
    fn from(error: Error) -> Self {
        Self::Error(error)
    }
}
impl From<GithubError> for ReadFailure {
    fn from(error: GithubError) -> Self {
        Self::Error(error.into())
    }
}
/// The unchanging arguments of one walk's requests; only `actor` differs
/// between a hinted first try and the unfiltered retry after `WrongActor`.
struct Request<'a> {
    owner: &'a str,
    name: &'a str,
    closed_ids: &'a [Value],
    actor: Option<&'a str>,
    /// The branch prefix `refs(query:)` narrows the walk to when a write
    /// receipt exists for it — `None` sends no `query` argument at all.
    ref_query: Option<&'a str>,
}
/// The receipt set a full write leaves behind, emptied, with a walk of
/// every branch's verdict, as `actor`, that nothing of the Count's lies
/// outside the prefix: enough state for the read to take the prefix walk without a
/// real write. For tests and
/// benchmarks that seed a steady-state repository.
#[cfg(feature = "testing")]
pub async fn seed_receipts(
    cache: &Cache,
    repository: &str,
    config: &Config,
    actor: &str,
) -> Result<(), Error> {
    cache
        .set_state(
            &receipts_scope(repository, &config.prs.branch),
            &Receipts::default(),
        )
        .await
        .map_err(Error::Cache)?;
    cache
        .set_state(
            &crate::repository_scope(repository),
            &PrefixVerified {
                prefix: config.prs.branch.clone(),
                actor: actor.into(),
                seen: BTreeSet::new(),
            },
        )
        .await
        .map_err(Error::Cache)?;
    mark_prefix(cache, repository, &config.prs.branch).await
}
/// Record that a walk of every branch as `actor` found nothing of the
/// Count's outside `prefix`, as the restore before a real full write would
/// have: for tests that save receipts directly.
#[cfg(feature = "testing")]
pub async fn seed_verified(
    cache: &Cache,
    repository: &str,
    prefix: &str,
    actor: &str,
) -> Result<(), Error> {
    cache
        .set_state(
            &crate::repository_scope(repository),
            &PrefixVerified {
                prefix: prefix.into(),
                actor: actor.into(),
                seen: BTreeSet::new(),
            },
        )
        .await
        .map_err(Error::Cache)
}
/// The write receipts `repository` holds under the branch `prefix`, as
/// JSON. For tests that inspect what a run stored.
#[cfg(feature = "testing")]
pub async fn stored_receipts(
    cache: &Cache,
    repository: &str,
    prefix: &str,
) -> Result<Option<Value>, Error> {
    Ok(cache
        .state::<Receipts>(&receipts_scope(repository, prefix))
        .await?
        .map(|receipts| serde_json::to_value(receipts).expect("serializable receipts")))
}
/// The numbers of `actor`'s open PRs the repository's most recent write
/// receipts hold, or `None` when they hold none: no prefix marker, no
/// receipts under the prefix the marker names, or none of `actor`'s PRs. A PR of his that the last
/// write left unreceipted (unverified, or its release notes unsettled) is
/// not among them, so the caller waits for the repository's next run.
pub async fn receipted_pulls(
    cache: &Cache,
    repository: &str,
    actor: &str,
) -> Result<Option<BTreeSet<u64>>, Error> {
    let Some(prefix) = cache
        .state::<ReceiptsPrefix>(&crate::repository_scope(repository))
        .await?
    else {
        return Ok(None);
    };
    let Some(receipts) = cache
        .state::<Receipts>(&receipts_scope(repository, &prefix.prefix))
        .await?
    else {
        return Ok(None);
    };
    let numbers: BTreeSet<u64> = receipts
        .writes
        .values()
        .filter(|receipt| receipt.actor == actor)
        .filter_map(|receipt| receipt.pr["number"].as_u64())
        .collect();
    Ok(Some(numbers).filter(|numbers| !numbers.is_empty()))
}
/// One connection's walk: the last cursor sent, the cursors already seen
/// (a repeat fails rather than looping) and the nodes gathered so far.
#[derive(Default)]
struct Walk {
    done: bool,
    next: Value,
    visited: std::collections::HashSet<String>,
    nodes: Vec<Option<Value>>,
}
impl Walk {
    /// Gather one page's nodes and the cursor for the next request.
    fn page(&mut self, connection: Option<&Connection>) -> Result<(), Error> {
        let (nodes, page_info) = connection
            .and_then(|c| c.nodes.as_ref().zip(c.page_info.as_ref()))
            .ok_or(GithubError::Pagination)?;
        self.nodes.extend(nodes.iter().cloned());
        if page_info.has_next_page {
            let end = page_info
                .end_cursor
                .clone()
                .filter(|c| !c.is_empty())
                .ok_or(Error::Refused("missing inventory cursor".into()))?;
            if !self.visited.insert(end.clone()) {
                return Err(Error::Refused("repeated inventory cursor".into()));
            }
            self.next = json!(end);
        } else {
            self.done = true;
        }
        Ok(())
    }
}

impl crate::write::Receipted {
    /// The branches whose write receipt proves them the Count's at the
    /// inventory's tip: the receipt names `inventory.actor` and the commit
    /// and tree the inventory found at the branch, every ref the walk
    /// returned decoded, and the branch's pull requests and their labels
    /// read in full (it is not `unsettled`). Any other branch takes the full check. Receipts
    /// saved before their shape recorded the tip's tree miss the cache
    /// (`VERSION`), so their branches take it too.
    pub async fn read(
        cache: &Cache,
        repository: &str,
        prefix: &str,
        inventory: &Inventory,
    ) -> Result<Self, Error> {
        if !inventory.refs.complete {
            return Ok(Self::default());
        }
        let Some(receipts) = cache
            .state::<Receipts>(&receipts_scope(repository, prefix))
            .await?
        else {
            return Ok(Self::default());
        };
        let refs = inventory.by_name();
        let proofs = receipts
            .writes
            .into_iter()
            .filter(|(_, receipt)| receipt.actor == inventory.actor)
            // A branch whose pull requests or labels did not read in full
            // is not settled from the inventory anywhere; neither is its
            // ownership.
            .filter(|(branch, _)| !inventory.unsettled.contains(branch))
            .filter_map(|(branch, receipt)| {
                let tip = refs.get(&branch)?;
                let Some(RefTarget::Commit(commit)) = &tip.target else {
                    return None;
                };
                (commit.oid == receipt.commit && commit.tree.oid == receipt.tree).then(|| {
                    let proof = crate::write::Proof {
                        commit: receipt.commit,
                        tree: receipt.tree,
                        message: commit.message.clone(),
                        tip: receipt.tip,
                    };
                    (branch, proof)
                })
            })
            .collect();
        Ok(Self(proofs))
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn restore_inventory(
    cache: &Cache,
    repository: &Repository,
    config: &Config,
    plans: &mut [Plan],
    controls: &crate::dashboard::Controls,
    recheck: Recheck,
    server: Option<&str>,
    inventory: &Inventory,
    evidence: &crate::Evidence,
) -> Result<RestoreOutcome, Error> {
    let stored = cache
        .state::<Receipts>(&receipts_scope(&repository.repository, &config.prs.branch))
        .await?;
    let proven = stored.is_some();
    let pending = plans
        .iter()
        .any(|p| p.action().status == BranchStatus::Planned);
    let receipts = stored.unwrap_or_default();
    let gap = inventory.gap(&receipts);
    let listing = if gap.is_none() {
        Listing::Inventory
    } else {
        Listing::Rest
    };
    record_verified(cache, repository, config, &receipts, inventory, gap).await?;
    if !proven && pending {
        return Ok(not_restored(repository, plans, "missing-receipt", listing));
    }
    if (receipts.writes.is_empty() && receipts.closed.is_empty() && receipts.held.is_empty()
        || receipts.closed.len() > CLOSED_RECEIPTS)
        && pending
    {
        return Ok(not_restored(
            repository,
            plans,
            "unusable-receipts",
            listing,
        ));
    }
    let actor = inventory.actor.as_str();
    let refs = &inventory.refs;
    let by_name = inventory.by_name();
    let closed = &inventory.closed;
    // An unreadable ref node hides a branch and its pull requests: what the
    // walk cannot name it must not settle around.
    if gap == Some(Gap::IncompleteRefs) {
        return Ok(not_restored(repository, plans, "incomplete-refs", listing));
    }
    // A rebasing banner still up belongs to a rebuild in flight or one
    // that stopped before its last write. Its own PR's receipt is refused
    // (`restore_write`), every other receipt still holds, and the run
    // takes the write path so the lifecycle's acknowledgement pass can
    // take the banner down wherever it is.
    // Only a PR whose body shows a banner is projected to check whose it
    // is, so a warm run clones none of the others.
    let bannered = refs
        .items
        .iter()
        .flatten()
        .flat_map(|r| r.associated_pull_requests.items.iter().flatten())
        .filter(|p| crate::pr::banner::shown(&p.body))
        .filter_map(crate::pull_requests::tracked_pr)
        .any(|p| crate::pull_requests::owned_pr(&p.pr, actor, &repository.repository));
    // A receipted branch the narrowed walk did not return was renamed out
    // of the prefix or deleted — GitHub's rename keeps its open pull
    // request, whose rechecks and dashboard row the settled run would
    // silently drop. Unless a plan rewrites that branch this run — its
    // `missing-head` fails the restore on its own — take the full write
    // path, which lists every open pull request and branch over REST
    // exactly as an unfiltered run would.
    if inventory
        .missing_written(&by_name, &receipts)
        .any(|branch| {
            !plans.iter().any(|plan| {
                plan.action().status == BranchStatus::Planned && plan.action().branch == branch
            })
        })
    {
        return Ok(not_restored(
            repository,
            plans,
            "receipted-branch-missing",
            listing,
        ));
    }
    let desired: BTreeSet<_> = plans.iter().map(|p| p.action().branch.as_str()).collect();
    let obsolete = refs.items.iter().flatten().any(|r| {
        let name = r.name.as_str();
        Some(name) != repository.default_branch.as_deref()
            && !desired.contains(name)
            && matches!(&r.target, Some(RefTarget::Commit(c))
                if crate::trailers::fixup(&c.message) == Some(name)
                    || c.author.as_ref().and_then(|a| a.user.as_ref()).is_some_and(|u| u.login == actor)
                    && (c.committer.as_ref().and_then(|a| a.user.as_ref())
                        .is_some_and(|u| u.login == actor || u.login == crate::cleanup::WEB_FLOW))
                    && c.signature.as_ref().is_some_and(|s| s.is_valid)
                    && (name.starts_with(&config.prs.branch)
                        || crate::trailers::version(&c.message)))
    });
    // An obsolete PR of his that the full path would act on — closing it,
    // or, on a branch with history that is not his, marking it tainted —
    // until it shows that callout. Closure decides on the same evidence,
    // so a PR whose dependencies are uncertain holds nothing up.
    let unmarked = inventory
        .pull_requests(&repository.repository)
        .iter()
        .filter(|p| !desired.contains(crate::pull_requests::branch(&p.pr)))
        .filter(|p| {
            !crate::markers::ownership_marker(crate::pull_requests::body(&p.pr))
                .is_some_and(|m| controls.batched.contains(&m.update))
        })
        .filter(|p| evidence.certain(&crate::Depends::of_tracked(p)).is_some())
        .any(|p| {
            // Marked and unticked for the head it stands at, it settles as
            // it is; anything else needs the full write path.
            !crate::pr::taint::shown(crate::pull_requests::body(&p.pr)).is_some_and(|shown| {
                shown.taint == crate::pr::taint::Taint::Obsolete
                    && shown.head == p.pr.head.sha
                    && !shown.ticked
            })
        });
    // The open PRs of his the full write path could not close this run:
    // those on a branch a plan wants. They all count against
    // `prs.concurrent` whatever else the lifecycle does.
    let kept = match gap {
        None if !receipts.held.is_empty() => inventory
            .pull_requests(&repository.repository)
            .iter()
            .filter(|p| desired.contains(crate::pull_requests::branch(&p.pr)))
            .count(),
        _ => 0,
    };
    let held = Held {
        inventory,
        refs: &by_name,
        open: (gap.is_none() && !receipts.held.is_empty()).then(|| inventory.listed_pulls()),
        kept,
        controls,
        repository: &repository.repository,
    };
    let mut restored = 0;
    for plan in plans
        .iter_mut()
        .filter(|p| p.action().status == BranchStatus::Planned)
    {
        let result = if plan.retry() {
            Err("rebuild-requested")
        } else if let Some(receipt) = receipts.closed.get(&plan.action().branch) {
            restore_closed(
                receipt,
                closed,
                &repository.repository,
                actor,
                plan,
                config,
                recheck,
                server,
            )
        } else if let Some(receipt) = receipts.held.get(&plan.action().branch) {
            restore_held(receipt, &held, plan, config, recheck, server)
        } else {
            restore_write(&receipts, &by_name, actor, plan, config, recheck, server)
        };
        match result {
            Ok(()) => {
                restored += 1;
                tracing::debug!(target: "patchula_update::receipts", repo = %repository.repository,
                    branch = %plan.action().branch, "write receipt restored");
            }
            Err(reason) => fallback(repository, plan, reason),
        }
    }
    let complete = !obsolete
        && !unmarked
        && !bannered
        && gap.is_none()
        && inventory.closed.complete
        && plans
            .iter()
            .all(|p| p.action().status != BranchStatus::Planned);
    tracing::debug!(target: "patchula_update::receipts", repo = %repository.repository,
        restored, complete, obsolete, unmarked, bannered, unsettled = inventory.unsettled.len(), "write receipts restored");
    Ok(if complete {
        // An unfiltered walk just verified every claim these receipts
        // make against live data. When the walk ran unfiltered because
        // the prefix marker was absent or stale — a `prs.branch` flip
        // back, or receipts saved before the marker existed — these are
        // again the repository's most recent receipts: mark them, so the
        // next read may narrow the refs walk. A failed write only costs
        // the next run its narrowed walk.
        if proven
            && inventory.ref_filter.is_none()
            && let Err(error) = mark_prefix(cache, &repository.repository, &config.prs.branch).await
        {
            tracing::warn!(target: "patchula_update::receipts", repo = %repository.repository,
                %error, "receipts prefix marker not saved");
        }
        RestoreOutcome::Complete
    } else {
        RestoreOutcome::Partial(listing)
    })
}

/// Keep [`PrefixVerified`] in step with this run's walk: a walk of every
/// branch stores what it proves (or clears what it disproves), and a
/// narrowed walk that cannot stand in clears it, so the next read walks
/// every branch. A narrowed walk that stands in leaves it as it is.
async fn record_verified(
    cache: &Cache,
    repository: &Repository,
    config: &Config,
    receipts: &Receipts,
    inventory: &Inventory,
    gap: Option<Gap>,
) -> Result<(), Error> {
    let scope = crate::repository_scope(&repository.repository);
    let prefix = config.prs.branch.as_str();
    let verified = match inventory.ref_filter {
        // A narrowed walk that stands in adds the branches it returned, so
        // a closed receipt's branch it sees now is checked from here on.
        Some(_) if gap.is_none() => {
            let seen: BTreeSet<String> = inventory.names_under(prefix).collect();
            if seen.is_subset(&inventory.seen) {
                return Ok(());
            }
            Some(inventory.seen.union(&seen).cloned().collect())
        }
        Some(_) => None,
        None => inventory.verify(
            receipts,
            prefix,
            repository.default_branch.as_deref(),
            &repository.repository,
        ),
    };
    match verified {
        Some(seen) => {
            cache
                .set_state(
                    &scope,
                    &PrefixVerified {
                        prefix: prefix.into(),
                        actor: inventory.actor.clone(),
                        seen,
                    },
                )
                .await?
        }
        None => cache.clear_state::<PrefixVerified>(&scope).await?,
    }
    Ok(())
}

/// What [`restore_held`] checks a held receipt against: the inventory's
/// open pull requests, when it stands in for the listing, and the
/// dashboard's controls.
struct Held<'a> {
    inventory: &'a Inventory,
    /// The inventory's refs by name.
    refs: &'a Refs<'a>,
    /// Every open pull request the listing would return; `None` when the
    /// inventory cannot stand in for it.
    open: Option<Vec<crate::pull_requests::Tracked>>,
    /// The open PRs of his on a branch a plan wants.
    kept: usize,
    controls: &'a crate::dashboard::Controls,
    repository: &'a str,
}

/// Hold `plan` for `prs.concurrent` again from its held receipt, exactly
/// when the lifecycle's admission would: the plan is unchanged, no pull
/// request is open on its branch, nothing lets it bypass the limit, and the
/// open PRs of his that no closure this run can touch already reach it.
/// The receipt stands for the closed-PR check admission made before
/// holding it. This run's admission would have replaced the receipt, so a
/// PR of his on the branch since could come only from another run as the
/// same identity, and that PR needs a commit on the branch: a branch tip
/// other than the one the receipt recorded falls back to admission. One
/// written, closed and deleted entirely between two runs goes unseen; the
/// plan then stays held under the wrong reason, writes nothing, and
/// admission names it once a slot frees.
fn restore_held(
    receipt: &HeldReceipt,
    held: &Held<'_>,
    plan: &mut Plan,
    config: &Config,
    recheck: Recheck,
    server: Option<&str>,
) -> Result<(), &'static str> {
    let actor = held.inventory.actor.as_str();
    if receipt.actor != actor {
        return Err("actor-mismatch");
    }
    if receipt.intent != intent(plan, config, recheck, server) {
        return Err("intent-changed");
    }
    let open = held.open.as_ref().ok_or("inventory-incomplete")?;
    if held.refs.tip(&plan.action().branch) != receipt.tip.as_deref() {
        return Err("head-oid-changed");
    }
    if open.iter().any(|p| {
        crate::pull_requests::branch(&p.pr) == plan.action().branch
            && crate::pull_requests::same_repo(&p.pr, held.repository)
    }) {
        return Err("pr-state-changed");
    }
    if crate::pr::view::bypasses(plan, held.controls) {
        return Err("bypassed");
    }
    if !config
        .prs
        .concurrent
        .is_some_and(|limit| held.kept >= limit as usize)
    {
        return Err("slot-free");
    }
    plan.hold(crate::plan::Hold::Concurrent);
    Ok(())
}

/// Settle `plan` from its closed receipt: the PR the owner closed is still
/// closed, unmerged and unchanged, so the plan stays held.
#[allow(clippy::too_many_arguments)]
fn restore_closed(
    receipt: &ClosedReceipt,
    closed: &Page<ClosedNode>,
    repository: &str,
    actor: &str,
    plan: &mut Plan,
    config: &Config,
    recheck: Recheck,
    server: Option<&str>,
) -> Result<(), &'static str> {
    if receipt.actor != actor {
        return Err("actor-mismatch");
    }
    if receipt.intent != intent(plan, config, recheck, server) {
        return Err("intent-changed");
    }
    let same_repository = |r: &Option<NamedRepository>| {
        r.as_ref()
            .is_some_and(|r| crate::pull_requests::same_repository(&r.name_with_owner, repository))
    };
    let unchanged = closed.items.iter().flatten().any(|pr| match pr {
        ClosedNode::PullRequest(pr) => {
            receipt.pr["node_id"].as_str() == Some(pr.id.as_str())
                && pr.state == PullRequestState::CLOSED
                && !pr.merged
                && crate::pr::body::body_hash(&pr.body)
                    == crate::pr::body::body_hash(receipt.pr["body"].as_str().unwrap_or(""))
                && pr.author.as_ref().map(actor_login).as_deref() == Some(actor)
                && same_repository(&pr.head_repository)
                && same_repository(&pr.base_repository)
        }
        _ => false,
    });
    if !unchanged {
        return Err("pr-state-changed");
    }
    plan.hold(crate::plan::Hold::ClosedByOwner);
    Ok(())
}

fn restore_write(
    receipts: &Receipts,
    refs: &Refs<'_>,
    actor: &str,
    plan: &mut Plan,
    config: &Config,
    recheck: Recheck,
    server: Option<&str>,
) -> Result<(), &'static str> {
    let receipt = receipts
        .writes
        .get(&plan.action().branch)
        .ok_or("missing-receipt")?;
    if receipt.actor != actor {
        return Err("actor-mismatch");
    }
    if receipt.intent != intent(plan, config, recheck, server) {
        return Err("intent-changed");
    }
    let r = refs.get(&plan.action().branch).ok_or("missing-head")?;
    let Some(RefTarget::Commit(commit)) = &r.target else {
        return Err("head-oid-changed");
    };
    if commit.oid != receipt.commit {
        return Err("head-oid-changed");
    }
    if commit.tree.oid != receipt.tree {
        return Err("tree-oid-changed");
    }
    // A fixup on top is someone else's commit and need not be signed: the
    // receipt was saved for this very commit once the one below was proven
    // his.
    let fixup = crate::trailers::fixup(&commit.message) == Some(plan.action().branch.as_str());
    if !fixup && commit.signature.as_ref().is_none_or(|s| !s.is_valid) {
        return Err("signature-invalid");
    }
    let prs = &r.associated_pull_requests;
    if prs.items.len() != 1 || !prs.complete {
        return Err("pr-state-changed");
    }
    let node = prs.items[0].as_ref().ok_or("pr-state-incomplete")?;
    let pr = crate::pull_requests::tracked_pr(node).ok_or("pr-state-incomplete")?;
    if pr.pr.user.as_ref().map(|u| u.login.as_str()) != Some(actor) {
        return Err("actor-mismatch");
    }
    if crate::pr::banner::shown(crate::pull_requests::body(&pr.pr)) {
        return Err("rebasing-banner");
    }
    if pr.pr.head.sha != receipt.commit || PrState::from_rest(&pr.pr).value() != receipt.pr {
        return Err("pr-state-changed");
    }
    if receipt.base != plan.action().base_commit
        // The new base may have changed a file only a fixup changes.
        && (config.prs.rebase != Rebase::Conflicts
            || fixup
            // A refresh names no release, so running it again would move a PR
            // whose lockfiles the new base left alone.
            || plan.has_lock_jobs()
                && !plan
                    .upkeep()
                    .is_some_and(|upkeep| upkeep.at_base(&receipt.files)))
    {
        return Err("base-changed");
    }
    plan.restored(
        &receipt.commit,
        &receipt.tree,
        &receipt.fingerprint,
        receipt.files.clone(),
        pr,
    );
    plan.set_tip(receipt.tip.clone());
    Ok(())
}

pub(crate) async fn save_merge_states(
    cache: &Cache,
    repository: &Repository,
    config: &Config,
    plans: &[Plan],
) -> Result<(), Error> {
    let scope = receipts_scope(&repository.repository, &config.prs.branch);
    let Some(mut receipts) = cache.state::<Receipts>(&scope).await? else {
        return Ok(());
    };
    for plan in plans {
        let Some(pr) = plan.restored_pr() else {
            continue;
        };
        if plan.action().status == BranchStatus::Merged {
            receipts.writes.remove(&plan.action().branch);
        } else if let Some(receipt) = receipts.writes.get_mut(&plan.action().branch) {
            receipt.pr = PrState::from_rest(&pr.pr).value();
        }
    }
    cache.set_state(&scope, &receipts).await?;
    mark_prefix(cache, &repository.repository, &config.prs.branch).await
}

/// `inventory` is the run's, read before its writes; a plan held for
/// `prs.concurrent` was not written since.
pub async fn save_receipts(
    cache: &Cache,
    repository: &Repository,
    config: &Config,
    plans: &[Plan],
    lifecycle: &Lifecycle,
    inventory: &Inventory,
) -> Result<(), Error> {
    let scope = receipts_scope(&repository.repository, &config.prs.branch);
    // A plan restored from its closed receipt this run was held before
    // admission, so the lifecycle names no suppressor for it: the receipt
    // the restore just verified carries over.
    let mut stored = cache.state::<Receipts>(&scope).await?.unwrap_or_default();
    let refs = inventory.by_name();
    let mut receipts = Receipts::default();
    for plan in plans {
        if plan.held(&crate::plan::Hold::ClosedByOwner)
            && lifecycle.closed_for(plan).is_none()
            && let Some(receipt) = stored.closed.get(&plan.action().branch)
            && receipt.actor == lifecycle.actor()
            && receipt.intent
                == intent(plan, config, lifecycle.recheck, lifecycle.server.as_deref())
        {
            receipts.closed.insert(
                plan.action().branch.clone(),
                ClosedReceipt {
                    actor: receipt.actor.clone(),
                    intent: receipt.intent.clone(),
                    pr: receipt.pr.clone(),
                },
            );
        }
        if plan.held(&crate::plan::Hold::Concurrent) {
            receipts.held.insert(
                plan.action().branch.clone(),
                HeldReceipt {
                    actor: lifecycle.actor().into(),
                    intent: intent(plan, config, lifecycle.recheck, lifecycle.server.as_deref()),
                    tip: refs.tip(&plan.action().branch).map(str::to_owned),
                },
            );
        }
        if plan.held(&crate::plan::Hold::ClosedByOwner)
            && let Some(pr) = lifecycle.closed_for(plan)
        {
            let Some(actor) = pr.pr.user.as_ref().map(|u| u.login.as_str()) else {
                fallback(repository, plan, "missing-pr-author");
                continue;
            };
            receipts.closed.insert(
                plan.action().branch.clone(),
                ClosedReceipt {
                    actor: actor.into(),
                    intent: intent(plan, config, lifecycle.recheck, lifecycle.server.as_deref()),
                    pr: json!({"node_id":pr.pr.node_id,"body":pr.pr.body}),
                },
            );
        }
        // A refused refresh leaves its PR as the last one wrote it.
        if plan.is_maintenance()
            && plan.refusal().is_some()
            && let Some(receipt) = stored.writes.remove(&plan.action().branch)
        {
            receipts
                .writes
                .insert(plan.action().branch.clone(), receipt);
        }
        // A body with a retryable release-notes failure is not settled:
        // without a receipt the next run renders it, and fetches, again.
        if lifecycle.unsettled(plan)
            || !crate::pull_requests::published(plan.action().status)
            || plan.action().verified != Some(true)
            || !lifecycle.actions.iter().any(|a| {
                a.branch == plan.action().branch && crate::pull_requests::pr_published(a.status)
            })
        {
            continue;
        }
        let (Some(commit), Some(tree), Some(tip)) =
            (plan.action().commit.as_ref(), plan.tree(), plan.tip())
        else {
            continue;
        };
        let Some(pr) = plan.restored_pr().or_else(|| {
            lifecycle
                .prs
                .iter()
                .find(|pr| pr.pr.state == "open" && pr.pr.head.branch == plan.action().branch)
        }) else {
            continue;
        };
        let Some(actor) = pr.pr.user.as_ref().map(|u| u.login.as_str()) else {
            fallback(repository, plan, "missing-pr-author");
            continue;
        };
        if pr.pr.head.sha != *commit {
            fallback(repository, plan, "pr-head-oid-changed");
            continue;
        }
        receipts.writes.insert(
            plan.action().branch.clone(),
            Receipt {
                actor: actor.into(),
                commit: commit.clone(),
                tree: tree.to_owned(),
                base: plan.action().base_commit.clone(),
                intent: intent(plan, config, lifecycle.recheck, lifecycle.server.as_deref()),
                pr: PrState::from_rest(&pr.pr).value(),
                fingerprint: plan.fingerprint().to_owned(),
                files: plan.action().files.clone(),
                tip: tip.clone(),
            },
        );
    }
    cache.set_state(&scope, &receipts).await?;
    mark_prefix(cache, &repository.repository, &config.prs.branch).await?;
    tracing::debug!(target: "patchula_update::receipts", repo = %repository.repository,
        count = receipts.writes.len() + receipts.closed.len() + receipts.held.len(),
        writes = receipts.writes.len(), closed = receipts.closed.len(),
        held = receipts.held.len(), "write receipts saved");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_state_golden() {
        let pr = serde_json::from_value::<model::PullRequest>(serde_json::json!({
            "number": 17,
            "node_id": "PR_node17",
            "html_url": "https://github.com/acme/repo/pull/17",
            "title": "chore(deps): bump serde from 1.0.0 to 1.0.1",
            "body": "Bumps serde.\n\nSigned-off-by: patchula[bot] <bot@patchula>",
            "state": "open",
            "head": { "ref": "patchula/serde-1.0.1", "sha": "abc123", "repo": { "full_name": "acme/repo" } },
            "base": { "ref": "main", "repo": { "full_name": "acme/repo" } },
            "user": { "login": "patchula[bot]" },
            "labels": [{ "name": "automerge" }, { "name": "dependencies" }],
            "auto_merge": { "enabled_at": "2025-01-01T00:00:00Z" },
        }))
        .unwrap();
        // Frozen receipt bytes — captured from the Value-based `pr_state`
        // before the typed-inventory refactor.
        assert_eq!(
            serde_json::to_string(&PrState::from_rest(&pr).value()).unwrap(),
            "{\"actor\":\"patchula[bot]\",\"base\":{\"ref\":\"main\",\"repo\":\"acme/repo\"},\"body_hash\":\"e7a9832c1be74db14193558e3b03bb92d1c607068599b5ebe1aca13225191acf\",\"head\":{\"ref\":\"patchula/serde-1.0.1\",\"repo\":\"acme/repo\",\"sha\":\"abc123\"},\"labels\":[\"automerge\",\"dependencies\"],\"merge\":true,\"number\":17,\"title\":\"chore(deps): bump serde from 1.0.0 to 1.0.1\"}"
        );
        // The inventory's projection builds the identical bytes.
        let inventory_pr = serde_json::from_value::<InventoryPr>(serde_json::json!({
            "number": 17,
            "id": "PR_node17",
            "url": "https://github.com/acme/repo/pull/17",
            "title": "chore(deps): bump serde from 1.0.0 to 1.0.1",
            "body": "Bumps serde.\n\nSigned-off-by: patchula[bot] <bot@patchula>",
            "headRefName": "patchula/serde-1.0.1",
            "headRefOid": "abc123",
            "baseRefName": "main",
            "isDraft": false, "createdAt": "2025-01-01T00:00:00Z", "updatedAt": "2025-01-01T00:00:00Z", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "author": { "__typename": "User", "login": "patchula[bot]" },
            "headRepository": { "nameWithOwner": "acme/repo" },
            "baseRepository": { "nameWithOwner": "acme/repo" },
            "labels": { "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": [{ "name": "automerge" }, { "name": "dependencies" }] },
            "autoMergeRequest": { "enabledAt": "2025-01-01T00:00:00Z" },
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_string(
                &PrState::from_rest(
                    &crate::pull_requests::tracked_pr(&inventory_pr)
                        .expect("complete labels")
                        .pr
                )
                .value()
            )
            .unwrap(),
            serde_json::to_string(&PrState::from_rest(&pr).value()).unwrap()
        );
    }

    #[test]
    fn bot_actors_are_marked_and_humans_pass_through() {
        let actor = |typename: &str, login: &str| Actor {
            typename: typename.into(),
            login: login.into(),
        };
        assert_eq!(actor_login(&actor("Bot", "hubot")), "hubot[bot]");
        assert_eq!(
            actor_login(&actor("Bot", "dependabot[bot]")),
            "dependabot[bot]"
        );
        assert_eq!(actor_login(&actor("User", "octocat")), "octocat");
        assert_eq!(actor_login(&actor("User", "hubot[bot]")), "hubot[bot]");
    }

    /// Only a write receipt for this run's identity, naming the commit and
    /// tree the inventory found at its branch, in an inventory whose every
    /// ref decoded and whose pull requests on that branch read in full,
    /// lets a rewrite skip the branch's history reads.
    #[tokio::test]
    async fn receipted_needs_the_identity_tip_and_every_ref() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let receipt = |actor: &str| Receipt {
            actor: actor.into(),
            commit: "c1".into(),
            tree: "t1".into(),
            base: "base".into(),
            intent: String::new(),
            pr: Value::Null,
            fingerprint: String::new(),
            files: Vec::new(),
            tip: serde_json::from_value(json!({"leaves":{},"whole":true})).unwrap(),
        };
        let inventory = |oid: &str, tree: &str, complete: bool| {
            let tip: InventoryRef = serde_json::from_value(json!({
                "name": "patchula/x",
                "target": {"__typename": "Commit", "oid": oid, "message": "m",
                           "tree": {"oid": tree}, "author": null, "committer": null,
                           "signature": null},
                "associatedPullRequests": {"nodes": [], "pageInfo": {"hasNextPage": false}},
            }))
            .unwrap();
            let mut refs = Page::of(vec![tip]);
            refs.complete = complete;
            Inventory {
                actor: "patchula[bot]".into(),
                refs,
                ..Default::default()
            }
        };
        let vouched = async |actor: &str, inventory: &Inventory| {
            let receipts = Receipts {
                writes: BTreeMap::from([("patchula/x".into(), receipt(actor))]),
                ..Default::default()
            };
            cache
                .set_state(&receipts_scope("o/r", "patchula/"), &receipts)
                .await
                .unwrap();
            crate::write::Receipted::read(&cache, "o/r", "patchula/", inventory)
                .await
                .unwrap()
                .0
                .contains_key("patchula/x")
        };
        assert!(vouched("patchula[bot]", &inventory("c1", "t1", true)).await);
        assert!(!vouched("someone-else[bot]", &inventory("c1", "t1", true)).await);
        assert!(!vouched("patchula[bot]", &inventory("c2", "t1", true)).await);
        assert!(!vouched("patchula[bot]", &inventory("c1", "t2", true)).await);
        assert!(!vouched("patchula[bot]", &inventory("c1", "t1", false)).await);
        let mut unsettled = inventory("c1", "t1", true);
        unsettled.unsettled.insert("patchula/x".into());
        assert!(!vouched("patchula[bot]", &unsettled).await);
        let none =
            crate::write::Receipted::read(&cache, "o/r", "other/", &inventory("c1", "t1", true))
                .await
                .unwrap();
        assert!(none.0.is_empty());
    }

    /// Check events answer from the newest receipts only when they hold a
    /// PR of the actor's: none at all, an empty set or only another
    /// identity's PRs leave the caller to read each PR.
    #[tokio::test]
    async fn receipted_pulls_are_some_only_with_a_pr_of_the_actor() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let repo = "acme/app";
        let actor = "patchula[bot]";
        assert_eq!(receipted_pulls(&cache, repo, actor).await.unwrap(), None);
        let save = |receipts: Receipts| {
            let cache = cache.clone();
            async move {
                cache
                    .set_state(&receipts_scope(repo, "patchula/"), &receipts)
                    .await
                    .unwrap();
                mark_prefix(&cache, repo, "patchula/").await.unwrap();
            }
        };
        save(Receipts::default()).await;
        assert_eq!(receipted_pulls(&cache, repo, actor).await.unwrap(), None);
        let receipt = |author: &str| Receipt {
            actor: author.into(),
            commit: "c1".into(),
            tree: "t1".into(),
            base: "base".into(),
            intent: String::new(),
            pr: json!({"number": 7}),
            fingerprint: String::new(),
            files: Vec::new(),
            tip: serde_json::from_value(json!({"leaves":{},"whole":true})).unwrap(),
        };
        let mut receipts = Receipts::default();
        receipts
            .writes
            .insert("patchula/x".into(), receipt("someone"));
        save(receipts).await;
        assert_eq!(receipted_pulls(&cache, repo, actor).await.unwrap(), None);
        let mut receipts = Receipts::default();
        receipts.writes.insert("patchula/x".into(), receipt(actor));
        save(receipts).await;
        assert_eq!(
            receipted_pulls(&cache, repo, actor).await.unwrap(),
            Some(BTreeSet::from([7]))
        );
    }
}
