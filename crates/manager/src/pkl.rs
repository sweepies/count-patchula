//! Pkl modules: the `package://` URIs their `amends`, `extends` and
//! `import` clauses name, looked up in the `pkl` source.
//!
//! Pkl reads `package://<host>/<path>@<version>` from any host, fetching
//! its metadata from `https://<host>/<path>@<version>`, and so does the
//! Count. The package is the URI without its scheme and version, which
//! `PklPackage` reads back; three forms name the GitHub releases that list
//! the package's versions themselves:
//!
//! - `package://github.com/<owner>/<repo>/releases/download/<tag>/<name>@<version>`
//! - `package://pkg.pkl-lang.org/github.com/<owner>/<repo>/<name>@<version>`
//! - `package://pkg.pkl-lang.org/<project>/<name>@<version>`
//!
//! A release URI writes the version twice, in the tag and after the `@`:
//! each is an occurrence of the one declaration, so the report merges them
//! and one update edits both. A URI that pins a checksum,
//! `@<version>::sha256:<hex>`, records it as the dependency's digest, and
//! the occurrence after the `@` covers the checksum too, so an update
//! writes the new version's.
//!
//! A `PklProject` declares its packages in `dependencies`, read without
//! evaluating the project ([`patchula_config::pkl_project`]): each entry's
//! `uri` is a package URI as above, and a `checksums { sha256 = … }` block,
//! which takes the place of a checksum in the URI there, is the
//! dependency's digest and a further occurrence an update rewrites. A local
//! dependency (`import("…")`) is skipped: its lock entry and its packages
//! are another project's, which the lockfile run does not render.
use crate::*;
use patchula_config::{
    PklPackage, PklProjectSource, VERSION_PLACEHOLDER, pkl_authority, pkl_package, pkl_semver,
};

/// The file name of a Pkl project.
pub const PKL_PROJECT: &str = "PklProject";
/// The lock `pkl project resolve` writes beside it.
pub const PKL_PROJECT_LOCK: &str = "PklProject.deps.json";

const HOST: &str = "package URI host is not a DNS name, with an optional port";
const PATH: &str = "package URI path is not plain segments of letters, digits and `._+@-`";
const CHECKSUM: &str = "package URI checksum is not `sha256:` and 64 lowercase hex digits";
const ESCAPED: &str = "package URIs written with escapes or as a text block are not supported";
const VERSION: &str = "package version is not a semantic version";
const NOT_PACKAGE: &str = "PklProject dependency URI is not a `package://` URI";
const PROJECT_CHECKSUM: &str = "PklProject dependency URI pins a checksum, which Pkl refuses there; it belongs in a `checksums` block";
const FRAGMENT: &str = "PklProject dependency URI has a fragment, which Pkl refuses there";
const LOCAL: &str = "local project dependencies are not followed: the lock records the other project's own package and dependencies, which the Count does not read";

/// A package URI read: the package, its name, version and checksum, and the
/// byte ranges of each copy of the version within the URI, the one after
/// the `@` running through the checksum.
#[derive(Debug)]
struct Read {
    package: String,
    name: String,
    version: String,
    checksum: Option<String>,
    spans: Vec<std::ops::Range<usize>>,
}

/// Whether `hex` is a SHA-256 as Pkl writes and compares it: 64 lowercase
/// hex digits.
fn sha256(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The package `uri` imports, or why it is skipped. `None` for an import
/// that is no package URI.
fn read(uri: &str) -> Option<Result<Read, &'static str>> {
    let rest = uri.strip_prefix("package://")?;
    Some((|| {
        let base = &rest[..rest.find('#').unwrap_or(rest.len())];
        let (host, path) = base.split_once('/').ok_or(HOST)?;
        if !pkl_authority(host) {
            return Err(HOST);
        }
        if path.contains('?') {
            return Err(PATH);
        }
        let (path, checksum) = match path.split_once("::") {
            Some((path, checksum)) => (path, Some(checksum)),
            None => (path, None),
        };
        let checksum = checksum
            .map(|checksum| {
                checksum
                    .strip_prefix("sha256:")
                    .filter(|hex| sha256(hex))
                    .ok_or(CHECKSUM)
            })
            .transpose()?;
        let (path_base, version) = path.rsplit_once('@').ok_or(PATH)?;
        if !pkl_semver(version) {
            return Err(VERSION);
        }
        // Byte offsets in `uri`: the path starts after `package://<host>/`.
        let path_at = "package://".len() + host.len() + 1;
        let version_at = path_at + path_base.len() + 1;
        let parts: Vec<&str> = path_base.split('/').collect();
        let name = parts.last().copied().unwrap_or_default();
        let version_end =
            version_at + version.len() + checksum.map_or(0, |hex| "::sha256:".len() + hex.len());
        let mut spans = Vec::with_capacity(2);
        spans.push(version_at..version_end);
        let released = match (host, parts.as_slice()) {
            ("github.com", [owner, repo, "releases", "download", tag, _]) => {
                patchula_config::tag_affixes(tag, version).and_then(|(prefix, suffix)| {
                    let package = format!(
                        "github.com/{owner}/{repo}/releases/download/{prefix}{VERSION_PLACEHOLDER}{suffix}/{name}"
                    );
                    PklPackage::parse(&package)?;
                    let tag_at = path_at + path_base.len() - name.len() - 1 - tag.len();
                    let at = tag_at + prefix.len();
                    Some((package, at..at + version.len()))
                })
            }
            _ => None,
        };
        let package = match released {
            Some((package, tag_span)) => {
                spans.insert(0, tag_span);
                package
            }
            // Any other path is the package as written, on whatever host:
            // `pkg.pkl-lang.org`'s own forms included.
            None => format!("{host}/{path_base}"),
        };
        if !pkl_package(&package) {
            return Err(PATH);
        }
        Ok(Read {
            package,
            name: name.into(),
            version: version.into(),
            checksum: checksum.map(|hex| format!("sha256:{hex}")),
            spans,
        })
    })())
}

