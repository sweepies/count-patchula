//! The repositories a Maven build tries for each artifact, in Maven's order,
//! read from the POMs, `.mvn/maven.config` and the settings files it names.
//!
//! What Maven 3.9 does, and this reproduces:
//!
//! - A module's list is its own repositories with each active profile's put
//!   in front (one injected after another, so the last active profile comes
//!   first), then, for the module being built, the active settings
//!   profiles' in front of those the same way; then its parent's list, read
//!   the same way without the settings profiles, behind it. The super POM's
//!   `central` comes last. A repository whose id is already in the list
//!   adds nothing: the module's own `central` replaces the super POM's.
//! - Repositories of the settings profiles that `<activeProfiles>` names
//!   follow, whether or not the profile ended up active.
//! - Plugins, build extensions and their own `pluginRepositories` form a
//!   second list, read the same way.
//! - A mirror stands in for each repository it matches: the first whose
//!   `mirrorOf` is the repository's id exactly, else the first whose
//!   pattern matches (`*`, `external:*`, `external:http:*`, lists with
//!   `!id`). Repositories one mirror takes become one entry, where the
//!   first stood.
//! - A repository with releases disabled serves no release.
//! - POM profiles active by default count only when no other profile of
//!   that POM is active; settings profiles active by default always count.
//!   `-P` in `.mvn/maven.config` and `<activeProfiles>` activate profiles,
//!   `-P !id` or `-P -id` deactivate them.
//! - `${…}` in URLs is read from the module's properties, its active
//!   profiles', its parents', the settings profiles' and `-D` in
//!   `.mvn/maven.config`.
//!
//! A parent is the POM where `relativePath` points (`../pom.xml` by default)
//! with the same group and artifact, or another POM of the build with them.
//! Any other is fetched from a repository before extraction
//! (`Scanner::maven_parents`), in every build, since a parent may declare
//! repositories of its own: from the repositories of the POMs read so far
//! and the request's. It joins the chain like a local one. Its own parent is
//! always fetched, even one with the coordinates of a POM in this
//! repository: Maven 3.9 resolves a fetched POM's parent from repositories,
//! never from the projects it builds. A parent that is no fixed release,
//! that no repository has, or that could not be fetched fails the lookups
//! that need it.
//!
//! A build whose POMs, settings and fetched parents name only public
//! repositories looks its artifacts up in the public repositories as it
//! always has, whatever its profiles' conditions: none can change which
//! repository answers. A profile on a condition the Count does not
//! evaluate that adds a repository fails the lookups of any other build.
use crate::origins::{Repositories, Tried};
use crate::*;
use roxmltree::Node;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// Where Maven resolves an artifact a POM names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Context {
    /// `<parent>`: resolved, for the POM and each module below it, from
    /// the repositories of the module and the POMs up to this one, before
    /// any of this one's parents.
    Parent,
    /// Dependencies and managed dependencies.
    Dependency,
    /// Plugins, managed plugins and build extensions.
    Plugin,
}

/// Which of a POM's two lists.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Repositories,
    PluginRepositories,
}

impl Kind {
    fn index(self) -> usize {
        match self {
            Kind::Repositories => 0,
            Kind::PluginRepositories => 1,
        }
    }
}

/// A `<repository>` or `<pluginRepository>` as written.
#[derive(Clone, Debug)]
struct Repo {
    id: String,
    url: String,
    /// `<releases><enabled>` as written; none when absent.
    releases: Option<String>,
    layout: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activation {
    /// Only `-P` or `<activeProfiles>` activate it.
    Explicit,
    ByDefault,
    /// A condition (JDK, OS, property, file, packaging) the Count does not
    /// evaluate.
    Conditional,
}

#[derive(Clone, Debug)]
struct Profile {
    id: String,
    activation: Activation,
    repositories: [Vec<Repo>; 2],
    properties: Vec<(String, String)>,
}

impl Profile {
    fn adds_repositories(&self) -> bool {
        self.repositories.iter().any(|list| !list.is_empty())
    }
}

struct Pom<'a> {
    /// Its path in the repository, or its coordinates for a parent POM
    /// fetched from a repository.
    path: Cow<'a, str>,
    /// Fetched from a repository rather than read from this one: its own
    /// parent is always fetched too.
    remote: bool,
    group: Option<String>,
    artifact: Option<String>,
    version: Option<String>,
    parent: Option<Parent>,
    properties: Vec<(String, String)>,
    repositories: [Vec<Repo>; 2],
    profiles: Vec<Profile>,
    /// Which coordinates the POM resolves where.
    contexts: BTreeMap<String, BTreeSet<Context>>,
    /// The paths each `<module>` or `<subproject>` it lists can be, its
    /// profiles' included.
    modules: Vec<Vec<String>>,
}

struct Parent {
    group: String,
    artifact: String,
    version: String,
    /// Where the parent's POM sits: `../pom.xml` unless `relativePath` says
    /// otherwise; none for an empty `relativePath`.
    relative: Option<String>,
}

#[derive(Clone, Debug)]
struct Mirror {
    id: String,
    of: String,
    url: String,
    layouts: String,
    blocked: bool,
}

#[derive(Default)]
struct Settings {
    profiles: Vec<Profile>,
    active: Vec<String>,
    mirrors: Vec<Mirror>,
}

/// What a `.mvn/maven.config` sets for the builds under it.
#[derive(Default)]
struct Config {
    enabled: BTreeSet<String>,
    disabled: BTreeSet<String>,
    properties: BTreeMap<String, String>,
    settings: Settings,
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .find(|c| c.is_element() && c.tag_name().name() == name)
}

