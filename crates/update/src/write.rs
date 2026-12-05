use crate::cleanup::{all_ours, recorded_base};
use crate::error::Error;
use crate::{Plan, Snapshot, blob_sha, trailers};
use futures_util::{FutureExt, StreamExt, stream};
use patchula_config::Rebase;
use patchula_github::{
    Client,
    model::{GitCommit, GitRef, Repository, Tree, TreeEntry},
};
use patchula_report::BranchStatus;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[allow(dead_code)]
mod ref_update {
    use graphql_client::GraphQLQuery;

    /// Scalars the generated variables resolve as `super::*`.
    type GitObjectID = String;
    type GitRefname = String;

    /// `ref-update.graphql` — GitHub's Git Data ref update, atomic across
    /// the branch refs it names — checked against the vendored schema.
    #[derive(GraphQLQuery)]
    #[graphql(
        schema_path = "../github/graphql/schema.docs.graphql",
        query_path = "src/ref-update.graphql",
        response_derives = "Debug"
    )]
    pub struct RefUpdate;
}
pub(crate) use ref_update::ref_update::ResponseData as RefUpdates;

/// The updateRefs document, exported for tests that compare request bodies.
/// The default branch is never named: rulesets that require a pull request
/// reject even a no-op update to it, so the base is checked when it is read.
pub const REF_UPDATE: &str = ref_update::ref_update::QUERY;

/// The `git-tree` fields a tree creation returns that the write reads: the
/// OpenAPI `git-tree` schema's required `sha`.
#[derive(Deserialize)]
struct CreatedTree {
    sha: String,
}

/// One path of a branch tip's tree: the blob it holds and its mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Leaf {
    sha: String,
    mode: String,
}

/// What a write knows of its branch tip's tree beyond the tree OID, kept in
/// the write receipt so a later rewrite can decide without reading the
/// tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TipTree {
    /// The tip's tree at every path the plan wrote: the leaf it holds, or
    /// `None` where the path is absent.
    leaves: BTreeMap<String, Option<Leaf>>,
    /// Whether `leaves` names every path where the tip's tree differs from
    /// the tree of the base its `Patchula-Base` trailer records. A plan
    /// found unchanged on an older base only proves its own paths.
    whole: bool,
}

/// A branch whose write receipt proves, for this run's identity, that the
/// inventory's tip is a commit the Count wrote or proved his own: what the
/// write needs of that tip in place of reading it.
pub(crate) struct Proof {
    /// The tip's commit OID: the receipt's, and the inventory's.
    pub(crate) commit: String,
    /// The tip's tree OID.
    pub(crate) tree: String,
    /// The tip's commit message, from the inventory.
    pub(crate) message: String,
    /// The receipt's knowledge of the tip's tree.
    pub(crate) tip: TipTree,
}

/// The branches this run may rewrite without reading their history: each
/// one's write receipt names this run's identity and the commit the
/// inventory found at its tip, in an inventory whose every ref decoded and
/// whose read of the branch's pull requests was complete.
/// Built by [`Receipted::read`](crate::Receipted::read); the default proves
/// nothing, so every branch takes the full check.
#[derive(Default)]
pub struct Receipted(pub(crate) BTreeMap<String, Proof>);

/// The plan's edits as leaves: each path's new blob and mode, or `None`
/// for a path it deletes.
fn edits(plan: &Plan, modes: &BTreeMap<String, String>) -> BTreeMap<String, Option<Leaf>> {
    plan.contents()
        .iter()
        .map(|(path, content)| {
            let leaf = (!plan.deleted().contains(path)).then(|| Leaf {
                sha: blob_sha(content),
                mode: modes[path].clone(),
            });
            (path.clone(), leaf)
        })
        .collect()
}

/// A tree's leaf entries — directory OIDs change with their children, so
/// only files and submodules are compared.
fn leaves(entries: &[TreeEntry]) -> BTreeMap<String, Value> {
    entries
        .iter()
        .filter(|e| e.kind != "tree")
        .map(|e| (e.path.clone(), json!([e.sha, e.mode, e.kind])))
        .collect()
}

/// What an existing branch holds against the plan, decided either from a
/// full read of its history or from its write receipt.
enum Existing {
    /// The branch already holds exactly the plan's tree.
    Unchanged {
        commit: String,
        tree: String,
        tip: TipTree,
    },
    /// The branch is the Count's and needs the plan written over it;
    /// `moved_base` when the plan's base differs from the one it records.
    Rewrite { moved_base: bool },
}

