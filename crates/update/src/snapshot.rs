//! The snapshot an extraction keeps of the files it read, which the
//! `extract` state stores beside the extraction, its planning-only texts
//! apart in `extract-texts`. Its shape and the texts
//! [`Snapshot::keep_read_texts`] keeps are part of that stored value, so they
//! live here, apart from the planner that reads them: the `extract` row in
//! `tests/state-versions.tsv` hashes this file, not `plan.rs`.
use patchula_lockfiles as contract;
use patchula_manager::Dependency;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// Includes unselected lockfile paths, for conservative write gating.
    pub paths: BTreeSet<String>,
    /// The files the extraction read whose text a later reader needs.
    pub files: BTreeMap<String, contract::BaseFile>,
    /// The other files the extraction read, by blob identity alone (see
    /// [`Snapshot::keep_read_texts`]).
    pub blobs: BTreeMap<String, Blob>,
    /// For each file that can steer a lockfile tool's fetches, whether it
    /// can fetch only from the ecosystem's well-known public registry. A
    /// run may share the `public` cache partition only when every file it
    /// reads decides so; a missing verdict is not public.
    #[serde(default)]
    pub public_only: BTreeMap<String, bool>,
    /// Each Cargo manifest or lockfile directory's committed publish-age
    /// cooldown, for the lockfile run's Cargo environment.
    #[serde(default)]
    pub cargo_cooldowns: BTreeMap<String, patchula_manager::CargoCooldown>,
    /// The lockfile each project has or would have, for the managers whose
    /// missing lockfiles the Count creates.
    #[serde(default)]
    pub lockable: patchula_manager::Lockable,
}
/// A file read at a blob whose text the snapshot does not keep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub sha: String,
    pub mode: String,
}
impl Snapshot {
    /// Moves every file whose text no reader of the snapshot reads from
    /// `files` to `blobs`, keeping its blob SHA and mode. The readers, and
    /// the files whose text each reads:
    ///
    /// - planning's edits and the write's content check: each file an
    ///   extracted dependency is declared in (`dependencies`);
    /// - lookup's pinning decision and the composite-action walk:
    ///   `actions.lock`, the workflows it lists and the action files they
    ///   call;
    /// - the tooling evidence: CI workflows and pipelines, and every file
    ///   that declares Flux or Argo CD resources.
    ///
    /// A reader that asks for a moved file's text finds it unread and fails
    /// closed, as it does for a path the run never fetched: a held plan or
    /// unknown evidence, never an answer from missing text. The write still
    /// checks a moved file's blob SHA and mode.
    pub fn keep_read_texts(&mut self, dependencies: &[Dependency]) {
        let declared: BTreeSet<&str> = dependencies.iter().map(|dep| dep.file.as_str()).collect();
        self.move_texts(|path| declared.contains(path));
    }
    /// Moves the texts only planning reads from `files` to `blobs`, as
    /// [`Snapshot::keep_read_texts`] does with no dependencies, and returns
    /// them: what stays is what lookup reads. [`Snapshot::restore_texts`]
    /// puts them back.
    pub fn split_planning_texts(&mut self) -> BTreeMap<String, contract::BaseFile> {
        self.move_texts(|_| false)
    }
    /// Puts back texts [`Snapshot::split_planning_texts`] split off.
    pub fn restore_texts(&mut self, texts: BTreeMap<String, contract::BaseFile>) {
        for (path, file) in texts {
            self.blobs.remove(&path);
            self.files.insert(path, file);
        }
    }
    /// Moves every text that neither `keep` nor lookup reads to `blobs`,
    /// returning the moved files.
    fn move_texts(&mut self, keep: impl Fn(&str) -> bool) -> BTreeMap<String, contract::BaseFile> {
        let (kept, moved) = std::mem::take(&mut self.files)
            .into_iter()
            .partition::<BTreeMap<_, _>, _>(|(path, file)| {
                keep(path)
                    || path == contract::ACTIONS_LOCK
                    || patchula_manager::roles::github_workflow(path)
                    || patchula_manager::roles::action_file(path)
                    || crate::tooling::inputs::reads(path)
                    || crate::tooling::inputs::declares_delivery(&file.content)
            });
        self.files = kept;
        self.blobs.extend(moved.iter().map(|(path, file)| {
            (
                path.clone(),
                Blob {
                    sha: file.sha.clone(),
                    mode: file.mode.clone(),
                },
            )
        }));
        moved
    }
    /// The blob SHA of a file the extraction read.
    pub(crate) fn sha(&self, path: &str) -> Option<&str> {
        let file = self.files.get(path).map(|file| file.sha.as_str());
        file.or_else(|| self.blobs.get(path).map(|blob| blob.sha.as_str()))
    }
    /// Whether the extraction read `path`, with or without keeping its
    /// text.
    pub fn read(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.blobs.contains_key(path)
    }
}