fn children<'a, 'i>(node: Node<'a, 'i>, name: &'a str) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children()
        .filter(move |c| c.is_element() && c.tag_name().name() == name)
}

fn text_of(node: Node<'_, '_>, name: &str) -> Option<String> {
    child(node, name).and_then(crate::maven::whole_text)
}

fn repos(node: Node<'_, '_>, list: &str, item: &str) -> Vec<Repo> {
    let Some(list) = child(node, list) else {
        return Vec::new();
    };
    children(list, item)
        .map(|repo| Repo {
            id: text_of(repo, "id").unwrap_or_default(),
            url: text_of(repo, "url").unwrap_or_default(),
            releases: child(repo, "releases").and_then(|r| text_of(r, "enabled")),
            layout: text_of(repo, "layout").unwrap_or_else(|| "default".into()),
        })
        .collect()
}

fn properties(node: Node<'_, '_>) -> Vec<(String, String)> {
    child(node, "properties")
        .into_iter()
        .flat_map(|p| p.children().filter(|c| c.is_element()))
        .map(|p| {
            (
                p.tag_name().name().to_owned(),
                crate::maven::whole_text(p).unwrap_or_default(),
            )
        })
        .collect()
}

fn profiles(node: Node<'_, '_>) -> Vec<Profile> {
    let Some(list) = child(node, "profiles") else {
        return Vec::new();
    };
    children(list, "profile")
        .map(|profile| {
            let activation = match child(profile, "activation") {
                None => Activation::Explicit,
                Some(activation) => {
                    let conditional = activation
                        .children()
                        .filter(|c| c.is_element())
                        .any(|c| c.tag_name().name() != "activeByDefault");
                    let by_default = text_of(activation, "activeByDefault")
                        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
                    if conditional {
                        Activation::Conditional
                    } else if by_default {
                        Activation::ByDefault
                    } else {
                        Activation::Explicit
                    }
                }
            };
            Profile {
                id: text_of(profile, "id").unwrap_or_default(),
                activation,
                repositories: [
                    repos(profile, "repositories", "repository"),
                    repos(profile, "pluginRepositories", "pluginRepository"),
                ],
                properties: properties(profile),
            }
        })
        .collect()
}

/// Each coordinate a POM resolves, with where it resolves it.
fn contexts(root: Node<'_, '_>) -> BTreeMap<String, BTreeSet<Context>> {
    let mut out: BTreeMap<String, BTreeSet<Context>> = BTreeMap::new();
    let mut add = |node: Node<'_, '_>, context: Context| {
        let group = text_of(node, "groupId").or_else(|| {
            (context == Context::Plugin).then(|| "org.apache.maven.plugins".to_owned())
        });
        if let (Some(group), Some(artifact)) = (group, text_of(node, "artifactId")) {
            out.entry(format!("{group}:{artifact}"))
                .or_default()
                .insert(context);
        }
    };
    if let Some(parent) = child(root, "parent") {
        add(parent, Context::Parent);
    }
    for list in [
        child(root, "dependencies"),
        child(root, "dependencyManagement").and_then(|m| child(m, "dependencies")),
    ]
    .into_iter()
    .flatten()
    {
        for dependency in children(list, "dependency") {
            add(dependency, Context::Dependency);
        }
    }
    if let Some(build) = child(root, "build") {
        for (list, item) in [
            (child(build, "plugins"), "plugin"),
            (
                child(build, "pluginManagement").and_then(|m| child(m, "plugins")),
                "plugin",
            ),
            (child(build, "extensions"), "extension"),
        ] {
            for node in list.into_iter().flat_map(|l| children(l, item)) {
                add(node, Context::Plugin);
            }
        }
    }
    out
}

fn pom<'a>(path: Cow<'a, str>, remote: bool, document: &roxmltree::Document<'_>) -> Pom<'a> {
    let root = document.root_element();
    let parent = child(root, "parent").map(|parent| Parent {
        group: text_of(parent, "groupId").unwrap_or_default(),
        artifact: text_of(parent, "artifactId").unwrap_or_default(),
        version: text_of(parent, "version").unwrap_or_default(),
        relative: match child(parent, "relativePath") {
            None => Some("../pom.xml".into()),
            Some(node) => crate::maven::whole_text(node).filter(|r| !r.is_empty()),
        },
    });
    let modules = if remote {
        Vec::new()
    } else {
        root.descendants()
            .filter(|n| {
                let list = n.parent_element().map(|p| p.tag_name().name());
                matches!(
                    (n.tag_name().name(), list),
                    ("module", Some("modules")) | ("subproject", Some("subprojects"))
                )
            })
            .filter_map(crate::maven::whole_text)
            .map(|named| crate::maven::pom_at(&path, &named))
            .collect()
    };
    Pom {
        path,
        remote,
        modules,
        group: text_of(root, "groupId").or_else(|| parent.as_ref().map(|p| p.group.clone())),
        artifact: text_of(root, "artifactId"),
        version: text_of(root, "version").or_else(|| parent.as_ref().map(|p| p.version.clone())),
        parent,
        properties: properties(root),
        repositories: [
            repos(root, "repositories", "repository"),
            repos(root, "pluginRepositories", "pluginRepository"),
        ],
        profiles: profiles(root),
        contexts: contexts(root),
    }
}