/// Decide an existing branch from its write receipt alone, or `None` when
/// the receipt cannot decide it and the full check must run. The tip is
/// the commit the receipt recorded, so the receipt's proof that it is his
/// holds for it: a commit OID hashes its whole history.
fn decide_receipted(
    plan: &Plan,
    proof: &Proof,
    entries: &[TreeEntry],
    modes: &BTreeMap<String, String>,
    rebase: Rebase,
) -> Option<Existing> {
    let message = proof.message.as_str();
    if trailers::branch(message) != Some(plan.identity()) {
        return None;
    }
    let recorded = recorded_base(message)?;
    let moved_base = recorded != plan.action().base_commit;
    if moved_base
        && (rebase != Rebase::Conflicts || trailers::plan(message) != Some(plan.fingerprint()))
    {
        return Some(Existing::Rewrite { moved_base });
    }
    let tip = &proof.tip;
    let planned = edits(plan, modes);
    let unchanged = if moved_base {
        // Only the plan's own paths are compared on an older base.
        let mut contents_match = true;
        for (path, leaf) in &planned {
            contents_match &= tip.leaves.get(path)? == leaf;
        }
        contents_match
    } else {
        // The tip is its recorded base, this plan's base, with exactly the
        // receipt's leaves applied, so its leaves can be compared whole.
        if !tip.whole {
            return None;
        }
        let apply = |changes: &BTreeMap<String, Option<Leaf>>| {
            let mut tree = leaves(entries);
            for (path, leaf) in changes {
                match leaf {
                    Some(leaf) => {
                        tree.insert(path.clone(), json!([leaf.sha, leaf.mode, "blob"]));
                    }
                    None => {
                        tree.remove(path);
                    }
                }
            }
            tree
        };
        let green_matches = plan.batch_items().is_none()
            || trailers::batch_green(message) == crate::batch::is_green(plan);
        green_matches && apply(&tip.leaves) == apply(&planned)
    };
    Some(if unchanged {
        Existing::Unchanged {
            commit: proof.commit.clone(),
            tree: proof.tree.clone(),
            tip: tip.clone(),
        }
    } else {
        Existing::Rewrite { moved_base }
    })
}

/// A write that did not happen: an expected extraction race goes stale so a
/// rerun retries it; anything else is the branch's error.
fn refuse(plan: &mut Plan, error: &Error) {
    match error {
        Error::Raced(reason) => plan.stale(*reason),
        error => plan.error(error.to_string()),
    }
}

pub(crate) fn ref_path(repo: &str, branch: &str) -> String {
    let mut url = reqwest::Url::parse(&format!(
        "https://api.github.com/repos/{repo}/git/ref/heads/"
    ))
    .expect("validated repo");
    url.path_segments_mut().unwrap().pop_if_empty().push(branch);
    url.path().into()
}

struct Base {
    repository: String,
    commit: String,
    node_id: String,
    tree_sha: String,
    entries: Vec<TreeEntry>,
    default_branch: String,
    /// The run's one viewer login, read with the inventory.
    actor: String,
}
async fn prepare(
    client: &Client,
    repo: &str,
    base_commit: &str,
    default_branch: &str,
    actor: &str,
) -> Result<Base, Error> {
    // The mutable reads are one wave; a raced answer to either keeps its
    // error. The commit and its tree are named by SHA and cannot change, so
    // they are immutable reads: a run that already scanned this commit
    // answers them from the cache.
    let metadata_path = format!("repos/{repo}");
    let head_path = ref_path(repo, default_branch);
    let (metadata, head) = tokio::join!(
        client.get_fresh::<Repository>(&metadata_path),
        client.get_fresh::<GitRef>(&head_path),
    );
    let metadata = metadata?;
    if metadata.default_branch != default_branch {
        return Err(Error::Raced(
            "default branch changed since extraction; rerun",
        ));
    }
    let head = head?;
    if head.object.sha != base_commit {
        return Err(Error::Raced(
            "default branch moved since extraction; stale blob refusal, rerun",
        ));
    }
    let base = client
        .get_immutable::<GitCommit>(&format!("repos/{repo}/git/commits/{base_commit}"))
        .await?;
    let tree_sha = base.tree.sha;
    let tree = client
        .get_immutable::<Tree>(&format!("repos/{repo}/git/trees/{tree_sha}?recursive=1"))
        .await?;
    if tree.truncated {
        return Err(Error::Refused(
            "truncated tree; cannot validate extracted blobs".into(),
        ));
    }
    Ok(Base {
        default_branch: default_branch.into(),
        repository: repo.into(),
        commit: base_commit.into(),
        node_id: metadata.node_id,
        tree_sha,
        entries: tree.tree,
        actor: actor.into(),
    })
}

