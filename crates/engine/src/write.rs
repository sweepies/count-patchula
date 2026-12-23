//! The write path as named steps over one repository's plans, one
//! authoritative inventory and one shared reconciliation tail.
use super::{Engine, Result, Stage, Work, fail, stale};
use patchula_config::Config;
use patchula_manager::Dependency;
use patchula_report::{
    BranchAction, BranchStatus, PullRequestAction, PullRequestStatus, Repository, Scope, Status,
    Warning,
};
use patchula_update::dashboard::Controls;
use patchula_update::{
    Evidence, Hold, Inventory, Lifecycle, Listing, Plan, Planning, RestoreOutcome, Settlement,
};

/// One run's write context: what every repository's pipeline shares. All of
/// it is read-only or internally synchronised — the notes client's memoised
/// reads, the engine's governor-paced client and progress — so repositories
/// write side by side.
pub(super) struct Write<'a> {
    engine: &'a Engine,
    now: chrono::DateTime<chrono::Utc>,
    dry_run: bool,
    allow_lockfile_pending: bool,
    note_sources: patchula_notes::Client,
    /// Where the repositories' writes spent their time.
    pub(super) steps: patchula_http::Steps,
}

/// The branch and pull-request actions one repository's write produced.
/// They join the run's report after every repository has written, in the
/// report's sorted repository order, so a side-by-side write reports what a
/// sequential one would.
#[derive(Default)]
pub(super) struct Written {
    pub(super) branches: Vec<BranchAction>,
    pub(super) pull_requests: Vec<PullRequestAction>,
    /// The open PRs of his the write left, when what it holds names every
    /// one (`patchula_update::open`); `None` after a step failed.
    pub(super) open: Option<Vec<patchula_github::model::PullRequest>>,
    /// The dashboard issue the run created, edited or closed.
    pub(super) dashboard_written: Option<u64>,
    /// The branches whose pull request the Count merges itself once its
    /// checks pass.
    pub(super) merging: std::collections::BTreeSet<String>,
    /// Whether the run wrote a pull request body only to put up or change
    /// a tainted callout, which no `updated` action records.
    pub(super) marked_tainted: bool,
}

/// The branches of `plans` whose pull request the Count merges itself once
/// its checks pass.
fn merging(plans: &[Plan]) -> std::collections::BTreeSet<String> {
    plans
        .iter()
        .filter(|plan| patchula_update::pull_requests::merge_requested(plan))
        .map(|plan| plan.action().branch.clone())
        .collect()
}

/// A write step's failure, with the severity the report gives it declared
/// once per step. `Repo` fails the repository; `Stale` marks it stale for
/// the rerun that re-reads what changed; `Warning` leaves it complete.
/// Any of them ends the repository's write here — a step whose failure must
/// not end it carries the failure inside its result instead.
pub(super) enum StepFailure {
    Repo(String),
    Stale(String),
    Warning(String),
}

/// An update error's declared severity: a lost race with the repository is
/// stale — nothing was written against the changed state and a rerun
/// retries it — and anything else is the repository's failure.
impl From<patchula_update::Error> for StepFailure {
    fn from(error: patchula_update::Error) -> Self {
        match error {
            patchula_update::Error::Raced(reason) => Self::Stale(reason.into()),
            error => Self::Repo(error.to_string()),
        }
    }
}

/// Applies a step's declared severity.
pub(super) fn failed(repo: &mut Repository, failure: StepFailure) {
    match failure {
        StepFailure::Repo(reason) => fail(repo, reason),
        StepFailure::Stale(reason) => stale(repo, reason),
        StepFailure::Warning(reason) => repo.warnings.push(Warning::new(Scope::Run, reason)),
    }
}

/// The dashboard's outcome lands after whatever earlier failure the
/// caller checked first, so the first failure keeps its reason: its own
/// race — the issue changed under the run — marks the repository stale
/// for the rerun that re-reads it, and anything else fails it.
fn dashboard_failed(repo: &mut Repository, settlement: &Settlement) {
    if let Err(error) = &settlement.dashboard {
        match error {
            patchula_update::Error::Raced(reason) => stale(repo, *reason),
            error => fail(repo, format!("dependency dashboard: {error}")),
        }
    }
}

impl Engine {
    /// The engine's GitHub client. Clones share its write pacing, so a
    /// server's writes between runs, such as a re-check acknowledgement,
    /// count against the same budget as the runs' own.
    pub fn github(&self) -> &patchula_github::Client {
        &self.github
    }
}

