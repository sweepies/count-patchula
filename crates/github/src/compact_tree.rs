//! Git trees as the cache keeps them: each entry's path, mode, type, SHA and
//! size, without the per-entry API `url` and the tree's own `sha` and `url`,
//! which no reader uses. The client stores every tree read this way, so
//! immutable and revalidated reads of one tree share one entry, and no
//! reader can store the raw response. `tests/derived-versions.tsv` hashes
//! this file.
use patchula_http::{Derived, conditional};
use reqwest::Url;
use serde::{Deserialize, Serialize};

/// `model::Tree` reads exactly these fields.
#[derive(Serialize, Deserialize)]
struct Tree {
    tree: Vec<Entry>,
    truncated: bool,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
}

fn compact(body: &mut dyn std::io::Read) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&conditional::json_document::<Tree>(body)?)
}
/// The derived representation every Git tree read is stored under.
pub const GIT_TREE: Derived<serde_json::Error> = Derived::new("git-tree", 1, compact);

/// Whether `url`, under the API root `root`, reads one Git tree by SHA:
/// `repos/{owner}/{repo}/git/trees/{sha}` or its renamed-repository form
/// `repositories/{id}/git/trees/{sha}`, with any query.
pub(crate) fn reads_tree(root: &Url, url: &Url) -> bool {
    if url.origin() != root.origin() {
        return false;
    }
    let Some(path) = url.path().strip_prefix(root.path()) else {
        return false;
    };
    let segments: Vec<&str> = path.split('/').collect();
    let named = |s: &str| !s.is_empty();
    match segments.as_slice() {
        ["repos", owner, repo, "git", "trees", sha] => named(owner) && named(repo) && named(sha),
        ["repositories", id, "git", "trees", sha] => named(id) && named(sha),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tree reads by SHA are recognised under the API root, in both
    /// repository forms; creating a tree, other endpoints and other hosts
    /// are not.
    #[test]
    fn only_tree_reads_are_compacted() {
        let root = Url::parse("https://ghe.example/api/v3/").unwrap();
        let check = |path: &str| reads_tree(&root, &root.join(path).unwrap());
        assert!(check("repos/o/r/git/trees/abc?recursive=1"));
        assert!(check("repos/o/r/git/trees/abc"));
        assert!(check("repositories/12/git/trees/abc?recursive=1"));
        assert!(!check("repos/o/r/git/trees"));
        assert!(!check("repos/o/r/git/blobs/abc"));
        assert!(!check("repos/o/r/git/trees/abc/more"));
        assert!(!reads_tree(
            &root,
            &Url::parse("https://other.example/api/v3/repos/o/r/git/trees/abc").unwrap()
        ));
    }

    /// The compact tree keeps what readers decode and drops the URLs.
    #[test]
    fn a_compact_tree_keeps_what_readers_decode() {
        let raw = br#"{"sha":"t","url":"https://api.github.com/repos/o/r/git/trees/t","truncated":false,"tree":[{"path":"a","mode":"100644","type":"blob","sha":"1","size":3,"url":"https://api.github.com/repos/o/r/git/blobs/1"},{"path":"d","mode":"040000","type":"tree","sha":"2","url":"https://api.github.com/repos/o/r/git/trees/2"}]}"#;
        let compacted = compact(&mut &raw[..]).unwrap();
        let text = String::from_utf8(compacted.clone()).unwrap();
        assert!(!text.contains("url"), "{text}");
        let tree: crate::model::Tree = serde_json::from_slice(&compacted).unwrap();
        assert!(!tree.truncated);
        assert_eq!(tree.tree.len(), 2);
        assert_eq!(tree.tree[0].size, Some(3));
        assert_eq!(tree.tree[1].kind, "tree");
        assert_eq!(tree.tree[1].size, None);
        assert!(compacted.len() < raw.len() / 2);
    }
}
