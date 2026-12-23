//! What a destructive decision depends on, and whether this run's evidence
//! about it is certain.
//!
//! Closing an obsolete PR, deleting a branch and merging a PR each need a
//! [`Certain`], and [`Evidence::certain`] is the only way to get one. A
//! decision names what it depends on as a [`Depends`]; the report's scoped
//! warnings, lookup failures and unreadable image comparisons, folded once
//! per run into an [`Evidence`], say what is uncertain. Unknown is always
//! the widest case: a PR whose marker does not read depends on
//! [`Depends::Everything`], and a warning whose producer cannot attribute
//! it is [`Scope::Repository`].
use crate::markers;
use crate::{Change, pull_requests};
use patchula_report::{ImageState, Repository, Scope};
use patchula_words::Source;
use std::collections::BTreeSet;

/// One declaration a decision depends on. Registry and occurrence are left
/// out on purpose: a lookup failure names no registry, and matching on
/// fewer fields can only block more.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    pub file: String,
    pub source: Source,
    pub package: String,
}
impl Target {
    pub(crate) fn of(change: &Change) -> Self {
        Self {
            file: change.file.clone(),
            source: change.source,
            package: change.package.clone(),
        }
    }
}

/// What a decision depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Depends {
    /// Unknown: any evidence scope makes it uncertain.
    Everything,
    /// The set of files and what they declare, but no lookup: lockfile
    /// maintenance.
    Extraction,
    /// These declarations, and these files beyond the ones they name.
    /// With `whole_extraction`, also every file- and source-scoped warning
    /// anywhere: a grouped PR's membership is read from the extraction, and
    /// a member a broken file or source hid cannot be ruled out.
    Targets {
        targets: BTreeSet<Target>,
        files: BTreeSet<String>,
        whole_extraction: bool,
    },
}
impl Depends {
    /// The declarations `changes` update.
    pub(crate) fn changes<'a>(changes: impl IntoIterator<Item = &'a Change>) -> Self {
        Self::Targets {
            targets: changes.into_iter().map(Target::of).collect(),
            files: BTreeSet::new(),
            whole_extraction: false,
        }
    }
    /// What an open PR of his depends on, from its own markers, which name
    /// what it was written from even when this run no longer finds it:
    /// lockfile maintenance by its identity, the batch PR by its items,
    /// every other update by its targets, and a group PR also on the whole
    /// extraction (see [`Depends::grouped`]). A PR none of them reads for
    /// depends on everything.
    pub(crate) fn of_pr(body: &str) -> Self {
        if markers::ownership_marker(body)
            .is_some_and(|m| m.identity == crate::plan::maintenance_identity())
        {
            return Self::Extraction;
        }
        if let Some(items) =
            markers::section_json::<Vec<crate::batch::Item>>(body, markers::ITEMS, markers::PAYLOAD)
        {
            return Self::batch(&items);
        }
        match markers::section_json::<Vec<Change>>(body, markers::TARGETS, markers::PAYLOAD) {
            Some(changes) if markers::grouped(body) => Self::changes(&changes).grouped(),
            Some(changes) => Self::changes(&changes),
            None => Self::Everything,
        }
    }
    /// What the batch PR of `items` depends on: what each item's source PR
    /// did, its targets, and the whole extraction when any was a group PR.
    pub(crate) fn batch(items: &[crate::batch::Item]) -> Self {
        items.iter().fold(Self::changes([]), |depends, item| {
            let one = Self::changes(&item.targets);
            depends.and(if item.grouped { one.grouped() } else { one })
        })
    }
    /// Also depending on the whole extraction, as a grouped PR does: its
    /// members are what the extraction found, so a file that failed to read
    /// or parse, or a source whose declarations could not all be resolved,
    /// may hide one.
    pub(crate) fn grouped(self) -> Self {
        match self {
            Self::Targets { targets, files, .. } => Self::Targets {
                targets,
                files,
                whole_extraction: true,
            },
            other => other,
        }
    }
    /// What `pr` depends on.
    pub(crate) fn of_tracked(pr: &pull_requests::Tracked) -> Self {
        Self::of_pr(pull_requests::body(&pr.pr))
    }
    /// Depending on both: the wider of the two where one contains the other.
    pub(crate) fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Everything, _) | (_, Self::Everything) => Self::Everything,
            // Extraction and a target set together are uncertain wherever
            // either is; only `Everything` covers both.
            (Self::Extraction, Self::Targets { .. }) | (Self::Targets { .. }, Self::Extraction) => {
                Self::Everything
            }
            (Self::Extraction, Self::Extraction) => Self::Extraction,
            (
                Self::Targets {
                    mut targets,
                    mut files,
                    whole_extraction,
                },
                Self::Targets {
                    targets: more,
                    files: more_files,
                    whole_extraction: more_extraction,
                },
            ) => {
                targets.extend(more);
                files.extend(more_files);
                Self::Targets {
                    targets,
                    files,
                    whole_extraction: whole_extraction || more_extraction,
                }
            }
        }
    }
    /// Also depending on `files`.
    pub(crate) fn with_files<'a>(self, paths: impl IntoIterator<Item = &'a String>) -> Self {
        match self {
            Self::Targets {
                targets,
                mut files,
                whole_extraction,
            } => {
                files.extend(paths.into_iter().cloned());
                Self::Targets {
                    targets,
                    files,
                    whole_extraction,
                }
            }
            other => other,
        }
    }
}

