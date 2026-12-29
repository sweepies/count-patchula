//! Choose dashboard entries and controls before rendering Markdown.
use super::*;
use crate::pull_requests::Tracked;
use patchula_report::{HeldBack, ImageCheck, Scope, Warning};
use patchula_words::Source;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct LookupKey<'a> {
    manager: &'static str,
    package: &'a str,
    pub source: Source,
}

impl LookupKey<'_> {
    pub fn retry(&self) -> Action {
        Action::Retry(retry_key(self.manager, self.package, self.source.as_str()))
    }
}

#[derive(Default)]
pub(super) struct Dashboard<'a> {
    pub open_batch_pr: Option<u64>,
    pub open: Vec<Open<'a>>,
    pub batched: Vec<&'a Plan>,
    pub closed: Vec<(&'a Plan, Action)>,
    pub pending: Vec<(&'a Plan, Waiting, Option<Action>)>,
    pub merged: Vec<(u64, &'a crate::automerge::MergedPr)>,
    pub vulnerabilities: BTreeMap<(String, String, String), Vulnerable<'a>>,
    pub images: Vec<(&'a str, &'a Dependency, &'a ImageCheck)>,
    /// Dependencies whose source marks the package deprecated, with its
    /// message.
    pub deprecated: Vec<(&'a str, &'a Dependency, &'a str)>,
    pub held: Vec<Held<'a>>,
    pub detected: Vec<(&'a str, &'a Dependency)>,
    pub lookups: BTreeMap<LookupKey<'a>, Lookup<'a>>,
    pub warnings: Vec<&'a Warning>,
    pub tooling: Vec<(&'a patchula_report::ToolingWarning, Vec<u64>)>,
}

pub(super) struct Open<'a> {
    pub tracked: &'a Tracked,
    pub plan: Option<&'a Plan>,
    pub batch: Option<Action>,
}

pub(super) struct Held<'a> {
    pub path: &'a str,
    pub dep: &'a Dependency,
    pub release: &'a HeldBack,
    pub reason: HoldReason<'a>,
}

pub(super) enum HoldReason<'a> {
    Cooldown(&'a str),
    ReleaseAge(Action),
}

impl<'a> Dashboard<'a> {
    pub fn collect(
        repo: &'a Repository,
        plans: &'a [Plan],
        prs: &'a [Tracked],
        merged: &'a [crate::automerge::MergedPr],
    ) -> Self {
        let mut dashboard = Self::default();
        dashboard.branches(plans, prs);
        dashboard.merged = merged
            .iter()
            .filter(|row| row.merged_at.is_some())
            .filter_map(|row| Some((row.number?, row)))
            .collect();
        dashboard.dependencies(repo, plans, prs);
        for warning in &repo.tooling {
            let open = prs
                .iter()
                .filter(|t| t.pr.state == "open" && warning.branches.contains(&t.pr.head.branch))
                .map(|t| t.pr.number)
                .collect();
            dashboard.tooling.push((warning, open));
        }
        dashboard
    }

    fn branches(&mut self, plans: &'a [Plan], prs: &'a [Tracked]) {
        let branches: BTreeSet<_> = plans
            .iter()
            .map(|plan| plan.action().branch.as_str())
            .collect();
        let mut open = BTreeMap::new();
        for tracked in prs.iter().filter(|t| t.pr.state == "open") {
            open.entry(tracked.pr.head.branch.as_str())
                .or_insert(tracked);
            if !branches.contains(tracked.pr.head.branch.as_str()) {
                self.open.push(Open {
                    tracked,
                    plan: None,
                    batch: None,
                });
            }
        }
        for plan in plans {
            let tracked = open.get(plan.action().branch.as_str()).copied();
            if plan.batch_items().is_some() {
                self.open_batch_pr = tracked.map(|t| t.pr.number);
            }
            if plan.action().status == patchula_report::BranchStatus::Merged {
                continue;
            }
            if let Some(tracked) = tracked {
                let batch = if plan.batch_items().is_none() && crate::pr::body::batchable(plan) {
                    batchable_pr_origin(tracked).map(Action::Batch)
                } else {
                    None
                };
                self.open.push(Open {
                    tracked,
                    plan: Some(plan),
                    batch,
                });
            } else if plan.held(&crate::plan::Hold::Batched) {
                self.batched.push(plan);
            } else if plan.held(&crate::plan::Hold::ClosedByOwner) {
                self.closed
                    .push((plan, Action::Recreate(plan.update_key())));
            } else if plan.action().reason.is_some() {
                let waiting = Waiting::of(plan);
                self.pending.push((
                    plan,
                    waiting,
                    waiting
                        .tickable()
                        .then(|| Action::Create(plan.update_key())),
                ));
            }
        }
    }

    fn dependencies(&mut self, repo: &'a Repository, plans: &[Plan], prs: &[Tracked]) {
        let mut warnings = BTreeMap::<_, Vec<_>>::new();
        for warning in &repo.warnings {
            if let Scope::Package { source, package } = &warning.scope {
                warnings
                    .entry((*source, package.as_str()))
                    .or_default()
                    .push(warning.message.as_str());
            }
        }
        let mut failures = BTreeMap::<_, Vec<_>>::new();
        for f in &repo.lookup_failures {
            failures
                .entry((
                    f.path.as_str(),
                    f.manager,
                    f.name.as_str(),
                    f.package.as_str(),
                    f.datasource,
                ))
                .or_default()
                .push(f);
        }
        let mut matched = BTreeSet::new();
        for file in &repo.package_files {
            for dep in &file.dependencies {
                self.detected.push((&file.path, dep));
                let Some(metadata) = &dep.metadata else {
                    continue;
                };
                let key = (metadata.source, dep.package.as_str());
                let notes = warnings.get(&key);
                let failed = failures.get(&(
                    file.path.as_str(),
                    dep.manager,
                    dep.name.as_str(),
                    dep.package.as_str(),
                    metadata.source,
                ));
                if !metadata.stale.is_empty() || notes.is_some() || failed.is_some() {
                    let lookup = self
                        .lookups
                        .entry(LookupKey {
                            manager: dep.manager.as_str(),
                            package: &dep.package,
                            source: metadata.source,
                        })
                        .or_insert_with(|| Lookup {
                            name: dep.name.clone(),
                            ..Default::default()
                        });
                    lookup.files.insert(file.path.clone());
                    for (key, fetched) in &metadata.stale {
                        let newest = lookup.stale.entry(key.clone()).or_insert(*fetched);
                        *newest = (*newest).max(*fetched);
                    }
                    if let Some(notes) = notes {
                        matched.insert(key);
                        lookup.warnings.extend(notes.iter().copied());
                    }
                    if let Some(failed) = failed {
                        lookup.failures.extend(failed.iter().map(|f| {
                            (
                                f.datasource.to_string(),
                                f.kind.as_str().to_owned(),
                                f.message.clone(),
                            )
                        }));
                    }
                }
                let version = dep
                    .current
                    .version
                    .as_deref()
                    .or(dep.current.value.as_deref())
                    .unwrap_or("unknown");
                for advisory in &metadata.advisories {
                    let fix = fix_status(plans, prs, &file.path, dep, metadata, advisory);
                    let group = self
                        .vulnerabilities
                        .entry((dep.manager.to_string(), dep.package.clone(), version.into()))
                        .or_insert_with(|| Vulnerable {
                            name: dep.name.clone(),
                            version: version.into(),
                            ..Default::default()
                        });
                    group.files.insert(file.path.clone());
                    group.via.extend(metadata.via.iter().map(String::as_str));
                    let entry = group
                        .advisories
                        .entry(advisory.id.clone())
                        .or_insert_with(|| (advisory, fix.clone()));
                    entry.1 = entry.1.clone().min(fix);
                }

                let previous = dep
                    .updates
                    .iter()
                    .filter_map(|u| u.image.as_deref())
                    .find(|check| check.state == patchula_report::ImageState::PreviousUnavailable);
                // An unavailable previous digest already explains why the
                // comparison cannot run. Show one coverage gap per pin.
                if let Some(check) = previous.or(metadata.image.as_ref()) {
                    self.images.push((&file.path, dep, check));
                }
                if let Some(message) = &metadata.deprecated {
                    self.deprecated.push((&file.path, dep, message));
                }
                for release in &metadata.held_back {
                    let reason = match &release.cooldown {
                        Some(cooldown) => HoldReason::Cooldown(&cooldown.file),
                        None => HoldReason::ReleaseAge(Action::Create(held_key(
                            &file.path,
                            dep,
                            &release.version,
                            release.update_type.as_str(),
                        ))),
                    };
                    self.held.push(Held {
                        path: &file.path,
                        dep,
                        release,
                        reason,
                    });
                }
            }
        }
        self.warnings = repo
            .warnings
            .iter()
            .filter(|warning| match &warning.scope {
                Scope::Package { source, package } => {
                    !matched.contains(&(*source, package.as_str()))
                }
                _ => true,
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_previous_digest_explains_the_gap_once_per_pin() {
        let repo: Repository = serde_json::from_value(json!({
            "repository":"demo/app","status":"complete","reason":null,
            "packageFiles":[{"path":"Dockerfile","dependencies":[{
                "manager":"dockerfile","name":"base","package":"base","current":{"value":"1"},
                "metadata":{"source":"docker","kinds":[],"locations":[],"image":{"state":"no-sbom"}},
                "updates":[{"updateType":"digest","image":{"state":"previous-unavailable"}}]
            }]}]
        })).unwrap();
        let dashboard = Dashboard::collect(&repo, &[], &[], &[]);
        assert_eq!(dashboard.images.len(), 1);
        assert_eq!(
            dashboard.images[0].2.state,
            patchula_report::ImageState::PreviousUnavailable
        );
    }

    #[test]
    fn retry_uses_package_and_source_even_when_names_and_messages_collide() {
        let repo:Repository=serde_json::from_value(json!({
            "repository":"demo/app","status":"complete","reason":null,
            "packageFiles":[{"path":"package.json","dependencies":[
                {"manager":"npm","name":"same","package":"real","current":{"value":"1"},"updates":[],"metadata":{"source":"npm","kinds":[],"locations":[]}},
                {"manager":"npm","name":"same","package":"other","current":{"value":"1"},"updates":[],"metadata":{"source":"npm","kinds":[],"locations":[]}},
                {"manager":"npm","name":"same","package":"real","current":{"value":"1"},"updates":[],"metadata":{"source":"docker","kinds":[],"locations":[]}}
            ]}],
            "warnings":[
                {"scope":{"kind":"package","source":"npm","package":"real"},"message":"rate limited"},
                {"scope":{"kind":"run"},"message":"rate limited"},
                {"scope":{"kind":"package","source":"npm","package":"absent"},"message":"same: missing"}
            ],
            "lookupFailures":[{"manager":"npm","path":"package.json","name":"same","package":"real","datasource":"npm","kind":"network","message":"offline"}]
        })).unwrap();
        let dashboard = Dashboard::collect(&repo, &[], &[], &[]);
        assert_eq!(dashboard.lookups.len(), 1);
        let (key, lookup) = dashboard.lookups.first_key_value().unwrap();
        assert_eq!(key.retry(), Action::Retry(retry_key("npm", "real", "npm")));
        assert_eq!(lookup.warnings.len(), 1);
        assert_eq!(lookup.failures.len(), 1);
        assert_eq!(
            dashboard.warnings,
            vec![&repo.warnings[1], &repo.warnings[2]]
        );
    }
}
