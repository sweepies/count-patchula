//! `composer.json` `require` and `require-dev`, resolved from `composer.lock`.
//! Platform packages (`php`, `ext-*`, `lib-*`, Composer's APIs) are not
//! updated.
//!
//! Where each package comes from follows `crate::origins`. What
//! `composer.lock` records wins: Packagist's download notifications mark a
//! package from Packagist, and a package from another Composer registry is
//! looked up in the project's repositories without Packagist. An unrecorded
//! package is looked up as Composer would find it: in the repositories
//! `composer.json` configures, in order, then Packagist unless it is turned
//! off, skipping those whose `only` or `exclude` filters leave it out. The
//! first canonical repository that has it is the last one asked
//! (`patchula_config::COMPOSER`). A path or inline `package` repository that
//! provides the package first leaves it alone; a VCS or artifact repository,
//! which may provide any package, fails the lookup when Composer would ask
//! it. A stale lock is Composer's to catch: the update stage resolves with
//! the real `composer.json`.
use crate::origins::{Named, Origin, Origins, Public};
use crate::*;
use jsonc_parser::common::Ranged;
use std::collections::BTreeSet;

fn platform(name: &str) -> bool {
    !name.contains('/')
        || name.starts_with("ext-")
        || name.starts_with("lib-")
        || matches!(name, "composer-plugin-api" | "composer-runtime-api")
}

fn locked(lock: Option<&str>) -> BTreeMap<String, String> {
    let Some(value) = lock.and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok()) else {
        return BTreeMap::new();
    };
    ["packages", "packages-dev"]
        .iter()
        .filter_map(|k| value[k].as_array())
        .flatten()
        .filter_map(|p| {
            let version = p["version"].as_str()?;
            Some((
                p["name"].as_str()?.to_ascii_lowercase(),
                version.to_string(),
            ))
        })
        .collect()
}

pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    files: &Files,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Dependency>, String> {
    if crate::roles::leaf(path) != "composer.json" {
        return Ok(Vec::new());
    }
    let root = jsonc_parser::parse_to_ast(text, &Default::default(), &Default::default())
        .map_err(|e| e.to_string())?
        .value
        .ok_or("empty composer.json")?;
    let object = root.as_object().ok_or("composer.json must be an object")?;
    let lock_path = format!(
        "{}composer.lock",
        path.strip_suffix("composer.json").unwrap_or("")
    );
    let mut origins = Origins::default();
    let mut lock_text = files.get(&lock_path);
    let manifest = match manifest(path, text, files) {
        Ok(manifest) => {
            if manifest.unlocked {
                lock_text = None;
            }
            Some(manifest)
        }
        Err(unread) => {
            origins.uncertain.push(unread);
            None
        }
    };
    let lock_versions = locked(lock_text.and_then(|l| l.read().ok()));
    // Repositories the Count cannot see, which the merge plugin or a
    // Composer plugin can add: a package the lock does not record could come
    // from one.
    let mut open = manifest.as_ref().and_then(|m| m.merged.clone());
    // An unread lock reads as one the Count cannot parse: lookups it could
    // steer fail.
    match lock_text.map(|l| l.read().ok().and_then(lock)) {
        None => {}
        Some(Some(Lock {
            mut recorded,
            plugins,
        })) => {
            if plugins {
                open.get_or_insert(Named::Unusable(format!(
                    "Composer plugins in {lock_path}, which can add repositories"
                )));
            }
            // A package from a Composer registry other than Packagist is
            // looked up where Composer would find it, Packagist left out.
            if let Some(manifest) = manifest.as_ref().filter(|_| open.is_none()) {
                for (name, origin) in &mut recorded {
                    if matches!(origin, Origin::Index(Named::Unusable(_))) {
                        *origin = manifest.origin(name, false);
                    }
                }
            }
            origins.locks.push(recorded.into());
        }
        Some(None) => origins.uncertain.push(Named::Unusable(format!(
            "{lock_path}, which the Count cannot read"
        ))),
    }
    let mut out = Vec::new();
    for (field, kind) in [
        ("require", DependencyKind::Production),
        ("require-dev", DependencyKind::Development),
    ] {
        let Some(requirements) = object.get_object(field) else {
            continue;
        };
        for prop in &requirements.properties {
            let name = prop.name.as_str();
            let Some(value) = prop.value.as_string_lit() else {
                continue;
            };
            let (start, end) = (value.start(), value.end());
            // Escapes, local `dev-` branches and `*` are not version pins.
            if platform(name)
                || end - start != value.value.len() + 2
                || value.value.starts_with("dev-")
                || value.value.trim() == "*"
            {
                continue;
            }
            out.push(Dependency {
                cooldown: None,
                manager: Manager::Composer,
                file: path.into(),
                location: Location::new(
                    text,
                    start + 1,
                    end - 1,
                    format!("/{field}/{}", pointer_token(name)),
                ),
                form: EditForm::Scalar(Syntax::Inner),
                name: name.into(),
                package: name.to_ascii_lowercase(),
                kind,
                current: value.value.to_string(),
                resolved: lock_versions.get(&name.to_ascii_lowercase()).cloned(),
                digest: None,
                source: Source::Packagist,
                scheme: Scheme::Composer,
                extract: None,
                lockfiles: Vec::new(),
                subpath: None,
                registry: None,
            });
        }
    }
    // A package the lock does not record is found the way Composer finds
    // it. One a path or inline repository provides first is never looked
    // up, whatever the lock says: inline data can claim any origin.
    if let Some(manifest) = &manifest {
        for dep in &out {
            if manifest.origin(&dep.package, true) == Origin::Other {
                origins.outside.insert(dep.package.clone());
            }
            let recorded = origins
                .locks
                .iter()
                .any(|lock| lock.contains_key(&dep.package));
            if !recorded {
                let origin = match &open {
                    Some(open) => Origin::Index(open.clone()),
                    None => manifest.origin(&dep.package, true),
                };
                origins.declared.insert(dep.package.clone(), origin);
            }
        }
    }
    skipped.extend(origins::skipped(
        Manager::Composer,
        origins.assign(&mut out, &PACKAGIST),
        NOT_FROM_PACKAGIST,
    ));
    Ok(out)
}

