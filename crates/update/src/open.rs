//! The Count's open pull requests as a run leaves them, which the server's
//! public record publishes. Each view comes from what the run already read
//! or wrote: the inventory, the PRs settled from receipts, or the write
//! lifecycle's listing with every write's answer applied. A view is `None`
//! when what the run holds cannot name every open PR of his.
use crate::{Error, Inventory, Lifecycle, Plan};
use patchula_cache::Cache;
use patchula_github::model::PullRequest;

/// The open PRs of his the inventory shows.
fn pulls(inventory: &Inventory, repo: &str) -> Vec<PullRequest> {
    inventory
        .pull_requests(repo)
        .into_iter()
        .map(|tracked| tracked.pr)
        .collect()
}

/// A repository whose run wrote nothing: the inventory's PRs, when the
/// inventory names every open PR of his ([`Inventory::covers`]).
pub async fn unwritten(
    cache: &Cache,
    inventory: &Inventory,
    repo: &str,
) -> Result<Option<Vec<PullRequest>>, Error> {
    Ok(inventory
        .covers(cache, repo)
        .await?
        .then(|| pulls(inventory, repo)))
}

/// A run settled from receipts: the inventory's PRs, each restored one as
/// the settlement left it (auto-merge it turned on). The settlement is
/// complete only from an inventory that covers every open PR of his.
pub fn restored(inventory: &Inventory, repo: &str, plans: &[Plan]) -> Vec<PullRequest> {
    let mut pulls = pulls(inventory, repo);
    for tracked in plans.iter().filter_map(Plan::restored_pr) {
        if let Some(pr) = pulls.iter_mut().find(|pr| pr.number == tracked.pr.number) {
            pr.clone_from(&tracked.pr);
        }
    }
    pulls
}

/// A run that took the write path: the lifecycle's open PRs, which its
/// listing read and each write's answer replaced. The listing carries no
/// mergeability, so a PR whose head is the one the inventory read takes
/// the inventory's: no write since moved it.
pub fn written(lifecycle: &Lifecycle, inventory: &Inventory) -> Option<Vec<PullRequest>> {
    let mut pulls = lifecycle.open_pulls()?;
    let read = inventory.pull_requests(lifecycle.repository());
    for pr in pulls.iter_mut().filter(|pr| pr.mergeable_state.is_none()) {
        if let Some(seen) = read
            .iter()
            .find(|seen| seen.pr.number == pr.number && seen.pr.head.sha == pr.head.sha)
        {
            pr.mergeable = seen.pr.mergeable;
            pr.mergeable_state.clone_from(&seen.pr.mergeable_state);
        }
    }
    Some(pulls)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that wrote nothing gives a view only from an inventory that
    /// covers every open PR of his: a narrowed walk that no longer
    /// returns a receipted branch (renamed out of the prefix, say) leaves
    /// none, so the record lists every open PR instead.
    #[tokio::test]
    async fn a_run_that_wrote_nothing_uses_the_inventory_only_when_it_covers() {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let walked = |ref_filter: Option<&str>| Inventory {
            actor: "patchula[bot]".into(),
            refs: crate::Page::of(Vec::new()),
            ref_filter: ref_filter.map(str::to_owned),
            ..Inventory::default()
        };
        let views = |cache: Cache| async move {
            (
                unwritten(&cache, &walked(None), "acme/app")
                    .await
                    .unwrap()
                    .map(|p| p.len()),
                unwritten(&cache, &walked(Some("patchula/")), "acme/app")
                    .await
                    .unwrap()
                    .map(|p| p.len()),
            )
        };
        // No receipts: both walks name everything.
        assert_eq!(views(cache.clone()).await, (Some(0), Some(0)));
        // A receipted branch the narrowed walk did not return.
        crate::receipts::seed_written(&cache, "acme/app", "patchula/", "patchula/serde-2.x")
            .await
            .unwrap();
        assert_eq!(views(cache).await, (Some(0), None));
    }
}
