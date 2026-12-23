//! Moving a locked package to a chosen version the tool cannot be told.
//! Bundler and the Node tools move a direct dependency to the newest release
//! its declaration allows, which can be one the Count is still holding back,
//! so the declaration is pinned to the target for one resolution. The manifest
//! is then restored as planned and the lock resolved again, which keeps the
//! locked version and writes the declared constraint back into the lock.
use super::*;
use patchula_manager::{Dependency, Edit, EditForm, Extraction, Scanner};
use patchula_versioning::Ecosystem as Versions;

/// The declarations pinned for one resolution, and the manifests they were
/// in, which are put back when this is dropped.
#[derive(Default)]
pub(super) struct Pins {
    files: context::Replaced,
    /// Each pinned declaration, as planned, with its target.
    pub(super) declarations: Vec<(Dependency, String)>,
    /// Each pinned package, with the version it moves from.
    moved: BTreeSet<(String, String)>,
}

impl Pins {
    pub(super) fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }
    pub(super) fn restore(&mut self) -> Result<(), String> {
        self.files.restore()
    }
    /// The jobs that move a lock alone and no declaration was pinned for.
    pub(super) fn undeclared<'a>(&self, jobs: &[&'a Job]) -> Vec<&'a Job> {
        jobs.iter()
            .copied()
            .filter(|job| {
                job.exact_version
                    && job.package().is_some_and(|package| {
                        !self
                            .moved
                            .iter()
                            .any(|(p, from)| p == package && Some(from.as_str()) == job.current())
                    })
            })
            .collect()
    }
}

/// Pin the package of every job that names one to its target, in the
/// manifests of `managers` under the run's directory. A declaration that
/// already names one version needs no pin.
pub(super) fn apply(
    context: &context::Context<'_>,
    managers: &[Manager],
    jobs: &[&Job],
) -> Result<Pins, String> {
    let mut pins = Pins::default();
    if context.maintenance || !jobs.iter().any(|job| job.package().is_some()) {
        return Ok(pins);
    }
    let scanner = Scanner::new(context.config)?;
    let extract = |files: &BTreeMap<String, String>| -> Result<Extraction, String> {
        scanner.extract(&patchula_manager::all_read(files))
    };
    // The committed files say which declarations a job moves, by the version
    // it moves them from: a lock may not record a range the plan just wrote.
    let committed = context
        .baseline
        .iter()
        .map(|(path, blob)| (path.clone(), blob.content.to_string()))
        .collect();
    let mut moving = BTreeMap::<(String, String), (String, Vec<&str>)>::new();
    for dep in extract(&committed)?.dependencies {
        // A reference to a shared entry, such as a pnpm catalog's, moves
        // with that entry.
        if !managers.contains(&dep.manager)
            || !under(&dep.file, context.directory)
            || matches!(dep.form, EditForm::Inherited { .. })
            || !dep.proposing().lock.movable
        {
            continue;
        }
        let from = dep.resolved.as_deref().unwrap_or(&dep.current);
        let targets: Vec<&str> = jobs
            .iter()
            .filter(|job| job.package() == Some(&dep.package) && job.current() == Some(from))
            .filter_map(|job| job.target())
            .collect();
        if !targets.is_empty() {
            let from = from.to_owned();
            moving.insert((dep.file, dep.location.pointer), (from, targets));
        }
    }
    let files = collect(context.root)?;
    let mut edits = BTreeMap::<String, Vec<Edit>>::new();
    for dep in extract(&files)?.dependencies {
        if !managers.contains(&dep.manager) {
            continue;
        }
        let Some((from, targets)) = moving.get(&(dep.file.clone(), dep.location.pointer.clone()))
        else {
            continue;
        };
        // A declaration the plan leaves behind, by a rule for its file, say,
        // stays where it is when it does not allow the target.
        let versions = Versions::of(dep.scheme, dep.source);
        let Some(target) = targets.iter().find(|target| {
            versions
                .parse(target)
                .is_ok_and(|target| versions.matches(&dep.current, &target).unwrap_or(false))
        }) else {
            continue;
        };
        let pin = versions
            .new_range(&dep.current, target, patchula_words::VersionPolicy::Exact)
            .map_err(|e| e.to_string())?;
        if pin == dep.current {
            continue;
        }
        edits
            .entry(dep.file.clone())
            .or_default()
            .extend(patchula_manager::edits(
                &dep,
                &files[&dep.file],
                &pin,
                None,
            )?);
        pins.moved.insert((dep.package.clone(), from.clone()));
        pins.declarations.push((dep, (*target).to_owned()));
    }
    for (path, edits) in edits {
        let original = &files[&path];
        let content = patchula_manager::apply(original, edits)?;
        pins.files
            .replace(&context.root.join(&path), original.clone(), &content)?;
    }
    Ok(pins)
}
