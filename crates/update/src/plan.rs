use crate::Snapshot;
use crate::error::PlanError;
use crate::identity::update_key;
use futures_util::StreamExt;
use patchula_config::{Config, PackageId, Registry, split_package};
use patchula_lockfiles as contract;
use patchula_manager::{Dependency, Edit, EditForm, Edits, hash, hash_json};
use patchula_report::{BranchAction, BranchStatus, FileAction, Repository, Update};
use patchula_words::{Source, Update as UpdateKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Policy and inputs shared by ordinary, batch and maintenance plans.
pub struct Planning<'a> {
    pub evaluator: patchula_lookup::Evaluator,
    pub dependencies: &'a [&'a Dependency],
    pub snapshot: &'a Snapshot,
}

impl<'a> Planning<'a> {
    /// Prepare a repository that hasn't gone through lookup.
    pub fn new(
        config: &Config,
        dependencies: &'a [&'a Dependency],
        snapshot: &'a Snapshot,
    ) -> Result<Self, PlanError> {
        let evaluator = repository_evaluator(config, snapshot, dependencies.to_vec())
            .map_err(PlanError::Lookup)?;
        Ok(Self {
            evaluator,
            dependencies,
            snapshot,
        })
    }
}

pub fn repository_evaluator(
    config: &Config,
    snapshot: &Snapshot,
    dependencies: Vec<&Dependency>,
) -> patchula_lookup::Result<patchula_lookup::Evaluator> {
    patchula_lookup::Evaluator::new(
        config,
        patchula_lookup::Context {
            locked_workflows: actions_locked_workflows(snapshot),
            dependencies,
        },
    )
}

/// The workflow paths the snapshot's `actions.lock` lists, which the
/// pinning decision reads; none when the file is absent or unreadable.
pub fn actions_locked_workflows(snapshot: &Snapshot) -> BTreeSet<String> {
    snapshot
        .files
        .get(contract::ACTIONS_LOCK)
        .and_then(|lock| contract::actions_lock_workflows(&lock.content))
        .map(|workflows| workflows.into_keys().collect())
        .unwrap_or_default()
}
/// What a plan fingerprint hashes, by lifecycle stage. A built plan's
/// fingerprint covers its contents, message, pending flag and lock jobs; once the
/// tools generate, it covers the generated contents, deleted set and
/// message instead, so the two never collide.
enum FingerprintStage<'a> {
    /// `build` and `batch_plan`, before the tools run.
    Built {
        contents: &'a BTreeMap<String, String>,
        message: &'a str,
        lockfile_pending: bool,
        lock_jobs: &'a [contract::Job],
    },
    /// `lockfiles_generated`, after the tools rewrote the plan.
    Generated {
        contents: &'a BTreeMap<String, String>,
        deleted: &'a BTreeSet<String>,
        message: &'a str,
        /// The blob of each file that is not text.
        binary: BTreeMap<&'a String, String>,
        modes: &'a BTreeMap<String, contract::Mode>,
    },
}
/// The plan fingerprint: the exact bytes the commit's `Patchula-Plan`
/// trailer and the write receipts hash.
fn fingerprint(stage: FingerprintStage<'_>) -> String {
    match stage {
        FingerprintStage::Built {
            contents,
            message,
            lockfile_pending,
            lock_jobs,
        } => hash_json(&(contents, message, lockfile_pending, lock_jobs)),
        // A plan of text files at the modes their paths already have
        // hashes what it always has; one that says more hashes that too.
        FingerprintStage::Generated {
            contents,
            deleted,
            message,
            binary,
            modes,
        } if binary.is_empty() && modes.is_empty() => hash_json(&(contents, deleted, message)),
        FingerprintStage::Generated {
            contents,
            deleted,
            message,
            binary,
            modes,
        } => hash_json(&(
            contents,
            deleted,
            message,
            binary,
            modes
                .iter()
                .map(|(path, mode)| (path, mode.as_str()))
                .collect::<BTreeMap<_, _>>(),
        )),
    }
    .expect("serializable plan")
}

/// Where a plan is in the lockfile lifecycle. The data each stage owns
/// exists only while the plan is in it: jobs the tools still owe, the
/// deletions a run produced, the PR a receipt restored.
#[derive(Debug)]
enum Stage {
    /// From the planner. `jobs` is what the lockfile tools still owe; empty is ready.
    Built { jobs: Vec<contract::Job> },
    /// The tools ran: `contents` holds the text they wrote, `deleted` what
    /// they removed.
    Generated {
        deleted: BTreeSet<String>,
        /// The files they wrote that are not text, by path.
        binary: BTreeMap<String, Vec<u8>>,
        /// The mode of each file they left with another than its path has
        /// at base, or than a new file gets.
        modes: BTreeMap<String, contract::Mode>,
    },
    /// A verified receipt proved branch and PR already hold the plan.
    Restored {
        pr: Box<crate::pull_requests::Tracked>,
    },
}
/// What a lockfile run left beyond the text it wrote: the `Generated`
/// stage's own data.
#[derive(Debug, Default)]
pub(crate) struct Generated {
    pub(crate) deleted: BTreeSet<String>,
    pub(crate) binary: BTreeMap<String, Vec<u8>>,
    pub(crate) modes: BTreeMap<String, contract::Mode>,
}
#[derive(Debug)]
pub struct Plan {
    action: BranchAction,
    /// What the plan's PR carries; fixed at construction.
    kind: Kind,
    /// The hash of the branch's identity, as the ownership marker names it.
    identity: String,
    changes: Vec<Change>,
    /// The fingerprint the plan's inputs produced, before generation or a
    /// verified receipt replaced it.
    input_fingerprint: String,
    /// The files the write puts on the branch, by path.
    contents: BTreeMap<String, String>,
    /// Always the hash of the plan's current data, or the receipt's.
    fingerprint: String,
    /// What the plan's lockfile run warned it could not enforce, for the
    /// repository's report warnings.
    lock_warnings: Vec<String>,
    /// The `actions.lock` refs the plan's maintenance relock advanced, for
    /// the pull request body.
    moved_refs: Vec<contract::MovedRef>,
    /// Where the plan is in the lockfile lifecycle; owns the stage's data.
    stage: Stage,
    /// The tree the plan's commit produced, once a write or receipt names it.
    tree: Option<String>,
    /// What the write or receipt knows of that commit's tree at the plan's
    /// paths, for the next run's write receipt.
    tip: Option<crate::write::TipTree>,
    retry: bool,
    /// Tooling warnings shown on this PR.
    tooling: Vec<crate::tooling::Callout>,
    /// Why the plan is not written this run, if it is held; private so the
    /// status and reason it implies can only change through the named
    /// transitions on [`Plan`].
    hold: Option<Hold>,
    /// The dashboard's rendering of `action.reason`, kept in step with it
    /// by every transition: the report reads the reason, the dashboard
    /// this typed form, so the two cannot disagree.
    failure: Option<crate::text::Failure>,
    /// For a plan a group rule names, every declaration the rule takes in
    /// this run's extraction, members whose lookup failed and that were
    /// therefore planned out included; `Everything` when that cannot be
    /// told. Auto-merge waits on all of them, so half a group never merges
    /// on its own.
    members: Option<crate::Depends>,
    /// Why the branch is tainted, when the write found it someone else's:
    /// what the callout on its PR says. Set only with `Tainted`.
    taint: Option<crate::pr::taint::Taint>,
    /// The PR whose tainted callout was ticked, and the foreign head it was
    /// ticked for: the write takes the branch back over exactly that head.
    take_back: Option<(u64, String)>,
    /// The taint and reason the write would have left the branch with,
    /// had the tick not had it rewritten instead: what the plan falls back
    /// to when the tick does not hold right before the ref moves.
    taken_back: Option<(crate::pr::taint::Taint, String)>,
}

/// What a plan's pull request carries, fixed at construction: one update, a
/// lockfile refresh, or the ticked updates the batch PR collects.
#[derive(Debug)]
pub enum Kind {
    /// An update plan.
    Update,
    /// A lockfile-maintenance plan: it refreshes locks rather than
    /// declarations.
    Maintenance,
    /// The batch PR's plan, carrying its items.
    Batch(Vec<crate::batch::Item>),
}

