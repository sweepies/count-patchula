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
use serde::Deserialize;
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
/// `actor` is the run's one viewer login, read with the inventory. A dry
/// run never gets here: it ends at the pure planner.
pub async fn apply_all(
    client: &Client,
    plans: &mut [Plan],
    snapshot: &Snapshot,
    default_branch: &str,
    actor: &str,
    rebase: Rebase,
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
                        if let Err(error) = patchula_http::site::scope(
                            "branch-rewrite",
                            apply_inner(client, plan, snapshot, rebase, base),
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
                for p in chunk.iter_mut().filter(|p| eligible(p)) {
                    p.error(error.clone());
                }
            }
        }
    }
}
async fn apply_inner(
    client: &Client,
    plan: &mut Plan,
    snapshot: &Snapshot,
    rebase: Rebase,
    base: &Base,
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
        // An extracted file is checked against the blob extraction read; a
        // file only a lockfile run changed was read by that run from the
        // base commit, whose tree `entries` is.
        if let Some(blob) = snapshot.files.get(&file.path)
            && (blob.sha != file.blob_sha
                || blob_sha(&blob.content) != blob.sha
                || blob.mode != entry.mode)
        {
            return Err(stale());
        }
        modes.insert(file.path.clone(), entry.mode.clone());
    }
    let old = match client
        .get_fresh::<GitRef>(&ref_path(&repo, &plan.action().branch))
        .await
    {
        Ok(reference) => Some(reference.object.sha),
        Err(patchula_github::Error::Status(404)) => None,
        Err(e) => return Err(e.into()),
    };
    plan.record_head(old.clone());
    let mut moved_base = false;
    if let Some(old) = &old {
        let actor = base.actor.as_str();
        let existing_tip = client
            .get_fresh::<GitCommit>(&format!("repos/{repo}/git/commits/{old}"))
            .await?;
        let tip_message = existing_tip.message.as_str();
        if trailers::base(tip_message).is_none() {
            plan.protect("unmarked branch history; left untouched");
            return Ok(());
        }
        let Some(recorded) = recorded_base(tip_message) else {
            plan.protect("invalid recorded branch base; left untouched");
            return Ok(());
        };
        let Some(compare) = crate::cleanup::compare(client, &repo, recorded, old).await? else {
            plan.protect("recorded branch base is not a commit here; left untouched");
            return Ok(());
        };
        let commits = &compare.commits;
        let total = compare.total_commits;
        let owned = total == commits.len() as u64 && all_ours(commits, actor);
        if !owned {
            plan.protect(
                "branch contains human, unverified, unmarked or uninspectable commits; left untouched",
            );
            return Ok(());
        }
        // `all_ours` holds only for a non-empty history.
        if commits.last().is_none_or(|latest| latest.sha != *old) {
            return Err(Error::Refused(
                "branch history does not end at the observed head".into(),
            ));
        }
        moved_base = recorded != plan.action().base_commit;
        if !moved_base
            || rebase == Rebase::Conflicts
                && trailers::plan(tip_message) == Some(plan.fingerprint())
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
            // Directory OIDs change with children; compare leaf entries only.
            let leaves = |entries: &[TreeEntry]| -> BTreeMap<String, Value> {
                entries
                    .iter()
                    .filter(|e| e.kind != "tree")
                    .map(|e| (e.path.clone(), json!([e.sha, e.mode, e.kind])))
                    .collect()
            };
            let mut expected = leaves(entries);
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
            if contents_match
                && (moved_base || (green_matches && leaves(existing_entries) == expected))
            {
                plan.unchanged(old.clone(), existing_tree);
                return Ok(());
            }
        }
    }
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
    Ok(())
}
