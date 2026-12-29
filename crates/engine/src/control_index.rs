//! Map the branches and targets offered in one run to the declarations
//! to refresh on a click. Plans and extracted rows are inputs. A change
//! to grouping policy must not reinterpret an already offered action.
use super::*;

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ControlIndex {
    pub(crate) branches: BTreeMap<String, BTreeSet<String>>,
    pub(crate) targets: BTreeMap<String, BTreeSet<String>>,
}
impl State for ControlIndex {
    const NAMESPACE: &'static str = "catalog-controls";
    const VERSION: u32 = 127;
    const CODE_VERSIONED: bool = true;
    type Scope = CredentialScope;
}
impl ControlIndex {
    pub(super) fn plans(plans: &[patchula_update::Plan], dependencies: &[&Dependency]) -> Self {
        let mut index = Self::default();
        for p in plans {
            index.insert(
                p.action().branch.clone(),
                p.update_key(),
                p.targets(),
                dependencies,
            );
        }
        index
    }

    pub(super) fn projection(
        plans: Vec<patchula_update::PlanControl>,
        dependencies: &[&Dependency],
    ) -> Self {
        let mut index = Self::default();
        for p in plans {
            index.insert(p.branch, p.update_key, &p.targets, dependencies);
        }
        index
    }

    fn insert<'a>(
        &mut self,
        branch: String,
        update_key: String,
        targets: impl IntoIterator<Item = &'a patchula_update::ReviewedTarget>,
        dependencies: &[&Dependency],
    ) {
        let keys: BTreeSet<_> = targets
            .into_iter()
            .flat_map(|change| {
                dependencies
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
        self.branches.insert(branch, keys.clone());
        self.targets.insert(update_key, keys);
    }

    pub(super) fn add_held(&mut self, repo: &Repository) {
        for file in &repo.package_files {
            for dep in &file.dependencies {
                let Some(metadata) = &dep.metadata else {
                    continue;
                };
                if metadata.held_back.is_empty() {
                    continue;
                }
                let key = patchula_update::identity::dependency_key(&file.path, dep);
                for held in &metadata.held_back {
                    for (.., target) in patchula_update::identity::held_targets(&key, held) {
                        self.targets.insert(target, BTreeSet::from([key.clone()]));
                    }
                }
            }
        }
    }
}
