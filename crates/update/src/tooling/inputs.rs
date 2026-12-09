//! The files the tooling evidence reads beyond what the managers select.
//! The repository view selects them and the snapshot keeps their text, so
//! they shape what the `extract` state stores: its row in
//! `tests/state-versions.tsv` hashes this file, not the rest of the tooling
//! warnings.

/// Most unread YAML files read to look for Flux and Argo CD manifests; a tree
/// with more leaves delivery unknown.
pub const MANIFEST_LIMIT: usize = 300;

/// Files whose contents the warnings read, beyond what the managers select.
pub fn reads(path: &str) -> bool {
    let yaml = path.ends_with(".yml") || path.ends_with(".yaml");
    yaml && (path
        .strip_prefix(".github/workflows/")
        .is_some_and(|name| !name.contains('/'))
        || woodpecker(path))
}
/// A Woodpecker pipeline: `.woodpecker.yml` or a file directly under
/// `.woodpecker/`.
pub(crate) fn woodpecker(path: &str) -> bool {
    let stem = path
        .strip_suffix(".yml")
        .or_else(|| path.strip_suffix(".yaml"))
        .unwrap_or_default();
    stem == ".woodpecker"
        || stem
            .strip_prefix(".woodpecker/")
            .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// Whether `text` declares a Flux or Argo CD resource that ships every
/// change. A snapshot keeps the text of every file this holds for.
pub fn declares_delivery(text: &str) -> bool {
    (text.contains("fluxcd.io/")
        && (text.contains("kind: Kustomization") || text.contains("kind: HelmRelease")))
        || (text.contains("argoproj.io/")
            && (text.contains("kind: Application") || text.contains("kind: ApplicationSet")))
}

/// A file that may declare Flux or Argo CD resources.
pub fn manifest(path: &str) -> bool {
    path.ends_with(".yml") || path.ends_with(".yaml")
}
