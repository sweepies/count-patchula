//! The lockfile a project would have, whether or not the repository holds
//! one. Extraction decides it, since the project's root and its tool are in
//! the manifests' text; planning compares it with the repository's paths.
use crate::roles::{self, directory, leaf};
use crate::{Dependency, Extraction, Files};
use patchula_words::Manager;

/// Record the lockfile of every project that declares one of `out`'s
/// dependencies. Cargo's, which needs the parsed workspaces, are recorded as
/// it finishes.
pub(crate) fn add(files: &Files, out: &mut Extraction) {
    let locks: Vec<_> = out
        .dependencies
        .iter()
        .filter_map(|dep| Some((dep.manager, lock(files, &out.dependencies, dep)?)))
        .collect();
    out.lockable.extend(locks);
}

fn lock(files: &Files, dependencies: &[Dependency], dep: &Dependency) -> Option<String> {
    let dir = directory(&dep.file);
    let beside = |name: &str| {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        }
    };
    match dep.manager {
        // A `composer.json` above is the project, and this one a package it
        // takes from a path or splits into a repository of its own.
        Manager::Composer => {
            let nested = dependencies.iter().any(|other| {
                other.manager == Manager::Composer
                    && other.file != dep.file
                    && within(dir, directory(&other.file))
            });
            (!nested).then(|| beside(roles::COMPOSER_LOCK))
        }
        // Helm reads a chart of `apiVersion: v1`'s dependencies from
        // `requirements.yaml`, and locks them beside it.
        Manager::Helm => match leaf(&dep.file) {
            roles::CHART_YAML => Some(beside(roles::CHART_LOCK)),
            roles::REQUIREMENTS_YAML => Some(beside(roles::REQUIREMENTS_LOCK)),
            _ => None,
        },
        Manager::Pkl => (leaf(&dep.file) == crate::pkl::PKL_PROJECT)
            .then(|| beside(crate::pkl::PKL_PROJECT_LOCK)),
        Manager::Pyproject => (leaf(&dep.file) == roles::PYPROJECT)
            .then(|| crate::pypi::settings::uv_lock(&dep.file, files))
            .flatten(),
        // Recorded as it finishes.
        Manager::Cargo => None,
        // Not created yet.
        Manager::Npm
        | Manager::Bun
        | Manager::Bundler
        | Manager::Mise
        | Manager::Nix
        | Manager::Terraform => None,
        // `go.sum` is part of every refresh of a `go.mod`.
        Manager::Go => None,
        // `apm install` also writes the files it deploys, and an
        // `actions.lock` changes how the workflows run.
        Manager::Apm | Manager::GithubActions => None,
        // The Count does not regenerate their lockfiles.
        Manager::Nuget | Manager::Gradle => None,
        // No lockfile.
        Manager::Flux
        | Manager::Dockerfile
        | Manager::Compose
        | Manager::Kubernetes
        | Manager::Kustomize
        | Manager::HelmValues
        | Manager::PreCommit
        | Manager::Devcontainer
        | Manager::Woodpecker
        | Manager::Copier
        | Manager::Maven
        | Manager::Gitlabci
        | Manager::GitlabciInclude
        | Manager::Regex => None,
    }
}

/// Whether `dir` is below `above`.
fn within(dir: &str, above: &str) -> bool {
    dir != above
        && (above.is_empty()
            || dir
                .strip_prefix(above)
                .is_some_and(|rest| rest.starts_with('/')))
}