/// Why a plan is not written this run. A plan has at most one: when several
/// apply, one no tick can lift wins over one a tick can, so ticking "Create
/// it now anyway" never writes a plan that is also blocked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hold {
    /// Outside its update windows.
    Window,
    /// `prs.concurrent` PRs are open.
    Concurrent,
    /// `prs.perHour` PRs opened in the last hour.
    PerHour,
    /// Its PR moved into the batch and has not closed yet.
    WaitingForBatch,
    /// The batch PR carries it.
    Batched,
    /// Its owner closed its PR; a newer target opens a new one.
    ClosedByOwner,
    /// A lockfile refresh that found nothing to change.
    LockfilesCurrent,
    /// Lockfile maintenance outside its schedule.
    MaintenanceWindow,
    /// Lockfile maintenance already ran this week, or waits for
    /// `lockfiles.waitHours`.
    MaintenanceDone,
    /// It cannot be written as it stands.
    Blocked(String),
}
impl Hold {
    /// The report's reason.
    pub fn text(&self) -> &str {
        match self {
            Self::Window => "outside the configured update windows",
            Self::Concurrent => "prs.concurrent limit reached",
            Self::PerHour => "prs.perHour limit reached",
            Self::WaitingForBatch => "waiting for its batched PR to close",
            Self::Batched => "batched: carried by the batch PR",
            Self::ClosedByOwner => {
                "closed-by-owner: this update was manually closed; waiting for a newer target"
            }
            Self::LockfilesCurrent => "lockfiles already current",
            Self::MaintenanceWindow => "outside lockfile maintenance window",
            Self::MaintenanceDone => {
                "maintenance already completed this week or waiting for lockfiles.waitHours"
            }
            Self::Blocked(reason) => reason,
        }
    }
    /// Whether a dashboard tick to create the update anyway lifts it.
    pub fn overridable(&self) -> bool {
        matches!(self, Self::Window | Self::Concurrent | Self::PerHour)
    }
    fn rank(&self) -> u8 {
        match self {
            Self::Window | Self::Concurrent | Self::PerHour => 0,
            Self::WaitingForBatch
            | Self::ClosedByOwner
            | Self::LockfilesCurrent
            | Self::MaintenanceWindow
            | Self::MaintenanceDone => 1,
            Self::Blocked(_) => 2,
            // The batch PR carries it and its own PR closes as batched, whatever
            // else would have held it.
            Self::Batched => 3,
        }
    }
}
impl Plan {
    /// A plan for `action`'s branch, with no edits or results yet.
    pub fn new(action: BranchAction) -> Self {
        Self {
            failure: action.reason.as_deref().map(crate::text::failure),
            action,
            kind: Kind::Update,
            contents: BTreeMap::new(),
            identity: String::new(),
            fingerprint: String::new(),
            changes: Vec::new(),
            retry: false,
            tree: None,
            tip: None,
            stage: Stage::Built { jobs: Vec::new() },
            input_fingerprint: String::new(),
            lock_warnings: Vec::new(),
            moved_refs: Vec::new(),
            tooling: Vec::new(),
            hold: None,
            members: None,
            taint: None,
            take_back: None,
            taken_back: None,
        }
    }
    /// The lockfile-maintenance plan: the refresh `jobs` its run owes and
    /// the fingerprint the week's schedule produced for them.
    pub(crate) fn maintenance(
        action: BranchAction,
        jobs: Vec<contract::Job>,
        fingerprint: String,
    ) -> Self {
        Self {
            kind: Kind::Maintenance,
            identity: maintenance_identity(),
            fingerprint: fingerprint.clone(),
            // The tools always run for maintenance, even with no jobs.
            stage: Stage::Built { jobs },
            input_fingerprint: fingerprint,
            ..Self::new(action)
        }
    }
    /// The branch action the report carries.
    pub fn action(&self) -> &BranchAction {
        &self.action
    }
    /// The branch action, once the plan's work is done and the report reads it.
    pub fn into_action(self) -> BranchAction {
        self.action
    }
    /// The dashboard's rendering of `action.reason`; every transition keeps
    /// it in step, so it is present exactly when the reason is.
    pub fn failure(&self) -> Option<&crate::text::Failure> {
        self.failure.as_ref()
    }
    /// The updates this branch carries.
    pub fn changes(&self) -> &[Change] {
        &self.changes
    }
    /// The text files the write puts on the branch, by path. A deleted
    /// path is here too, with no text.
    pub fn contents(&self) -> &BTreeMap<String, String> {
        &self.contents
    }
    /// Every path the write changes on the branch, with the bytes it puts
    /// there: `None` for a path it deletes.
    pub fn writes(&self) -> BTreeMap<&String, Option<&[u8]>> {
        let deleted = self.deleted();
        let mut writes: BTreeMap<_, _> = self
            .contents
            .iter()
            .map(|(path, text)| (path, (!deleted.contains(path)).then_some(text.as_bytes())))
            .collect();
        if let Stage::Generated { binary, .. } = &self.stage {
            writes.extend(
                binary
                    .iter()
                    .map(|(path, bytes)| (path, Some(bytes.as_slice()))),
            );
        }
        writes
    }
    /// The mode a lockfile run left `path` with, when it is not the mode
    /// the path has at base, or the one a new file gets.
    pub fn mode(&self, path: &str) -> Option<contract::Mode> {
        match &self.stage {
            Stage::Generated { modes, .. } => modes.get(path).copied(),
            _ => None,
        }
    }
    /// The hash of the branch's identity, as the ownership marker names it.
    pub fn identity(&self) -> &str {
        &self.identity
    }
    /// The plan fingerprint: the exact bytes the commit's `Patchula-Plan`
    /// trailer and the write receipts hash.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    /// The fingerprint the plan's inputs produced, before generation or a
    /// verified receipt replaced it.
    pub fn input_fingerprint(&self) -> &str {
        &self.input_fingerprint
    }
    /// The lockfile work the plan asks a [`contract::Generate`] run for.
    pub fn lock_jobs(&self) -> &[contract::Job] {
        match &self.stage {
            Stage::Built { jobs } => jobs,
            _ => &[],
        }
    }
    /// Whether the plan still owes a lockfile run work.
    pub fn has_lock_jobs(&self) -> bool {
        !self.lock_jobs().is_empty()
    }
    /// Whether the plan owes no lockfile work: the tools ran, none were
    /// owed, or a verified receipt restored the plan.
    pub fn lockfiles_ready(&self) -> bool {
        !matches!(self.stage, Stage::Built { .. })
    }
    /// The paths a lockfile run removed; the write drops them from the tree.
    pub fn deleted(&self) -> &BTreeSet<String> {
        static NONE: BTreeSet<String> = BTreeSet::new();
        match &self.stage {
            Stage::Generated { deleted, .. } => deleted,
            _ => &NONE,
        }
    }
    /// What merging the plan's PR depends on: lockfile maintenance on
    /// extraction alone; any other plan on the declarations it updates and
    /// every file it publishes, its group's whole membership, and what its
    /// restored PR's own markers name. The published files are the plan's
    /// file actions, which every stage sets: the edited manifests when
    /// built, every path the lockfile run changed or removed when
    /// generated, and the receipt's files when restored.
    pub fn depends(&self) -> crate::Depends {
        if self.is_maintenance() {
            return crate::Depends::Extraction;
        }
        let mut depends = crate::Depends::changes(&self.changes)
            .with_files(self.action.files.iter().map(|file| &file.path));
        if let Some(members) = &self.members {
            depends = depends.and(members.clone());
        }
        if let Some(items) = self.batch_items() {
            depends = depends.and(crate::Depends::batch(items));
        }
        if let Some(pr) = self.restored_pr() {
            depends = depends.and(crate::Depends::of_tracked(pr));
        }
        depends
    }
    /// Whether a group rule names the plan.
    pub fn is_grouped(&self) -> bool {
        self.members.is_some()
    }
    /// A lockfile-maintenance plan refreshes locks rather than declarations.
    pub fn is_maintenance(&self) -> bool {
        matches!(self.kind, Kind::Maintenance)
    }
    /// The batch PR's items; `None` for every other plan.
    pub fn batch_items(&self) -> Option<&[crate::batch::Item]> {
        match &self.kind {
            Kind::Batch(items) => Some(items),
            _ => None,
        }
    }
    /// The `actions.lock` refs the plan's maintenance relock advanced.
    pub fn moved_refs(&self) -> &[contract::MovedRef] {
        &self.moved_refs
    }
    /// Tooling warnings shown on this PR.
    pub fn callouts(&self) -> &[crate::tooling::Callout] {
        &self.tooling
    }
    /// Whether a rerun writes the plan again.
    pub fn retry(&self) -> bool {
        self.retry
    }
    /// The tree the plan's commit produced, once a write or receipt names it.
    pub fn tree(&self) -> Option<&str> {
        self.tree.as_deref()
    }
    /// What is known of the plan commit's tree at the plan's paths.
    pub(crate) fn tip(&self) -> Option<&crate::write::TipTree> {
        self.tip.as_ref()
    }
    /// Record what is known of the plan commit's tree at the plan's paths.
    pub(crate) fn set_tip(&mut self, tip: crate::write::TipTree) {
        self.tip = Some(tip);
    }
    /// The plan's commit was never published: GitHub refused the ref
    /// update. `head` is the branch's head as read afterwards.
    pub(crate) fn unpublished(&mut self, head: Option<String>) {
        self.action.commit = None;
        self.action.previous_commit = head;
        self.tree = None;
        self.tip = None;
    }
    /// The PR a verified write receipt restored with this plan.
    pub fn restored_pr(&self) -> Option<&crate::pull_requests::Tracked> {
        match &self.stage {
            Stage::Restored { pr } => Some(pr),
            _ => None,
        }
    }
    /// The restored PR, for the auto-merge pass to update its merge note.
    pub(crate) fn restored_pr_mut(&mut self) -> Option<&mut crate::pull_requests::Tracked> {
        match &mut self.stage {
            Stage::Restored { pr } => Some(pr.as_mut()),
            _ => None,
        }
    }
    /// One PR's update: its branch and the targets it moves to, hashed as the
    /// ownership marker names it. The branch makes the key unique per PR, so
    /// groups on different branches that bump the same package to the same
    /// version (one group per service in a monorepo) are batched, closed and
    /// recreated independently. The key excludes current/base/file/message so
    /// a closed update stays closed after a rebase, policy wording change or
    /// new occurrence.
    pub fn update_key(&self) -> String {
        if self.is_maintenance() {
            return hash(format!("maintenance:{}", self.input_fingerprint).as_bytes());
        }
        update_key(&self.action.branch, &self.changes)
    }
    /// A rerun writes the plan again.
    pub(crate) fn request_retry(&mut self) {
        self.retry = true;
    }
    /// The tooling warnings this run puts on the plan's PR.
    pub(crate) fn warn(&mut self, callouts: Vec<crate::tooling::Callout>) {
        self.tooling = callouts;
    }
    /// `action.reason` and its dashboard `failure`, always set together.
    fn set_reason(&mut self, reason: Option<String>) {
        self.failure = reason.as_deref().map(crate::text::failure);
        self.action.reason = reason;
    }
    /// Hold the plan, unless a stronger hold already does; of equals, the
    /// later wins, as in [`keep`].
    pub fn hold(&mut self, hold: Hold) {
        let text = hold.text().to_owned();
        if keep(&mut self.hold, hold) {
            self.action.status = BranchStatus::Skipped;
            self.set_reason(Some(text));
        }
    }
    /// Whether `hold` is what holds the plan.
    pub fn held(&self, hold: &Hold) -> bool {
        self.hold.as_ref() == Some(hold)
    }
    /// Whether a dashboard tick to create the update anyway lifts the hold.
    pub fn overridable(&self) -> bool {
        self.hold.as_ref().is_some_and(Hold::overridable)
    }
    /// Release a hold a dashboard tick may lift; a plan held for any other
    /// reason stays held.
    pub fn lift(&mut self) {
        if self.hold.as_ref().is_some_and(Hold::overridable) {
            self.hold = None;
            self.action.status = BranchStatus::Planned;
            self.set_reason(None);
        }
    }
    /// An open PR on the branch is not the Count's to reconcile.
    pub(crate) fn protect(&mut self, reason: impl Into<String>) {
        self.action.status = BranchStatus::Protected;
        self.set_reason(Some(reason.into()));
    }
    /// The branch is tainted: someone else took it, so it is left as it
    /// is and its PR gets the callout for `taint`.
    pub(crate) fn taint(&mut self, taint: crate::pr::taint::Taint, reason: impl Into<String>) {
        self.action.status = BranchStatus::Tainted;
        self.taint = Some(taint);
        self.set_reason(Some(reason.into()));
    }
    /// PR `number`'s tainted callout was ticked for `head`: a write that
    /// finds the branch tainted at exactly that head rebuilds it instead.
    pub(crate) fn request_take_back(&mut self, number: u64, head: String) {
        self.take_back = Some((number, head));
    }
    /// The PR and head a ticked callout asks to take the branch back over.
    pub(crate) fn take_back(&self) -> Option<(u64, &str)> {
        self.take_back
            .as_ref()
            .map(|(number, head)| (*number, head.as_str()))
    }
    /// The write is taking the branch back, over what would otherwise have
    /// tainted it with `taint` for `reason`.
    pub(crate) fn taking_back(&mut self, taint: crate::pr::taint::Taint, reason: &str) {
        self.taken_back = Some((taint, reason.to_owned()));
    }
    /// The taint a take-back is overriding, when the write is one.
    pub(crate) fn taken_back(&self) -> Option<(crate::pr::taint::Taint, &str)> {
        self.taken_back
            .as_ref()
            .map(|(taint, reason)| (*taint, reason.as_str()))
    }
    /// Why the branch is tainted, when it is.
    pub(crate) fn tainted(&self) -> Option<crate::pr::taint::Taint> {
        self.taint
            .filter(|_| self.action.status == BranchStatus::Tainted)
    }
    /// The write failed; an errored plan names no commit.
    pub fn error(&mut self, reason: impl Into<String>) {
        self.action.status = BranchStatus::Error;
        self.action.commit = None;
        self.set_reason(Some(reason.into()));
    }
    /// The default branch moved before the write; a rerun retries it.
    pub(crate) fn stale(&mut self, reason: impl Into<String>) {
        self.action.status = BranchStatus::Stale;
        self.set_reason(Some(reason.into()));
    }
    /// Lockfile generation failed; the report keeps the reason and the
    /// dashboard the typed failure, both from the same error. A refusal is
    /// no failure: the update is skipped with its reason, which stands
    /// until the repository changes, and nothing is written.
    pub fn lockfiles_failed(&mut self, error: contract::Failure) {
        if let contract::Failure::Refused(reason) = error {
            self.hold(Hold::Blocked(reason));
            return;
        }
        self.action.status = BranchStatus::Error;
        let reason = format!("lockfile generation failed: {error}");
        self.action.reason = Some(reason.clone());
        self.failure = Some(match error {
            contract::Failure::Tool { context, failure } => crate::text::tool_failure(
                &format!("lockfile generation failed: {context}"),
                &failure,
            ),
            contract::Failure::Text(_) | contract::Failure::Refused(_) => {
                crate::text::failure(&reason)
            }
        });
    }
    /// Whether the plan still owes a lockfile run: it is planned and its
    /// lockfiles have not run yet.
    pub fn owes_lockfiles(&self) -> bool {
        self.owed_jobs().is_some()
    }
    /// The jobs a planned plan's lockfile run still owes.
    fn owed_jobs(&self) -> Option<&[contract::Job]> {
        match &self.stage {
            Stage::Built { jobs } if self.action.status == BranchStatus::Planned => Some(jobs),
            _ => None,
        }
    }
    /// The lockfile work this plan asks a [`contract::Generate`] run for,
    /// with `snapshot`'s public-only verdicts and Cargo cooldowns, or `None`
    /// when the plan does not owe one.
    pub fn lock_work<'a>(&'a self, snapshot: &'a Snapshot) -> Option<contract::Work<'a>> {
        let jobs = self.owed_jobs()?;
        Some(contract::Work {
            repository: &self.action.repository,
            base_commit: &self.action.base_commit,
            jobs,
            edits: &self.contents,
            extracted: self
                .action
                .files
                .iter()
                .map(|file| (file.path.as_str(), file.blob_sha.as_str()))
                .collect(),
            targets: self
                .changes
                .iter()
                .map(|change| contract::Target {
                    file: &change.file,
                    package: &change.package,
                    current: &change.current,
                    value: change.value.as_deref(),
                    version: change.version.as_deref(),
                })
                .collect(),
            public_only: &snapshot.public_only,
            cargo_cooldowns: &snapshot.cargo_cooldowns,
            maintenance: self.is_maintenance(),
        })
    }
    /// A finished run's files join the plan, or its failure becomes the
    /// plan's error (a refusal, its hold).
    pub fn locked(&mut self, result: Result<contract::Generated, contract::Failure>) {
        let generated = match result {
            Ok(generated) => generated,
            Err(error) => {
                self.lockfiles_failed(error);
                return;
            }
        };
        self.lock_warnings.extend(generated.warnings);
        self.moved_refs = generated.moved;
        // The generated files replace the planned ones: take the plan's
        // contents rather than copying every manifest and lockfile.
        let mut contents = std::mem::take(&mut self.contents);
        let mut generated_stage = Generated::default();
        let mut files = Vec::new();
        for (path, file) in generated.files {
            // A side with no text is a file that is not text, unless the
            // path has no file on that side.
            let old = match &file.base {
                Some(base) => base.text.as_deref(),
                None => Some(""),
            };
            let new = match &file.written {
                Some(written) => written.as_text(),
                None => Some(""),
            };
            files.push(FileAction {
                path: path.clone(),
                blob_sha: file
                    .base
                    .as_ref()
                    .map(|b| b.sha.clone())
                    .unwrap_or_default(),
                diff: match (old, new) {
                    (Some(old), Some(new)) => unified(&path, old, new),
                    _ => format!("Binary files a/{path} and b/{path} differ\n"),
                },
            });
            // The mode the write gives the path when the run says nothing.
            let default = file
                .base
                .as_ref()
                .map_or(crate::write::NEW_FILE_MODE, |base| base.mode.as_str());
            match file.written {
                None => {
                    contents.insert(path.clone(), String::new());
                    generated_stage.deleted.insert(path);
                }
                Some(written) => {
                    if written.mode.as_str() != default {
                        generated_stage.modes.insert(path.clone(), written.mode);
                    }
                    match String::from_utf8(written.bytes) {
                        Ok(text) => {
                            contents.insert(path, text);
                        }
                        Err(binary) => {
                            contents.remove(&path);
                            generated_stage.binary.insert(path, binary.into_bytes());
                        }
                    }
                }
            }
        }
        self.lockfiles_generated(contents, generated_stage, files);
        if self.action.files.is_empty() {
            self.hold(Hold::LockfilesCurrent);
        }
    }
    /// GitHub's verdict on the commit's signature.
    pub(crate) fn set_verified(&mut self, verified: Option<bool>) {
        self.action.verified = verified;
    }
    /// The update branch's head observed before the write.
    pub(crate) fn record_head(&mut self, previous: Option<String>) {
        self.action.previous_commit = previous;
    }
    /// The plan's commit is on its branch with `status`, produced from `tree`.
    pub(crate) fn committed(&mut self, commit: String, tree: String, status: BranchStatus) {
        self.action.commit = Some(commit);
        self.action.status = status;
        self.tree = Some(tree);
        if self.action.lockfile_pending {
            self.set_reason(Some(format!("lockfile pending: {PENDING_BRANCH}")));
        }
    }
    /// The update branch already holds exactly this plan's tree.
    pub fn unchanged(&mut self, commit: String, tree: String) {
        self.action.status = BranchStatus::Unchanged;
        self.action.previous_commit = Some(commit.clone());
        self.action.commit = Some(commit);
        self.action.verified = Some(true);
        self.tree = Some(tree);
    }
    /// A verified write receipt proves the branch is already at the plan.
    pub(crate) fn restored(
        &mut self,
        commit: &str,
        tree: &str,
        fingerprint: &str,
        files: Vec<patchula_report::FileAction>,
        pr: crate::pull_requests::Tracked,
    ) {
        self.action.status = BranchStatus::Unchanged;
        self.action.previous_commit = Some(commit.into());
        self.action.commit = Some(commit.into());
        self.action.verified = Some(true);
        self.tree = Some(tree.into());
        self.stage = Stage::Restored { pr: Box::new(pr) };
        self.fingerprint = fingerprint.into();
        self.action.files = files;
    }
    /// Lockfile generation produced these files for the plan.
    pub(crate) fn lockfiles_generated(
        &mut self,
        contents: BTreeMap<String, String>,
        generated: Generated,
        files: Vec<patchula_report::FileAction>,
    ) {
        self.contents = contents;
        self.action.files = files;
        self.fingerprint = fingerprint(FingerprintStage::Generated {
            contents: &self.contents,
            deleted: &generated.deleted,
            message: &self.action.message,
            binary: generated
                .binary
                .iter()
                .map(|(path, bytes)| (path, patchula_github::blob_sha(bytes)))
                .collect(),
            modes: &generated.modes,
        });
        let Generated {
            deleted,
            binary,
            modes,
        } = generated;
        self.stage = Stage::Generated {
            deleted,
            binary,
            modes,
        };
    }
    pub(crate) fn merged(&mut self) {
        self.action.status = BranchStatus::Merged;
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Change {
    pub source: Source,
    pub package: String,
    /// The registry the package comes from, when it is not the public one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    pub file: String,
    pub current: String,
    pub current_version: Option<String>,
    pub value: Option<String>,
    pub version: Option<String>,
    pub digest: Option<String>,
    pub kind: UpdateKind,
    pub merge: bool,
    pub labels: Vec<String>,
    pub release_notes: bool,
    pub body_notes: Vec<String>,
    /// Advisories affecting the current version that this change leaves behind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<patchula_report::Advisory>,
    /// The image SBOM comparison, for a pinned image's new digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Box<patchula_report::ImageCheck>>,
    /// For a package only a lockfile records, the direct dependencies that
    /// pull it in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<String>,
    /// The source's message when it marks the whole package deprecated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<String>,
}
impl Change {
    /// The package the change updates.
    pub fn id(&self) -> PackageId {
        PackageId::new(self.source, self.registry.clone(), &self.package)
    }
    /// Whether `update` proposes exactly this change's target.
    pub fn same_target(&self, update: &Update) -> bool {
        update.new_value == self.value
            && update.new_version == self.version
            && update.new_digest == self.digest
            && update.update_type == self.kind
    }
    /// Whether the target moves the lock alone: it carries no manifest value
    /// or digest. This is a property of the recorded target,
    /// not of the update that produced it — a batch target deserialized
    /// from a marker answers the same way.
    pub fn lock_only(&self) -> bool {
        self.value.is_none() && self.digest.is_none()
    }
}
pub fn blob_sha(content: &str) -> String {
    patchula_github::blob_sha(content.as_bytes())
}
/// Hex digits of a branch identity's hash that a still-shared label takes.
const COLLISION_HASH_LEN: usize = 8;
/// The suffix a label still shared after the manager prefix takes.
fn collision_suffix(identity: &str) -> String {
    hash(identity.as_bytes())[..COLLISION_HASH_LEN].to_owned()
}
/// The lockfile-maintenance branch's label: the longest label the Count
/// writes whatever the repository holds. `prs.branch`'s cap leaves room for
/// it, and for any fixed label with a collision suffix.
pub(crate) const MAINTENANCE_LABEL: &str = "lock-file-maintenance";
const _: () = assert!(
    MAINTENANCE_LABEL.len() >= crate::batch::LABEL.len()
        && MAINTENANCE_LABEL.len() + 1 + COLLISION_HASH_LEN <= patchula_config::BRANCH_LABEL_ROOM
);
/// The lockfile-maintenance branch's identity hash, as its ownership marker
/// names it.
pub(crate) fn maintenance_identity() -> String {
    hash(MAINTENANCE_LABEL.as_bytes())
}
/// Readable branch labels; repository planning resolves manager collisions.
pub fn branch_name(prefix: &str, label: &str) -> Result<String, PlanError> {
    let name = format!("{prefix}{}", label.to_ascii_lowercase());
    if name.len() > patchula_config::MAX_BRANCH_LEN
        || name.starts_with('/')
        || name.ends_with('.')
        || name.contains([' ', '~', '^', ':', '?', '*', '[', '\\'])
        || name.contains("..")
        || name.contains("@{")
        || name.chars().any(char::is_control)
        || name
            .split('/')
            .any(|s| s.is_empty() || s.starts_with('.') || s.ends_with(".lock"))
    {
        return Err(PlanError::BranchName);
    }
    Ok(name)
}
/// Each branch label's packages, by source, package and registry; a label
/// shared by several gets a prefix to tell their branches apart.
type PackageNames = BTreeMap<String, BTreeSet<(Source, String, Option<Registry>)>>;

struct Item<'a> {
    dep: &'a Dependency,
    update: &'a Update,
    current_version: Option<&'a str>,
    advisories: &'a [patchula_report::Advisory],
    /// The direct dependencies that pull in a package only a lockfile
    /// records.
    via: &'a [String],
    /// The source's deprecation message for the package.
    deprecated: Option<&'a str>,
}

pub fn plan(
    repo: &Repository,
    planning: &Planning<'_>,
    allow_pending: bool,
    since: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<Plan>, PlanError> {
    let evaluator = &planning.evaluator;
    let config = evaluator.config();
    let dependencies = planning.dependencies;
    let snapshot = planning.snapshot;
    each_branch(
        repo,
        config,
        dependencies,
        snapshot,
        allow_pending,
        |identity, key, branch, items| {
            let mut plan = build(
                repo,
                config,
                evaluator,
                snapshot,
                allow_pending,
                since,
                now,
                key,
                branch,
                items,
                Kind::Update,
            )?;
            if let BranchIdentity::Group { name: group, .. } = identity {
                plan.members = Some(group_members(evaluator, dependencies, &group));
            }
            Ok(plan)
        },
    )
}

/// What the dashboard controls keep of a plan [`plan`] builds: its branch,
/// update key and changes.
#[derive(Debug, PartialEq, Eq)]
pub struct PlanControl {
    pub branch: String,
    pub update_key: String,
    pub changes: Vec<Change>,
}

/// The branch, update key and changes of each plan [`plan`] builds from the
/// same inputs, failing exactly when it fails, without editing a file,
/// building a lockfile job or hashing a fingerprint. It reads no file's
/// text, only whether the extraction read each manifest, so a read-only
/// lookup, whose snapshot keeps no dependency file's text, saves the
/// controls a run would.
pub fn plan_controls(
    repo: &Repository,
    config: &Config,
    dependencies: &[&Dependency],
    snapshot: &Snapshot,
    allow_pending: bool,
) -> Result<Vec<PlanControl>, PlanError> {
    each_branch(
        repo,
        config,
        dependencies,
        snapshot,
        allow_pending,
        |_, _, branch, items| {
            // The only failures `build` returns rather than holding.
            for item in items {
                if edits_manifest(item, items) && !snapshot.read(&item.dep.file) {
                    return Err(PlanError::MissingExtractedFile(item.dep.file.clone()));
                }
            }
            base_commit(repo)?;
            let changes = changes(config, items, &Kind::Update);
            Ok(PlanControl {
                update_key: update_key(&branch, &changes),
                branch,
                changes,
            })
        },
    )
}

/// Groups the reported updates into branches and names them, then calls
/// `branch` with each one's identity, key, branch name and items in
/// branch order, stopping at the first failure. [`plan`] and
/// [`plan_controls`] both go through it, so the controls always name the
/// branches the plans do.
fn each_branch<'a, T>(
    repo: &'a Repository,
    config: &Config,
    dependencies: &[&'a Dependency],
    snapshot: &Snapshot,
    allow_pending: bool,
    mut branch: impl FnMut(BranchIdentity<'a>, &str, String, &[Item<'a>]) -> Result<T, PlanError>,
) -> Result<Vec<T>, PlanError> {
    let mut package_names = PackageNames::new();
    for dep in dependencies {
        package_names
            .entry(package_slug(dep.bare_package()))
            .or_default()
            .insert((
                dep.source,
                dep.branch_package().into(),
                dep.registry.clone(),
            ));
    }
    let inheritors = inheritors(dependencies);
    // The extracted dependencies by the fields `Declaration::match_key`
    // compares, in extraction order, so each reported dependency finds its
    // own without a scan of every extracted one.
    let mut declared_deps = std::collections::HashMap::<_, Vec<&Dependency>>::new();
    for &dep in dependencies {
        // An inherited reference plans nothing of its own: it rides its
        // root entry's update, whatever lookup proposed for it.
        if !matches!(dep.form, EditForm::Inherited { .. }) {
            declared_deps
                .entry(dep.declaration().match_key())
                .or_default()
                .push(dep);
        }
    }
    let mut groups = BTreeMap::new();
    for file in &repo.package_files {
        for reported in &file.dependencies {
            let declared = crate::identity::declaration(&file.path, reported);
            let equivalent = declared_deps
                .get(&declared.match_key())
                .map_or(&[][..], Vec::as_slice);
            for update in &reported.updates {
                for &dep in equivalent {
                    // One best proposal per occurrence and track avoids overlapping edits.
                    let track = |u: &Update| match u.update_type {
                        UpdateKind::Pin => "pin",
                        UpdateKind::Major => "major",
                        UpdateKind::Minor | UpdateKind::Patch | UpdateKind::Digest => "non-major",
                    };
                    let best = reported
                        .updates
                        .iter()
                        .filter(|u| track(u) == track(update))
                        .max_by(|a, b| proposal_order(dep, a, b));
                    if best != Some(update) {
                        continue;
                    }
                    let (identity, label) = branch_identity(
                        dep,
                        reported,
                        update,
                        dependencies,
                        &package_names,
                        (!allow_pending).then_some(snapshot),
                    );
                    groups
                        .entry(identity.key())
                        .or_insert_with(|| (identity, label, Vec::new()))
                        .2
                        .push(Item {
                            dep,
                            update,
                            current_version: reported.current.version.as_deref(),
                            advisories: reported
                                .metadata
                                .as_ref()
                                .map_or(&[], |m| m.advisories.as_slice()),
                            via: reported.metadata.as_ref().map_or(&[], |m| m.via.as_slice()),
                            deprecated: reported
                                .metadata
                                .as_ref()
                                .and_then(|m| m.deprecated.as_deref()),
                        });
                }
            }
        }
    }
    let mut labels = BTreeMap::<String, usize>::new();
    for (_, label, _) in groups.values() {
        *labels.entry(label.clone()).or_default() += 1;
    }
    let mut named = Vec::new();
    for (key, (identity, mut label, items)) in groups {
        let items = inheriting(superseding(items), &inheritors);
        if labels[&label] > 1 {
            let managers: BTreeSet<_> = items.iter().map(|i| manager_slug(i.dep)).collect();
            label = format!(
                "{}-{label}",
                managers.into_iter().collect::<Vec<_>>().join("-")
            );
        }
        named.push((key, identity, label, items));
    }
    // Names that differ only in case or punctuation (`Sirupsen/logrus` and
    // `sirupsen/logrus`, groups `Linters` and `linters`) can still share a
    // label after the manager prefix. Every label still shared takes a
    // short hash of its branch's identity, which depends on nothing else
    // the run reads, so the names stay the same from run to run.
    let mut counts = BTreeMap::<String, usize>::new();
    for (_, _, label, _) in &named {
        *counts.entry(label.clone()).or_default() += 1;
    }
    let mut names = BTreeSet::new();
    let mut out = Vec::new();
    for (key, identity, mut label, items) in named {
        if counts[&label] > 1 {
            label = format!("{label}-{}", collision_suffix(&key));
        }
        let name = branch_name(&config.prs.branch, &label)?;
        // Only a hash collision, or a suffixed label equal to another
        // branch's own label, is left to refuse.
        if !names.insert(name.clone()) {
            return Err(PlanError::BranchCollision);
        }
        out.push(branch(identity, &key, name, &items)?);
    }
    Ok(out)
}

/// The persisted key also fixes branch order and collision suffixes.
#[derive(Debug, PartialEq, Eq)]
enum BranchIdentity<'a> {
    Pins,
    Pin(Source, &'a str),
    Group {
        name: String,
        major: bool,
    },
    Flake {
        file: &'a str,
        name: &'a str,
    },
    Dependency {
        source: Source,
        package: &'a str,
        line: String,
        registry: Option<&'a Registry>,
    },
}

impl BranchIdentity<'_> {
    fn key(&self) -> String {
        match self {
            Self::Pins => "pins".into(),
            Self::Pin(source, package) => serde_json::to_string(&("pin", source, package)).unwrap(),
            Self::Group { name, major } => serde_json::to_string(&("group", name, major)).unwrap(),
            Self::Flake { file, name } => serde_json::to_string(&("flake", file, name)).unwrap(),
            Self::Dependency {
                source,
                package,
                line,
                registry,
            } => match registry {
                Some(registry) => {
                    serde_json::to_string(&("dependency", source, package, line, registry)).unwrap()
                }
                None => serde_json::to_string(&("dependency", source, package, line)).unwrap(),
            },
        }
    }
}