/// The branches prepared at once, below the client's own concurrency.
const PARALLEL_WRITES: usize = 4;
/// The branch refs one `updateRefs` mutation moves.
const REFS_PER_UPDATE: usize = 50;
/// The mode of a file a lockfile run creates.
const NEW_FILE_MODE: &str = "100644";

/// Shared base validation, bounded independent branch preparation and governed writes.
/// `actor` is the run's one viewer login, read with the inventory. A branch
/// `receipted` names is decided from its write receipt, without reading
/// its ref, tip, history or tree; its ref update stays leased on the tip
/// the receipt and the inventory agree on. A dry run never gets here: it
/// ends at the pure planner.
pub async fn apply_all(
    client: &Client,
    plans: &mut [Plan],
    snapshot: &Snapshot,
    default_branch: &str,
    actor: &str,
    rebase: Rebase,
    receipted: &Receipted,
) {
    for plan in plans.iter_mut().filter(|p| p.owes_lockfiles()) {
        plan.error("lockfiles must be generated successfully before publication");
    }
    let Some(first) = plans
        .iter()
        .find(|p| p.action().status == BranchStatus::Planned)
    else {
        return;
    };
    let base = patchula_http::site::scope(
        "publish-base",
        prepare(
            client,
            &first.action().repository,
            &first.action().base_commit,
            default_branch,
            actor,
        ),
    )
    .await;
    let pending: std::collections::BTreeSet<_> = plans
        .iter()
        .filter(|p| p.action().status == BranchStatus::Planned)
        .map(|p| p.action().branch.clone())
        .collect();
    // Build the borrowed futures before awaiting the stream. This also keeps
    // the engine future Send when a long-lived server spawns its batch worker.
    let writes: Vec<_> = plans
        .iter_mut()
        .map(|plan: &mut Plan| {
            let base = &base;
            async move {
                if plan.action().status != BranchStatus::Planned {
                    return;
                }
                match base {
                    Ok(base) => {
                        let proof = receipted.0.get(&plan.action().branch);
                        if let Err(error) = patchula_http::site::scope(
                            "branch-rewrite",
                            apply_inner(client, plan, snapshot, rebase, base, proof),
                        )
                        .await
                        {
                            refuse(plan, &error);
                        }
                    }
                    Err(error) => refuse(plan, error),
                }
            }
            .boxed()
        })
        .collect();
    stream::iter(writes)
        .buffer_unordered(client.concurrency().min(PARALLEL_WRITES))
        .collect::<Vec<_>>()
        .await;
    if let Ok(base) = &base {
        // Bound each atomic mutation to `REFS_PER_UPDATE` branch refs. The
        // default branch is never named: rulesets that require pull requests
        // reject even a no-op update of it.
        for chunk in plans.chunks_mut(REFS_PER_UPDATE) {
            let eligible = |p: &Plan| {
                pending.contains(&p.action().branch)
                    && matches!(
                        p.action().status,
                        BranchStatus::Created | BranchStatus::Updated | BranchStatus::Rebased
                    )
            };
            let mut refs = Vec::new();
            for p in chunk.iter().filter(|p| eligible(p)) {
                refs.push(json!({"name":format!("refs/heads/{}",p.action().branch),"beforeOid":p.action().previous_commit.as_deref().unwrap_or(crate::cleanup::ZERO_OID),"afterOid":p.action().commit,"force":true}));
            }
            if refs.is_empty() {
                continue;
            }
            let result = client
                .graphql::<RefUpdates>(
                    REF_UPDATE,
                    json!({"input":{"repositoryId":base.node_id,"refUpdates":refs}}),
                )
                .await;
            let refused =
                matches!(&result, Err(patchula_github::Error::Graphql(m)) if stale_lease(m));
            let error = match result {
                Ok(value) if value.update_refs.is_some() => None,
                Ok(_) => {
                    Some("GitHub did not acknowledge atomic batch ref publication; rerun".into())
                }
                Err(e) => Some(format!(
                    "atomic batch ref lease failed; inspect current heads and rerun: {e}"
                )),
            };
            if let Some(error) = error {
                let named: Vec<&mut Plan> = chunk.iter_mut().filter(|p| eligible(p)).collect();
                let settled = refused
                    && patchula_http::site::scope(
                        "lease-refused",
                        settle_refused(client, &base.repository, &base.actor, named),
                    )
                    .await;
                if !settled {
                    for p in chunk.iter_mut().filter(|p| eligible(p)) {
                        p.error(error.clone());
                    }
                }
            }
        }
    }
}
/// GitHub's error for a stale `beforeOid` carries no type, only its
/// generic message (or none), so that is all a lease refusal can be told
/// by. A specific message, such as a ruleset's, is another refusal.
const GENERIC_ERROR: &str = "Something went wrong while executing your query";