fn settings(document: &roxmltree::Document<'_>) -> Settings {
    let root = document.root_element();
    Settings {
        profiles: profiles(root),
        active: child(root, "activeProfiles")
            .into_iter()
            .flat_map(|a| children(a, "activeProfile"))
            .filter_map(crate::maven::whole_text)
            .collect(),
        mirrors: child(root, "mirrors")
            .into_iter()
            .flat_map(|m| children(m, "mirror"))
            .map(|mirror| Mirror {
                id: text_of(mirror, "id").unwrap_or_default(),
                of: text_of(mirror, "mirrorOf").unwrap_or_default(),
                url: text_of(mirror, "url").unwrap_or_default(),
                layouts: text_of(mirror, "mirrorOfLayouts")
                    .unwrap_or_else(|| "default,legacy".into()),
                blocked: text_of(mirror, "blocked").is_some_and(|b| b.eq_ignore_ascii_case("true")),
            })
            .collect(),
    }
}

/// `dominant` with each of `recessive`'s repositories whose id it lacks
/// behind it, as Maven merges a profile into a model and a parent into a
/// child: a later repository of `dominant` with an id already seen takes
/// the earlier one's place.
fn merge(dominant: &[Repo], recessive: &[Repo]) -> Vec<Repo> {
    let mut out: Vec<Repo> = Vec::new();
    for repo in dominant {
        match out.iter_mut().find(|r| r.id == repo.id) {
            Some(seen) => *seen = repo.clone(),
            None => out.push(repo.clone()),
        }
    }
    for repo in recessive {
        if !out.iter().any(|r| r.id == repo.id) {
            out.push(repo.clone());
        }
    }
    out
}

/// The profiles active in `profiles`, in the order Maven injects them, or
/// why the Count cannot tell. `pom` is false for settings profiles, whose
/// default activation does not yield to others. In a build whose every
/// repository is public (`public`), a profile's activation cannot change
/// which repository answers: one on a condition counts as active, so a
/// parent is fetched from every repository Maven may ask.
fn active<'p>(
    profiles: &'p [Profile],
    config: &Config,
    pom: bool,
    public: bool,
    path: &str,
) -> Result<Vec<&'p Profile>, String> {
    let mut active = Vec::new();
    let mut by_default = Vec::new();
    let mut activated = false;
    let mut unknown = false;
    for profile in profiles {
        if config.disabled.contains(&profile.id) {
            continue;
        }
        // `-P` and the settings' `<activeProfiles>` both name profiles of
        // the request, which activate POM and settings profiles alike.
        let named =
            config.enabled.contains(&profile.id) || config.settings.active.contains(&profile.id);
        if named {
            active.push(profile);
            activated |= pom;
            continue;
        }
        match profile.activation {
            Activation::Explicit => {}
            Activation::Conditional if public => active.push(profile),
            Activation::Conditional => {
                if profile.adds_repositories() {
                    return Err(format!(
                        "profile {} in {path} adds a repository on a condition the Count does not evaluate",
                        crate::origins::shown(&profile.id).unwrap_or("(unnamed)")
                    ));
                }
                unknown = true;
            }
            Activation::ByDefault if pom => by_default.push(profile),
            Activation::ByDefault => active.push(profile),
        }
    }
    if !activated {
        if unknown && by_default.iter().any(|p| p.adds_repositories()) {
            return Err(format!(
                "a profile in {path} active by default adds a repository, and another one's condition the Count does not evaluate could turn it off"
            ));
        }
        active.extend(by_default);
    }
    Ok(active)
}

/// The Maven build the POMs, settings and configurations of a repository
/// make up.
struct Build<'a> {
    poms: BTreeMap<&'a str, Pom<'a>>,
    /// Parent POMs fetched from a repository, by what was asked for, as
    /// POMs or why a lookup that needs one fails.
    remote: BTreeMap<&'a ParentPom, Result<Pom<'a>, String>>,
    /// The `.mvn/maven.config` folders, as path prefixes, with what each
    /// sets.
    configs: BTreeMap<String, Config>,
    /// The folders holding a `.mvn` folder, as path prefixes.
    mvn: BTreeSet<String>,
    /// The POM that lists each module POM, by path.
    aggregators: BTreeMap<&'a str, &'a str>,
    empty: Config,
    /// Every repository its POMs, settings and fetched parents name is
    /// public.
    public: bool,
}

impl<'a> Build<'a> {
    /// Record which POM lists each module, once every POM is in.
    fn index(&mut self) {
        let mut aggregators = BTreeMap::new();
        for (path, pom) in &self.poms {
            for targets in &pom.modules {
                if let Some((module, _)) = targets
                    .iter()
                    .find_map(|target| self.poms.get_key_value(target.as_str()))
                {
                    aggregators.entry(*module).or_insert(*path);
                }
            }
        }
        self.aggregators = aggregators;
    }

    /// What `.mvn/maven.config` sets for `pom`. Maven reads the one file
    /// in its multi-module project directory: the nearest folder holding a
    /// `.mvn` folder at or above where it runs, which is the folder of the
    /// top POM whose modules lead to `pom`.
    fn config(&self, pom: &str) -> &Config {
        let mut top = pom;
        let mut seen = BTreeSet::new();
        while let Some(aggregator) = self.aggregators.get(top) {
            if !seen.insert(top) {
                break;
            }
            top = aggregator;
        }
        let mut dir = &top[..top.rfind('/').map_or(0, |i| i + 1)];
        loop {
            if self.mvn.contains(dir) {
                return self.configs.get(dir).unwrap_or(&self.empty);
            }
            if dir.is_empty() {
                return &self.empty;
            }
            let parent = dir.trim_end_matches('/');
            dir = &parent[..parent.rfind('/').map_or(0, |i| i + 1)];
        }
    }

