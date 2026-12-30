//! Dependency identity: the key recipes every persisted record — plans,
//! dashboard rows, cache bookkeeping — shares, kept together so they change
//! with the identity, not with any one consumer.
use crate::ReviewedTarget;
use patchula_config::Registry;
use patchula_manager::{Declaration, hash};
use patchula_report::Dependency;
use patchula_words::Source;
use std::collections::BTreeSet;

/// The declaration a report dependency describes.
pub(crate) fn declaration<'a>(file: &'a str, dep: &'a Dependency) -> Declaration<'a> {
    Declaration {
        file,
        manager: dep.manager,
        name: &dep.name,
        package: &dep.package,
        source: dep.metadata.as_ref().map(|m| m.source),
        current: dep.current.value.as_deref(),
        digest: dep.current.digest.as_deref(),
        registry: dep.registry.as_deref(),
    }
}
pub fn dependency_key(file: &str, dep: &Dependency) -> String {
    declaration(file, dep).key()
}
pub fn extracted_key(dep: &patchula_manager::Dependency) -> String {
    dep.declaration().key()
}
/// The key of a retry box: one package from one source, whichever files
/// declare it. A lookup is shared by all of them.
pub fn retry_key(manager: &str, package: &str, source: &str) -> String {
    hash(
        serde_json::to_string(&("retry", manager, package, source))
            .expect("retry identity")
            .as_bytes(),
    )
}
pub fn extracted_retry_key(dep: &patchula_manager::Dependency) -> String {
    retry_key(dep.manager.as_str(), &dep.package, dep.source.as_str())
}
pub fn held_target(dependency: &str, version: &str, kind: &str) -> String {
    hash(
        serde_json::to_string(&(dependency, version, kind))
            .expect("held identity")
            .as_bytes(),
    )
}
pub fn held_key(file: &str, dep: &Dependency, version: &str, kind: &str) -> String {
    held_target(&dependency_key(file, dep), version, kind)
}

/// The update key of a branch moving `changes`: see [`crate::Plan::update_key`].
pub(crate) fn update_key<'a>(
    branch: &str,
    changes: impl IntoIterator<Item = &'a ReviewedTarget>,
) -> String {
    let targets: BTreeSet<_> = changes
        .into_iter()
        .map(|c| (&c.source, &c.package, &c.value, &c.version, &c.digest))
        .collect();
    hash(
        serde_json::to_string(&(branch, targets))
            .expect("serializable targets")
            .as_bytes(),
    )
}

impl ReviewedTarget {
    /// Whether the change updates this declaration: same file, source,
    /// package and registry. The registry counts — same-named packages from
    /// different registries are different declarations.
    pub fn touches(
        &self,
        file: &str,
        source: Source,
        package: &str,
        registry: Option<&str>,
    ) -> bool {
        self.file == file
            && self.source == source
            && self.package == package
            && self.registry.as_ref().map(Registry::recorded) == registry
    }
}

/// Every held-back target `held` names for the dependency `key`: the
/// summary version and each blocked release in its class, as `(version,
/// update kind, target)`.
pub fn held_targets<'a>(
    key: &'a str,
    held: &'a patchula_report::HeldBack,
) -> impl Iterator<Item = (&'a str, &'a str, String)> + 'a {
    let kind = held.update_type.as_str();
    std::iter::once(&held.version)
        .chain(&held.versions)
        .map(move |version| (version.as_str(), kind, held_target(key, version, kind)))
}