impl Write<'_> {
    pub(super) fn new(
        engine: &Engine,
        now: chrono::DateTime<chrono::Utc>,
        dry_run: bool,
        allow_lockfile_pending: bool,
    ) -> Write<'_> {
        Write {
            engine,
            now,
            dry_run,
            allow_lockfile_pending,
            note_sources: patchula_notes::Client::new(engine.sources.clone()),
            steps: Default::default(),
        }
    }

    /// One repository's write: plan it, settle it from receipts or write it,
    /// then reconcile through the shared tail.
    pub(super) async fn repository(&self, work: &mut Work) -> Result<Written> {
        // The config stays on the work: the quiet sweep's `next_due` is
        // computed from it once the repository stayed complete.
        let Some(config) = work.config.clone() else {
            return Ok(Written::default());
        };
        if work.report.status != Status::Complete {
            return Ok(Written::default());
        }
        // Manifest-only testing can group updates differently. The saved
        // controls must still describe the normal, lockfile-aware branches.
        if self.allow_lockfile_pending {
            self.engine.save_lookup_controls(work).await?;
        }
        let mut written = Written::default();
        let mut controls = std::mem::take(&mut work.controls);
        let mut snapshot = std::mem::take(&mut work.snapshot);
        let inventory = work.inventory.take();
        work.observed = inventory
            .as_ref()
            .and_then(|inventory| super::sweep::Observed::of(inventory, &config.prs.branch));
        let dependencies: Vec<&Dependency> = work
            .dependencies
            .iter()
            .map(|dep| &dep.dependency)
            .collect();
        // The proposals' catalogs the lookup served from a stored view; the
        // ones a write carries are read again before it.
        let reused: Vec<Reused> = work
            .dependencies
            .iter()
            .filter_map(|dep| {
                let key = dep.needs.catalog_key.as_ref()?;
                let evaluated = work.reused.get(key)?.clone();
                Some(Reused {
                    file: dep.file.clone(),
                    source: dep.source,
                    package: dep.package.clone(),
                    registry: dep.registry.as_ref().map(|r| r.recorded().to_owned()),
                    key: key.clone(),
                    evaluated,
                })
            })
            .collect();
        let via = Engine::mise_repository(work);
        // Release notes look mise tools up as the repository's own lookups
        // did, with the same token and listing scope.
        let note_sources = self
            .note_sources
            .with_mise_repository(Engine::mise_repository(work));
        let repo = &mut work.report;
        // The one snapshot of what extraction and lookup left uncertain:
        // closure, cleanup and auto-merge all decide on it, and nothing
        // the write path warns about later changes it.
        let evidence = Evidence::of(repo);
        let since = self.engine.last_run(&repo.repository).await?;
        let planning = Planning {
            evaluator: work
                .evaluator
                .take()
                .expect("complete lookup prepared policy"),
            dependencies: &dependencies,
            snapshot: &snapshot,
        };
        let plans = patchula_update::plan(
            repo,
            &planning,
            self.allow_lockfile_pending,
            since,
            self.now,
        );
        if !self.allow_lockfile_pending {
            let index = plans
                .as_ref()
                .map(|plans| crate::control_index::ControlIndex::plans(plans, &dependencies));
            self.engine.save_controls(repo, index).await?;
        }
        let mut plans = match plans.map_err(|e| StepFailure::Repo(e.to_string())) {
            Ok(plans) => plans,
            Err(failure) => {
                failed(repo, failure);
                return Ok(written);
            }
        };
        // Every write needs the inventory read during lookup; a missing one
        // is a broken invariant, failed closed rather than assumed away.
        // `inventory` is `None` exactly on a dry run from here on.
        let inventory = if self.dry_run {
            None
        } else {
            match inventory.as_ref() {
                Some(inventory) => Some(inventory),
                None => {
                    fail(repo, "write inventory missing");
                    return Ok(written);
                }
            }
        };
        if let Err(failure) = self
            .maintenance(
                repo,
                work.tree.as_deref(),
                &planning,
                &mut plans,
                since,
                inventory,
            )
            .await?
        {
            failed(repo, failure);
            return Ok(written);
        }
        work.refresh_due = patchula_update::maintenance::next_refresh(&planning, self.now);
        // Where the full write path reads open pull requests and branches
        // from; the receipts path decides it, and a dry run never lists.
        let mut listing = Listing::Rest;
        if let Some(inventory) = inventory {
            if let Err(failure) = self
                .controls(repo, &planning, &mut plans, &mut controls, inventory, since)
                .await
            {
                failed(repo, failure);
                return Ok(written);
            }
            self.tooling(repo, &config, &snapshot, inventory, &mut plans);
            match self
                .restore(repo, &config, &mut plans, &controls, inventory, &evidence)
                .await
            {
                Ok(RestoreOutcome::Complete) => {
                    let settlement = self
                        .settle(repo, &config, inventory, &mut plans, None, &evidence)
                        .await;
                    if settlement.merge_actions.iter().any(|a| {
                        matches!(
                            a.status,
                            PullRequestStatus::Error | PullRequestStatus::Protected
                        )
                    }) {
                        fail(repo, "auto-merge failed or was protected; inspect actions");
                    }
                    dashboard_failed(repo, &settlement);
                    written.dashboard_written = settlement.dashboard_written;
                    // A raced auto-merge still makes the repository stale
                    // once failures have had their say: a rerun retries it.
                    if let Some(reason) = settlement
                        .merge_actions
                        .iter()
                        .find(|a| a.status == PullRequestStatus::Stale)
                        .and_then(|a| a.reason.clone())
                    {
                        stale(repo, reason);
                    }
                    written.pull_requests.extend(
                        plans
                            .iter()
                            .filter(|p| {
                                !settlement
                                    .merge_actions
                                    .iter()
                                    .any(|a| a.branch == p.action().branch)
                            })
                            .filter_map(|p| {
                                p.restored_pr().map(|tracked| {
                                    patchula_update::pull_requests::unchanged(
                                        &repo.repository,
                                        &p.action().branch,
                                        &tracked.pr,
                                    )
                                })
                            }),
                    );
                    written.pull_requests.extend(settlement.merge_actions);
                    written.open = Some(patchula_update::open::restored(
                        inventory,
                        &repo.repository,
                        &plans,
                    ));
                    written.merging = merging(&plans);
                    written
                        .branches
                        .extend(plans.into_iter().map(|p| p.into_action()));
                    return Ok(written);
                }
                Ok(RestoreOutcome::Partial(found)) => listing = found,
                Err(failure) => {
                    failed(repo, failure);
                    return Ok(written);
                }
            }
        }
        let mut lifecycle = if let Some(inventory) = inventory {
            match self
                .lifecycle(
                    repo, &config, &mut plans, &controls, inventory, listing, &evidence,
                )
                .await
            {
                Ok(state) => Some(state),
                Err(failure) => {
                    failed(repo, failure);
                    return Ok(written);
                }
            }
        } else {
            written.pull_requests.extend(
                plans
                    .iter()
                    .filter(|p| p.action().status == BranchStatus::Planned)
                    .map(|p| PullRequestAction {
                        repository: repo.repository.clone(),
                        branch: p.action().branch.clone(),
                        number: None,
                        url: None,
                        status: PullRequestStatus::Planned,
                        reason: Some(
                            "create or reconcile after authoritative live inventory".into(),
                        ),
                    }),
            );
            None
        };
        // A catalog read from a stored view could have changed since; the
        // catalogs of the versions about to be written are read live first.
        // When one differs from what the run evaluated, nothing derived from
        // it is written or settled: the repository is stale, its next run
        // reads those catalogs live, and the server runs it again at once.
        if inventory.is_some() && !reused.is_empty() {
            let changed =
                patchula_http::site::scope("recheck", self.recheck(&plans, &reused, via.as_ref()))
                    .await;
            if !changed.is_empty() {
                #[cfg(feature = "testing")]
                if !patchula_http::site::shadowed() {
                    RECHECK_CHANGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if let Err(error) = self
                    .engine
                    .remember_changed(&repo.repository, &changed)
                    .await
                {
                    repo.warnings.push(Warning::new(
                        Scope::Run,
                        format!("changed catalogs not remembered: {error}"),
                    ));
                }
                let names: Vec<&str> = changed.iter().map(|key| key.1.name.as_str()).collect();
                stale(
                    repo,
                    format!(
                        "the catalog of {} changed after the run read it",
                        names.join(", ")
                    ),
                );
                if let Some(state) = lifecycle.as_mut() {
                    written.pull_requests.append(&mut state.actions);
                    written.marked_tainted = state.marked_tainted();
                }
                return Ok(written);
            }
        }
        // The release-notes fetch fills the notes client's caches; the
        // bodies rendered later are unchanged. It runs beside lockfile
        // generation, cleanup and publication instead of behind them.
        let notes = lifecycle.as_ref().map(|state| {
            let ranges = state.note_ranges(&plans);
            let sources = note_sources.clone();
            tokio::spawn(async move { sources.prefetch_release_notes(&ranges).await })
        });
        if inventory.is_some() {
            // The rebuilds with a real wait say so on their PRs first. A run
            // that may stop with a banner up — killed, out of memory, timed
            // out, before `record_runs` — first forgets the sweep's stored
            // answer, so the sweep never skips over that banner; a run that
            // completes records a fresh one. A run that cannot forget it
            // shows no banner.
            if let Some(state) = lifecycle.as_mut()
                && state.may_leave_banners(&plans)
            {
                match self.engine.clear_quiet(&repo.repository).await {
                    Ok(()) => {
                        let _step = self.steps.start("banner");
                        patchula_http::site::scope(
                            "banner",
                            state.announce(&self.engine.github, &plans),
                        )
                        .await
                    }
                    Err(error) => repo.warnings.push(Warning::new(
                        Scope::Run,
                        format!("quiet run cache: {error}; no rebasing banner shown"),
                    )),
                }
            }
            self.lockfiles(repo, &mut plans, &mut snapshot, &config)
                .await;
        }
        // Cleanup decides each branch on the lifecycle's evidence, the one
        // obsolete closure used.
        let cleanup = match (lifecycle.as_ref(), inventory) {
            (Some(state), Some(inventory)) if state.may_clean_up() => {
                self.cleanup(repo, &plans, inventory, listing, &|branch| {
                    state.certain_branch(branch)
                })
                .await
            }
            _ => Ok(Vec::new()),
        };
        match cleanup {
            Ok(actions) => written.branches.extend(actions),
            Err(failure) => {
                // A dropped prefetch task would finish whenever the runtime
                // reached it; wait so the reads it made are always the same.
                if let Some(notes) = notes {
                    let _ = notes.await;
                }
                failed(repo, failure);
                // Nothing is rebuilt now: the banners come down, the ticks
                // stay for the next run.
                if let Some(state) = lifecycle.as_mut()
                    && let Err(error) = state.withdraw(&self.engine.github).await
                {
                    repo.warnings.push(Warning::new(
                        Scope::Run,
                        format!("rebasing banner not taken down: {error}"),
                    ));
                }
                return Ok(written);
            }
        }
        if let Some(inventory) = inventory {
            self.engine.progress.stage(Stage::Writing, plans.len());
            self.publish(&mut plans, &snapshot, repo, &config, inventory)
                .await;
        }
        if let Some(inventory) = inventory
            && let Some(state) = lifecycle.as_mut()
        {
            if let Some(notes) = notes {
                let _step = self.steps.start("notes");
                let _ = notes.await;
            }
            let publishing = self.steps.start("pull-requests");
            patchula_http::site::scope(
                "pr-publish",
                state.publish_with_sources(&self.engine.github, &note_sources, &mut plans),
            )
            .await;
            drop(publishing);
            let settlement = self
                .settle(
                    repo,
                    &config,
                    inventory,
                    &mut plans,
                    Some(&mut *state),
                    &evidence,
                )
                .await;
            dashboard_failed(repo, &settlement);
            written.dashboard_written = settlement.dashboard_written;
            // A box left ticked or a banner left up must not be hidden by a
            // quiet-run answer: failing the repository records none, and
            // the server retries it.
            if let Err(error) = &settlement.acknowledged {
                fail(
                    repo,
                    format!("PR checkbox or banner acknowledgement: {error}"),
                );
            }
            if state.actions.iter().any(|a| {
                matches!(
                    a.status,
                    PullRequestStatus::Error | PullRequestStatus::Protected
                )
            }) {
                fail(
                    repo,
                    "one or more pull request actions failed or were protected; inspect actions",
                );
            }
            written.pull_requests.append(&mut state.actions);
            written.marked_tainted = state.marked_tainted();
            written.open = patchula_update::open::written(state, inventory);
        }
        // A `prs.perHour` hold lifts as the PRs its count covered leave
        // the hour window — the oldest counted `created_at`, or the run's
        // own time when the listing counted none — so a quiet sweep's
        // `next_due` holds the answer until then at the latest.
        if let Some(state) = &lifecycle
            && plans.iter().any(|plan| plan.held(&Hold::PerHour))
        {
            work.per_hour_due =
                Some(state.per_hour_oldest.unwrap_or(self.now) + chrono::Duration::hours(1));
        }
        for plan in &plans {
            if matches!(
                plan.action().status,
                BranchStatus::Error | BranchStatus::Protected
            ) {
                fail(
                    repo,
                    "one or more branch actions failed or were protected; inspect actions",
                );
            }
        }
        // Failures and protections have had their say; any action that lost a
        // race with the repository still makes it stale for the rerun, and
        // the first such action names what changed. `stale` itself never
        // overrides a failure.
        let stale_reason = plans
            .iter()
            .find(|p| p.action().status == BranchStatus::Stale)
            .and_then(|p| p.action().reason.clone())
            .or_else(|| {
                written
                    .pull_requests
                    .iter()
                    .find(|a| a.status == PullRequestStatus::Stale)
                    .and_then(|a| a.reason.clone())
            });
        if let Some(reason) = stale_reason {
            stale(repo, reason);
        }
        written.merging = merging(&plans);
        written
            .branches
            .extend(plans.into_iter().map(|p| p.into_action()));
        Ok(written)
    }

    /// Reads live the catalog of every version a plan about to be written
    /// carries (a proposal or an approved batch target), where the lookup
    /// served that catalog from a stored view, and returns the ones that
    /// differ from the catalog the run evaluated. Only planned writes are
    /// checked: an unchanged PR settled from its receipt, or a held plan,
    /// sends nothing. The fresh views are stored when they can be; the
    /// comparison reads what was fetched either way. A catalog that cannot
    /// be read again, or only from a registry's quota fallback, counts as
    /// unchanged.
    async fn recheck(
        &self,
        plans: &[Plan],
        reused: &[Reused],
        via: Option<&patchula_datasource::MiseRepository>,
    ) -> std::collections::BTreeSet<super::LookupKey> {
        let _step = self.steps.start("recheck");
        let mut evaluated = std::collections::BTreeMap::new();
        for plan in plans {
            if plan.action().status != BranchStatus::Planned || plan.restored_pr().is_some() {
                continue;
            }
            for change in plan.changes() {
                if change.version.is_none() {
                    continue;
                }
                for entry in reused.iter().filter(|entry| {
                    change.touches(
                        &entry.file,
                        entry.source,
                        &entry.package,
                        entry.registry.as_deref(),
                    )
                }) {
                    if let Some(hash) = entry.evaluated.hash() {
                        evaluated.insert(entry.key.clone(), hash);
                    }
                }
            }
        }
        let mut changed = std::collections::BTreeSet::new();
        if evaluated.is_empty() {
            return changed;
        }
        let keys: std::collections::BTreeSet<super::LookupKey> =
            evaluated.keys().cloned().collect();
        let mut candidates = super::CatalogCandidates::new();
        for key in &keys {
            if let Ok(Some(view)) = self.engine.stored_view(key).await {
                candidates.insert(key.clone(), view.candidates().clone());
            }
        }
        let vias: super::MiseVias = keys
            .iter()
            .filter(|key| key.2 != patchula_datasource::MiseAccess::Run)
            .filter_map(|key| Some((key.clone(), via?.clone())))
            .collect();
        #[cfg(feature = "testing")]
        if !patchula_http::site::shadowed() {
            RECHECKED.fetch_add(keys.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let (mut fetched, sends) = self
            .engine
            .catalogs(
                keys,
                &self.engine.sources.revalidating(),
                &vias,
                &candidates,
            )
            .await;
        // Storing the fresh views is best effort; the comparison below
        // reads what was fetched either way.
        if let Err(error) = self
            .engine
            .store_views(&mut fetched, sends, &candidates, self.now, false)
            .await
        {
            tracing::warn!(target: "patchula_engine", %error, "catalogs read again before a write were not stored");
        }
        for (key, result) in &fetched {
            // Only a catalog read fresh counts: a registry quota fallback is
            // an older snapshot, which says nothing about what changed since.
            let Ok(fresh) = result else {
                continue;
            };
            if !self.engine.read_fresh(key).await {
                continue;
            }
            let content = patchula_manager::hash_json(fresh).ok();
            if content.as_deref() != evaluated.get(key).copied() {
                changed.insert(key.clone());
            }
        }
        changed
    }

    /// The run's schedule turn for every repository that stayed complete,
    /// including ones settled from their write receipts, and every
    /// repository's stored answer for the sweep.
    pub(super) async fn record_runs(&self, work: &mut [Work]) {
        if self.dry_run {
            return;
        }
        for work in work.iter_mut() {
            if work.report.status == Status::Complete
                && work.forced_read
                && let Err(error) = self.engine.forget_changed(&work.report.repository).await
            {
                failed(
                    &mut work.report,
                    StepFailure::Warning(format!("changed catalogs cache: {error}")),
                );
            }
            if work.report.status == Status::Complete
                && let Err(error) = self
                    .engine
                    .record_run(&work.report.repository, self.now)
                    .await
            {
                failed(
                    &mut work.report,
                    StepFailure::Warning(format!("last run cache: {error}")),
                );
            }
            // The stored answer a later sweep may skip the repository
            // with: a complete run's, or that it has no config. A run that
            // did not complete — one that left a banner up among them —
            // removes it, so the next sweep runs it in full; a failure to
            // store or remove it is only a warning.
            if let Err(error) = self.engine.record_quiet(work, self.now).await {
                failed(
                    &mut work.report,
                    StepFailure::Warning(format!("quiet run cache: {error}")),
                );
            }
        }
    }

    /// The plans that refresh and create lockfiles, when the repository has
    /// work for them. A planning failure
    /// comes from this repository's config and fails only the repository
    /// (`Err`); a cache failure fails the run (the outer `Err`).
    async fn maintenance(
        &self,
        repo: &Repository,
        tree: Option<&str>,
        planning: &Planning<'_>,
        plans: &mut Vec<Plan>,
        since: Option<chrono::DateTime<chrono::Utc>>,
        inventory: Option<&Inventory>,
    ) -> Result<std::result::Result<(), StepFailure>> {
        use patchula_update::maintenance::{
            LastCreation, LastRefresh, creation, maintenance, refresh_scope,
        };
        let scope = refresh_scope(&repo.repository);
        let last = self.engine.cache.state::<LastRefresh>(&scope).await?;
        let created = self.engine.cache.state::<LastCreation>(&scope).await?;
        let open: std::collections::BTreeSet<String> = inventory
            .map(|inventory| inventory.pull_requests(&repo.repository))
            .unwrap_or_default()
            .into_iter()
            .map(|pr| pr.pr.head.branch)
            .collect();
        let mut planned = Vec::new();
        for plan in [
            maintenance(repo, planning, since, self.now, last.as_ref(), &open),
            creation(repo, planning, since, self.now, created.as_ref(), &open),
        ] {
            match plan {
                Ok(plan) => planned.extend(plan),
                Err(error) => return Ok(Err(StepFailure::Repo(error.to_string()))),
            }
        }
        for plan in planned
            .iter_mut()
            .filter(|plan| !plan.retry() && open.contains(&plan.action().branch))
        {
            let Some(tree) = tree else { break };
            // The listing extraction read, which the cache answers again.
            // The snapshot names only the files extraction reads, and many
            // lockfiles are not among them.
            match self.engine.github.tree(&repo.repository, tree).await {
                Ok(entries) => plan.read_base(
                    entries
                        .into_iter()
                        .filter(|entry| entry.kind == "blob")
                        .map(|entry| (entry.path, entry.sha))
                        .collect(),
                ),
                Err(error) => return Ok(Err(StepFailure::Repo(error.to_string()))),
            }
        }
        plans.extend(planned);
        Ok(Ok(()))
    }

    /// Dashboard controls onto the plans, then the batch PR over the
    /// inventory's open owned pull requests.
    async fn controls(
        &self,
        repo: &Repository,
        planning: &Planning<'_>,
        plans: &mut Vec<Plan>,
        controls: &mut Controls,
        inventory: &Inventory,
        since: Option<chrono::DateTime<chrono::Utc>>,
    ) -> std::result::Result<(), StepFailure> {
        let _step = self.steps.start("controls");
        controls.apply(plans, planning.dependencies);
        let batched = patchula_http::site::scope(
            "batch",
            patchula_update::batch::apply(
                &self.engine.github,
                plans,
                repo,
                planning,
                inventory,
                &controls.batch,
                self.allow_lockfile_pending,
                since,
                self.now,
            ),
        )
        .await;
        match batched {
            Ok(batched) => {
                controls.batched = batched;
                Ok(())
            }
            Err(error) => Err(StepFailure::Repo(error.to_string())),
        }
    }

    /// Tooling-analysis warnings onto the plans and the report.
    fn tooling(
        &self,
        repo: &mut Repository,
        config: &Config,
        snapshot: &patchula_update::Snapshot,
        inventory: &Inventory,
        plans: &mut [Plan],
    ) {
        let branch = repo.default_branch.clone().expect("configured branch");
        let evidence = patchula_update::tooling::Evidence::read(snapshot, &branch, inventory);
        repo.tooling = patchula_update::tooling::apply(&evidence, config, &branch, plans);
    }

    /// Settle what verified receipts already prove.
    async fn restore(
        &self,
        repo: &Repository,
        config: &Config,
        plans: &mut [Plan],
        controls: &Controls,
        inventory: &Inventory,
        evidence: &Evidence,
    ) -> std::result::Result<RestoreOutcome, StepFailure> {
        let _step = self.steps.start("restore");
        patchula_update::restore_inventory(
            &self.engine.cache,
            repo,
            config,
            plans,
            controls,
            self.engine.recheck,
            self.engine.advertised_server.as_deref(),
            inventory,
            evidence,
        )
        .await
        .map_err(StepFailure::from)
    }

    /// The lifecycle view for a full write: every open pull request, from
    /// the inventory or the REST listing as `listing` says, and the closed
    /// ones admission asks about, prepared against the plans.
    #[allow(clippy::too_many_arguments)]
    async fn lifecycle(
        &self,
        repo: &Repository,
        config: &Config,
        plans: &mut [Plan],
        controls: &Controls,
        inventory: &Inventory,
        listing: Listing,
        evidence: &Evidence,
    ) -> std::result::Result<Lifecycle, StepFailure> {
        let _step = self.steps.start("lifecycle");
        let mut state = patchula_http::site::scope(
            "lifecycle",
            Lifecycle::prepare_with_controls(
                &self.engine.github,
                repo,
                plans,
                config,
                self.now,
                self.engine.recheck,
                controls,
                inventory,
                listing,
                evidence,
            ),
        )
        .await
        .map_err(StepFailure::from)?;
        state.set_advertised_server(self.engine.advertised_server.clone());
        state.set_merge_settings(inventory.merge_settings.clone());
        Ok(state)
    }

    /// Generate lockfiles for the plans that need them. What a run warns it
    /// could not enforce joins the repository's report warnings.
    async fn lockfiles(
        &self,
        repo: &mut Repository,
        plans: &mut [Plan],
        snapshot: &mut patchula_update::Snapshot,
        config: &Config,
    ) {
        let _step = self.steps.start("lockfiles");
        if let Some(runner) = &self.engine.lockfiles {
            self.engine.progress.stage(Stage::Lockfiles, plans.len());
            let generator = Generator {
                runner,
                sources: &self.engine.sources,
                now: self.now,
            };
            let warnings = patchula_update::lock_all(&generator, plans, snapshot, config, &|| {
                self.engine.progress.advance(1)
            })
            .await;
            // About this run's lockfile tools, not about what extraction
            // or lookup found.
            repo.warnings
                .extend(warnings.into_iter().map(|w| Warning::new(Scope::Run, w)));
            repo.warnings.sort();
            repo.warnings.dedup();
        } else {
            for plan in plans.iter_mut() {
                if plan.owes_lockfiles() {
                    plan.error("lockfile generation requires a disk cache or an injected runner");
                }
            }
        }
    }

    /// Delete obsolete owned branches, leased on the default-branch head.
    async fn cleanup(
        &self,
        repo: &Repository,
        plans: &[Plan],
        inventory: &Inventory,
        listing: Listing,
        certain: &(dyn Fn(&str) -> Option<patchula_update::Certain> + Sync),
    ) -> std::result::Result<Vec<BranchAction>, StepFailure> {
        let _step = self.steps.start("cleanup");
        patchula_http::site::scope(
            "cleanup",
            patchula_update::cleanup(
                &self.engine.github,
                &self.engine.cache,
                &repo.repository,
                repo.commit.as_deref().expect("extracted commit"),
                repo.default_branch.as_deref().expect("configured branch"),
                plans,
                inventory,
                listing,
                certain,
            ),
        )
        .await
        .map_err(StepFailure::from)
    }

    /// Publish the planned branches: trees, commits and the leased ref move.
    /// A branch whose write receipt names the inventory's tip is rewritten
    /// without reading its history; a receipt that cannot be read leaves
    /// every branch to the full check.
    async fn publish(
        &self,
        plans: &mut [Plan],
        snapshot: &patchula_update::Snapshot,
        repo: &mut Repository,
        config: &Config,
        inventory: &Inventory,
    ) {
        let _step = self.steps.start("branches");
        let receipted = match patchula_update::Receipted::read(
            &self.engine.cache,
            &repo.repository,
            &config.prs.branch,
            inventory,
        )
        .await
        {
            Ok(receipted) => receipted,
            Err(error) => {
                repo.warnings.push(Warning::new(
                    Scope::Run,
                    format!("write receipt cache: {error}"),
                ));
                Default::default()
            }
        };
        patchula_http::site::scope(
            "branch-write",
            patchula_update::apply_all(
                &self.engine.github,
                plans,
                snapshot,
                repo.default_branch.as_deref().expect("configured branch"),
                &inventory.actor,
                config.prs.rebase,
                &receipted,
            ),
        )
        .await;
    }

    /// The shared tail both outcomes call: auto-merge, the dashboard and the
    /// write receipts over the run's one inventory.
    async fn settle(
        &self,
        repo: &mut Repository,
        config: &Config,
        inventory: &Inventory,
        plans: &mut [Plan],
        lifecycle: Option<&mut Lifecycle>,
        evidence: &Evidence,
    ) -> Settlement {
        let _step = self.steps.start("settle");
        let mut settlement = patchula_http::site::scope(
            "settle",
            patchula_update::settle(
                &self.engine.github,
                &self.engine.cache,
                repo,
                config,
                inventory,
                plans,
                lifecycle,
                evidence,
                self.engine.recheck,
                self.engine.advertised_server.as_deref(),
                self.now,
            ),
        )
        .await;
        repo.warnings.extend(
            settlement
                .warnings
                .drain(..)
                .map(|w| Warning::new(Scope::Run, w)),
        );
        settlement
    }
}

/// The lockfile runner, with what it writes checked and completed from the
/// registries: a refresh's releases are held to their release-age wait, and
/// each regenerated Flux bundle's images are pinned to their multi-arch
/// index digests when the bundle it replaces pinned them.
struct Generator<'a> {
    runner: &'a patchula_tools::Runner,
    sources: &'a patchula_datasource::Client,
    now: chrono::DateTime<chrono::Utc>,
}

impl patchula_lockfiles::Generate for Generator<'_> {
    fn generate<'a>(
        &'a self,
        work: &'a patchula_lockfiles::Work<'a>,
        config: &'a Config,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<
                        patchula_lockfiles::Generated,
                        patchula_lockfiles::Failure,
                    >,
                > + Send
                + 'a,
        >,
    > {
        use patchula_manager::flux_bundle;
        Box::pin(async move {
            let mut generated =
                patchula_lockfiles::Generate::generate(self.runner, work, config).await?;
            if work.maintenance {
                super::release_age::check(self.sources, work, &generated.files, self.now).await?;
            }
            let bundles = work
                .jobs
                .iter()
                .filter(|j| j.ecosystem == patchula_lockfiles::Ecosystem::FluxBundle)
                .filter_map(patchula_lockfiles::Job::package);
            for path in bundles {
                let Some(file) = generated.files.get_mut(path) else {
                    continue;
                };
                let (Some(base), Some(content)) = (&file.base, &mut file.content) else {
                    continue;
                };
                if !flux_bundle::pinned(&base.content) {
                    continue;
                }
                let mut digests = std::collections::BTreeMap::new();
                for (image, tag) in flux_bundle::images(content) {
                    let digest = self
                        .sources
                        .registry_digest(&image, &tag)
                        .await
                        .map_err(|e| format!("{path}: digest of {image}:{tag}: {e}"))?;
                    digests.insert((image, tag), digest);
                }
                *content = flux_bundle::pin(content, &digests)?;
            }
            Ok(generated)
        })
    }
}