/// Packagist, for `crate::origins`.
pub(crate) const PACKAGIST: Public = Public {
    source: Source::Packagist,
    label: "https://packagist.org",
    hosts: &["packagist.org", "repo.packagist.org"],
};

/// Why a package not from a Composer registry is skipped.
const NOT_FROM_PACKAGIST: &str = "comes from a path or inline package repository, or from one composer.lock records as no Composer registry (a VCS or artifact repository, or a registry without download notifications), so it is not looked up";

/// What `composer.json` says about repositories.
struct Manifest {
    /// The repositories Composer asks, in its order, Packagist included
    /// unless it is turned off.
    repositories: Vec<Repository>,
    /// `config.lock` is false, so Composer ignores `composer.lock`.
    unlocked: bool,
    /// The merge plugin's files, which can add repositories.
    merged: Option<Named>,
}

/// One repository Composer asks, with the filters on what it may provide.
struct Repository {
    kind: Kind,
    /// Whether Composer stops at it for a package it has.
    canonical: bool,
    /// `only`: the packages it may provide, as Composer patterns.
    only: Option<Vec<String>>,
    /// `exclude`: the packages it may not provide.
    exclude: Vec<String>,
}

enum Kind {
    /// A Composer repository: Packagist, a URL, or one the Count cannot
    /// read.
    Composer(Named),
    /// A path or inline `package` repository and the packages it provides.
    Local(BTreeSet<String>),
    /// A repository that may provide any package, which the Count cannot
    /// read (VCS, artifact, a path it cannot follow, an unknown type), by
    /// how a report names it.
    Opaque(String),
}

impl Repository {
    /// Whether its filters let it provide `package`.
    fn allows(&self, package: &str) -> bool {
        let matches = |patterns: &[String]| {
            patterns
                .iter()
                .any(|p| patchula_config::composer_pattern(p, package))
        };
        self.only.as_deref().is_none_or(matches) && !matches(&self.exclude)
    }
}

