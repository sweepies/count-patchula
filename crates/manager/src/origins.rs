//! Where a package comes from, decided the same way in every ecosystem:
//!
//! 1. What the tool's own lockfile records, and what the declarations say
//!    where the Count can read them with certainty. When both speak they
//!    must agree: a package they disagree on is ambiguous and fails, or, when
//!    either takes it from git or a path, is skipped.
//! 2. Otherwise the public registry, but only where the repository configures
//!    no other; anywhere else the lookup fails rather than guess, since the
//!    public package of the name may be someone else's.
//!
//! Settings the Count cannot read or check make every lookup fail, locked or
//! not. Where a tool's choice follows from its configuration by rules the
//! Count reproduces (Composer's repository order, NuGet's merged sources, a
//! plain Gemfile's sources), the declarations record that choice: a list of
//! registries the lookup reads as the tool does (`patchula_config::COMPOSER`,
//! `patchula_config::MERGED`); Maven and Gradle try the repositories a build
//! declares in the order it declares them, which `maven_repositories` and
//! `gradle_repositories` reproduce, and the lookup takes the first that has
//! the artifact (`Tried`). Elsewhere the tool's lockfile says.
use crate::*;
use std::collections::{BTreeMap, BTreeSet};

/// An ecosystem's public registry: its packages' source, the web hosts its
/// URLs are on, and how to name it in a report.
pub(crate) struct Public {
    pub source: Source,
    pub label: &'static str,
    pub hosts: &'static [&'static str],
}

impl Public {
    /// Whether `url` is on one of the registry's hosts, over https or plain
    /// http; for crates.io, also its git index and `registry+`/`sparse+`
    /// source forms, which `cargo::crates_io` reads.
    pub(crate) fn is_public(&self, url: &str) -> bool {
        if self.source == Source::Crates {
            return crate::cargo::crates_io(url);
        }
        self.on_host(url)
    }
    /// Whether `url`'s web host is one of the registry's.
    pub(crate) fn on_host(&self, url: &str) -> bool {
        crate::web_host(url).is_some_and(|host| self.hosts.contains(&host.as_str()))
    }
}

/// What a registry setting or lockfile entry names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Named {
    /// The ecosystem's public registry.
    Public,
    Url(String),
    /// A value the Count cannot read from, such as `${VAR}` or plain http,
    /// or why it cannot read the setting, kept (without secrets) so its
    /// packages' lookups fail.
    Unusable(String),
}

impl Named {
    pub(crate) fn parse(value: &str, public: &Public) -> Self {
        let raw = value.trim().trim_matches(['"', '\'']);
        if public.is_public(raw) {
            return Self::Public;
        }
        match crate::registry_url(raw) {
            Some(url) => Self::Url(url),
            None => Self::Unusable(crate::redacted(raw)),
        }
    }
    /// The registry a dependency records: none for the public one.
    pub(crate) fn recorded(&self) -> Option<String> {
        self.registry()
            .map(|registry| registry.recorded().to_owned())
    }
    /// The registry a dependency records, typed: none for the public one.
    /// An unusable value is recorded in brackets, so no note, whatever text
    /// a path or setting puts in it, reads as a URL or as a `composer: ` or
    /// `merged: ` list the lookup would request.
    pub(crate) fn registry(&self) -> Option<Registry> {
        match self {
            Self::Public => None,
            Self::Url(value) => Some(Registry::Named(value.clone())),
            Self::Unusable(value) => Some(Registry::Named(format!("[{value}]"))),
        }
    }
    fn label(&self, public: &Public) -> String {
        self.recorded().unwrap_or_else(|| public.label.into())
    }
}

/// Where a package comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    Index(Named),
    /// Any of several registries, which the Count does not choose between.
    Ambiguous(Vec<Named>),
    /// Not a registry at all: git, a path, a URL or a workspace member. The
    /// Count leaves such a package alone, since its public name may be
    /// someone else's.
    Other,
}

impl Origin {
    /// One origin for several that should agree: the same, or ambiguous.
    pub(crate) fn of(origins: impl IntoIterator<Item = Origin>) -> Option<Self> {
        let mut unique: Vec<Named> = Vec::new();
        for origin in origins {
            let named = match origin {
                Origin::Other => return Some(Origin::Other),
                Origin::Index(named) => vec![named],
                Origin::Ambiguous(named) => named,
            };
            for named in named {
                if !unique.contains(&named) {
                    unique.push(named);
                }
            }
        }
        match unique.len() {
            0 => None,
            1 => unique.pop().map(Origin::Index),
            _ => Some(Origin::Ambiguous(unique)),
        }
    }
}