/// Every declaration in `dependencies` that `group`'s rule takes, whatever
/// its lookup found, and the whole extraction, since a member a broken file
/// hid is not among them; `Everything` when a rule cannot be evaluated.
fn group_members(
    evaluator: &patchula_lookup::Evaluator,
    dependencies: &[&Dependency],
    group: &str,
) -> crate::Depends {
    let mut targets = BTreeSet::new();
    for dep in dependencies {
        match evaluator.groups(dep) {
            Ok(groups) if groups.contains(group) => {
                targets.insert(crate::evidence::Target {
                    file: dep.file.clone(),
                    source: dep.source,
                    package: dep.package.clone(),
                });
            }
            Ok(_) => {}
            Err(_) => return crate::Depends::Everything,
        }
    }
    crate::Depends::Targets {
        targets,
        files: BTreeSet::new(),
        whole_extraction: true,
    }
}

/// Whether the update writes no manifest edit: a package recorded only in a
/// lockfile, which its tool alone can move (a transitive package, or a flake
/// input that nix relocks), or a release a direct dependency's declared
/// range already allows, which has no `newValue`. This is decided from the
/// declaration and the update; `Change::lock_only` answers a different
/// question about the recorded target, and `Job::exact_version` about what
/// the tool must be told — the three cannot merge.
fn no_manifest_edit(dep: &Dependency, update: &Update) -> bool {
    dep.kind == patchula_words::DependencyKind::Transitive
        || matches!(dep.proposing().edits, Edits::Relock | Edits::Regenerate)
        || (update.new_value.is_none() && update.new_version.is_some())
}