impl Manifest {
    /// Where Composer would find `package`: the repositories it would ask,
    /// in order (Packagist only when `packagist` is set), or none at all
    /// when a local repository provides it first.
    fn origin(&self, package: &str, packagist: bool) -> Origin {
        let mut entries: Vec<(String, bool)> = Vec::new();
        let mut public = true;
        for repository in self.repositories.iter().filter(|r| r.allows(package)) {
            let entry = match &repository.kind {
                Kind::Composer(Named::Public) if !packagist => continue,
                Kind::Composer(Named::Public) => PACKAGIST_REPOSITORY.to_owned(),
                Kind::Composer(Named::Url(url)) => {
                    public = false;
                    url.clone()
                }
                Kind::Composer(Named::Unusable(url)) => {
                    public = false;
                    format!("[the Composer repository {}]", url.replace(", ", ","))
                }
                Kind::Opaque(label) => {
                    public = false;
                    format!("[{}]", label.replace(", ", ","))
                }
                Kind::Local(provided) if provided.contains(package) => {
                    if entries.is_empty() {
                        return Origin::Other;
                    }
                    public = false;
                    format!("[a local repository that provides {package}]")
                }
                Kind::Local(_) => continue,
            };
            entries.push((entry, repository.canonical));
        }
        // What comes after a canonical repository is still asked when it
        // does not have the package; the last one's flag changes nothing.
        if let Some(last) = entries.last_mut() {
            last.1 = true;
        }
        match entries.as_slice() {
            [] => Origin::Index(Named::Unusable(format!(
                "no repository in composer.json may provide {package}"
            ))),
            _ if public => Origin::Index(Named::Public),
            [(entry, _)] if entry.starts_with('[') => {
                Origin::Index(Named::Unusable(entry.trim_matches(['[', ']']).to_owned()))
            }
            [(entry, _)] => Origin::Index(Named::Url(entry.clone())),
            entries => Origin::Index(Named::Url(format!(
                "{}{}",
                patchula_config::COMPOSER,
                entries
                    .iter()
                    .map(|(entry, canonical)| if *canonical {
                        entry.clone()
                    } else {
                        format!("{entry}{}", patchula_config::NOT_CANONICAL)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }
}

/// Packagist's repository, as a lookup names it.
const PACKAGIST_REPOSITORY: &str = "https://repo.packagist.org";

/// Read `composer.json` as Composer does, as strict JSON: a file only a
/// JSON-with-comments parser takes is unreadable. Its repositories come in
/// the order Composer asks them, which `merge` works out.
fn manifest(path: &str, text: &str, files: &Files) -> Result<Manifest, Named> {
    let unread = || Named::Unusable(format!("{path}, which the Count cannot read as JSON"));
    let json = serde_json::from_str::<serde_json::Value>(text).map_err(|_| unread())?;
    let merged = json
        .pointer("/extra/merge-plugin")
        .map(|_| Named::Unusable(format!("the merge plugin's files in {path}")));
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    let mut ordered = Vec::new();
    for entry in merge(repositories(text).ok_or_else(unread)?) {
        ordered.push(match entry {
            Merged::Packagist => Repository {
                kind: Kind::Composer(Named::Public),
                canonical: true,
                only: None,
                exclude: Vec::new(),
            },
            Merged::Declared(entry) => repository(&entry, dir, files).ok_or_else(unread)?,
        });
    }
    Ok(Manifest {
        repositories: ordered,
        unlocked: json.pointer("/config/lock") == Some(&serde_json::Value::Bool(false)),
        merged,
    })
}

/// One repository `merge` leaves in Composer's list.
#[derive(Debug, PartialEq)]
enum Merged {
    /// The default Packagist.
    Packagist,
    /// An entry `composer.json` declares.
    Declared(serde_json::Value),
}

/// The repositories Composer asks, in its order, from `composer.json`'s
/// `repositories` entries, the way Composer's `Config::merge` lays them
/// over its default list (Packagist, keyed `packagist.org`). A list entry
/// is keyed by its index, as in PHP. It walks the entries from the last to
/// the first, so each lands before the ones after it and the default ends
/// up last:
///
/// - `false` under a key, or an object holding only `"name": false`,
///   removes the repository of that key or name (`packagist` names
///   Packagist) from what is already laid down: entries after it in the
///   file, and the default.
/// - A Composer repository whose URL matches
///   `^https?://(?:[a-z0-9-.]+\.)?packagist.org(/|$)` removes the default.
/// - An entry whose key is already laid down replaces that entry where it
///   stands: keyed `packagist.org` or `packagist`, it takes the default's
///   place at the end.
fn merge(entries: Vec<(Option<String>, serde_json::Value)>) -> Vec<Merged> {
    static PACKAGIST_URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // PCRE's `$` also matches before a final newline.
        regex::Regex::new(r"^https?://(?:[a-z0-9-.]+\.)?packagist.org(?:/|\n?\z)")
            .expect("valid regex")
    });
    // Laid down from the last entry to the first, as Composer reverses its
    // list while merging.
    let mut laid: Vec<(String, Merged)> = vec![("packagist.org".to_owned(), Merged::Packagist)];
    // PHP's `isset` misses a key whose value is null, so such an entry stays.
    let disable = |laid: &mut Vec<(String, Merged)>, name: &str| {
        let set = |laid: &[(String, Merged)], name: &str| {
            laid.iter().any(|(key, entry)| {
                key == name && entry != &Merged::Declared(serde_json::Value::Null)
            })
        };
        let name = if !set(laid, name) && name == "packagist" {
            "packagist.org"
        } else {
            name
        };
        if set(laid, name) {
            laid.retain(|(key, _)| key != name);
        }
    };
    let keyed: Vec<(String, serde_json::Value)> = entries
        .into_iter()
        .enumerate()
        .map(|(index, (key, entry))| (key.unwrap_or_else(|| index.to_string()), entry))
        .collect();
    for (key, entry) in keyed.into_iter().rev() {
        if entry == serde_json::Value::Bool(false) {
            disable(&mut laid, &key);
            continue;
        }
        if let serde_json::Value::Object(map) = &entry
            && map.len() == 1
            && let Some((name, serde_json::Value::Bool(false))) = map.iter().next()
        {
            disable(&mut laid, name);
            continue;
        }
        if entry.get("type").and_then(|t| t.as_str()) == Some("composer")
            && entry
                .get("url")
                .and_then(|u| u.as_str())
                .is_some_and(|url| PACKAGIST_URL.is_match(url))
        {
            disable(&mut laid, "packagist.org");
        }
        let key = match key.as_str() {
            "packagist" => "packagist.org".to_owned(),
            _ => key,
        };
        match laid.iter_mut().find(|(laid, _)| laid == &key) {
            Some((_, slot)) => *slot = Merged::Declared(entry),
            None => laid.push((key, Merged::Declared(entry))),
        }
    }
    laid.into_iter().rev().map(|(_, entry)| entry).collect()
}

/// Composer repository keys that do not change which packages it provides
/// or how they are fetched.
const COMPOSER_KEYS: [&str; 7] = [
    "type",
    "url",
    "canonical",
    "only",
    "exclude",
    "security-advisories",
    "name",
];

/// One `repositories` entry as Composer reads it; none when it is not one
/// Composer would take.
fn repository(entry: &serde_json::Value, dir: &str, files: &Files) -> Option<Repository> {
    let map = entry.as_object()?;
    let patterns = |key: &str| -> Option<Option<Vec<String>>> {
        match map.get(key) {
            None => Some(None),
            Some(serde_json::Value::Array(values)) => values
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .map(Some),
            Some(_) => None,
        }
    };
    let only = patterns("only")?;
    let exclude = patterns("exclude")?;
    // Composer refuses a repository with both.
    if only.is_some() && exclude.is_some() {
        return None;
    }
    let canonical = match map.get("canonical") {
        None => true,
        Some(value) => value.as_bool()?,
    };
    let url = map.get("url").and_then(|url| url.as_str());
    let kind = match map.get("type").and_then(|t| t.as_str()) {
        Some("composer") => match url {
            // Stream options (headers, TLS settings) are fetches the Count
            // does not reproduce.
            Some(_) if map.keys().any(|key| !COMPOSER_KEYS.contains(&key.as_str())) => {
                Kind::Opaque("a Composer repository with options the Count does not follow".into())
            }
            Some(url) => Kind::Composer(Named::parse(url, &PACKAGIST)),
            None => return None,
        },
        Some("path") => match url.and_then(|url| path_packages(dir, url, files)) {
            Some(provided) => Kind::Local(provided),
            None => Kind::Opaque("a path repository the Count cannot follow".into()),
        },
        Some("package") => {
            let packages = match map.get("package")? {
                serde_json::Value::Array(packages) => packages.iter().collect(),
                package => vec![package],
            };
            let names = packages
                .into_iter()
                .map(|p| Some(p.get("name")?.as_str()?.to_ascii_lowercase()))
                .collect::<Option<BTreeSet<_>>>()?;
            Kind::Local(names)
        }
        Some("artifact") => Kind::Opaque("an artifact repository".into()),
        // Composer's schema requires a type.
        None => return None,
        Some(
            "vcs" | "git" | "github" | "gitlab" | "bitbucket" | "git-bitbucket" | "hg" | "fossil"
            | "svn" | "perforce",
        ) => Kind::Opaque("a VCS repository".into()),
        Some(_) => Kind::Opaque("a repository of a type the Count does not read".into()),
    };
    Some(Repository {
        kind,
        canonical,
        only,
        exclude: exclude.unwrap_or_default(),
    })
}

/// The packages a path repository at `url`, relative to `dir`, provides:
/// the name in each `composer.json` its path or `*` pattern reaches in the
/// checkout. None when the path leaves the repository, uses other glob
/// syntax, reaches nothing the Count read, or reaches a `composer.json` the
/// Count cannot read.
fn path_packages(dir: &str, url: &str, files: &Files) -> Option<BTreeSet<String>> {
    if url.starts_with('/') || url.contains(['?', '[', '{', '\\', ':']) {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in url.trim_end_matches('/').split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    let glob = parts.iter().any(|p| p.contains('*'));
    let mut provided = BTreeSet::new();
    let mut reached = false;
    for (file, text) in files {
        let Some(folder) = file.strip_suffix("composer.json") else {
            continue;
        };
        let folder: Vec<&str> = folder.split('/').filter(|p| !p.is_empty()).collect();
        if folder.len() != parts.len()
            || !folder
                .iter()
                .zip(&parts)
                .all(|(name, pattern)| patchula_config::wildcard(pattern, name))
        {
            continue;
        }
        reached = true;
        let json: serde_json::Value = serde_json::from_str(text.read().ok()?).ok()?;
        provided.insert(json.get("name")?.as_str()?.to_ascii_lowercase());
    }
    (reached || glob).then_some(provided)
}

/// A `composer.json`'s `repositories` entries in the file's order, each
/// with its key when the field is an object, as the lookup origin, the
/// public verdict and the credential scan all read them. A key given twice
/// keeps its first place and its last value, as PHP's `json_decode` reads
/// it, and of the field given twice the last one counts. Empty when the
/// field is absent; `None` when the text is not a JSON object or the field
/// is neither a list nor an object, which Composer's schema refuses.
pub(crate) fn repositories(text: &str) -> Option<Vec<(Option<String>, serde_json::Value)>> {
    use serde::de::{Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
    type Entries = Vec<(Option<String>, serde_json::Value)>;
    struct Document(Entries);
    /// The field's entries, or none when it is not a list or an object.
    struct Field(Option<Entries>);
    impl<'de> serde::Deserialize<'de> for Document {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Fields;
            impl<'de> Visitor<'de> for Fields {
                type Value = Document;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a JSON object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Document, A::Error> {
                    let mut field = Field(Some(Vec::new()));
                    while let Some(key) = map.next_key::<String>()? {
                        if key == "repositories" {
                            field = map.next_value::<Field>()?;
                        } else {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                    field
                        .0
                        .map(Document)
                        .ok_or_else(|| A::Error::custom("repositories is not a list or an object"))
                }
            }
            deserializer.deserialize_map(Fields)
        }
    }
    impl<'de> serde::Deserialize<'de> for Field {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Repositories;
            impl<'de> Visitor<'de> for Repositories {
                type Value = Field;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a list or object of repositories")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Field, A::Error> {
                    let mut entries = Vec::new();
                    while let Some(entry) = seq.next_element()? {
                        entries.push((None, entry));
                    }
                    Ok(Field(Some(entries)))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Field, A::Error> {
                    let mut entries: Entries = Vec::new();
                    while let Some((key, entry)) = map.next_entry::<String, serde_json::Value>()? {
                        match entries.iter_mut().find(|(k, _)| k.as_ref() == Some(&key)) {
                            Some((_, slot)) => *slot = entry,
                            None => entries.push((Some(key), entry)),
                        }
                    }
                    Ok(Field(Some(entries)))
                }
                fn visit_unit<E: Error>(self) -> Result<Field, E> {
                    Ok(Field(None))
                }
                fn visit_bool<E: Error>(self, _: bool) -> Result<Field, E> {
                    Ok(Field(None))
                }
                fn visit_i64<E: Error>(self, _: i64) -> Result<Field, E> {
                    Ok(Field(None))
                }
                fn visit_u64<E: Error>(self, _: u64) -> Result<Field, E> {
                    Ok(Field(None))
                }
                fn visit_f64<E: Error>(self, _: f64) -> Result<Field, E> {
                    Ok(Field(None))
                }
                fn visit_str<E: Error>(self, _: &str) -> Result<Field, E> {
                    Ok(Field(None))
                }
            }
            deserializer.deserialize_any(Repositories)
        }
    }
    serde_json::from_str::<Document>(text).ok().map(|d| d.0)
}

/// The Packagist switch a `repositories` entry is, if it is one:
/// `"packagist.org": false`, as a keyed entry or an object of its own.
pub(crate) fn packagist_switch(key: Option<&str>, entry: &serde_json::Value) -> Option<bool> {
    let packagist = |key: &str| matches!(key, "packagist.org" | "packagist");
    match (key, entry) {
        (Some(key), serde_json::Value::Bool(on)) if packagist(key) => Some(*on),
        (_, serde_json::Value::Object(map)) if map.len() == 1 => map
            .iter()
            .next()
            .filter(|(key, _)| packagist(key))
            .and_then(|(_, on)| on.as_bool()),
        _ => None,
    }
}

/// What `composer.lock` records.
struct Lock {
    recorded: BTreeMap<String, Origin>,
    /// Whether it holds a Composer plugin, which can add repositories.
    plugins: bool,
}

/// Read `composer.lock`. Composer marks a package from a Composer registry
/// with that registry's `notification-url`; Packagist's is
/// `https://packagist.org/downloads/`. A path package, one downloaded from a
/// local file (an artifact), or one with no `notification-url` (from a VCS
/// or inline repository) does not come from a registry. None when the file
/// is not a lock the Count can read.
fn lock(lock: &str) -> Option<Lock> {
    let lock = serde_json::from_str::<serde_json::Value>(lock).ok()?;
    lock.as_object()?;
    let mut origins = BTreeMap::<String, Vec<Origin>>::new();
    let mut plugins = false;
    for key in ["packages", "packages-dev"] {
        // `composer update --no-dev` writes a null `packages-dev`.
        let packages = match lock.get(key) {
            None | Some(serde_json::Value::Null) => continue,
            Some(packages) => packages.as_array()?,
        };
        for package in packages {
            let name = package.get("name")?.as_str()?.to_ascii_lowercase();
            let text = |pointer: &str| package.pointer(pointer).and_then(|v| v.as_str());
            plugins |= text("/type") == Some("composer-plugin");
            let local = [text("/dist/type"), text("/source/type")].contains(&Some("path"))
                || text("/dist/url").is_some_and(|url| crate::web_host(url).is_none());
            let origin = if local {
                Origin::Other
            } else {
                match package.get("notification-url") {
                    None => Origin::Other,
                    Some(serde_json::Value::String(url)) if PACKAGIST.is_public(url) => {
                        Origin::Index(Named::Public)
                    }
                    Some(serde_json::Value::String(url)) => {
                        Origin::Index(Named::Unusable(format!(
                            "the Composer repository of {}",
                            patchula_mise::redacted(url)
                        )))
                    }
                    Some(_) => return None,
                }
            };
            origins.entry(name).or_default().push(origin);
        }
    }
    let recorded = origins
        .into_iter()
        .filter_map(|(name, entries)| Some((name, Origin::of(entries)?)))
        .collect();
    Some(Lock { recorded, plugins })
}

/// Whether `text` parses as `composer.lock` and holds a Composer plugin
/// package, which can add repositories and run code the file does not
/// name.
pub(crate) fn lock_has_plugins(text: &str) -> Option<bool> {
    lock(text).map(|lock| lock.plugins)
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            lock: crate::Lock {
                keeps_ranges: true,
                movable: dep.source == Source::Packagist,
                ..Proposing::BASE.lock
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        matches!(
            crate::roles::leaf(path),
            crate::roles::COMPOSER_JSON | crate::roles::COMPOSER_LOCK
        )
    }
    fn prepare<'a>(
        &self,
        _scanner: &'a Scanner,
        files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        Ok(Prepared::each(move |path, text, skipped| {
            extract(path, text, files, skipped)
        }))
    }
}