/// Whether GraphQL error `messages` (joined with `; `) could be a refused
/// lease: empty, or only GitHub's generic error.
fn stale_lease(messages: &str) -> bool {
    messages.is_empty()
        || messages
            .split("; ")
            .all(|message| message.starts_with(GENERIC_ERROR))
}

/// What a refused `updateRefs` found at one branch it named.
enum Refusal {
    /// The branch is where the run read it: it waited on the refused update.
    Waited,
    /// The branch was deleted after the run read it.
    Gone,
    /// The branch moved and its new head is still provably his.
    Moved,
    /// The branch moved and its new head is not provably his.
    NotHis,
}

/// A refused `updateRefs` moved none of its refs: the mutation is atomic.
/// Re-read each branch it named against the head the run leased on. A
/// branch whose new head is not provably his is someone else's now, and
/// its plan is protected, as the full check would have left it. A branch
/// still his but moved, or deleted, moved under the run, and the branches
/// that waited on the refused update did not move at all: those end stale
/// for a rerun. Returns `false`, leaving the caller to fail the plans, when
/// no branch moved — the refusal is not a lease's — or a re-read failed.
async fn settle_refused(client: &Client, repo: &str, actor: &str, plans: Vec<&mut Plan>) -> bool {
    let mut found = Vec::new();
    for plan in &plans {
        let head = match client
            .get_fresh::<GitRef>(&ref_path(repo, &plan.action().branch))
            .await
        {
            Ok(reference) => Some(reference.object.sha),
            Err(patchula_github::Error::Status(404)) => None,
            Err(_) => return false,
        };
        let refusal = match &head {
            head if head.as_deref() == plan.action().previous_commit.as_deref() => Refusal::Waited,
            None => Refusal::Gone,
            Some(head) => match crate::cleanup::owned(client, repo, head, actor).await {
                Ok(true) => Refusal::Moved,
                Ok(false) => Refusal::NotHis,
                Err(_) => return false,
            },
        };
        found.push((head, refusal));
    }
    if found
        .iter()
        .all(|(_, refusal)| matches!(refusal, Refusal::Waited))
    {
        return false;
    }
    for (plan, (head, refusal)) in plans.into_iter().zip(found) {
        plan.unpublished(head);
        match refusal {
            Refusal::Waited => plan.stale("another branch in the atomic ref update moved; rerun"),
            Refusal::Gone => plan.stale("branch deleted before its rewrite; rerun"),
            Refusal::Moved => plan.stale("branch moved before its rewrite; rerun"),
            Refusal::NotHis => plan.protect(
                "branch contains human, unverified, unmarked or uninspectable commits; left untouched",
            ),
        }
    }
    true
}