/// Keep the stronger of `hold` and what `slot` holds, or the later of equals,
/// so a plan with several problems of one kind names the last. Answers
/// whether `hold` took the slot.
fn keep(slot: &mut Option<Hold>, hold: Hold) -> bool {
    let wins = slot.as_ref().is_none_or(|held| held.rank() <= hold.rank());
    if wins {
        *slot = Some(hold);
    }
    wins
}

/// One branch plan from its items: edits, lock jobs, message and changes.
/// `kind` fixes what its PR carries; a batch sets each change's merge to
/// `prs.batchMerge` and its message names the change count.
#[allow(clippy::too_many_arguments)]
fn build(
    repo: &Repository,
    config: &Config,
    evaluator: &patchula_lookup::Evaluator,
    snapshot: &Snapshot,
    allow_pending: bool,
    since: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
    identity: &str,
    branch: String,
    items: &[Item<'_>],
    kind: Kind,
) -> Result<Plan, PlanError> {
    let mut file_edits = BTreeMap::<String, Vec<Edit>>::new();
    let mut hold = None;
    // Every distinct reason a lockfile job cannot be built, first seen first.
    let mut pending: Vec<String> = Vec::new();
    let mut lock_jobs = BTreeSet::new();
    let mut prefixes = BTreeSet::new();
    let mut titles = BTreeSet::new();
    // A branch with a security fix is named for it: the occurrences that do not
    // need the fix move to the same version in the same commit.
    let secure = items.iter().any(|item| !item.update.fixes.is_empty());
    // The snapshot's text of a repository file, for decisions that read
    // contents: a path the tree has but the run did not read is unknown.
    let read = |path: &str| match snapshot.files.get(path) {
        Some(blob) => Ok(Some(blob.content.to_string())),
        None if snapshot.paths.contains(path) => Err(format!("{path} was not read")),
        None => Ok(None),
    };
    for item in items {
        let dep = item.dep;
        let update = item.update;
        if evaluator.needs_digest(dep, update) && update.new_digest.is_none() {
            keep(
                &mut hold,
                Hold::Blocked(format!(
                    "{}: required target digest is unavailable; retry lookup",
                    dep.name
                )),
            );
        }
        if let Some(policy) = &update.policy {
            if !secure || !update.fixes.is_empty() {
                prefixes.insert(policy.commit_prefix.clone());
            }
            if !patchula_config::due(&policy.windows, since, now) {
                keep(&mut hold, Hold::Window);
            }
        }
        // An inherited reference changes through its root entry's edit, and
        // the root entry's lock job covers it: a member's own lockfile, its
        // rules' Cargo wait or their errors never reach the shared branch.
        // One without its entry in the plan reaches `edits`, which refuses
        // it.
        let rides = rides_its_root(dep, items.iter().map(|item| item.dep));
        let jobs = if rides {
            Ok(Vec::new())
        } else {
            contract::job(dep, update, &snapshot.paths)
        };
        match jobs {
            Ok(jobs) => {
                let no_lock_job = jobs.is_empty();
                for mut job in jobs {
                    // A Cargo job's wait for unnamed crates is the effective
                    // wait the dependency's rules give the update's own kind,
                    // and a fix's comes from `security.apply`, so Cargo does not
                    // hold a fresh fix that lookup proposed. Lookup recorded
                    // the same wait in the update's policy, but a batch's
                    // rebuilt update records none, so it is always derived
                    // here. A rule error holds the plan: Cargo never runs with
                    // a wait the rules did not give.
                    if job.ecosystem == contract::Ecosystem::Cargo {
                        let wait = if update.fixes.is_empty() {
                            evaluator.routine_wait_hours(dep, update.update_type)
                        } else {
                            evaluator.security_wait_hours(dep, update.update_type)
                        };
                        match wait {
                            Ok(wait) => {
                                job.wait_hours = wait;
                                lock_jobs.insert(job);
                            }
                            Err(error) => {
                                keep(&mut hold, Hold::Blocked(format!("{}: {error}", dep.name)));
                            }
                        }
                    } else {
                        lock_jobs.insert(job);
                    }
                }
                // An in-repository action file is in actions.lock only through
                // a listed workflow that calls it with `$/`; when that cannot
                // be told, the update is held rather than publishing a lock
                // the runner would reject.
                if !rides && no_lock_job {
                    match contract::actions_composite_job(dep, &snapshot.paths, &read) {
                        Ok(Some(job)) => {
                            lock_jobs.insert(job);
                        }
                        Ok(None) => {}
                        Err(reason) => {
                            keep(&mut hold, Hold::Blocked(reason));
                        }
                    }
                }
            }
            Err(error) => {
                if !pending.contains(&error) {
                    pending.push(error);
                }
            }
        }
        let value = update.new_value.as_deref().unwrap_or(&dep.current);
        titles.insert(format!(
            "{} to {}",
            dep.name,
            // The version reads better than a specifier such as `==2.0.0`.
            update
                .new_version
                .as_deref()
                .or(update.new_value.as_deref())
                .or(update.new_digest.as_deref())
                .unwrap_or(value)
        ));
        let Some(blob) = manifest(item, items, snapshot)? else {
            continue;
        };
        if !matches!(blob.mode.as_str(), "100644" | "100755") {
            keep(
                &mut hold,
                Hold::Blocked(format!("unsupported manifest mode {}", blob.mode)),
            );
            continue;
        }
        match patchula_manager::edits(dep, &blob.content, value, update.new_digest.as_deref()) {
            Ok(edits) => file_edits
                .entry(dep.file.clone())
                .or_default()
                .extend(edits),
            Err(error) => {
                keep(&mut hold, Hold::Blocked(format!("{}: {error}", dep.file)));
            }
        }
    }
    if prefixes.len() > 1 {
        keep(
            &mut hold,
            Hold::Blocked("group has conflicting commitPrefix policies".into()),
        );
    }
    let prefix = prefixes.first().unwrap_or(&config.defaults.commit_prefix);
    let changes = changes(config, items, &kind);
    let mut message = match &kind {
        Kind::Batch(_) => format!(
            "{} batch of {} update{}",
            config.defaults.commit_prefix,
            changes.len(),
            if changes.len() == 1 { "" } else { "s" }
        ),
        _ if items
            .iter()
            .all(|item| item.update.update_type == UpdateKind::Pin) =>
        {
            format!("{prefix} pin dependencies")
        }
        _ => format!(
            "{prefix} update {}",
            titles.into_iter().collect::<Vec<_>>().join(", ")
        ),
    };
    // A batch's message is only its count, whatever its items fix.
    if !matches!(kind, Kind::Batch(_)) && items.iter().any(|item| !item.update.fixes.is_empty()) {
        message.push_str(" [security]");
    }
    let mut contents = BTreeMap::new();
    let mut files = Vec::new();
    for (path, edits) in file_edits {
        let blob = &snapshot.files[&path];
        match patchula_manager::apply(&blob.content, edits) {
            Ok(content) if *content != *blob.content => {
                files.push(FileAction {
                    path: path.clone(),
                    blob_sha: blob.sha.clone(),
                    diff: unified(&path, &blob.content, &content),
                });
                contents.insert(path, content);
            }
            Ok(_) => {}
            Err(error) => {
                keep(&mut hold, Hold::Blocked(format!("{path}: {error}")));
            }
        }
    }
    let lockfile_only = items
        .iter()
        .all(|item| no_manifest_edit(item.dep, item.update));
    if lockfile_only && lock_jobs.iter().any(|job| job.target().is_none()) {
        keep(
            &mut hold,
            Hold::Blocked("no lockfile tool can move this package to an exact version".into()),
        );
    }
    if contents.is_empty() && hold.is_none() && !(lockfile_only && !lock_jobs.is_empty()) {
        keep(
            &mut hold,
            Hold::Blocked(
                "no editable manifest change: the declaration already allows the target".into(),
            ),
        );
    }
    if !pending.is_empty() && !allow_pending {
        keep(
            &mut hold,
            Hold::Blocked(format!(
                "lockfile pending: {}; --allow-lockfile-pending permits manifest-only testing",
                pending.join("; ")
            )),
        );
    }
    let lock_jobs: Vec<_> = lock_jobs.into_iter().collect();
    let fingerprint = fingerprint(FingerprintStage::Built {
        contents: &contents,
        message: &message,
        lockfile_pending: !pending.is_empty(),
        lock_jobs: &lock_jobs,
    });
    let action = BranchAction {
        repository: repo.repository.clone(),
        branch,
        base_commit: base_commit(repo)?.to_owned(),
        status: if hold.is_some() {
            BranchStatus::Skipped
        } else {
            BranchStatus::Planned
        },
        reason: hold.as_ref().map(|hold| hold.text().to_owned()),
        message,
        previous_commit: None,
        commit: None,
        verified: None,
        lockfile_pending: !pending.is_empty(),
        files,
    };
    // A plan that owes the tools nothing is ready from the start.
    let stage = if lock_jobs.is_empty() {
        Stage::Generated {
            deleted: BTreeSet::new(),
            binary: BTreeMap::new(),
            modes: BTreeMap::new(),
        }
    } else {
        Stage::Built { jobs: lock_jobs }
    };
    // `new` renders the failure from `action.reason`, the hold's text.
    Ok(Plan {
        kind,
        contents,
        identity: hash(identity.as_bytes()),
        fingerprint: fingerprint.clone(),
        changes,
        stage,
        input_fingerprint: fingerprint,
        hold,
        ..Plan::new(action)
    })
}

/// The manifest `item` edits; `None` when its lockfile tool alone moves it
/// or it rides its root entry's edit among `items`.
fn manifest<'s>(
    item: &Item<'_>,
    items: &[Item<'_>],
    snapshot: &'s Snapshot,
) -> Result<Option<&'s contract::BaseFile>, PlanError> {
    if !edits_manifest(item, items) {
        return Ok(None);
    }
    snapshot
        .files
        .get(&item.dep.file)
        .map(Some)
        .ok_or_else(|| PlanError::MissingExtractedFile(item.dep.file.clone()))
}