    /// The POM in the repository that `pom`'s `<parent>` names: the one
    /// where `relativePath` points (`../pom.xml` by default) when its
    /// group, artifact and version match, or another POM of the build with
    /// them, as Maven finds a parent among the projects it builds. A fetched
    /// POM's parent is never one: Maven 3.9 fetches it too, even when a POM
    /// it builds has its coordinates.
    fn local_parent(&self, pom: &Pom<'a>) -> Option<&Pom<'a>> {
        if pom.remote {
            return None;
        }
        let parent = pom.parent.as_ref()?;
        let same = |a: &Option<String>, b: &str| a.as_deref() == Some(b);
        let version = |v: &str| v.contains("${") || v.is_empty();
        let matches = |found: &Pom<'a>| {
            same(&found.group, &parent.group)
                && same(&found.artifact, &parent.artifact)
                && (version(&parent.version)
                    || found.version.as_deref().is_none_or(version)
                    || same(&found.version, &parent.version))
        };
        let at = parent.relative.as_deref().and_then(|relative| {
            crate::maven::pom_at(&pom.path, relative)
                .into_iter()
                .find_map(|path| self.poms.get(path.as_str()))
        });
        at.filter(|found| matches(found))
            .or_else(|| self.poms.values().find(|found| matches(found)))
    }

    /// Whether `pom`'s parents lead out of the repository.
    fn reaches_remote(&self, pom: &Pom<'a>) -> bool {
        let mut seen = BTreeSet::new();
        let mut at = pom;
        while at.parent.is_some() {
            match self.local_parent(at) {
                Some(parent) if seen.insert(&parent.path) => at = parent,
                Some(_) => return false,
                None => return true,
            }
        }
        false
    }

    /// The POMs whose parents in the repository lead to `pom`. A fetched
    /// parent's own parent is never one of them (see `local_parent`), so
    /// the walk stops at the first parent outside the repository.
    fn descendants(&self, pom: &str) -> Vec<&Pom<'a>> {
        self.poms
            .values()
            .filter(|candidate| {
                let mut seen = BTreeSet::new();
                let mut at = self.local_parent(candidate);
                while let Some(parent) = at {
                    if parent.path == pom {
                        return true;
                    }
                    if !seen.insert(&parent.path) {
                        return false;
                    }
                    at = self.local_parent(parent);
                }
                false
            })
            .collect()
    }

    /// The chain of POMs Maven reads to build `leaf`'s model, `leaf` first,
    /// up to and including the POM at `until` when given, each with its
    /// lists and the properties it sets once its active profiles (and, for
    /// `leaf`, the settings' active profiles and `-D`) are in. A parent
    /// outside the repository is read from what was fetched for it; one not
    /// yet fetched joins `needs` and fails the chain.
    fn chain(
        &self,
        leaf: &Pom<'a>,
        until: Option<&str>,
        needs: &mut Vec<ParentPom>,
    ) -> Result<Vec<Level>, String> {
        // `-P` and the settings apply to every model of the module's build.
        let config = self.config(&leaf.path);
        let mut levels: Vec<Level> = Vec::new();
        let mut at = leaf;
        loop {
            if levels.len() > 32 {
                return Err(format!("parents of {} form a cycle", leaf.path));
            }
            let mut level = Level {
                repositories: at.repositories.clone(),
                properties: at.properties.clone(),
            };
            let label = if at.remote {
                format!("the parent POM {}", at.path)
            } else {
                at.path.to_string()
            };
            for profile in active(&at.profiles, config, true, self.public, &label)? {
                level.add(profile);
            }
            if levels.is_empty() {
                let settings = &config.settings.profiles;
                for profile in active(settings, config, false, self.public, "the settings")? {
                    level.add(profile);
                }
                level.properties.extend(config.properties.clone());
            }
            levels.push(level);
            if until == Some(&*at.path) {
                break;
            }
            let Some(parent) = at.parent.as_ref() else {
                break;
            };
            if let Some(local) = self.local_parent(at) {
                at = local;
                continue;
            }
            at = self.fetched_parent(parent, &levels, config, needs)?;
        }
        Ok(levels)
    }

    /// The parent POM `parent` names, fetched from a repository: Maven asks
    /// the repositories of the POMs read so far (`levels`), then the
    /// request's, mirrors standing in.
    fn fetched_parent(
        &self,
        parent: &Parent,
        levels: &[Level],
        config: &Config,
        needs: &mut Vec<ParentPom>,
    ) -> Result<&Pom<'a>, String> {
        let gav = format!("{}:{}:{}", parent.group, parent.artifact, parent.version);
        let shown = |gav: &str| crate::origins::shown(gav).unwrap_or("a parent").to_owned();
        let version = &parent.version;
        if version.is_empty()
            || version.contains("${")
            || version.starts_with(['[', '('])
            || version.to_ascii_uppercase().ends_with("-SNAPSHOT")
        {
            return Err(format!(
                "the parent POM {} is no fixed release, which the Count does not fetch",
                shown(&gav)
            ));
        }
        let (list, props) = fold(levels, Kind::Repositories);
        let repositories = request(&list, config, Kind::Repositories, &props)
            .iter()
            .map(|tried| match tried {
                Tried::Url(url) | Tried::Unusable(url) => url.clone(),
            })
            .collect();
        let wanted = ParentPom {
            group: parent.group.clone(),
            artifact: parent.artifact.clone(),
            version: parent.version.clone(),
            repositories,
        };
        match self.remote.get(&wanted) {
            Some(Ok(pom)) => Ok(pom),
            Some(Err(reason)) => Err(reason.clone()),
            None => {
                let reason = format!("the parent POM {} was not fetched", shown(&gav));
                needs.push(wanted);
                Err(reason)
            }
        }
    }

    /// The repositories `pom` tries for `kind`, in order, as entries a
    /// lookup takes; with its parents' up to the POM at `until` when given.
    fn tried(&self, pom: &Pom<'a>, kind: Kind, until: Option<&str>) -> Result<Vec<Tried>, String> {
        let levels = self.chain(pom, until, &mut Vec::new())?;
        let (list, props) = fold(&levels, kind);
        Ok(request(&list, self.config(&pom.path), kind, &props))
    }
}