/// What decides where one project's packages come from.
#[derive(Debug, Default)]
pub(crate) struct Origins {
    /// Where the declarations, read with certainty, say each package comes
    /// from.
    pub declared: BTreeMap<String, Origin>,
    /// Origins that depend on where the declaration sits — npm's `.npmrc`
    /// scopes answer per manifest — by file, then package.
    pub local: BTreeMap<String, BTreeMap<String, Origin>>,
    /// The registries and other sources the project configures besides the
    /// public one; empty when it configures none.
    pub configured: Vec<Named>,
    /// What each lockfile that applies records, by package.
    pub locks: Vec<BTreeMap<String, Origin>>,
    /// Settings that could move any package, recorded or not.
    pub uncertain: Vec<Named>,
    /// Packages the declarations take from git, a path, a URL or a
    /// workspace member: never looked up.
    pub outside: BTreeSet<String>,
    /// Every index the project's tool searches, when its lockfile records
    /// none and its settings say exactly which: these, in place of the
    /// public registry and `configured`, are where a package nothing else
    /// decides may come from.
    pub candidates: Option<Vec<Named>>,
}

impl Origins {
    fn origin(&self, file: &str, package: &str) -> Origin {
        if self.outside.contains(package) {
            return Origin::Other;
        }
        if let Some(origin) = self.local.get(file).and_then(|m| m.get(package)) {
            return origin.clone();
        }
        if let Some(origin) = Origin::of(self.uncertain.iter().cloned().map(Origin::Index)) {
            return origin;
        }
        let declared = self.declared.get(package).cloned();
        let recorded = self
            .locks
            .iter()
            .filter_map(|lock| lock.get(package).cloned());
        if let Some(origin) = Origin::of(declared.into_iter().chain(recorded)) {
            return origin;
        }
        let candidates: Vec<Named> = match &self.candidates {
            Some(candidates) => candidates.clone(),
            None => std::iter::once(Named::Public)
                .chain(self.configured.iter().cloned())
                .collect(),
        };
        match Origin::of(candidates.into_iter().map(Origin::Index)) {
            Some(origin) => origin,
            // A tool that searches no index has none to give the package.
            None if self.candidates.is_some() => {
                Origin::Index(Named::Unusable("no index the tool searches".into()))
            }
            None => Origin::Index(Named::Public),
        }
    }
    /// Whether every registry a tool run could fetch from is a well-known
    /// public one: nothing configured or locked but `Named::Public`, and
    /// nothing the Count cannot read or follow. Sources that are not
    /// registries at all — a git remote, a path, a workspace member — do
    /// not decide it either way; the caller rules on their remoteness for
    /// its ecosystem, since a local source fetches nothing.
    pub(crate) fn public_only(&self) -> bool {
        let public =
            |origin: &Origin| matches!(origin, Origin::Index(Named::Public) | Origin::Other);
        self.uncertain.is_empty()
            && self
                .configured
                .iter()
                .all(|named| matches!(named, Named::Public))
            && self.local.values().flat_map(|m| m.values()).all(&public)
            && self.declared.values().all(&public)
            && self.locks.iter().all(|lock| lock.values().all(&public))
    }

    /// Give each dependency of `public`'s source in `deps` its registry,
    /// keyed by package, and drop those that do not come from a registry,
    /// returning them.
    pub(crate) fn assign(&self, deps: &mut Vec<Dependency>, public: &Public) -> Vec<Dependency> {
        let mut dropped = Vec::new();
        deps.retain_mut(|dep| {
            // A registry already recorded — an extractor's own — stands.
            if dep.source != public.source || dep.registry.is_some() {
                return true;
            }
            match self.origin(&dep.file, &dep.package) {
                Origin::Index(named) => dep.registry = named.registry(),
                Origin::Ambiguous(named) => {
                    let labels: Vec<_> = named.iter().map(|n| n.label(public)).collect();
                    dep.registry = Some(Registry::ambiguous(&labels));
                }
                Origin::Other => {
                    dropped.push(dep.clone());
                    return false;
                }
            }
            true
        });
        dropped
    }

    /// The registry `file`'s `package` records, for lockfile entries that
    /// are not dependencies: the decision `assign` makes, without dropping.
    pub(crate) fn recorded(&self, file: &str, package: &str, public: &Public) -> Option<Registry> {
        match self.origin(file, package) {
            Origin::Index(named) => named.registry(),
            Origin::Ambiguous(named) => {
                let labels: Vec<_> = named.iter().map(|n| n.label(public)).collect();
                Some(Registry::ambiguous(&labels))
            }
            Origin::Other => None,
        }
    }
}

/// The skipped entries the packages `Origins::assign` dropped become: each
/// names its file and value and says `reason`.
pub(crate) fn skipped(manager: Manager, dropped: Vec<Dependency>, reason: &str) -> Vec<Skipped> {
    dropped
        .into_iter()
        .map(|dep| Skipped {
            manager,
            file: dep.file,
            line: Some(dep.location.line),
            value: dep.name,
            reason: reason.into(),
        })
        .collect()
}