/// Whether `item` edits its manifest: a lockfile-only package changes
/// through its lockfile tool alone, and an occurrence riding its root
/// entry changes with it.
fn edits_manifest(item: &Item<'_>, items: &[Item<'_>]) -> bool {
    !no_manifest_edit(item.dep, item.update)
        && !rides_its_root(item.dep, items.iter().map(|i| i.dep))
}

/// The commit the repository was extracted at, which every branch is based on.
fn base_commit(repo: &Repository) -> Result<&str, PlanError> {
    repo.commit
        .as_deref()
        .ok_or(PlanError::MissingExtractionCommit)
}

/// A branch's changes, one per item, sorted. `kind` fixes their merge: a
/// batch's is `prs.batchMerge`.
fn changes(config: &Config, items: &[Item<'_>], kind: &Kind) -> Vec<Change> {
    items
        .iter()
        .map(|item| {
            let u = item.update;
            let p = u.policy.as_ref();
            Change {
                current_version: item.current_version.map(str::to_owned),
                source: item.dep.source,
                package: item.dep.package.clone(),
                registry: item.dep.registry.clone(),
                file: item.dep.file.clone(),
                current: with_digest(&item.dep.current, item.dep.digest.as_deref()),
                value: u.new_value.clone(),
                version: u.new_version.clone(),
                digest: u.new_digest.clone(),
                kind: u.update_type,
                // The batch is merged by a person unless explicitly
                // configured otherwise.
                merge: if matches!(kind, Kind::Batch(_)) {
                    config.prs.batch_merge
                } else {
                    p.map_or(config.defaults.merge, |p| p.merge)
                },
                labels: p.map_or_else(|| config.defaults.labels.clone(), |p| p.labels.clone()),
                release_notes: p.map_or(config.defaults.release_notes, |p| p.release_notes),
                body_notes: p.map_or_else(
                    || config.defaults.body_notes.clone(),
                    |p| p.body_notes.clone(),
                ),
                advisories: item
                    .advisories
                    .iter()
                    .filter(|a| u.fixes.contains(&a.id))
                    .cloned()
                    .collect(),
                image: u.image.clone(),
                via: item.via.to_vec(),
                deprecated: item.deprecated.map(str::to_owned),
            }
        })
        .collect::<BTreeSet<Change>>()
        .into_iter()
        .collect()
}

/// What a branch written with its lockfile pending is, as its report
/// reason and commit message say.
pub(crate) const PENDING_BRANCH: &str = "manifest-only test branch; regenerate before merging";

/// `value`, followed by `@digest` when there is one: how a change records
/// a pinned version.
pub(crate) fn with_digest(value: &str, digest: Option<&str>) -> String {
    match digest {
        Some(digest) => format!("{value}@{digest}"),
        None => value.to_owned(),
    }
}

/// A one-hunk unified diff of a file's change, as dry runs print it.
pub fn unified(path: &str, old: &str, new: &str) -> String {
    let a: Vec<_> = old.split_inclusive('\n').collect();
    let b: Vec<_> = new.split_inclusive('\n').collect();
    let prefix = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let start = prefix.saturating_sub(3);
    let end_a = (a.len() - suffix + 3).min(a.len());
    let end_b = (b.len() - suffix + 3).min(b.len());
    let mut result = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -{},{} +{},{} @@\n",
        start + 1,
        end_a - start,
        start + 1,
        end_b - start
    );
    let mut line = |marker: char, text: &str| {
        result.push(marker);
        result.push_str(text);
        if !text.ends_with('\n') {
            result.push_str("\n\\ No newline at end of file\n");
        }
    };
    for text in &a[start..prefix] {
        line(' ', text);
    }
    for text in &a[prefix..a.len() - suffix] {
        line('-', text);
    }
    for text in &b[prefix..b.len() - suffix] {
        line('+', text);
    }
    for text in &a[a.len() - suffix..end_a] {
        line(' ', text);
    }
    result
}

/// Every plan's lockfiles through `generator`, all at once — the runner's
/// own semaphore bounds how many generations a run works at once across
/// every repository — calling `done` as each finishes. Each plan works in
/// its own scratch tree.
pub async fn lock_all(
    generator: &dyn contract::Generate,
    plans: &mut [Plan],
    snapshot: &Snapshot,
    config: &Config,
    done: &(dyn Fn() + Sync),
) -> Vec<String> {
    type Task<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
    let tasks: Vec<Task<'_>> = plans
        .iter_mut()
        .map(|plan| -> Task<'_> {
            Box::pin(async move {
                if let Some(work) = plan.lock_work(snapshot) {
                    let result = generator.generate(&work, config).await;
                    plan.locked(result);
                }
                done();
            })
        })
        .collect();
    let width = tasks.len().max(1);
    futures_util::stream::iter(tasks)
        .buffer_unordered(width)
        .collect::<Vec<()>>()
        .await;
    plans
        .iter()
        .flat_map(|plan| plan.lock_warnings.iter().cloned())
        .collect()
}

