//! Read and persist the index of dashboard and PR retry actions.
use super::*;
use crate::control_index::ControlIndex;

impl Engine {
    /// Whether each dependency is under a manual retry this run: the
    /// dashboard controls' retry box, a recheck, a ticked branch box, or a
    /// create/recreate whose saved controls name it. Parallel to
    /// `repo.dependencies`.
    pub(super) async fn retried(&self, repo: &Work) -> Result<Vec<bool>> {
        let controls = &repo.controls;
        let mut dependencies = BTreeSet::new();
        let mut all = controls.recheck;
        if !controls.branches.is_empty()
            || !controls.create.is_empty()
            || !controls.recreate.is_empty()
        {
            let saved = self
                .cache
                .state::<ControlIndex>(&self.credential_scope(&repo.report.repository))
                .await?;
            if let Some(saved) = saved {
                for (name, entries) in controls
                    .branches
                    .iter()
                    .map(|name| (name, &saved.branches))
                    .chain(
                        controls
                            .create
                            .iter()
                            .chain(&controls.recreate)
                            .map(|name| (name, &saved.targets)),
                    )
                {
                    if let Some(keys) = entries.get(name) {
                        if keys.iter().any(|key| {
                            !repo
                                .dependencies
                                .iter()
                                .any(|dep| patchula_update::identity::extracted_key(dep) == *key)
                        }) {
                            all = true;
                        }
                        dependencies.extend(keys.iter().cloned());
                    } else {
                        all = true;
                    }
                }
            } else {
                all = true;
            }
        }
        Ok(repo
            .dependencies
            .iter()
            .map(|dep| {
                all || dependencies.contains(&patchula_update::identity::extracted_key(dep))
                    || controls
                        .retry
                        .contains(&patchula_update::identity::extracted_retry_key(dep))
            })
            .collect())
    }
    /// Read-only lookup has no write plans or manifest texts. Project
    /// just the ordinary branches it would have offered.
    pub(super) async fn save_lookup_controls(&self, work: &Work) -> Result<()> {
        let Some(evaluator) = &work.evaluator else {
            return Ok(());
        };
        if work.report.status != Status::Complete {
            return Ok(());
        }
        let dependencies: Vec<_> = work.dependencies.iter().map(|d| &d.dependency).collect();
        let plans = patchula_update::plan_controls(
            &work.report,
            evaluator,
            &dependencies,
            &work.snapshot,
            false,
        );
        match plans {
            Ok(plans) => {
                self.save_controls(
                    &work.report,
                    Ok(ControlIndex::projection(plans, &dependencies)),
                )
                .await
            }
            Err(error) => self.save_controls(&work.report, Err(&error)).await,
        }
    }

    pub(super) async fn save_controls(
        &self,
        repo: &Repository,
        index: std::result::Result<ControlIndex, &patchula_update::PlanError>,
    ) -> Result<()> {
        let scope = self.credential_scope(&repo.repository);
        let mut controls = match index {
            Ok(controls) => controls,
            Err(error) => {
                // A failed plan cannot replace the last set of clickable branches.
                tracing::warn!(target: "patchula_engine", repository = %repo.repository,
                    %error, "the plan failed; the saved branch controls stand");
                self.cache
                    .state::<ControlIndex>(&scope)
                    .await?
                    .unwrap_or_default()
            }
        };
        controls.add_held(repo);
        self.cache.set_state(&scope, &controls).await?;
        Ok(())
    }
}
