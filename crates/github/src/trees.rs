//! Complete Git tree listings. GitHub truncates a recursive tree listing
//! past 100,000 entries or 7 MB; a truncated listing is never used. Its
//! tree is listed one level instead, and each subtree read the same way:
//! recursively first, one level when that is truncated too. A tree that is
//! not truncated costs one request, and every listing is named by its SHA,
//! so the cache answers it again without asking GitHub.
use crate::{
    Client, Error, Result,
    model::{Tree, TreeEntry},
};
use futures_util::stream::{FuturesUnordered, StreamExt};

/// Subtree listings read at once while walking a truncated tree.
const PARALLEL_SUBTREES: usize = 8;

/// One tree's listing: every entry below it, or only its own children.
enum Listing {
    Complete(Vec<TreeEntry>),
    Level(Vec<TreeEntry>),
}

impl Client {
    /// Every entry of the tree `sha` in `repo`, as one complete recursive
    /// listing gives them: paths from the tree's root, subtrees included.
    /// A single directory with more entries than GitHub lists in one
    /// answer fails with [`Error::TruncatedTree`].
    pub async fn tree(&self, repo: &str, sha: &str) -> Result<Vec<TreeEntry>> {
        let mut entries = Vec::new();
        let mut walked = false;
        let mut pending = vec![(String::new(), sha.to_owned())];
        let mut reads = FuturesUnordered::new();
        loop {
            while reads.len() < PARALLEL_SUBTREES
                && let Some((prefix, sha)) = pending.pop()
            {
                reads.push(self.listing(repo, prefix, sha));
            }
            let Some(read) = reads.next().await else {
                break;
            };
            let (prefix, listing) = read?;
            let (level, below) = match listing {
                Listing::Complete(below) => (false, below),
                Listing::Level(children) => {
                    walked = true;
                    (true, children)
                }
            };
            for mut entry in below {
                if !prefix.is_empty() {
                    entry.path = format!("{prefix}/{}", entry.path);
                }
                if level && entry.kind == "tree" {
                    pending.push((entry.path.clone(), entry.sha.clone()));
                }
                entries.push(entry);
            }
        }
        // Subtrees finish in any order; a walked listing is put in path
        // order so the same tree always lists the same way.
        if walked {
            entries.sort_by(|a, b| a.path.cmp(&b.path));
        }
        Ok(entries)
    }

    /// The tree `sha`, found at `prefix`: its recursive listing, or its own
    /// children when that is truncated.
    async fn listing(&self, repo: &str, prefix: String, sha: String) -> Result<(String, Listing)> {
        let recursive = self
            .get_immutable::<Tree>(&format!("repos/{repo}/git/trees/{sha}?recursive=1"))
            .await?;
        if !recursive.truncated {
            return Ok((prefix, Listing::Complete(recursive.tree)));
        }
        let level = self
            .get_immutable::<Tree>(&format!("repos/{repo}/git/trees/{sha}"))
            .await?;
        if level.truncated {
            return Err(Error::TruncatedTree);
        }
        Ok((prefix, Listing::Level(level.tree)))
    }
}
