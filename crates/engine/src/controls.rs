//! Saved dashboard control keys for manual retries, separate from `catalogs.rs`
//! so bumps to `catalog-controls` do not invalidate cached catalogs.
use super::*;
use chrono::{DateTime, Utc};

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Controls {
    pub(crate) branches: BTreeMap<String, BTreeSet<String>>,
    pub(crate) targets: BTreeMap<String, BTreeSet<String>>,
}
impl State for Controls {
    const NAMESPACE: &'static str = "catalog-controls";
    const VERSION: u32 = 95;
    // Code-versioned: the stored keys come from `identity` and `plan`
    // code, and a key written by older code that no longer matches its
    // dependency quietly un-retries a ticked box.
    const CODE_VERSIONED: bool = true;
    type Scope = CredentialScope;
}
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
                .state::<Controls>(&self.credential_scope(&repo.report.repository))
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
    pub(super) async fn save_catalog_controls(
        &self,
        work: &[Work],
        now: DateTime<Utc>,
    ) -> Result<()> {
        for repo in work {
            let Some(config) = &repo.config else { continue };
            if repo.report.status != Status::Complete {
                continue;
            }
            let since = self.last_run(&repo.report.repository).await?;
            let dependencies: Vec<Dependency> = repo
                .dependencies
                .iter()
                .map(|dep| dep.dependency.clone())
                .collect();
            // A plan error keeps the plan-derived controls the last run saved:
            // an empty set would quietly un-retry every ticked box on the
            // next run. This run's held-back targets are saved either way.
            let (mut controls, plans) = match patchula_update::plan(
                &repo.report,
                config,
                &dependencies,
                &repo.snapshot,
                false,
                since,
                now,
            ) {
                Ok(plans) => (Controls::default(), plans),
                Err(error) => {
                    tracing::warn!(target: "patchula_engine", repository = %repo.report.repository,
                        %error, "the plan failed; the saved branch controls stand");
                    let saved = self
                        .cache
                        .state::<Controls>(&self.credential_scope(&repo.report.repository))
                        .await?
                        .unwrap_or_default();
                    (saved, Vec::new())
                }
            };
            for plan in plans {
                let dependencies: BTreeSet<_> = plan
                    .changes()
                    .iter()
                    .flat_map(|change| {
                        repo.dependencies
                            .iter()
                            .filter(move |dep| {
                                change.touches(
                                    &dep.file,
                                    dep.source,
                                    &dep.package,
                                    dep.registry.as_ref().map(|r| r.recorded()),
                                )
                            })
                            .map(|dep| patchula_update::identity::extracted_key(dep))
                    })
                    .collect();
                controls
                    .branches
                    .insert(plan.action().branch.clone(), dependencies.clone());
                controls.targets.insert(plan.update_key(), dependencies);
            }
            for file in &repo.report.package_files {
                for dep in &file.dependencies {
                    for held in dep
                        .metadata
                        .as_ref()
                        .into_iter()
                        .flat_map(|meta| &meta.held_back)
                    {
                        let key = patchula_update::identity::dependency_key(&file.path, dep);
                        for (.., target) in crate::held_targets(&key, held) {
                            controls
                                .targets
                                .insert(target, BTreeSet::from([key.clone()]));
                        }
                    }
                }
            }
            self.cache
                .set_state(&self.credential_scope(&repo.report.repository), &controls)
                .await?;
        }
        Ok(())
    }
}