/// One repository a Maven or Gradle build tries for an artifact, in the
/// build's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Tried {
    /// An https URL the lookup requests.
    Url(String),
    /// One the lookup cannot request, kept as written without secrets: a
    /// variable the Count cannot resolve, plain http, a local folder, an
    /// Ivy layout. A lookup that reaches it fails.
    Unusable(String),
}

impl Tried {
    /// The repository at `url`, as a build names it.
    pub(crate) fn of(url: &str) -> Self {
        match crate::registry_url(url) {
            Some(url) => Self::Url(url),
            None => Self::Unusable(crate::redacted(url.trim())),
        }
    }
    fn recorded(&self) -> &str {
        match self {
            Self::Url(url) | Self::Unusable(url) => url,
        }
    }
}

/// The registry a Maven lookup of `package` records when the build tries
/// `tried` for it, in order: none when that is the repository the lookup
/// tries by default anyway (`patchula_config::maven_default`); the ordered
/// list otherwise, public repositories or not, since a list that differs
/// from the default answers differently. No repository at all fails the
/// lookup.
pub(crate) fn tried_registry(tried: &[Tried], package: &str) -> Result<Option<Registry>, String> {
    let shown = patchula_config::split_package(package).map_or(package, |(_, name)| name);
    if tried.is_empty() {
        return Err(format!("no repository the build declares serves {shown}"));
    }
    if let [Tried::Url(only)] = tried
        && canonical(only) == canonical(patchula_config::maven_default(package))
    {
        return Ok(None);
    }
    let urls: Vec<String> = tried.iter().map(|t| t.recorded().to_owned()).collect();
    Ok(Some(Registry::repositories(&urls)))
}

/// A Maven repository URL with another name for the same public
/// repository replaced by the one lookups use by default.
fn canonical(url: &str) -> &str {
    match url.trim_end_matches('/') {
        "https://repo1.maven.org/maven2" => patchula_config::MAVEN_CENTRAL,
        "https://maven.google.com" => patchula_config::GOOGLE_MAVEN,
        url => url,
    }
}

/// One registry for an artifact several projects or modules resolve: the
/// same from each, or a failure saying they differ.
pub(crate) fn agreed(
    answers: impl IntoIterator<Item = Result<Option<Registry>, String>>,
    differ: impl FnOnce() -> String,
) -> Result<Option<Registry>, String> {
    let mut agreed: Option<Result<Option<Registry>, String>> = None;
    for answer in answers {
        let answer = answer?;
        match &agreed {
            None => agreed = Some(Ok(answer)),
            Some(Ok(seen)) if *seen == answer => {}
            Some(_) => return Err(differ()),
        }
    }
    agreed.unwrap_or_else(|| Err(differ()))
}

/// What a build's own repository declarations mean for its Maven lookups:
/// once-per-build warnings, why every lookup fails when the Count cannot
/// read the build, and otherwise the repositories each artifact's lookup
/// tries.
#[derive(Debug, Default)]
pub(crate) struct Repositories {
    /// Once-per-build warnings.
    pub warnings: Vec<String>,
    /// Why every lookup fails, when the Count cannot read the build.
    pub closed: Option<String>,
}

impl Repositories {
    /// Mark every lookup of the build failed with `reason`, and report it
    /// once rather than once per dependency.
    pub(crate) fn close(&mut self, reason: String) {
        self.warnings
            .push(format!("{reason}; this build's lookups fail"));
        self.closed.get_or_insert(reason);
    }
    /// Record these repository warnings on `out`, then give each of
    /// `manager`'s Maven dependencies the registry `decide` finds for it,
    /// or mark it unusable with the reason it gives — every one of them,
    /// when the build's repositories are closed.
    pub(crate) fn apply(
        &self,
        manager: Manager,
        out: &mut crate::Extraction,
        decide: impl Fn(&Dependency) -> Result<Option<Registry>, String>,
    ) {
        out.warnings.extend(self.warnings.iter().map(|message| {
            crate::Warning::new(
                crate::Scope::Source {
                    source: Source::Maven,
                },
                message.clone(),
            )
        }));
        for dep in out
            .dependencies
            .iter_mut()
            .filter(|dep| dep.manager == manager && dep.source == Source::Maven)
        {
            let decided = match &self.closed {
                Some(reason) => Err(reason.clone()),
                None => decide(dep),
            };
            dep.registry = match decided {
                Ok(registry) => registry,
                Err(reason) => Named::Unusable(reason).registry(),
            };
        }
    }
}

/// `text`, which a repository wrote, when it is plainly a name; none
/// otherwise, so a report leaves the name out and nothing a repository wrote
/// reaches it unchecked.
pub(crate) fn shown(text: &str) -> Option<&str> {
    (!text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    .then_some(text)
}