/// One POM of a module's chain: its lists and properties with its active
/// profiles'.
struct Level {
    repositories: [Vec<Repo>; 2],
    properties: Vec<(String, String)>,
}

impl Level {
    /// Inject an active profile: its repositories go in front, one profile
    /// after another, so the last comes first.
    fn add(&mut self, profile: &Profile) {
        for kind in [Kind::Repositories, Kind::PluginRepositories] {
            let i = kind.index();
            self.repositories[i] = merge(&profile.repositories[i], &self.repositories[i]);
        }
        self.properties.extend(profile.properties.iter().cloned());
    }
}

/// A chain's list of `kind`, each POM's before its parent's, and the
/// properties that interpolate it, a child's winning over its parent's.
fn fold(levels: &[Level], kind: Kind) -> (Vec<Repo>, BTreeMap<String, String>) {
    let mut list: Vec<Repo> = Vec::new();
    let mut props = BTreeMap::new();
    for level in levels.iter().rev() {
        list = merge(&level.repositories[kind.index()], &list);
        props.extend(level.properties.iter().cloned());
    }
    (list, props)
}

/// What a model's list of `kind` resolves to in a request: the super POM's
/// `central` behind it, then the repositories of the settings profiles
/// `<activeProfiles>` names, the request's own; then mirrors and
/// interpolation.
fn request(
    list: &[Repo],
    config: &Config,
    kind: Kind,
    props: &BTreeMap<String, String>,
) -> Vec<Tried> {
    let central = Repo {
        id: "central".into(),
        url: patchula_config::MAVEN_CENTRAL.into(),
        releases: None,
        layout: "default".into(),
    };
    let list = merge(list, &[central]);
    let requested: Vec<Repo> = config
        .settings
        .profiles
        .iter()
        .filter(|p| config.settings.active.contains(&p.id))
        .flat_map(|p| p.repositories[kind.index()].iter().cloned())
        .collect();
    let list = merge(&list, &requested);
    mirrored(&list, &config.settings.mirrors, props, &config.properties)
}

/// `value` with each `${name}` that `props` defines replaced, a few rounds
/// deep, as Maven interpolates a model.
fn interpolate(value: &str, props: &BTreeMap<String, String>) -> String {
    let mut out = value.trim().to_owned();
    for _ in 0..8 {
        let mut next = String::new();
        let mut rest = out.as_str();
        while let Some(start) = rest.find("${") {
            next.push_str(&rest[..start]);
            let Some(end) = rest[start..].find('}') else {
                next.push_str(&rest[start..]);
                rest = "";
                break;
            };
            let name = &rest[start + 2..start + end];
            match props.get(name) {
                Some(value) => next.push_str(value),
                None => next.push_str(&rest[start..=start + end]),
            }
            rest = &rest[start + end + 1..];
        }
        next.push_str(rest);
        if next == out {
            break;
        }
        out = next;
    }
    out
}

/// A repository URL's protocol and host as Maven Resolver 1.9 reads them
/// (`RemoteRepository`'s `URL_PATTERN`): the protocol up to the first `:`,
/// or two parts for `dav:http://`, and the host after `//` and any user
/// info, up to `/` or `:`.
fn protocol_and_host(url: &str) -> (&str, &str) {
    let first = url
        .find([':', '/'])
        .filter(|&i| i > 0 && url.as_bytes()[i] == b':');
    let Some(first) = first else {
        return ("", "");
    };
    // A second part of two or more characters right before `://`.
    let mut protocol_end = first;
    let rest = &url[first + 1..];
    if let Some(n) = rest.find([':', '/'])
        && n >= 2
        && rest[n..].starts_with("://")
    {
        protocol_end = first + 1 + n;
    }
    let protocol = &url[..protocol_end];
    let host = url[protocol_end + 1..]
        .strip_prefix("//")
        .map(|authority| {
            let authority = &authority[..authority.find('/').unwrap_or(authority.len())];
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            &host[..host.find(':').unwrap_or(host.len())]
        })
        .unwrap_or("");
    (protocol, host)
}

/// Maven Resolver's `isLocal`: these two host names exactly.
fn local_host(host: &str) -> bool {
    host == "localhost" || host == "127.0.0.1"
}

/// Whether a repository at `url` is outside this machine, for `external:*`,
/// as Maven Resolver 1.9's `DefaultMirrorSelector.isExternalRepo` decides.
fn external(url: &str) -> bool {
    let (protocol, host) = protocol_and_host(url);
    !(local_host(host) || protocol.eq_ignore_ascii_case("file"))
}

/// Whether a repository at `url` is outside this machine and plain HTTP,
/// for `external:http:*`, as `isExternalHttpRepo` decides.
fn external_http(url: &str) -> bool {
    let (protocol, host) = protocol_and_host(url);
    ["http", "dav", "dav:http", "dav+http"]
        .iter()
        .any(|p| protocol.eq_ignore_ascii_case(p))
        && !local_host(host)
}