async fn apply_inner(
    client: &Client,
    plan: &mut Plan,
    snapshot: &Snapshot,
    rebase: Rebase,
    base: &Base,
    proof: Option<&Proof>,
) -> Result<(), Error> {
    let default_branch = &base.default_branch;
    let repo = plan.action().repository.clone();
    if repo != base.repository || plan.action().base_commit != base.commit {
        return Err(Error::Refused(
            "mixed repositories or base commits in write batch".into(),
        ));
    }
    if plan.action().branch == *default_branch {
        return Err(Error::Refused("update branch equals default branch".into()));
    }
    if plan.contents().len() != plan.action().files.len()
        || plan
            .action()
            .files
            .iter()
            .any(|f| !plan.contents().contains_key(&f.path))
    {
        return Err(Error::Refused(
            "plan contents and file preconditions differ".into(),
        ));
    }
    let tree_sha = &base.tree_sha;
    let entries = &base.entries;
    // Each written file's mode, read from where its precondition is checked.
    let mut modes = BTreeMap::new();
    for file in &plan.action().files {
        let entry = entries.iter().find(|e| e.path == file.path);
        if file.blob_sha.is_empty() {
            if entry.is_some() {
                return Err(Error::Refused(
                    format!("{}: expected new file is already present", file.path).into(),
                ));
            }
            modes.insert(file.path.clone(), NEW_FILE_MODE.to_owned());
            continue;
        }
        let stale = || {
            Error::Refused(
                format!(
                    "{}: stale blob SHA or contents; refusing all branch writes",
                    file.path
                )
                .into(),
            )
        };
        let entry = entry
            .filter(|e| e.sha == file.blob_sha && e.kind == "blob")
            .ok_or_else(stale)?;
        // An extracted file is checked against the blob extraction read,
        // by its text too where the snapshot keeps it; a file only a
        // lockfile run changed was read by that run from the base commit,
        // whose tree `entries` is.
        if let Some(blob) = snapshot.files.get(&file.path)
            && (blob.sha != file.blob_sha
                || blob_sha(&blob.content) != blob.sha
                || blob.mode != entry.mode)
        {
            return Err(stale());
        }
        if let Some(blob) = snapshot.blobs.get(&file.path)
            && (blob.sha != file.blob_sha || blob.mode != entry.mode)
        {
            return Err(stale());
        }
        modes.insert(file.path.clone(), entry.mode.clone());
    }
    let receipted = proof.and_then(|proof| {
        decide_receipted(plan, proof, entries, &modes, rebase).map(|existing| (proof, existing))
    });
    let (old, existing) = match receipted {
        Some((proof, existing)) => {
            plan.record_head(Some(proof.commit.clone()));
            (Some(proof.commit.clone()), Some(existing))
        }
        None => {
            let old = match client
                .get_fresh::<GitRef>(&ref_path(&repo, &plan.action().branch))
                .await
            {
                Ok(reference) => Some(reference.object.sha),
                Err(patchula_github::Error::Status(404)) => None,
                Err(e) => return Err(e.into()),
            };
            plan.record_head(old.clone());
            let existing = match &old {
                Some(old) => match inspect(client, plan, base, &modes, rebase, old).await? {
                    Some(existing) => Some(existing),
                    None => return Ok(()),
                },
                None => None,
            };
            (old, existing)
        }
    };
    let moved_base = match existing {
        Some(Existing::Unchanged { commit, tree, tip }) => {
            plan.unchanged(commit, tree);
            plan.set_tip(tip);
            return Ok(());
        }
        Some(Existing::Rewrite { moved_base }) => moved_base,
        None => false,
    };
    let blobs: Vec<_> = plan
        .contents()
        .iter()
        .map(|(path, content)| {
            if plan.deleted().contains(path) {
                json!({"path":path,"mode":modes[path],"type":"blob","sha":null})
            } else {
                json!({"path":path,"mode":modes[path],"type":"blob","content":content})
            }
        })
        .collect();
    let tree = client
        .post::<CreatedTree>(
            &format!("repos/{repo}/git/trees"),
            json!({"base_tree":tree_sha,"tree":blobs}),
        )
        .await?;
    let tree = tree.sha;
    let pending = if plan.action().lockfile_pending {
        format!("\n\nLockfile pending: {}.", crate::plan::PENDING_BRANCH)
    } else {
        String::new()
    };
    let trailer_block = if crate::batch::is_green(plan) {
        trailers::batch_green_block(
            plan.identity(),
            &plan.action().base_commit,
            plan.fingerprint(),
        )
    } else {
        trailers::block(
            plan.identity(),
            &plan.action().base_commit,
            plan.fingerprint(),
        )
    };
    let message = format!("{}{}\n\n{}", plan.action().message, pending, trailer_block);
    // App bot signing requires GitHub-supplied authorship and signature.
    let commit = client
        .post::<GitCommit>(
            &format!("repos/{repo}/git/commits"),
            json!({"message":message,"tree":tree,"parents":[plan.action().base_commit]}),
        )
        .await?;
    let verified = commit.verification.verified;
    plan.set_verified(Some(verified));
    if !verified {
        return Err(Error::Refused("GitHub returned an unverified Git Data commit; branch left untouched. Check App bot signing; createCommitOnBranch may be required".into()));
    }
    let sha = commit.sha;
    let status = if old.is_none() {
        BranchStatus::Created
    } else if moved_base {
        BranchStatus::Rebased
    } else {
        BranchStatus::Updated
    };
    plan.committed(sha, tree, status);
    plan.set_tip(TipTree {
        leaves: edits(plan, &modes),
        whole: true,
    });
    Ok(())
}