/// A dependency whose catalog the lookup served from a stored view.
struct Reused {
    file: String,
    source: patchula_words::Source,
    package: String,
    registry: Option<String>,
    key: super::LookupKey,
    /// The catalog the run evaluated.
    evaluated: std::sync::Arc<Evaluated>,
}

/// A catalog the lookup served from a stored view, hashed only when a write
/// carries one of its versions: most runs write none, so hashing every
/// reused catalog up front was wasted work on a warm lookup.
pub(super) struct Evaluated {
    catalog: std::sync::Arc<patchula_datasource::Catalog>,
    hash: std::sync::OnceLock<Option<String>>,
}
impl Evaluated {
    pub(super) fn new(catalog: std::sync::Arc<patchula_datasource::Catalog>) -> Self {
        Self {
            catalog,
            hash: std::sync::OnceLock::new(),
        }
    }
    /// The catalog's content hash, computed on the first ask.
    fn hash(&self) -> Option<&str> {
        self.hash
            .get_or_init(|| patchula_manager::hash_json(&*self.catalog).ok())
            .as_deref()
    }
}

/// The catalogs, as [`crate::inputs::catalog_key`]s, a pre-write re-read
/// found changed from the ones the run evaluated. The repository's next run
/// reads them live, so its own re-read has nothing of them left to find; a
/// complete run clears the row.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct ChangedCatalogs(std::collections::BTreeSet<String>);