/// Registry-qualified identities (`registry|name`) name their branch after the
/// package, not the registry URL.
fn package_slug(package: &str) -> String {
    slug(split_package(package).map_or(package, |(_, name)| name))
}
fn slug(value: &str) -> String {
    let s = value
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if s.is_empty() { "update".into() } else { s }
}
fn manager_slug(dep: &Dependency) -> String {
    if matches!(
        dep.source,
        patchula_words::Source::Docker | patchula_words::Source::Oci
    ) {
        "docker".into()
    } else {
        dep.manager.to_string()
    }
}
fn proposal_order(dep: &Dependency, a: &Update, b: &Update) -> std::cmp::Ordering {
    let value = |u: &Update| {
        u.new_version
            .clone()
            .or_else(|| u.new_value.clone())
            .unwrap_or_else(|| dep.current.clone())
    };
    let scheme = patchula_versioning::Ecosystem::of(dep.scheme, dep.source);
    let (a, b) = (value(a), value(b));
    if let (Ok(a), Ok(b)) = (
        scheme.parse(tag_version(dep, &a)),
        scheme.parse(tag_version(dep, &b)),
    ) {
        return scheme.order(&a, &b);
    }
    a.cmp(&b)
}
/// The version an action's monorepo tag names after its component's prefix
/// (`v1.2.3` of `deploy/v1.2.3`), or `value` itself. Only a commit-pinned
/// action follows such tags.
fn tag_version<'a>(dep: &Dependency, value: &'a str) -> &'a str {
    if dep.proposing().pin.comment && dep.digest.is_some() {
        value.rsplit_once('/').map_or(value, |(_, version)| version)
    } else {
        value
    }
}
/// A batch target the dependency has already moved past, such as an update
/// whose PR was ticked into the batch after a later batch carried a newer
/// release. Writing it would go backwards, so it is dropped.
fn superseded(dep: &Dependency, target: &Change) -> bool {
    let Some(version) = target.version.as_deref() else {
        return false;
    };
    let scheme = patchula_versioning::Ecosystem::of(dep.scheme, dep.source);
    let Ok(wanted) = scheme.parse(tag_version(dep, version)) else {
        return false;
    };
    // The locked version is what is installed; a ranged declaration such as
    // `^2.0.0` names no single version, so the declared value only counts when
    // it is one. A lockfile-only target is measured against the lock alone.
    let declared = (!target.lock_only()).then_some(dep.current.as_str());
    dep.resolved
        .as_deref()
        .into_iter()
        .chain(declared)
        .filter_map(|current| scheme.parse(tag_version(dep, current)).ok())
        .any(|current| scheme.order(&wanted, &current).is_lt())
}
/// The references that inherit each root entry, by the entry's file and
/// pointer.
type Inheritors<'a> = BTreeMap<(&'a str, &'a str), Vec<&'a Dependency>>;
fn inheritors<'a>(dependencies: &[&'a Dependency]) -> Inheritors<'a> {
    let mut out = Inheritors::new();
    for &dep in dependencies {
        if let EditForm::Inherited { file, pointer } = &dep.form {
            out.entry((file.as_str(), pointer.as_str()))
                .or_default()
                .push(dep);
        }
    }
    out
}
/// `items`, each root entry followed by the references that inherit it,
/// carrying the entry's update: one edit to the entry moves them all, so
/// they share its branch, its target and its policy, and the PR names
/// each of them. A reference never plans on its own.
fn inheriting<'a>(items: Vec<Item<'a>>, inheritors: &Inheritors<'a>) -> Vec<Item<'a>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let members = inheritors
            .get(&(item.dep.file.as_str(), item.dep.location.pointer.as_str()))
            .map_or(&[][..], Vec::as_slice);
        let (update, current_version, advisories, deprecated) = (
            item.update,
            item.current_version,
            item.advisories,
            item.deprecated,
        );
        out.push(item);
        // A reference is a declaration, never a lockfile-only package.
        out.extend(members.iter().map(|dep| Item {
            dep,
            update,
            current_version,
            advisories,
            via: &[],
            deprecated,
        }));
    }
    out
}
/// Whether `dep` is a reference whose root entry is among `planned`, which
/// edits the entry for it.
fn rides_its_root<'a>(dep: &Dependency, mut planned: impl Iterator<Item = &'a Dependency>) -> bool {
    planned.any(|root| dep.inherits_from(root))
}
/// One update per occurrence of a dependency. A `0.x` crate's in-range release
/// and its next minor share a branch line, so both can reach one branch; only
/// the higher can be written, and it contains the other.
fn superseding(items: Vec<Item<'_>>) -> Vec<Item<'_>> {
    let mut kept: Vec<Item<'_>> = Vec::new();
    for item in items {
        match kept.iter_mut().find(|k| std::ptr::eq(k.dep, item.dep)) {
            Some(held) => {
                if proposal_order(item.dep, held.update, item.update).is_lt() {
                    *held = item;
                }
            }
            None => kept.push(item),
        }
    }
    kept
}
/// The branch an update belongs to, as its identity and name label. `snapshot`
/// is `None` when lockfile-pending branches are allowed; otherwise a pin joins
/// the shared pins branch only when its lockfile can be regenerated.
fn branch_identity<'a>(
    dep: &'a Dependency,
    reported: &patchula_report::Dependency,
    update: &Update,
    dependencies: &[&Dependency],
    package_names: &PackageNames,
    snapshot: Option<&Snapshot>,
) -> (BranchIdentity<'a>, String) {
    // Pins share one branch, except reference data: a pin branch of
    // its own lets it merge without waiting on unrelated pins, and
    // keeps it apart from that package's version upgrade. Like
    // other pins it never joins a group, where it would share a
    // line with the grouped upgrade.
    let reference_data = dep
        .kinds()
        .contains(&patchula_words::DependencyKind::ReferenceData);
    if update.update_type == UpdateKind::Pin
        && !reference_data
        && snapshot.is_none_or(|snapshot| contract::job(dep, update, &snapshot.paths).is_ok())
    {
        (BranchIdentity::Pins, "pin-dependencies".into())
    } else if update.update_type == UpdateKind::Pin && reference_data {
        (
            BranchIdentity::Pin(dep.source, &dep.package),
            format!("pin-{}", package_slug(dep.bare_package())),
        )
    } else if let Some(group) = &update.group {
        let major = update.update_type == UpdateKind::Major;
        (
            BranchIdentity::Group {
                name: group.clone(),
                major,
            },
            format!("{}{}", if major { "major-" } else { "" }, slug(group)),
        )
    } else if dep.proposing().edits == Edits::Relock {
        // An input belongs to its own lock: the same name in two flakes moves
        // on two branches, named after the input rather than its long URL. A
        // slug never holds "--", so it keeps the directory apart from the name.
        let directory = dep.file.strip_suffix("flake.lock").unwrap_or_default();
        let name = if directory.is_empty() {
            slug(&dep.name)
        } else {
            format!("{}--{}", slug(directory), slug(&dep.name))
        };
        (
            BranchIdentity::Flake {
                file: &dep.file,
                name: &dep.name,
            },
            format!("nix-{name}"),
        )
    } else {
        let line = line(dep, reported, update);
        let label = {
            // A mise tool is named without the options it passes to mise.
            // Options that only change how it is installed are out of its
            // identity too; any other option stays in it.
            let named = package_slug(dep.bare_package());
            let sharing = &package_names[&named];
            // The same tool on another branch from the same source keeps
            // its options in the name, or the two would share a branch name.
            let package = if sharing.iter().any(|(source, package, registry)| {
                *source == dep.source
                    && *registry == dep.registry
                    && package != dep.branch_package()
            }) {
                package_slug(&dep.package)
            } else {
                named
            };
            let manager = match &dep.registry {
                _ if sharing.len() <= 1 => String::default(),
                // The whole registry, path included: one host can serve several.
                Some(registry) => {
                    format!(
                        "{}-",
                        slug(registry.recorded().trim_start_matches("https://"))
                    )
                }
                None => format!("{}-", manager_slug(dep)),
            };
            let variants: BTreeSet<_> = dependencies
                .iter()
                .filter(|d| {
                    d.package == dep.package && d.source == dep.source && d.registry == dep.registry
                })
                .map(|d| d.current.split_once('-').map(|(_, v)| v))
                .collect();
            let display = if variants.len() == 1 && line.contains(".x-") {
                line.split_once(".x-")
                    .map_or_else(|| line.clone(), |(major, _)| format!("{major}.x"))
            } else {
                line.clone()
            };
            format!("{manager}{package}-{display}")
        };
        (
            BranchIdentity::Dependency {
                source: dep.source,
                package: dep.branch_package(),
                line,
                registry: dep.registry.as_ref(),
            },
            label,
        )
    }
}