/// Whether `pattern`, a `mirrorOf`, matches `repo`, as Maven matches it.
fn matches(pattern: &str, repo: &Repo, url: &str) -> bool {
    if pattern == "*" || pattern == repo.id {
        return true;
    }
    let mut result = false;
    for part in pattern.split(',').map(str::trim) {
        if let Some(excluded) = part.strip_prefix('!').filter(|e| !e.is_empty()) {
            if excluded == repo.id {
                return false;
            }
        } else if part == repo.id {
            return true;
        } else if part == "external:*" && external(url)
            || part == "external:http:*" && external_http(url)
            || part == "*"
        {
            result = true;
        }
    }
    result
}

fn layout_matches(layouts: &str, layout: &str) -> bool {
    layouts
        .split(',')
        .map(str::trim)
        .any(|l| l == "*" || l == layout)
}

/// What a repository list resolves to once mirrors stand in and
/// interpolation fills its URLs: an entry per repository or mirror, in
/// order, without those that serve no release.
fn mirrored(
    list: &[Repo],
    mirrors: &[Mirror],
    props: &BTreeMap<String, String>,
    user: &BTreeMap<String, String>,
) -> Vec<Tried> {
    // The key a repository is merged under, the URL its lookups use or why
    // they cannot, and whether it serves releases.
    let mut out: Vec<(String, Tried, bool)> = Vec::new();
    for repo in list {
        let url = interpolate(&repo.url, props);
        let releases = match repo.releases.as_deref().map(|r| interpolate(r, props)) {
            None => Some(true),
            Some(r) if r.contains("${") => None,
            Some(r) => Some(r.trim().eq_ignore_ascii_case("true")),
        };
        let mirror = mirrors
            .iter()
            .find(|m| m.of == repo.id && layout_matches(&m.layouts, &repo.layout))
            .or_else(|| {
                mirrors.iter().find(|m| {
                    matches(&m.of, repo, &url) && layout_matches(&m.layouts, &repo.layout)
                })
            });
        let (key, tried) = match mirror {
            Some(mirror) if mirror.blocked => (
                mirror.id.clone(),
                Tried::Unusable(format!("{} (blocked by a mirror)", crate::redacted(&url))),
            ),
            Some(mirror) => (mirror.id.clone(), usable(&interpolate(&mirror.url, user))),
            None if repo.layout != "default" => (
                repo.id.clone(),
                Tried::Unusable(format!(
                    "{} ({} layout)",
                    crate::redacted(&url),
                    repo.layout
                )),
            ),
            None => (repo.id.clone(), usable(&url)),
        };
        // A repository whose policy the Count cannot read may serve
        // releases; its lookups fail when they reach it.
        let (tried, serves) = match releases {
            Some(serves) => (tried, serves),
            None => (
                Tried::Unusable(format!(
                    "{} (releases policy unread)",
                    crate::redacted(&url)
                )),
                true,
            ),
        };
        match out.iter_mut().find(|(k, _, _)| *k == key) {
            Some(seen) => seen.2 |= serves,
            None => out.push((key, tried, serves)),
        }
    }
    out.into_iter()
        .filter(|(_, _, serves)| *serves)
        .map(|(_, tried, _)| tried)
        .collect()
}

/// A URL a lookup can request, or why not.
fn usable(url: &str) -> Tried {
    if url.contains("${") {
        return Tried::Unusable(crate::redacted(url));
    }
    Tried::of(url)
}

/// The settings files `.mvn/maven.config` at `path` names, and the
/// profiles and properties it sets.
fn config(
    files: &Files,
    path: &str,
    text: &str,
    named: &mut BTreeSet<String>,
) -> Result<Config, String> {
    let base = path.strip_suffix(".mvn/maven.config").unwrap_or("");
    let mut config = Config::default();
    let mut words = crate::maven::config_args(text).into_iter();
    let mut user = None;
    let mut global = None;
    while let Some(word) = words.next() {
        let mut take = |tail: Option<&str>| {
            tail.filter(|t| !t.is_empty())
                .map(str::to_owned)
                .or_else(|| words.next().map(str::to_owned))
                .unwrap_or_default()
        };
        if let Some((option, value)) = crate::maven::file_option(word) {
            let value = take(value);
            let target = crate::maven::relative(&format!("{base}x"), &value);
            match option {
                "settings" => user = target,
                "global-settings" => global = target,
                _ => {}
            }
            continue;
        }
        let profiles = match word.strip_prefix("--activate-profiles") {
            Some(tail) => Some(take(tail.strip_prefix('='))),
            None => word.strip_prefix("-P").map(|tail| take(Some(tail))),
        };
        if let Some(profiles) = profiles {
            for id in profiles.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                if let Some(off) = id.strip_prefix(['!', '-']) {
                    config
                        .disabled
                        .insert(off.trim_start_matches('?').to_owned());
                } else {
                    let on = id.trim_start_matches(['+', '?']).to_owned();
                    config.enabled.insert(on);
                }
            }
            continue;
        }
        let define = match word.strip_prefix("--define") {
            Some(tail) => Some(take(tail.strip_prefix('='))),
            None => word.strip_prefix("-D").map(|tail| take(Some(tail))),
        };
        if let Some(define) = define {
            let (name, value) = define.split_once('=').unwrap_or((define.as_str(), "true"));
            config.properties.insert(name.to_owned(), value.to_owned());
        }
    }
    // User settings win over global ones: their mirrors and profiles come
    // first, and a global one with the same id adds nothing.
    for target in [user, global].into_iter().flatten() {
        let text = files
            .get(&target)
            .ok_or_else(|| format!("a file {path} names, which the Count does not read"))?
            .read()
            .map_err(|unread| unread.reason(&target))?;
        let document =
            roxmltree::Document::parse(text).map_err(|_| Unread::Failed.reason(&target))?;
        named.insert(target);
        let read = settings(&document);
        let s = &mut config.settings;
        for mirror in read.mirrors {
            if !s.mirrors.iter().any(|m| m.id == mirror.id) {
                s.mirrors.push(mirror);
            }
        }
        for profile in read.profiles {
            if !s.profiles.iter().any(|p| p.id == profile.id) {
                s.profiles.push(profile);
            }
        }
        for id in read.active {
            if !s.active.contains(&id) {
                s.active.push(id);
            }
        }
    }
    Ok(config)
}