impl patchula_cache::State for ChangedCatalogs {
    const NAMESPACE: &'static str = "changed-catalogs";
    const VERSION: u32 = 1;
    type Scope = super::CredentialScope;
}

impl Engine {
    /// The catalogs an earlier run's pre-write re-read found changed for
    /// `repo`, which this run's lookup reads live.
    pub(super) async fn changed_catalogs(
        &self,
        repo: &str,
    ) -> Result<std::collections::BTreeSet<String>> {
        Ok(self
            .cache
            .state::<ChangedCatalogs>(&self.credential_scope(repo))
            .await?
            .unwrap_or_default()
            .0)
    }

    /// Adds `keys` to the catalogs `repo`'s next run reads live.
    async fn remember_changed(
        &self,
        repo: &str,
        keys: &std::collections::BTreeSet<super::LookupKey>,
    ) -> Result<()> {
        let mut changed = self.changed_catalogs(repo).await?;
        changed.extend(keys.iter().map(crate::inputs::catalog_key));
        self.cache
            .set_state(&self.credential_scope(repo), &ChangedCatalogs(changed))
            .await?;
        Ok(())
    }

    /// Forgets the catalogs `repo`'s runs read live, once one completed.
    async fn forget_changed(&self, repo: &str) -> Result<()> {
        self.cache
            .clear_state::<ChangedCatalogs>(&self.credential_scope(repo))
            .await?;
        Ok(())
    }
}

/// Catalogs read again before a write, counted for the fleet simulation.
#[cfg(feature = "testing")]
static RECHECKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many catalogs this process has read again before a write.
#[cfg(feature = "testing")]
pub fn rechecked() -> u64 {
    RECHECKED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Runs a changed re-read left stale, counted for the fleet simulation.
#[cfg(feature = "testing")]
static RECHECK_CHANGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many repository runs in this process a pre-write re-read left stale
/// because a catalog had changed.
#[cfg(feature = "testing")]
pub fn recheck_changes() -> u64 {
    RECHECK_CHANGES.load(std::sync::atomic::Ordering::Relaxed)
}