/// The proof that what a decision depends on is certain. Its field is
/// private, so only [`Evidence::certain`] makes one.
#[derive(Debug)]
pub struct Certain(());

/// This run's uncertainty, folded from one report snapshot taken after
/// lookup and before any write.
#[derive(Clone, Debug, Default)]
pub struct Evidence {
    repository: bool,
    /// The directories of files with a warning.
    directories: BTreeSet<String>,
    sources: BTreeSet<Source>,
    packages: BTreeSet<(Source, String)>,
}
impl Evidence {
    pub fn of(repository: &Repository) -> Self {
        let mut evidence = Self::default();
        for warning in &repository.warnings {
            match &warning.scope {
                Scope::Repository => evidence.repository = true,
                Scope::File { path } => {
                    evidence.directories.insert(directory(path).to_owned());
                }
                Scope::Source { source } => {
                    evidence.sources.insert(*source);
                }
                Scope::Package { source, package } => {
                    evidence.packages.insert((*source, package.clone()));
                }
                Scope::Run => {}
            }
        }
        for failure in &repository.lookup_failures {
            evidence
                .packages
                .insert((failure.datasource, failure.package.clone()));
        }
        // An image comparison that could not be read, because an SBOM or
        // OSV.dev failed (or the new digest is gone), says nothing about what
        // the rebuild fixes: the plan may have dropped a security update only
        // for that. It lives on the update, not in the warnings, so the
        // dashboard and PR text stay as they are.
        for dep in repository
            .package_files
            .iter()
            .flat_map(|file| &file.dependencies)
        {
            if !dep.updates.iter().any(|update| {
                update
                    .image
                    .as_ref()
                    .is_some_and(|image| image.state == ImageState::Unreadable)
            }) {
                continue;
            }
            match &dep.metadata {
                Some(metadata) => {
                    evidence
                        .packages
                        .insert((metadata.source, dep.package.clone()));
                }
                None => evidence.repository = true,
            }
        }
        evidence
    }
    /// The proof that nothing `depends` names is uncertain, if it is not.
    pub fn certain(&self, depends: &Depends) -> Option<Certain> {
        let uncertain = self.repository
            || match depends {
                Depends::Everything => {
                    !self.directories.is_empty()
                        || !self.sources.is_empty()
                        || !self.packages.is_empty()
                }
                Depends::Extraction => !self.directories.is_empty(),
                Depends::Targets {
                    targets,
                    files,
                    whole_extraction,
                } => {
                    (*whole_extraction
                        && (!self.directories.is_empty() || !self.sources.is_empty()))
                        || targets.iter().any(|t| {
                            self.sources.contains(&t.source)
                                || self.packages.contains(&(t.source, t.package.clone()))
                                || self.reaches(&t.file)
                        })
                        || files.iter().any(|file| self.reaches(file))
                }
            };
        (!uncertain).then_some(Certain(()))
    }
    /// Whether a file warning reaches `file`: one in its directory or an
    /// ancestor of it. Wider than the file itself, so a lockfile or
    /// settings file a declaration is derived from is covered too.
    fn reaches(&self, file: &str) -> bool {
        let mut dir = directory(file);
        loop {
            if self.directories.contains(dir) {
                return true;
            }
            if dir.is_empty() {
                return false;
            }
            dir = directory(dir);
        }
    }
}