/// The configurations of the Maven build `files` hold, or why its lookups
/// all fail; `poms` are the POMs it holds.
fn build<'a>(files: &'a Files, poms: &BTreeSet<&'a str>) -> Result<Build<'a>, String> {
    let mut named = BTreeSet::new();
    let mut configs = BTreeMap::new();
    let mvn = files
        .keys()
        .filter_map(|path| {
            let at = path
                .find(".mvn/")
                .filter(|&at| at == 0 || path.as_bytes()[at - 1] == b'/')?;
            Some(path[..at].to_owned())
        })
        .collect();
    for (path, text) in files.iter() {
        if path != ".mvn/maven.config" && !path.ends_with("/.mvn/maven.config") {
            continue;
        }
        let text = text.read().map_err(|unread| unread.reason(path))?;
        let base = path
            .strip_suffix(".mvn/maven.config")
            .unwrap_or("")
            .to_owned();
        configs.insert(base, config(files, path, text, &mut named)?);
    }
    // A settings file nothing names may be what the build runs with, as
    // `mvn -s` in a workflow; the Count cannot tell how it applies.
    for (path, text) in files.iter().filter(|(path, _)| {
        crate::maven::settings_file(path) && !named.contains(*path) && !poms.contains(path.as_str())
    }) {
        let Ok(text) = text.read() else {
            return Err(Unread::Failed.reason(path));
        };
        let Ok(document) = roxmltree::Document::parse(text) else {
            continue;
        };
        if document.root_element().tag_name().name() == "settings" && names_private(&document) {
            return Err(format!(
                "a repository or mirror in {path}, which no .mvn/maven.config names with -s, so the Count cannot tell whether the build uses it"
            ));
        }
    }
    Ok(Build {
        poms: BTreeMap::new(),
        remote: BTreeMap::new(),
        configs,
        mvn,
        aggregators: BTreeMap::new(),
        empty: Config::default(),
        public: false,
    })
}

/// The Maven build `files` hold, with the parent POMs fetched for it, and
/// whether anything it reads (its POMs, the settings, the fetched parents)
/// names a repository or mirror besides the public ones. None when it holds
/// no POM, or when the Count cannot read it, which a private build's lookups
/// fail for, with the reason on `out`.
fn read<'a>(
    files: &'a Files,
    fetched: &'a RemotePoms,
    out: &mut Repositories,
) -> Option<(Build<'a>, bool)> {
    let referenced = crate::maven::referenced(files);
    for (from, targets, required) in &referenced {
        if *required && !targets.iter().any(|target| files.contains_key(target)) {
            out.close(format!(
                "a file {from} names, which the Count does not read"
            ));
            return None;
        }
    }
    let named: BTreeSet<&str> = referenced
        .iter()
        .flat_map(|(_, targets, _)| targets)
        .map(String::as_str)
        .filter(|target| files.contains_key(*target))
        .collect();
    let mut private = false;
    let mut documents = Vec::new();
    for (path, text) in files
        .iter()
        .filter(|(path, _)| crate::maven::repository_file(path) || named.contains(path.as_str()))
    {
        let text = match text.read() {
            Ok(text) => text,
            Err(unread) => {
                out.close(unread.reason(path));
                return None;
            }
        };
        if path.ends_with("maven.config") {
            if crate::maven::config_args(text)
                .into_iter()
                .any(crate::maven::rejected)
            {
                out.close(format!(
                    "{path} has an option Maven does not recognize, as a long option and its value on one line"
                ));
                return None;
            }
            continue;
        }
        let Ok(document) = roxmltree::Document::parse(text) else {
            // Another tool's file that only ends in `settings.xml`; one that
            // looks like Maven's but does not parse here is not read.
            if crate::maven::settings_file(path)
                && !named.contains(path.as_str())
                && !text.contains("<settings")
            {
                continue;
            }
            out.close(Unread::Failed.reason(path));
            return None;
        };
        let root = document.root_element().tag_name().name();
        if crate::maven::settings_file(path) && !named.contains(path.as_str()) && root != "settings"
        {
            continue;
        }
        private |= names_private(&document);
        if root == "project" {
            documents.push((path.as_str(), document));
        }
    }
    if documents.is_empty() {
        return None;
    }
    let poms: BTreeSet<&str> = documents.iter().map(|(path, _)| *path).collect();
    let mut build = match build(files, &poms) {
        Ok(build) => build,
        // What fails here only matters to a build with a repository besides
        // the public ones.
        Err(reason) => {
            if private {
                out.close(reason);
            }
            return None;
        }
    };
    for (path, document) in &documents {
        build
            .poms
            .insert(path, pom(Cow::Borrowed(path), false, document));
    }
    build.index();
    for (wanted, fetched) in fetched {
        let gav = format!("{}:{}:{}", wanted.group, wanted.artifact, wanted.version);
        let shown = crate::origins::shown(&gav).unwrap_or("a parent").to_owned();
        let read = match fetched {
            Fetched::Pom(text) => match roxmltree::Document::parse(text) {
                Ok(document) if document.root_element().tag_name().name() == "project" => {
                    private |= names_private(&document);
                    Ok(pom(Cow::Owned(shown), true, &document))
                }
                _ => Err(format!("the parent POM {shown} does not parse")),
            },
            Fetched::Missing => Err(format!(
                "the parent POM {shown}, which no repository the build declares has"
            )),
            Fetched::Failed(reason) => Err(format!(
                "the parent POM {shown} could not be fetched: {reason}"
            )),
        };
        build.remote.insert(wanted, read);
    }
    build.public = !private;
    Some((build, private))
}