/// A skipped package URI as a report shows it: without its query, fragment
/// and checksum, and hidden when it could hold a credential (user
/// information or a `:` anywhere but before a port; every package path has
/// an `@`) or anything but printable ASCII.
fn shown(uri: &str) -> String {
    let rest = uri.strip_prefix("package://").unwrap_or(uri);
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path.split("::").next().unwrap_or(path);
    let port = |authority: &str| {
        authority
            .split_once(':')
            .is_none_or(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    };
    if authority.contains('@')
        || !port(authority)
        || path.contains(':')
        || !rest.bytes().all(|b| b.is_ascii_graphic())
    {
        "<unreadable URL>".into()
    } else if rest.contains('/') {
        format!("package://{authority}/{path}")
    } else {
        format!("package://{authority}")
    }
}

/// The text an update writes over `raw`, an occurrence of `dep`'s version:
/// `value` alone in a release tag, and `value::<digest>` where the URI pins
/// a checksum. A checksummed URI never moves without the new version's
/// checksum, which Pkl checks the metadata it downloads against.
pub(crate) fn replacement(
    dep: &Dependency,
    raw: &str,
    value: &str,
    digest: Option<&str>,
) -> Result<String, String> {
    let current = dep
        .digest
        .as_deref()
        .ok_or("package URI pins no checksum")?;
    // A `PklProject` writes the checksum alone, in its `checksums` block.
    let block = current.strip_prefix("sha256:") == Some(raw);
    let checksummed = raw.contains("::");
    let written = if checksummed {
        format!("{}::{current}", dep.current)
    } else {
        dep.current.clone()
    };
    if raw != written && !block {
        return Err(format!(
            "extracted package URI does not match {} at {}",
            dep.name, dep.location.pointer
        ));
    }
    let digest = match digest {
        Some(digest) => digest,
        None if value == dep.current => current,
        None => {
            return Err(
                "cannot move a package URI that pins a checksum without the new version's checksum"
                    .into(),
            );
        }
    };
    let Some(hex) = digest.strip_prefix("sha256:").filter(|hex| sha256(hex)) else {
        return Err("invalid package checksum".into());
    };
    Ok(if block {
        hex.into()
    } else if checksummed {
        format!("{value}::{digest}")
    } else {
        value.into()
    })
}

/// The package URIs `text` imports; one this manager cannot read is
/// recorded in `skipped` with the reason. A module pklr cannot lex is an
/// error, which skips the file with a warning.
///
/// A file that never writes `package:` imports no package and is not
/// lexed: `.pkl` is also the extension of Python pickles and of the Git LFS
/// pointers that stand for large ones, and a warning about one would turn
/// off auto-merge and cleanup for the whole repository.
pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Dependency>, String> {
    let mut out = Vec::new();
    if crate::roles::leaf(path) == PKL_PROJECT {
        project(path, text, skipped, &mut out);
    }
    if !text.contains("package:") {
        return Ok(out);
    }
    let imports = patchula_config::pkl_imports(text)?;
    for (index, import) in imports.into_iter().enumerate() {
        let mut skip = |reason: &str| {
            skipped.push(Skipped {
                manager: Manager::Pkl,
                file: path.into(),
                line: Some(text.line_column(import.at).0),
                value: shown(&import.target),
                reason: reason.into(),
            })
        };
        let found = match read(&import.target) {
            None => continue,
            Some(Ok(found)) => found,
            Some(Err(reason)) => {
                skip(reason);
                continue;
            }
        };
        // Contents that decode to the URI through an escape or a text block
        // have no span that is the URI as written.
        let Some(range) = &import.range else {
            skip(ESCAPED);
            continue;
        };
        let start = range.start;
        let occurrences = found.spans.len();
        for (n, span) in found.spans.iter().enumerate() {
            let pointer = if occurrences == 1 {
                format!("/imports/{index}")
            } else {
                format!("/imports/{index}/{n}")
            };
            out.push(dependency(
                path,
                Location::new(text, start + span.start, start + span.end, pointer),
                &found,
                found.checksum.clone(),
            ));
        }
    }
    Ok(out)
}

/// A local dependency's path as a report shows it: hidden unless it is
/// printable ASCII with no `:`.
fn shown_path(path: &str) -> String {
    if !path.is_empty() && path.bytes().all(|b| b.is_ascii_graphic() && b != b':') {
        format!("import(\"{path}\")")
    } else {
        "<unreadable path>".into()
    }
}

/// The packages a `PklProject` declares in `dependencies`, into `out`; an
/// entry this manager cannot read, or a project it cannot read without
/// evaluating it, is recorded in `skipped` with the reason.
fn project(path: &str, text: &Lines<'_>, skipped: &mut Vec<Skipped>, out: &mut Vec<Dependency>) {
    let project = match patchula_config::pkl_project(text) {
        Ok(project) => project,
        Err(reason) => {
            skipped.push(Skipped {
                manager: Manager::Pkl,
                file: path.into(),
                line: None,
                value: "dependencies".into(),
                reason,
            });
            return;
        }
    };
    for (index, entry) in project.dependencies.iter().enumerate() {
        let mut skip = |value: String, reason: &str| {
            skipped.push(Skipped {
                manager: Manager::Pkl,
                file: path.into(),
                line: Some(text.line_column(entry.at).0),
                value,
                reason: reason.into(),
            })
        };
        let (uri, sha256) = match &entry.source {
            PklProjectSource::Local { path } => {
                skip(shown_path(path), LOCAL);
                continue;
            }
            PklProjectSource::Remote { uri, sha256 } => (uri, sha256),
        };
        let found = match read(&uri.value) {
            None => {
                skip("<unreadable URL>".into(), NOT_PACKAGE);
                continue;
            }
            Some(Err(reason)) => {
                skip(shown(&uri.value), reason);
                continue;
            }
            Some(Ok(found)) => found,
        };
        let reason = if found.checksum.is_some() {
            Some(PROJECT_CHECKSUM)
        } else if uri.value.contains('#') {
            Some(FRAGMENT)
        } else if uri.range.is_none() || sha256.as_ref().is_some_and(|s| s.range.is_none()) {
            Some(ESCAPED)
        } else if sha256.as_ref().is_some_and(|s| !self::sha256(&s.value)) {
            Some(CHECKSUM)
        } else {
            None
        };
        if let Some(reason) = reason {
            skip(shown(&uri.value), reason);
            continue;
        }
        let start = uri.range.as_ref().map_or(0, |range| range.start);
        let digest = sha256.as_ref().map(|s| format!("sha256:{}", s.value));
        let occurrences = found.spans.len();
        let mut located: Vec<_> = found
            .spans
            .iter()
            .enumerate()
            .map(|(n, span)| {
                let pointer = if occurrences == 1 {
                    format!("/dependencies/{index}")
                } else {
                    format!("/dependencies/{index}/{n}")
                };
                (start + span.start..start + span.end, pointer)
            })
            .collect();
        if let Some(range) = sha256.as_ref().and_then(|s| s.range.clone()) {
            located.push((range, format!("/dependencies/{index}/checksums/sha256")));
        }
        for (range, pointer) in located {
            out.push(dependency(
                path,
                Location::new(text, range.start, range.end, pointer),
                &found,
                digest.clone(),
            ));
        }
    }
}

/// The dependency one occurrence of a package's version declares.
fn dependency(path: &str, location: Location, found: &Read, digest: Option<String>) -> Dependency {
    Dependency {
        cooldown: None,
        manager: Manager::Pkl,
        file: path.into(),
        location,
        form: EditForm::Scalar(Syntax::InnerToken),
        name: found.name.clone(),
        package: found.package.clone(),
        kind: DependencyKind::Production,
        current: found.version.clone(),
        resolved: Some(found.version.clone()),
        digest,
        source: Source::Pkl,
        scheme: Scheme::Semver,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    /// A package URI names one exact version, so an update writes the
    /// release's version as the catalog lists it, never a range: `widen`
    /// would otherwise write `2.9.0 || 2.13.0` into the URI.
    ///
    /// A URI that pins a checksum takes the new version's from the catalog,
    /// which the lookup reads from the metadata the host serves.
    fn proposing(&self, dep: &Dependency) -> Proposing {
        let checksum = dep.digest.is_some();
        Proposing {
            written: Written::Tag,
            pin: Pin {
                needs_digest: checksum,
                from_catalog: checksum,
                checksum,
                ..Proposing::BASE.pin
            },
            ..Proposing::BASE
        }
    }
    /// Every Pkl module but the repository's own config, whose imports
    /// config loading already refuses unless they are local modules, and
    /// every `PklProject`.
    fn selected(&self, _config: &Config, path: &str) -> bool {
        let leaf = crate::roles::leaf(path);
        (path != patchula_config::CONFIG_PATH && leaf.ends_with(".pkl")) || leaf == PKL_PROJECT
    }
    /// Python pickles are `.pkl` files too.
    fn shared_name(&self, path: &str) -> bool {
        crate::roles::leaf(path).ends_with(".pkl")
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