/// The full check of an existing branch at `old`: its tip, the history
/// since its recorded base, and its tree when the plan may already be on
/// it. `None` when the branch is not provably the Count's and was left
/// alone (the plan is protected).
async fn inspect(
    client: &Client,
    plan: &mut Plan,
    base: &Base,
    modes: &BTreeMap<String, String>,
    rebase: Rebase,
    old: &str,
) -> Result<Option<Existing>, Error> {
    let repo = base.repository.as_str();
    let actor = base.actor.as_str();
    let existing_tip = client
        .get_fresh::<GitCommit>(&format!("repos/{repo}/git/commits/{old}"))
        .await?;
    let tip_message = existing_tip.message.as_str();
    if trailers::base(tip_message).is_none() {
        plan.protect("unmarked branch history; left untouched");
        return Ok(None);
    }
    let Some(recorded) = recorded_base(tip_message) else {
        plan.protect("invalid recorded branch base; left untouched");
        return Ok(None);
    };
    let Some(compare) = crate::cleanup::compare(client, repo, recorded, old).await? else {
        plan.protect("recorded branch base is not a commit here; left untouched");
        return Ok(None);
    };
    let commits = &compare.commits;
    let total = compare.total_commits;
    let owned = total == commits.len() as u64 && all_ours(commits, actor);
    if !owned {
        plan.protect(
            "branch contains human, unverified, unmarked or uninspectable commits; left untouched",
        );
        return Ok(None);
    }
    // `all_ours` holds only for a non-empty history.
    if commits.last().is_none_or(|latest| latest.sha != *old) {
        return Err(Error::Refused(
            "branch history does not end at the observed head".into(),
        ));
    }
    let moved_base = recorded != plan.action().base_commit;
    if !moved_base
        || rebase == Rebase::Conflicts && trailers::plan(tip_message) == Some(plan.fingerprint())
    {
        let existing_tree = existing_tip.tree.sha;
        let existing = client
            .get_fresh::<Tree>(&format!(
                "repos/{repo}/git/trees/{existing_tree}?recursive=1"
            ))
            .await?;
        if existing.truncated {
            return Err(Error::Refused("incomplete existing branch tree".into()));
        }
        let existing_entries = &existing.tree;
        let contents_match = plan.contents().iter().all(|(p, c)| {
            if plan.deleted().contains(p) {
                return !existing_entries.iter().any(|e| e.path == *p);
            }
            existing_entries.iter().any(|e| {
                e.path == *p && e.sha == blob_sha(c) && e.mode == modes[p] && e.kind == "blob"
            })
        });
        // On the same base, also reject leftover edits from an older plan.
        let mut expected = leaves(&base.entries);
        for (path, content) in plan.contents() {
            if plan.deleted().contains(path) {
                expected.remove(path);
            } else {
                expected.insert(
                    path.clone(),
                    json!([blob_sha(content), modes[path], "blob"]),
                );
            }
        }
        let green_matches = plan.batch_items().is_none()
            || trailers::batch_green(tip_message) == crate::batch::is_green(plan);
        if contents_match && (moved_base || (green_matches && leaves(existing_entries) == expected))
        {
            // The plan's paths hold its edits; on the same base nothing
            // else differs from the base.
            return Ok(Some(Existing::Unchanged {
                commit: old.to_owned(),
                tree: existing_tree,
                tip: TipTree {
                    leaves: edits(plan, modes),
                    whole: !moved_base,
                },
            }));
        }
    }
    Ok(Some(Existing::Rewrite { moved_base }))
}