/// What the Maven build `files` hold means for each of its lookups.
pub(crate) fn lookups<'a>(
    files: &'a Files,
    fetched: &'a RemotePoms,
) -> (Repositories, Option<Decider<'a>>) {
    let mut out = Repositories::default();
    let Some((build, private)) = read(files, fetched, &mut out) else {
        return (out, None);
    };
    // Every repository is public: lookups go to the public repositories as
    // they always have, once every parent outside the repository is read.
    if !private
        && build.poms.values().all(|pom| {
            !build.reaches_remote(pom) || build.chain(pom, None, &mut Vec::new()).is_ok()
        })
    {
        return (out, None);
    }
    (
        out,
        Some(Decider {
            build,
            public: !private,
        }),
    )
}

/// The parent POMs outside the repository the Maven build `files` hold
/// needs that are not among `fetched` yet: those of every module's chain,
/// as far as `fetched` leads, whatever repositories the build declares.
pub(crate) fn parents(files: &Files, fetched: &RemotePoms) -> Vec<ParentPom> {
    let Some((build, _)) = read(files, fetched, &mut Repositories::default()) else {
        return Vec::new();
    };
    let mut needs = Vec::new();
    for pom in build.poms.values() {
        let _ = build.chain(pom, None, &mut needs);
    }
    needs.sort();
    needs.dedup();
    needs
}

/// A parent POM a Maven build names that is not in the repository: its
/// coordinates and the repositories Maven fetches it from, in order, as a
/// lookup records them (an entry that is not an https URL is one the Count
/// cannot request).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ParentPom {
    pub group: String,
    pub artifact: String,
    pub version: String,
    pub repositories: Vec<String>,
}

/// What fetching a parent POM gave.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fetched {
    /// Its text, from the first repository that has it.
    Pom(String),
    /// Every repository answered that it has none.
    Missing,
    /// A repository failed or could not be asked, for this reason.
    Failed(String),
}

/// The parent POMs fetched for an extraction, by what was asked for.
pub type RemotePoms = BTreeMap<ParentPom, Fetched>;

/// Whether a POM or settings document names a repository or mirror besides
/// the public ones where Maven reads them, deployment targets aside.
fn names_private(document: &roxmltree::Document<'_>) -> bool {
    document
        .descendants()
        .filter(|n| n.is_element())
        .any(|node| {
            let list = node.parent_element().map(|p| p.tag_name().name());
            matches!(
                (node.tag_name().name(), list),
                ("repository", Some("repositories"))
                    | ("pluginRepository", Some("pluginRepositories"))
                    | ("mirror", Some("mirrors"))
            ) && !node
                .ancestors()
                .any(|a| a.tag_name().name() == "distributionManagement")
                && !matches!(
                    text_of(node, "url").map(|url| Tried::of(&url)),
                    Some(Tried::Url(url)) if crate::gradle::MAVEN_PUBLIC.on_host(&url)
                )
        })
}

/// Decides each Maven dependency's registry from the build.
pub(crate) struct Decider<'a> {
    build: Build<'a>,
    /// Every repository the build reads is public, but a parent outside the
    /// repository could not be read: lookups go to the public repositories
    /// unless a module that resolves the artifact needs that parent.
    public: bool,
}

impl Decider<'_> {
    pub(crate) fn decide(&self, dep: &Dependency) -> Result<Option<Registry>, String> {
        let build = &self.build;
        let Some(pom) = build.poms.get(dep.file.as_str()) else {
            return Err(format!("{} is no POM the Count read", dep.file));
        };
        let contexts = pom
            .contexts
            .get(&dep.package)
            .cloned()
            .unwrap_or_else(|| BTreeSet::from([Context::Dependency]));
        let mut answers = Vec::new();
        // Maven builds each module's model on its own: a POM's parent is
        // resolved for every module below it too, from that module's
        // repositories and those of the POMs between, and so are its
        // dependencies and plugins, with all of the module's.
        let heirs = build.descendants(&pom.path);
        if self.public {
            for module in std::iter::once(pom).chain(heirs.iter().copied()) {
                if build.reaches_remote(module) {
                    build.chain(module, None, &mut Vec::new())?;
                }
            }
            return Ok(None);
        }
        for context in contexts {
            let (kind, until) = match context {
                Context::Parent => (Kind::Repositories, Some(&*pom.path)),
                Context::Dependency => (Kind::Repositories, None),
                Context::Plugin => (Kind::PluginRepositories, None),
            };
            for module in std::iter::once(pom).chain(heirs.iter().copied()) {
                answers.push(
                    build
                        .tried(module, kind, until)
                        .and_then(|tried| crate::origins::tried_registry(&tried, &dep.package)),
                );
            }
        }
        crate::origins::agreed(answers, || {
            format!(
                "modules inheriting {} from {} resolve it from different repositories",
                dep.package, dep.file
            )
        })
    }
}