/// The directory `path` is in; `""` for the repository root.
fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchula_report::{LookupFailure, Status, Warning};
    use patchula_words::{LookupErrorKind, Manager};

    fn repo(warnings: Vec<Warning>, failures: Vec<LookupFailure>) -> Repository {
        Repository {
            repository: "o/r".into(),
            status: Status::Complete,
            reason: None,
            package_files: Vec::new(),
            warnings,
            skipped: Vec::new(),
            notices: Vec::new(),
            lookup_failures: failures,
            tooling: Vec::new(),
            default_branch: None,
            commit: None,
        }
    }
    fn failure(source: Source, package: &str) -> LookupFailure {
        LookupFailure {
            manager: Manager::Npm,
            path: "elsewhere/package.json".into(),
            name: package.into(),
            package: package.into(),
            datasource: source,
            kind: LookupErrorKind::Auth,
            message: "401".into(),
        }
    }
    fn target(file: &str, source: Source, package: &str) -> Depends {
        Depends::Targets {
            targets: [Target {
                file: file.into(),
                source,
                package: package.into(),
            }]
            .into(),
            files: BTreeSet::new(),
            whole_extraction: false,
        }
    }
    fn warn(scope: Scope) -> Warning {
        Warning::new(scope, "w")
    }

    /// Every scope against every kind of dependency: what blocks what.
    #[test]
    fn certainty_by_scope_and_dependency() {
        let a = || target("app/package.json", Source::Npm, "a");
        let cases: Vec<(Repository, Depends, bool)> = vec![
            // Nothing uncertain: everything is certain.
            (repo(vec![], vec![]), Depends::Everything, true),
            (repo(vec![], vec![]), Depends::Extraction, true),
            (repo(vec![], vec![]), a(), true),
            // A run warning is no evidence about the repository.
            (
                repo(vec![warn(Scope::Run)], vec![]),
                Depends::Everything,
                true,
            ),
            // Repository-wide blocks everything.
            (repo(vec![warn(Scope::Repository)], vec![]), a(), false),
            (
                repo(vec![warn(Scope::Repository)], vec![]),
                Depends::Extraction,
                false,
            ),
            // An unrelated package's failure blocks only what depends on it.
            (repo(vec![], vec![failure(Source::Docker, "b")]), a(), true),
            (
                repo(vec![], vec![failure(Source::Docker, "b")]),
                Depends::Extraction,
                true,
            ),
            (
                repo(vec![], vec![failure(Source::Docker, "b")]),
                Depends::Everything,
                false,
            ),
            (repo(vec![], vec![failure(Source::Npm, "a")]), a(), false),
            // The same package name from another source is another package.
            (repo(vec![], vec![failure(Source::Pypi, "a")]), a(), true),
            (
                repo(
                    vec![warn(Scope::Package {
                        source: Source::Npm,
                        package: "a".into(),
                    })],
                    vec![],
                ),
                a(),
                false,
            ),
            (
                repo(
                    vec![warn(Scope::Source {
                        source: Source::Npm,
                    })],
                    vec![],
                ),
                a(),
                false,
            ),
            (
                repo(
                    vec![warn(Scope::Source {
                        source: Source::Maven,
                    })],
                    vec![],
                ),
                a(),
                true,
            ),
            (
                repo(
                    vec![warn(Scope::Source {
                        source: Source::Maven,
                    })],
                    vec![],
                ),
                Depends::Extraction,
                true,
            ),
            // A file warning reaches its directory and everything below it.
            (
                repo(
                    vec![warn(Scope::File {
                        path: "app/package.json".into(),
                    })],
                    vec![],
                ),
                a(),
                false,
            ),
            (
                repo(
                    vec![warn(Scope::File {
                        path: "app/package-lock.json".into(),
                    })],
                    vec![],
                ),
                a(),
                false,
            ),
            (
                repo(
                    vec![warn(Scope::File {
                        path: "renovate.json".into(),
                    })],
                    vec![],
                ),
                a(),
                false,
            ),
            (
                repo(
                    vec![warn(Scope::File {
                        path: "other/package.json".into(),
                    })],
                    vec![],
                ),
                a(),
                true,
            ),
            (
                repo(
                    vec![warn(Scope::File {
                        path: "app/sub/package.json".into(),
                    })],
                    vec![],
                ),
                a(),
                true,
            ),
            (
                repo(
                    vec![warn(Scope::File {
                        path: "other/package.json".into(),
                    })],
                    vec![],
                ),
                Depends::Extraction,
                false,
            ),
        ];
        for (i, (repository, depends, certain)) in cases.into_iter().enumerate() {
            assert_eq!(
                Evidence::of(&repository).certain(&depends).is_some(),
                certain,
                "case {i}: {depends:?} under {:?} / {:?}",
                repository.warnings,
                repository.lookup_failures
            );
        }
    }

    /// A file a PR edits beyond its targets' own is reached the same way.
    #[test]
    fn extra_files_are_reached() {
        let evidence = Evidence::of(&repo(
            vec![warn(Scope::File {
                path: "lock/Cargo.lock".into(),
            })],
            vec![],
        ));
        let depends =
            target("app/Cargo.toml", Source::Crates, "a").with_files(&["lock/Cargo.lock".into()]);
        assert!(evidence.certain(&depends).is_none());
    }

    /// Unreadable markers depend on everything; maintenance on extraction.
    #[test]
    fn a_pr_without_readable_markers_depends_on_everything() {
        assert_eq!(Depends::of_pr("no markers here"), Depends::Everything);
        assert_eq!(
            Depends::Extraction.and(target("a", Source::Npm, "a")),
            Depends::Everything
        );
    }
}
