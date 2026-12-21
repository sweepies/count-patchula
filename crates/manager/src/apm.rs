//! `apm.yml`: the Git-pinned string entries under `dependencies.apm` and
//! `devDependencies.apm`, written `[host/]owner/repo[/path]#ref`. A tag is
//! looked up as GitHub tags or, on GitLab and Gitea/Forgejo, as forge tags. A
//! commit pin is tracked through the tag in its trailing comment
//! (`owner/repo#<sha> # v2.0.0`), the same way as a GitHub Actions pin.
use crate::*;
use serde_yaml_ng::Value;

const SECTIONS: &[(&str, DependencyKind)] = &[
    ("dependencies", DependencyKind::Production),
    ("devDependencies", DependencyKind::Development),
];

pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Dependency>, String> {
    let locations = text.yaml_locations()?;
    let Some(document) = text.yaml_documents()?.first() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (section, kind) in SECTIONS {
        let Some(entries) = document
            .get(section)
            .and_then(|s| s.get("apm"))
            .and_then(Value::as_sequence)
        else {
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let pointer = format!("/0/{section}/apm/{index}");
            let location = locations.get(&pointer);
            let skip = |value: &str, reason: &str| Skipped {
                manager: Manager::Apm,
                file: path.into(),
                line: location.map(|l| l.line).or_else(|| {
                    locations
                        .iter()
                        .find(|(p, _)| p.starts_with(&format!("{pointer}/")))
                        .map(|(_, l)| l.line)
                }),
                value: value.into(),
                reason: reason.into(),
            };
            let Some(entry) = entry.as_str() else {
                if let Some((value, reason)) = object(entry) {
                    skipped.push(skip(value, reason));
                }
                continue;
            };
            let Some(location) = location else {
                skipped.push(skip(
                    entry,
                    "the entry is not a plain scalar the Count can edit in place",
                ));
                continue;
            };
            match dependency(path, text, entry, location, *kind) {
                Ok(Some(dep)) => out.push(dep),
                Ok(None) => {}
                Err(reason) => skipped.push(skip(entry, reason)),
            }
        }
    }
    Ok(out)
}

/// The spellings APM reads as a path on the machine, not as a package
/// reference: `./`, `../`, an absolute path or a home path, with either
/// slash.
const LOCAL_PREFIXES: [&str; 7] = ["./", "../", "/", "~/", ".\\", "..\\", "~\\"];

fn local(entry: &str) -> bool {
    LOCAL_PREFIXES.iter().any(|p| entry.starts_with(p))
}

/// Every path on the machine `apm.yml` tells `apm install` to read a
/// package from, as written: the local entries of `dependencies.apm` and
/// `devDependencies.apm` in either form, the local sources `replace` rules
/// substitute, and local marketplaces. The first two resolve against the
/// directory of the manifest that declares them. An unreadable manifest is
/// an error: its paths cannot be vouched for.
pub fn local_paths(text: &str) -> Result<Vec<String>, String> {
    let text = Lines::new(text);
    let Some(document) = text.yaml_documents()?.first() else {
        return Ok(Vec::new());
    };
    let field =
        |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    let list = |value: Option<&Value>| {
        value
            .and_then(Value::as_sequence)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .to_vec()
    };
    let mut paths = Vec::new();
    for (section, _) in SECTIONS {
        for entry in list(document.get(section).and_then(|s| s.get("apm"))) {
            match entry.as_str() {
                Some(entry) if local(entry) => paths.push(entry.to_owned()),
                Some(_) => {}
                None if entry.get("git").is_none() => paths.extend(field(&entry, "path")),
                None => {}
            }
        }
    }
    for rule in list(document.get("replace")) {
        paths.extend(rule.get("with").and_then(|with| field(with, "path")));
    }
    for marketplace in list(document.get("marketplaces")) {
        paths
            .extend(field(&marketplace, "source").filter(|source| {
                local(source) || source.to_ascii_lowercase().starts_with("file:")
            }));
    }
    Ok(paths)
}