fn line(dep: &Dependency, reported: &patchula_report::Dependency, update: &Update) -> String {
    let value = if update.update_type == UpdateKind::Major {
        update
            .new_version
            .as_deref()
            .or(update.new_value.as_deref())
    } else {
        reported
            .current
            .version
            .as_deref()
            .or(dep.resolved.as_deref())
            .or(Some(&dep.current))
    }
    .unwrap_or(&dep.current);
    let normalized = value.trim_start_matches(|c: char| !c.is_ascii_digit());
    let major = normalized
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap_or("");
    if major.is_empty() {
        return slug(&dep.current);
    }
    // Keep container variants independent while sharing the numeric major line.
    let variant = if matches!(
        dep.source,
        patchula_words::Source::Docker | patchula_words::Source::Oci
    ) {
        dep.current
            .split_once('-')
            .map(|(_, v)| format!("-{}", slug(v)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    format!("{major}.x{variant}")
}

/// The batch branch: the approved targets of every batched `items`, applied to
/// the current extraction. Targets the base already satisfies are complete,
/// and an item left with no change leaves the batch.
pub fn batch_plan(
    repo: &Repository,
    planning: &Planning<'_>,
    items: Vec<crate::batch::Item>,
    allow_pending: bool,
    since: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Plan>, PlanError> {
    let evaluator = &planning.evaluator;
    let config = evaluator.config();
    let dependencies = planning.dependencies;
    let snapshot = planning.snapshot;
    let targets: Vec<Change> = items.iter().flat_map(|i| i.targets.clone()).collect();
    let mut pending = Vec::new();
    for target in &targets {
        let candidates: Vec<&Dependency> = dependencies
            .iter()
            .copied()
            .filter(|d| {
                target.touches(
                    &d.file,
                    d.source,
                    &d.package,
                    d.registry.as_ref().map(Registry::recorded),
                )
            })
            .collect();
        let current = |d: &Dependency| with_digest(&d.current, d.digest.as_deref());
        // A target names its file once, but the file can declare the dependency
        // several times, such as one action in many jobs; every declaration
        // the PR moved moves in the batch too.
        let matching: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|d| current(d) == target.current)
            .collect();
        // When the file moved on since the PR, the batch can still tell which
        // declaration to move only when every candidate holds one value: a
        // single declaration, or the copies of one (a Pkl release URI writes
        // its version twice, and moving one copy would leave a URI naming no
        // release). Declarations that disagree are left alone rather than
        // guessed at, and the target leaves the batch.
        let deps = if !matching.is_empty() {
            matching
        } else if candidates
            .windows(2)
            .all(|pair| current(pair[0]) == current(pair[1]))
        {
            candidates
        } else {
            Vec::new()
        };
        for dep in deps {
            if pending.iter().any(
                |(held, ..): &(
                    &Dependency,
                    Update,
                    &[patchula_report::Advisory],
                    Option<&str>,
                )| { std::ptr::eq(*held, dep) },
            ) {
                continue;
            }
            // A lockfile-only target is complete once the lock holds its version.
            let applied = if target.lock_only() {
                target.version.as_deref().is_none_or(|v| {
                    dep.resolved
                        .as_deref()
                        .is_some_and(|locked| contract::same_release(locked, v))
                })
            } else {
                target.value.as_deref().is_none_or(|v| v == dep.current)
                    && target.digest == dep.digest
            };
            if applied || superseded(dep, target) {
                continue;
            }
            // The marker kept the target but not what made it a security
            // fix: the reported update that proposed it hands over its
            // fixes and cooldown, so the Cargo job runs under
            // `security.apply`'s wait and reaches `allow` inside a window,
            // and its dependency's advisory records list the fix in the
            // batch's body like a first-planned change's.
            let proposed = repo
                .package_files
                .iter()
                .filter(|file| file.path == target.file)
                .flat_map(|file| &file.dependencies)
                .filter(|reported| reported.package == dep.package)
                .find_map(|reported| {
                    reported
                        .updates
                        .iter()
                        .find(|proposed| target.same_target(proposed))
                        .map(|proposed| (reported, proposed))
                });
            let cooldown = proposed.and_then(|(_, proposed)| proposed.cooldown.clone());
            let fixes = proposed.map_or_else(Vec::new, |(_, proposed)| proposed.fixes.clone());
            let advisories = proposed.map_or(&[][..], |(reported, _)| {
                reported
                    .metadata
                    .as_ref()
                    .map_or(&[][..], |m| m.advisories.as_slice())
            });
            // The package is deprecated whatever target the marker kept.
            let deprecated = repo
                .package_files
                .iter()
                .filter(|file| file.path == target.file)
                .flat_map(|file| &file.dependencies)
                .filter(|reported| reported.package == dep.package)
                .find_map(|reported| reported.metadata.as_ref()?.deprecated.as_deref());
            pending.push((
                dep,
                Update {
                    new_value: target.value.clone(),
                    new_version: target.version.clone(),
                    new_digest: target.digest.clone(),
                    update_type: target.kind,
                    group: None,
                    policy: None,
                    release_age: None,
                    fixes,
                    image: target.image.clone(),
                    cooldown,
                },
                advisories,
                deprecated,
            ));
        }
    }
    // An inherited reference moves only through its root entry: when the
    // entry's target left the batch, such as for declarations that now
    // disagree in the root file, the reference leaves with it.
    let deps: Vec<&Dependency> = pending.iter().map(|(dep, ..)| *dep).collect();
    pending.retain(|(dep, ..)| {
        !matches!(dep.form, EditForm::Inherited { .. }) || rides_its_root(dep, deps.iter().copied())
    });
    if pending.is_empty() {
        return Ok(None);
    }
    let planned: Vec<_> = pending
        .iter()
        .map(|(dep, update, advisories, deprecated)| Item {
            dep,
            update,
            current_version: None,
            advisories,
            via: &[],
            deprecated: *deprecated,
        })
        .collect();
    let branch = branch_name(&config.prs.branch, crate::batch::LABEL)?;
    let mut plan = build(
        repo,
        config,
        evaluator,
        snapshot,
        allow_pending,
        since,
        now,
        "[\"batch\"]",
        branch,
        &planned,
        Kind::Batch(items),
    )?;
    // A reviewed target the run's catalog lists as yanked or deprecated is
    // not written, whether the catalog was read now or served from a stored
    // view: the batch waits until the item leaves it.
    if let Some(reason) = rejected_target(repo, &plan.changes) {
        plan.hold(Hold::Blocked(reason));
    }
    // An item whose targets produced no change — all applied or superseded —
    // leaves the batch.
    if let Kind::Batch(items) = &mut plan.kind {
        let changes = &plan.changes;
        items.retain(|i| {
            i.targets.iter().any(|t| {
                changes.iter().any(|c| {
                    c.touches(
                        &t.file,
                        t.source,
                        &t.package,
                        t.registry.as_ref().map(Registry::recorded),
                    )
                })
            })
        });
    }
    Ok(Some(plan))
}

/// Why one of `changes` names a release the report row lists as yanked or
/// deprecated for its dependency, if one does.
fn rejected_target(repo: &Repository, changes: &[Change]) -> Option<String> {
    changes.iter().find_map(|change| {
        let version = change.version.as_deref()?;
        repo.package_files
            .iter()
            .flat_map(|file| file.dependencies.iter().map(move |dep| (file, dep)))
            .filter(|(file, dep)| {
                dep.metadata.as_ref().is_some_and(|metadata| {
                    change.touches(
                        &file.path,
                        metadata.source,
                        &dep.package,
                        dep.registry.as_deref(),
                    )
                })
            })
            .flat_map(|(_, dep)| dep.metadata.iter())
            .flat_map(|metadata| metadata.lookup.iter())
            .flat_map(|lookup| &lookup.rejected)
            .find(|rejected| rejected.version == version)
            .map(|rejected| format!("{} {version} is {}", change.package, rejected.reason))
    })
}

#[cfg(test)]
mod frozen_bytes {
    //! The bytes `registry` and `package` persist as: the declaration key,
    //! the branch name, the branch identity and the serialized `Change`.
    //! Every registry form (public, URL, ambiguous, unusable) against every
    //! package encoding (plain, `registry|name`, helm `repo|name`, gradle
    //! plugin portal) must keep producing them.
    use super::*;
    use patchula_manager::{Dependency, EditForm, Location, Syntax};
    use patchula_words::{DependencyKind, Manager, Scheme};

    fn dep(registry: Option<&str>, package: &str) -> Dependency {
        Dependency {
            cooldown: None,
            manager: Manager::Npm,
            file: "package.json".into(),
            location: Location {
                start: 0,
                end: 0,
                line: 1,
                column: 1,
                pointer: "/dependencies/lodash".into(),
            },
            form: EditForm::Scalar(Syntax::Json),
            name: "lodash".into(),
            package: package.into(),
            kind: DependencyKind::Production,
            current: "1.0.0".into(),
            resolved: None,
            digest: None,
            source: Source::Npm,
            scheme: Scheme::Semver,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: registry.map(Registry::from_recorded),
        }
    }

    fn reported(dep: &Dependency) -> patchula_report::Dependency {
        patchula_report::Dependency {
            manager: dep.manager,
            name: dep.name.clone(),
            occurrence: None,
            package: dep.package.clone(),
            registry: dep.registry.as_ref().map(|r| r.recorded().to_owned()),
            current: patchula_report::Current {
                value: None,
                version: None,
                digest: None,
            },
            updates: vec![],
            metadata: None,
        }
    }

    fn update() -> Update {
        Update {
            cooldown: None,
            new_value: Some("1.2.0".into()),
            new_version: Some("1.2.0".into()),
            new_digest: None,
            update_type: UpdateKind::Minor,
            group: None,
            policy: None,
            release_age: None,
            fixes: vec![],
            image: None,
        }
    }

    fn change(dep: &Dependency) -> Change {
        Change {
            source: dep.source,
            package: dep.package.clone(),
            registry: dep.registry.clone(),
            file: dep.file.clone(),
            current: dep.current.clone(),
            current_version: None,
            value: Some("1.2.0".into()),
            version: Some("1.2.0".into()),
            digest: None,
            kind: UpdateKind::Minor,
            merge: false,
            labels: Vec::new(),
            release_notes: true,
            body_notes: Vec::new(),
            advisories: Vec::new(),
            image: None,
            via: Vec::new(),
            deprecated: None,
        }
    }

    #[test]
    fn registry_and_package_bytes_are_frozen() {
        // (registry, package, key, package slug, registry slug, identity, change)
        type Case = (
            Option<&'static str>,
            &'static str,
            &'static str,
            &'static str,
            Option<&'static str>,
            &'static str,
            &'static str,
        );
        let cases: [Case; 16] = [
            (
                None,
                "lodash",
                "cb360af58a71732d87bd6bbacf80b9294db02dffe0914bd10fe4536f5dc7083c",
                "lodash",
                None,
                r#"["dependency","npm","lodash","1.x"]"#,
                r#"{"source":"npm","package":"lodash","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                None,
                "https://npm.acme.dev|lodash",
                "8d6356b6f28e614a95be109042e4b1b478a83dcfbb7f84ff93a926cf1878c719",
                "lodash",
                None,
                r#"["dependency","npm","https://npm.acme.dev|lodash","1.x"]"#,
                r#"{"source":"npm","package":"https://npm.acme.dev|lodash","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                None,
                "https://charts.acme.dev|mychart",
                "49fa9d2169120fb496ba3ea0e797093271a26aac3e41d8200e99617dd32dcfa2",
                "mychart",
                None,
                r#"["dependency","npm","https://charts.acme.dev|mychart","1.x"]"#,
                r#"{"source":"npm","package":"https://charts.acme.dev|mychart","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                None,
                "https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin",
                "680ad27edf7ed85317291f1d740e82fccfff3b66e75bd79fc9c124d0b1f956db",
                "com-acme-plugin-com-acme-plugin-gradle-plugin",
                None,
                r#"["dependency","npm","https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","1.x"]"#,
                r#"{"source":"npm","package":"https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("https://npm.acme.dev"),
                "lodash",
                "f0fa3fd0c5da69b981a696a6c79707a309bc9999fba1c52499d321d1834cbc12",
                "lodash",
                Some("npm-acme-dev"),
                r#"["dependency","npm","lodash","1.x","https://npm.acme.dev"]"#,
                r#"{"source":"npm","package":"lodash","registry":"https://npm.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("https://npm.acme.dev"),
                "https://npm.acme.dev|lodash",
                "3ff51b432f6b25c649b96f1be7b22989d57f4fb259625e7c681d76983a080e89",
                "lodash",
                Some("npm-acme-dev"),
                r#"["dependency","npm","https://npm.acme.dev|lodash","1.x","https://npm.acme.dev"]"#,
                r#"{"source":"npm","package":"https://npm.acme.dev|lodash","registry":"https://npm.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("https://npm.acme.dev"),
                "https://charts.acme.dev|mychart",
                "666ab325667a8ac68dce0957db9ed066153b09bf2806d27a5e00c79bd7a804ae",
                "mychart",
                Some("npm-acme-dev"),
                r#"["dependency","npm","https://charts.acme.dev|mychart","1.x","https://npm.acme.dev"]"#,
                r#"{"source":"npm","package":"https://charts.acme.dev|mychart","registry":"https://npm.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("https://npm.acme.dev"),
                "https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin",
                "46b451c1faef05470af7738835138b8eb7319962501d00168f60953aea17a881",
                "com-acme-plugin-com-acme-plugin-gradle-plugin",
                Some("npm-acme-dev"),
                r#"["dependency","npm","https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","1.x","https://npm.acme.dev"]"#,
                r#"{"source":"npm","package":"https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","registry":"https://npm.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("ambiguous: https://a.acme.dev, https://b.acme.dev"),
                "lodash",
                "cdef217c26da17014b8f4d13fffb4a50a6c587a96087642255322ff2adf28a6c",
                "lodash",
                Some("ambiguous-https-a-acme-dev-https-b-acme-dev"),
                r#"["dependency","npm","lodash","1.x","ambiguous: https://a.acme.dev, https://b.acme.dev"]"#,
                r#"{"source":"npm","package":"lodash","registry":"ambiguous: https://a.acme.dev, https://b.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("ambiguous: https://a.acme.dev, https://b.acme.dev"),
                "https://npm.acme.dev|lodash",
                "a56161de2f4d43d7851010b0c498df1ae0396d38984fec6c4d080967ae6838e3",
                "lodash",
                Some("ambiguous-https-a-acme-dev-https-b-acme-dev"),
                r#"["dependency","npm","https://npm.acme.dev|lodash","1.x","ambiguous: https://a.acme.dev, https://b.acme.dev"]"#,
                r#"{"source":"npm","package":"https://npm.acme.dev|lodash","registry":"ambiguous: https://a.acme.dev, https://b.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("ambiguous: https://a.acme.dev, https://b.acme.dev"),
                "https://charts.acme.dev|mychart",
                "cf820a0cda4a8d54de429fb9a1f98bbde2438b835c3cca7809ab665450636bf1",
                "mychart",
                Some("ambiguous-https-a-acme-dev-https-b-acme-dev"),
                r#"["dependency","npm","https://charts.acme.dev|mychart","1.x","ambiguous: https://a.acme.dev, https://b.acme.dev"]"#,
                r#"{"source":"npm","package":"https://charts.acme.dev|mychart","registry":"ambiguous: https://a.acme.dev, https://b.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("ambiguous: https://a.acme.dev, https://b.acme.dev"),
                "https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin",
                "23257b357d833adf409a1c5d8969bf9ae9089b7cc0a7ba9f83cf66282dfe22ed",
                "com-acme-plugin-com-acme-plugin-gradle-plugin",
                Some("ambiguous-https-a-acme-dev-https-b-acme-dev"),
                r#"["dependency","npm","https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","1.x","ambiguous: https://a.acme.dev, https://b.acme.dev"]"#,
                r#"{"source":"npm","package":"https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","registry":"ambiguous: https://a.acme.dev, https://b.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("${NPM_REGISTRY}"),
                "lodash",
                "be5cd094f73b6dfaf788210d52e1bb5f1e1fc9b704f30a4008493ed87f9cf0bc",
                "lodash",
                Some("npm-registry"),
                r#"["dependency","npm","lodash","1.x","${NPM_REGISTRY}"]"#,
                r#"{"source":"npm","package":"lodash","registry":"${NPM_REGISTRY}","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("${NPM_REGISTRY}"),
                "https://npm.acme.dev|lodash",
                "1c1f215e654d25b5ece6aeafda33961545c52f69865ecc790d82a3d947bd7d69",
                "lodash",
                Some("npm-registry"),
                r#"["dependency","npm","https://npm.acme.dev|lodash","1.x","${NPM_REGISTRY}"]"#,
                r#"{"source":"npm","package":"https://npm.acme.dev|lodash","registry":"${NPM_REGISTRY}","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("${NPM_REGISTRY}"),
                "https://charts.acme.dev|mychart",
                "6f8f98d2cd57d3ac4d6bb413c1cc1c5a84da91fa1883af5357cd9587306bbc6d",
                "mychart",
                Some("npm-registry"),
                r#"["dependency","npm","https://charts.acme.dev|mychart","1.x","${NPM_REGISTRY}"]"#,
                r#"{"source":"npm","package":"https://charts.acme.dev|mychart","registry":"${NPM_REGISTRY}","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
            (
                Some("${NPM_REGISTRY}"),
                "https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin",
                "9a612f63dd398354a60fcfbf85650bf92702e346c28b674559a6cb97bacd642d",
                "com-acme-plugin-com-acme-plugin-gradle-plugin",
                Some("npm-registry"),
                r#"["dependency","npm","https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","1.x","${NPM_REGISTRY}"]"#,
                r#"{"source":"npm","package":"https://plugins.gradle.org/m2|com.acme.plugin:com.acme.plugin.gradle.plugin","registry":"${NPM_REGISTRY}","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}"#,
            ),
        ];
        for (registry, package, key, pslug, rslug, identity, change_json) in cases {
            let dep = dep(registry, package);
            assert_eq!(
                dep.declaration().key(),
                key,
                "key for {registry:?} {package}"
            );
            // A registry package shares its slug with the public one, so its
            // branch carries the registry slug; a public one carries none.
            let mut names = BTreeSet::from([(dep.source, dep.package.clone(), None)]);
            names.insert((dep.source, dep.package.clone(), dep.registry.clone()));
            let names = PackageNames::from([(package_slug(&dep.package), names)]);
            let (identity_json, branch) =
                branch_identity(&dep, &reported(&dep), &update(), &[&dep], &names, None);
            let expected = match rslug {
                Some(rslug) => format!("{rslug}-{pslug}-1.x"),
                None => format!("{pslug}-1.x"),
            };
            assert_eq!(branch, expected, "branch for {registry:?} {package}");
            assert_eq!(
                identity_json.key(),
                identity,
                "identity for {registry:?} {package}"
            );
            assert_eq!(
                serde_json::to_string(&change(&dep)).unwrap(),
                change_json,
                "change for {registry:?} {package}"
            );
            if let Some(registry) = registry {
                let recorded = dep.registry.as_ref().unwrap().recorded();
                assert_eq!(recorded, registry, "recorded round-trip");
                assert_eq!(
                    Registry::from_recorded(recorded).recorded(),
                    recorded,
                    "serde round-trip"
                );
                let json = serde_json::to_string(&dep.registry).unwrap();
                assert_eq!(json, format!("\"{recorded}\""), "registry serde");
            }
        }
    }

    /// A plan's changes, the PR body rows and the `patchula-targets` marker
    /// order registries by the recorded string, not the enum's variant
    /// order. `None`, then
    /// `${NPM_REGISTRY}`, `ambiguous: …` and `https://…` is that order.
    #[test]
    fn mixed_registry_changes_keep_their_recorded_order() {
        use std::collections::BTreeSet;
        let registries: [Option<&str>; 4] = [
            None,
            Some("${NPM_REGISTRY}"),
            Some("ambiguous: https://a.acme.dev, https://b.acme.dev"),
            Some("https://npm.acme.dev"),
        ];
        let changes: BTreeSet<Change> = registries
            .iter()
            .map(|registry| change(&dep(*registry, "lodash")))
            .collect();
        let order: Vec<Option<String>> = changes
            .iter()
            .map(|c| c.registry.as_ref().map(|r| r.recorded().to_owned()))
            .collect();
        assert_eq!(
            order,
            vec![
                None,
                Some("${NPM_REGISTRY}".to_owned()),
                Some("ambiguous: https://a.acme.dev, https://b.acme.dev".to_owned()),
                Some("https://npm.acme.dev".to_owned()),
            ]
        );
        assert_eq!(
            serde_json::to_string(&changes).unwrap(),
            r#"[{"source":"npm","package":"lodash","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]},{"source":"npm","package":"lodash","registry":"${NPM_REGISTRY}","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]},{"source":"npm","package":"lodash","registry":"ambiguous: https://a.acme.dev, https://b.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]},{"source":"npm","package":"lodash","registry":"https://npm.acme.dev","file":"package.json","current":"1.0.0","current_version":null,"value":"1.2.0","version":"1.2.0","digest":null,"kind":"minor","merge":false,"labels":[],"release_notes":true,"body_notes":[]}]"#
        );
    }
}

#[cfg(test)]
mod fingerprint_bytes {
    //! The fingerprint recipes reach the `Patchula-Plan:` trailer and the
    //! write receipts, so the bytes each stage hashes are pinned.
    use super::*;

    #[test]
    fn built_and_generated_stages_hash_their_own_tuples() {
        let contents = BTreeMap::from([("package.json".to_owned(), "new".to_owned())]);
        let built = fingerprint(FingerprintStage::Built {
            contents: &contents,
            message: "chore: update fixture",
            lockfile_pending: false,
            lock_jobs: &[],
        });
        assert_eq!(
            built,
            "3153cdda200d582ce0b46c6394ad36430b088494005a55f13f487acc6d8f1015"
        );
        let generated = fingerprint(FingerprintStage::Generated {
            contents: &contents,
            deleted: &BTreeSet::from(["old.lock".to_owned()]),
            message: "chore: update fixture",
            binary: BTreeMap::new(),
            modes: &BTreeMap::new(),
        });
        assert_eq!(
            generated,
            "72d5ad8b8b7bc5c1bdee3e8a6066640f444bad0ce916624f6ec4db729761fb7a"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchula_manager::{EditForm, Location, Syntax};
    use patchula_words::{DependencyKind, Manager, Scheme};

    /// A restored plan owes no lockfile work, so a restored maintenance plan
    /// is ready and `record_refresh` counts it.
    #[test]
    fn a_restored_maintenance_plan_is_ready() {
        let mut plan = Plan::maintenance(
            BranchAction {
                repository: "o/r".into(),
                branch: "patchula/lock-file-maintenance".into(),
                base_commit: "base".into(),
                status: BranchStatus::Planned,
                reason: None,
                message: "chore(deps): lock file maintenance".into(),
                previous_commit: None,
                commit: None,
                verified: None,
                lockfile_pending: false,
                files: Vec::new(),
            },
            Vec::new(),
            "fingerprint".into(),
        );
        assert!(!plan.lockfiles_ready());
        let pr = crate::pull_requests::Tracked::from(
            serde_json::from_value::<patchula_github::model::PullRequest>(serde_json::json!({
                "number":1,"node_id":"N1","html_url":"https://github.com/o/r/pull/1",
                "title":"lock file maintenance","state":"open","body":"","labels":[],
                "user":{"login":"bot"},
                "head":{"ref":"patchula/lock-file-maintenance","sha":"c","repo":{"full_name":"o/r"}},
                "base":{"ref":"main","repo":{"full_name":"o/r"}}}),
            )
            .unwrap(),
        );
        plan.restored("c", "t", "fingerprint", Vec::new(), pr);
        assert!(plan.restored_pr().is_some());
        assert!(plan.lockfiles_ready());
    }

    fn dep() -> Dependency {
        Dependency {
            cooldown: None,
            manager: Manager::Npm,
            file: "package.json".into(),
            location: Location {
                start: 0,
                end: 1,
                line: 1,
                column: 1,
                pointer: String::new(),
            },
            form: EditForm::Scalar(Syntax::Json),
            name: "left-pad".into(),
            package: "left-pad".into(),
            kind: DependencyKind::Production,
            current: "1.0.0".into(),
            resolved: Some("1.0.0".into()),
            digest: None,
            source: Source::Npm,
            scheme: Scheme::Semver,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: None,
        }
    }

    fn reported() -> patchula_report::Dependency {
        patchula_report::Dependency {
            manager: Manager::Npm,
            name: "left-pad".into(),
            occurrence: None,
            package: "left-pad".into(),
            registry: None,
            current: patchula_report::Current {
                value: None,
                version: None,
                digest: None,
            },
            updates: vec![],
            metadata: None,
        }
    }

    fn update() -> Update {
        Update {
            cooldown: None,
            new_value: Some("1.2.0".into()),
            new_version: Some("1.2.0".into()),
            new_digest: None,
            update_type: UpdateKind::Minor,
            group: None,
            policy: None,
            release_age: None,
            fixes: vec![],
            image: None,
        }
    }

    /// A monorepo action's proposals compare by the version after their
    /// tag's prefix, so `deploy/v1.10.0` is newer than `deploy/v1.9.5`.
    #[test]
    fn monorepo_action_proposals_order_by_their_version() {
        let dep = Dependency {
            manager: Manager::GithubActions,
            form: EditForm::Scalar(Syntax::Yaml),
            name: "acme/shared".into(),
            package: "acme/shared".into(),
            kind: DependencyKind::Action,
            current: "v1.9.0".into(),
            resolved: Some("v1.9.0".into()),
            digest: Some("a".repeat(40)),
            source: Source::GithubTags,
            scheme: Scheme::Loose,
            subpath: Some("actions/deploy".into()),
            ..dep()
        };
        let to = |tag: &str| Update {
            new_version: Some(tag.into()),
            ..update()
        };
        assert_eq!(
            proposal_order(&dep, &to("deploy/v1.10.0"), &to("deploy/v1.9.5")),
            std::cmp::Ordering::Greater
        );
    }

    /// A package looked up in its own registry is a different branch than
    /// the public package of the same name, named for that registry.
    #[test]
    fn a_registry_package_gets_its_own_identity_and_branch_prefix() {
        let mut dep = dep();
        dep.registry = Some(Registry::Named("https://npm.acme.dev".into()));
        let names: PackageNames = BTreeMap::from([(
            package_slug(&dep.package),
            BTreeSet::from([
                (Source::Npm, "left-pad".into(), dep.registry.clone()),
                (Source::Npm, "left-pad".into(), None),
            ]),
        )]);
        let (identity, branch) =
            branch_identity(&dep, &reported(), &update(), &[&dep], &names, None);
        assert!(identity.key().contains("npm.acme.dev"), "{identity:?}");
        assert!(branch.starts_with("npm-acme-dev-"), "{branch}");

        dep.registry = None;
        let names: PackageNames = BTreeMap::from([(
            package_slug(&dep.package),
            BTreeSet::from([(Source::Npm, "left-pad".into(), None)]),
        )]);
        let (_, plain) = branch_identity(&dep, &reported(), &update(), &[&dep], &names, None);
        assert!(plain.starts_with("left-pad-"), "{plain}");
    }

    /// A mise tool's options are passed to mise but kept out of its branch
    /// name, unless the same tool with other options would share that name.
    #[test]
    fn a_mise_tool_branch_is_named_without_its_options() {
        let tool = |package: &str| {
            let mut dep = dep();
            dep.manager = Manager::Mise;
            dep.source = Source::Mise;
            dep.file = "mise.toml".into();
            dep.name = patchula_mise::split(package).0.into();
            dep.package = package.into();
            dep
        };
        let linux = tool("forgejo:org/tool[api_url=https://codeberg.org/api/v1,os=linux]");
        let names = |deps: &[&Dependency]| -> PackageNames {
            let mut names = PackageNames::new();
            for dep in deps {
                names
                    .entry(package_slug(dep.bare_package()))
                    .or_default()
                    .insert((
                        dep.source,
                        dep.branch_package().into(),
                        dep.registry.clone(),
                    ));
            }
            names
        };
        let (identity, branch) = branch_identity(
            &linux,
            &reported(),
            &update(),
            &[&linux],
            &names(&[&linux]),
            None,
        );
        assert_eq!(branch, "forgejo-org-tool-1.x");
        assert!(identity.key().contains("os=linux"), "{identity:?}");

        let macos = tool("forgejo:org/tool[os=macos]");
        let (_, apart) = branch_identity(
            &macos,
            &reported(),
            &update(),
            &[&linux, &macos],
            &names(&[&linux, &macos]),
            None,
        );
        assert_eq!(apart, "mise-forgejo-org-tool-os-macos-1.x");
    }

    /// The same tool in two files, once with options that only change how
    /// mise installs it, moves on one branch named after the tool.
    #[test]
    fn a_mise_tool_with_install_options_shares_the_plain_tools_branch() {
        let tool = |file: &str, package: &str| {
            let mut dep = dep();
            dep.manager = Manager::Mise;
            dep.source = Source::Mise;
            dep.file = file.into();
            dep.name = patchula_mise::split(package).0.into();
            dep.package = package.into();
            dep
        };
        let plain = tool("defaults.toml", "rust");
        let options = tool(
            "mise.toml",
            r#"rust[components="clippy,rustfmt",mr_boxington=true,profile="minimal"]"#,
        );
        let both = [&plain, &options];
        let mut names = PackageNames::new();
        for dep in both {
            names
                .entry(package_slug(dep.bare_package()))
                .or_default()
                .insert((
                    dep.source,
                    dep.branch_package().into(),
                    dep.registry.clone(),
                ));
        }
        let identity = |dep: &Dependency| {
            let (id, label) = branch_identity(dep, &reported(), &update(), &both, &names, None);
            (id.key(), label)
        };
        assert_eq!(identity(&plain), identity(&options));
        assert_eq!(identity(&options).1, "rust-1.x");
    }
}

#[cfg(test)]
mod planning;
#[cfg(feature = "testing")]
pub mod testing;
