//! A `Plan` builder for tests, behind the `testing` feature: tests draft the
//! plan they need, and `Plan`'s fields stay private.
use super::{Change, Kind, Plan, ReviewedTarget, Stage};
use crate::batch;
use patchula_lockfiles as contract;
use patchula_report::{BranchAction, FileAction};
use std::collections::BTreeSet;

/// A planned branch action on `branch` in `o/r`, as the update's tests
/// write it.
pub fn action(branch: &str) -> BranchAction {
    BranchAction {
        repository: "o/r".into(),
        branch: branch.into(),
        base_commit: "b".repeat(40),
        status: patchula_report::BranchStatus::Planned,
        reason: None,
        message: "m".into(),
        previous_commit: None,
        commit: None,
        verified: None,
        lockfile_pending: false,
        files: Vec::new(),
    }
}
pub fn target(package: &str) -> ReviewedTarget {
    ReviewedTarget {
        registry: None,
        source: patchula_words::Source::Npm,
        package: package.into(),
        file: "package.json".into(),
        current: "1.0.0".into(),
        value: Some("1.1.0".into()),
        version: Some("1.1.0".into()),
        digest: None,
        kind: patchula_words::Update::Minor,
    }
}

pub fn change(package: &str) -> Change {
    Change {
        release_notes: true,
        ..planned(target(package))
    }
}

pub fn planned(target: ReviewedTarget) -> Change {
    Change {
        target,
        current_version: None,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        skip_pr_limits: false,
        security: false,
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    }
}
/// The draft's lockfile jobs, moving the plan to `Built` when a later stage
/// was drafted — the plan owes the tools again.
fn owed(plan: &mut Plan) -> &mut Vec<contract::Job> {
    if !matches!(plan.stage, Stage::Built { .. }) {
        plan.stage = Stage::Built { jobs: Vec::new() };
    }
    match &mut plan.stage {
        Stage::Built { jobs } => jobs,
        _ => unreachable!(),
    }
}
/// The draft's deleted set, moving the plan to `Generated` when an earlier
/// stage was drafted — the tools' output replaces what they still owed.
fn removed(plan: &mut Plan) -> &mut BTreeSet<String> {
    if !matches!(plan.stage, Stage::Generated { .. }) {
        plan.stage = Stage::Generated {
            deleted: BTreeSet::new(),
        };
    }
    match &mut plan.stage {
        Stage::Generated { deleted } => deleted,
        _ => unreachable!(),
    }
}

/// A plan under construction. `build` returns the plan exactly as drafted:
/// nothing is recomputed, so an explicit or absent fingerprint reaches
/// commit trailers and transcripts as given.
pub struct Draft {
    plan: Plan,
}
impl Draft {
    /// A plan for `action`'s branch, as [`Plan::new`] starts it: no edits,
    /// no results, an empty fingerprint.
    pub fn new(action: BranchAction) -> Self {
        Self {
            plan: Plan::new(action),
        }
    }
    pub fn from(plan: Plan) -> Self {
        Self { plan }
    }
    pub fn update(mut self) -> Self {
        self.plan.kind = Kind::Update;
        self
    }
    pub fn maintenance(mut self) -> Self {
        self.plan.kind = Kind::Maintenance(Default::default());
        self
    }
    pub fn batch(mut self, items: Vec<batch::Item>) -> Self {
        self.plan.kind = Kind::Batch(items);
        self
    }
    pub fn change(mut self, change: Change) -> Self {
        self.plan.changes.push(change);
        self
    }
    pub fn changes(mut self, changes: Vec<Change>) -> Self {
        self.plan.changes = changes;
        self
    }
    pub fn changes_mut(&mut self) -> &mut Vec<Change> {
        &mut self.plan.changes
    }
    /// A file the plan writes, with the report entry recording it.
    pub fn edit(
        mut self,
        path: impl Into<String>,
        content: impl Into<String>,
        file: FileAction,
    ) -> Self {
        self.plan.contents.insert(path.into(), content.into());
        self.plan.action.files.push(file);
        self
    }
    pub fn content(mut self, path: impl Into<String>, content: impl Into<String>) -> Self {
        self.plan.contents.insert(path.into(), content.into());
        self
    }
    pub fn file(mut self, file: FileAction) -> Self {
        self.plan.action.files.push(file);
        self
    }
    pub fn delete(mut self, path: impl Into<String>) -> Self {
        removed(&mut self.plan).insert(path.into());
        self
    }
    pub fn moved_refs(mut self, moved: Vec<contract::MovedRef>) -> Self {
        self.plan.moved_refs = moved;
        self
    }
    pub fn lock_job(mut self, job: contract::Job) -> Self {
        owed(&mut self.plan).push(job);
        self
    }
    pub fn lock_jobs(mut self, jobs: Vec<contract::Job>) -> Self {
        *owed(&mut self.plan) = jobs;
        self
    }
    pub fn lock_jobs_mut(&mut self) -> &mut Vec<contract::Job> {
        owed(&mut self.plan)
    }
    /// Whether the plan's lockfiles already ran.
    pub fn lockfiles_ready(mut self, ready: bool) -> Self {
        if ready {
            removed(&mut self.plan);
        } else {
            owed(&mut self.plan);
        }
        self
    }
    /// An explicit plan fingerprint; unset, the draft keeps the one it was
    /// made with, which is what the trailer carries.
    pub fn fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.plan.fingerprint = fingerprint.into();
        self
    }
    /// The fingerprint the plan's inputs produced, as the marker hashes it.
    pub fn input_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.plan.input_fingerprint = fingerprint.into();
        self
    }
    /// The hash of the branch's identity, as the ownership marker names it.
    pub fn identity(mut self, identity: impl Into<String>) -> Self {
        self.plan.identity = identity.into();
        self
    }
    pub fn retry(mut self, retry: bool) -> Self {
        self.plan.retry = retry;
        self
    }
    pub fn branch(mut self, branch: impl Into<String>) -> Self {
        self.plan.action.branch = branch.into();
        self
    }
    /// The extraction commit the plan's edits and write apply to.
    pub fn base(mut self, commit: impl Into<String>) -> Self {
        self.plan.action.base_commit = commit.into();
        self
    }
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.plan.action.message = message.into();
        self
    }
    /// Whether the write is a manifest-only lockfile-pending test branch.
    pub fn lockfile_pending(mut self, pending: bool) -> Self {
        self.plan.action.lockfile_pending = pending;
        self
    }
    /// What the plan's group rule takes, as planning records it for a
    /// grouped plan.
    pub fn members(mut self, members: crate::Depends) -> Self {
        self.plan.members = Some(members);
        self
    }
    pub fn build(self) -> Plan {
        self.plan
    }
}