/// Every local path `apm.lock.yaml` records a package was read from.
pub fn locked_local_paths(lock: &str) -> Result<Vec<String>, String> {
    fn walk(value: &Value, paths: &mut Vec<String>) {
        match value {
            Value::Mapping(mapping) => {
                for (key, value) in mapping {
                    match (key.as_str(), value.as_str()) {
                        (Some("local_path" | "anchored_local_path"), Some(path)) => {
                            paths.push(path.to_owned());
                        }
                        _ => walk(value, paths),
                    }
                }
            }
            Value::Sequence(sequence) => sequence.iter().for_each(|value| walk(value, paths)),
            Value::Tagged(tagged) => walk(&tagged.value, paths),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    let mut paths = Vec::new();
    for document in Lines::new(lock).yaml_documents()? {
        walk(document, &mut paths);
    }
    Ok(paths)
}

/// Why an object entry is not updated, or `None` for a local path.
fn object(entry: &Value) -> Option<(&str, &'static str)> {
    let field = |key: &str| entry.get(key).and_then(Value::as_str);
    if let Some(git) = field("git") {
        return Some((
            git,
            "object entries are not updated; write the entry as owner/repo#tag",
        ));
    }
    if let Some(id) = field("id").or_else(|| field("registry")) {
        return Some((id, "registry entries have no Count datasource"));
    }
    if let Some(name) = field("marketplace").and(field("name")) {
        return Some((name, "marketplace entries have no Count datasource"));
    }
    None
}

fn dependency(
    path: &str,
    text: &Lines<'_>,
    entry: &str,
    location: &Location,
    kind: DependencyKind,
) -> Result<Option<Dependency>, &'static str> {
    if local(entry) {
        return Ok(None);
    }
    if entry.contains("://") || entry.starts_with("git@") {
        return Err("URL entries are not updated; write the entry as [host/]owner/repo#tag");
    }
    let Some((name, reference)) = entry.split_once('#') else {
        return Err("no #ref to update; the lockfile pins its commit");
    };
    let mut segments = name.split('/');
    let first = segments.next().unwrap_or_default();
    let host = first.contains('.').then(|| first.to_ascii_lowercase());
    let (owner, repo) = if host.is_some() {
        (segments.next(), segments.next())
    } else {
        (Some(first), segments.next())
    };
    let valid = |s: &&str| {
        !s.is_empty()
            && !matches!(*s, "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
    };
    let (Some(owner), Some(repo)) = (owner.filter(valid), repo.filter(valid)) else {
        return Err("not an owner/repo reference");
    };
    let (source, package) = match host.as_deref() {
        None | Some("github.com") => (Source::GithubTags, format!("{owner}/{repo}")),
        Some(host) if host.contains(':') => {
            return Err("hosts with a custom port have no Count datasource");
        }
        Some(host)
            if host == "gitlab.com"
                || host.split('.').any(|l| l == "gitlab")
                || gitea_host(host) =>
        {
            (Source::ForgeTags, format!("{host}/{owner}/{repo}"))
        }
        Some(_) => return Err("the host has no Count datasource for its tags"),
    };
    let comment = trailing_comment(text, location).map(|range| &text[range]);
    let hex = reference.bytes().all(|b| b.is_ascii_hexdigit());
    let (digest, version) = if commit_hash(reference) {
        let tag = comment.and_then(|c| c[1..].split_whitespace().next());
        let Some(version) = tag.filter(|v| actions::version_comment(v)) else {
            return Err("commit pin has no tag comment to track");
        };
        (Some(reference.to_owned()), version)
    } else if (7..40).contains(&reference.len()) && hex {
        return Err("short commit pins are not updated; pin the full commit with a tag comment");
    } else if actions::version_comment(reference) {
        (None, reference)
    } else {
        return Err("the ref is a branch or a tag that is not a version");
    };
    // A pin adds a tag comment, which would swallow the rest of a flow list.
    if in_flow_list(text, location) {
        return Err("entries in a flow-style list are not edited in place");
    }
    // The located range takes in a trailing comment, which carries the tag of a
    // commit pin and is rewritten with it.
    let end = trailing_comment(text, location).map_or(location.end, |range| range.end);
    Ok(Some(Dependency {
        cooldown: None,
        manager: Manager::Apm,
        file: path.into(),
        location: Location::new(text, location.start, end, location.pointer.clone()),
        form: EditForm::Scalar(Syntax::Bare),
        name: name.into(),
        package,
        kind,
        current: version.into(),
        resolved: Some(version.into()),
        digest,
        source,
        scheme: Scheme::Loose,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }))
}

/// The comment after an entry on its line, from its `#`, when the whitespace
/// before it ends in a space: where the edit splits a scalar from its comment.
fn trailing_comment(text: &str, location: &Location) -> Option<std::ops::Range<usize>> {
    let rest = &text[location.end..];
    let rest = rest.lines().next().unwrap_or_default().trim_end();
    let hash = rest.find('#')?;
    (hash > 0 && rest[..hash].trim().is_empty() && rest[..hash].ends_with(' '))
        .then(|| location.end + hash..location.end + rest.len())
}

/// Whether an entry sits in a `[...]` list: the token before it, past any
/// anchor or tag, opens the list or separates its items.
fn in_flow_list(text: &str, location: &Location) -> bool {
    let mut before = text[..location.start].trim_end();
    if let Some((rest, token)) = before.rsplit_once(char::is_whitespace)
        && token.starts_with(['&', '!'])
    {
        before = rest.trim_end();
    }
    before.ends_with(['[', ','])
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            written: Written::Tag,
            unversioned: Unversioned {
                looked_up: matches!(dep.source, Source::GithubTags | Source::ForgeTags),
                ..Proposing::BASE.unversioned
            },
            pin: Pin {
                commit: matches!(dep.source, Source::GithubTags | Source::ForgeTags),
                comment: matches!(dep.source, Source::GithubTags | Source::ForgeTags),
                needs_digest: true,
                from_catalog: matches!(dep.source, Source::GithubTags | Source::ForgeTags),
                checksum: false,
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        // APM reads no other name: a directory without `apm.yml` is no
        // APM package, whatever else it holds.
        crate::roles::leaf(path) == crate::roles::APM_YML
    }
    fn prepare<'a>(
        &self,
        _scanner: &'a Scanner,
        _files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        Ok(Prepared::each(extract))
    }
}
