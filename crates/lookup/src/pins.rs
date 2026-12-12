//! A commit pin is named by the tags its commit carries in the tag catalog,
//! not by the text of its version comment: the commit is what runs, and the
//! comment may spell the tag differently (`7.0.6` for `v7.0.6`), leave out
//! the monorepo prefix of an action's own tags (`v1.3.1` for
//! `deploy/v1.3.1`), or have gone stale.
use super::{Result, numeric_prefix, pinned_tag};
use patchula_datasource::{Catalog, Version};
use patchula_manager::Dependency;
use patchula_versioning::Ecosystem;

/// What a commit pin is evaluated as.
pub(crate) struct Named {
    /// The prefix of the tag family the pin's releases are tagged in:
    /// `deploy/` for a monorepo action's own tags, empty for the
    /// repository's plain version tags.
    pub prefix: String,
    /// The family's tags with the prefix taken off, sorted as the catalog
    /// would be; `None` for the plain family, which is the catalog itself.
    pub view: Option<Catalog>,
    /// The pin's tag within the family.
    pub tag: String,
    /// How a proposal writes its version comment.
    pub spelling: Spelling,
    /// Why the comment was not followed, where it was not.
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spelling {
    /// The pin has no comment: the new one is the whole tag.
    Tag,
    /// The comment names the pin's release: the new one keeps its
    /// precision, its `v` and whether it writes the prefix.
    Kept,
    /// The comment names another release than the commit is: the new one
    /// is the target's tag, with the prefix only if the comment wrote one.
    Corrected,
}

impl Named {
    /// The comment a proposal writes for `value`, the target as the
    /// family's evaluation wrote it. `comment` is the pin's own.
    pub fn written(&self, comment: Option<&str>, value: &str) -> String {
        let full = comment.is_some_and(|c| c.contains('/'));
        let short = comment.map(|c| c.rsplit_once('/').map_or(c, |(_, v)| v));
        let value = match (self.spelling, short) {
            (Spelling::Kept, Some(short)) => respell(short, value),
            _ => value.to_owned(),
        };
        if full || self.spelling == Spelling::Tag {
            format!("{}{value}", self.prefix)
        } else {
            value
        }
    }
}

/// `value` at the precision of `comment` and with its `v`, or without it.
fn respell(comment: &str, value: &str) -> String {
    let value = super::action_value(comment, value);
    let digit = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
    match value.strip_prefix('v') {
        Some(bare) if !comment.starts_with('v') && digit(bare) => bare.to_owned(),
        None if comment.starts_with('v') && digit(&value) => format!("v{value}"),
        _ => value,
    }
}

/// A tag naming a release: a number, perhaps after a `v`, that the loose
/// scheme reads.
fn version_tag(tag: &str) -> bool {
    tag.trim_start_matches('v')
        .starts_with(|c: char| c.is_ascii_digit())
        && Ecosystem::Loose.parse(tag).is_ok()
}

/// The tag among `tags` that `spelled` names: itself, or the same text with
/// or without a leading `v`.
fn find<'a>(spelled: &str, tags: impl Iterator<Item = &'a str> + Clone) -> Option<&'a str> {
    let bare = |s: &'a str| s.strip_prefix('v').unwrap_or(s);
    let wanted = spelled.strip_prefix('v').unwrap_or(spelled);
    tags.clone()
        .find(|t| *t == spelled)
        .or_else(|| tags.into_iter().find(|t| bare(t) == wanted))
}

/// The tags of `catalog` that start with `prefix`, with it taken off,
/// sorted newest first under `scheme`.
fn family(catalog: &Catalog, prefix: &str, scheme: Ecosystem) -> Catalog {
    let mut view = Catalog {
        versions: catalog
            .versions
            .iter()
            .filter_map(|v| {
                Some(Version {
                    version: v.version.strip_prefix(prefix)?.to_owned(),
                    ..v.clone()
                })
            })
            .collect(),
        ..Default::default()
    };
    view.sort(scheme);
    view
}

/// What the commit pin `dep` stands for in `catalog`, or `None` for a pin
/// whose comment is taken as written, since the catalog records no commits
/// to check it by.
///
/// The family comes first. A comment that writes a prefix (`deploy/v1.3.1`)
/// names it. Otherwise an action in a subdirectory follows its directory's
/// own tags (`deploy/` for `owner/repo/actions/deploy`) when its commit
/// carries one, or when the commit carries no version tag and the comment
/// names one of them; anything else follows the plain version tags.
///
/// Within the family, the tag at the commit that the comment names stands.
/// A commit carrying another release than the comment names (outside its
/// release line: `v7.0.8` for `# v7.0.6`, not `v4.1.0` for `# v4`) is that
/// release, with a warning: the comment is stale. A comment whose tag sits
/// at another commit names it, and the pin's digest check moves the pin to
/// it, as for any moved tag. A comment naming no tag at all, on a commit no
/// version tag points at, is an error the engine reports as a warning. A
/// comment whose prefix names no tags at all (`ghost/v1.3.1`) is stale: the
/// pin follows the tag its commit carries, with a warning, or is that error
/// when it carries none.
pub(crate) fn name(dep: &Dependency, catalog: &Catalog) -> Result<Option<Named>> {
    let Some(commit) = dep.digest.as_deref() else {
        return Ok(None);
    };
    let comment = dep.resolved.as_deref();
    if catalog.versions.iter().all(|v| v.digest.is_none()) {
        // An unnamed pin has nothing else to go by.
        return match comment {
            Some(_) => Ok(None),
            None => pinned_tag(dep, catalog).map(|_| None),
        };
    }
    let at_commit = |v: &&Version| {
        v.digest
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case(commit))
    };
    let carries = |prefix: &str| {
        catalog
            .versions
            .iter()
            .filter(at_commit)
            .any(|v| v.version.strip_prefix(prefix).is_some_and(version_tag))
    };
    let mut warnings = Vec::new();
    let (prefix, spelled) = match comment.and_then(|c| c.rsplit_once('/')) {
        Some((written, version)) => {
            let written = format!("{written}/");
            if catalog
                .versions
                .iter()
                .any(|v| v.version.starts_with(&written))
            {
                (written, Some(version))
            } else {
                // A family with no tags at all is a stale prefix: the
                // commit's own tag names the pin, if it carries one.
                let prefix = own_family(dep, catalog, commit, Some(version)).unwrap_or_default();
                if !carries(&prefix) {
                    return Err(format!(
                        "the version comment `{}` names tags under `{written}`, and {} has none, nor does a version tag point at commit {commit}, so no release can replace it. Correct the comment to the release the commit is",
                        comment.unwrap_or_default(),
                        dep.package
                    ));
                }
                warnings.push(format!(
                    "the version comment `{}` names tags under `{written}`, and {} has none: the Count follows the tag at commit {commit}, and the next update rewrites the comment",
                    comment.unwrap_or_default(),
                    dep.package
                ));
                (prefix, Some(version))
            }
        }
        None => (
            own_family(dep, catalog, commit, comment).unwrap_or_default(),
            comment,
        ),
    };
    let view = (!prefix.is_empty())
        .then(|| family(catalog, &prefix, Ecosystem::of(dep.scheme, dep.source)));
    let tags = view.as_ref().unwrap_or(catalog);
    let tagged: Vec<&str> = tags
        .versions
        .iter()
        .filter(at_commit)
        .map(|v| v.version.as_str())
        .collect();
    let (tag, spelling) = match spelled {
        None => (pinned_tag(dep, tags)?, Spelling::Tag),
        Some(spelled) => {
            if let Some(tag) = find(spelled, tagged.iter().copied()) {
                (tag.to_owned(), Spelling::Kept)
            } else if tagged
                .iter()
                .any(|t| version_tag(t) && !numeric_prefix(spelled, t))
            {
                let tag = pinned_tag(dep, tags)?;
                warnings.push(format!(
                    "the version comment `{}` names another release than commit {commit} is: it carries `{prefix}{tag}`, which the Count follows, and the next update rewrites the comment",
                    comment.unwrap_or_default()
                ));
                (tag, Spelling::Corrected)
            } else if let Some(tag) =
                find(spelled, tags.versions.iter().map(|v| v.version.as_str()))
            {
                (tag.to_owned(), Spelling::Kept)
            } else if tagged.iter().any(|t| version_tag(t)) {
                (pinned_tag(dep, tags)?, Spelling::Kept)
            } else {
                return Err(format!(
                    "the version comment `{}` names no tag of {}, and no version tag points at commit {commit}, so no release can replace it. Correct the comment to the release the commit is",
                    comment.unwrap_or_default(),
                    dep.package
                ));
            }
        }
    };
    Ok(Some(Named {
        prefix,
        view,
        tag,
        spelling,
        warnings,
    }))
}

/// The prefix of the directory's own tags (`deploy/` for an action at
/// `owner/repo/actions/deploy`) when the commit pin `dep` follows them: its
/// commit carries one, or it carries no version tag and `comment` names one
/// of them.
fn own_family(
    dep: &Dependency,
    catalog: &Catalog,
    commit: &str,
    comment: Option<&str>,
) -> Option<String> {
    let own = format!("{}/", dep.subpath.as_deref()?.rsplit('/').next()?);
    let tagged: Vec<&str> = catalog
        .versions
        .iter()
        .filter(|v| {
            v.digest
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(commit))
        })
        .map(|v| v.version.as_str())
        .collect();
    let follows = tagged
        .iter()
        .any(|t| t.strip_prefix(own.as_str()).is_some_and(version_tag))
        || (!tagged.iter().any(|t| version_tag(t))
            && comment.is_some_and(|c| {
                find(
                    c,
                    catalog
                        .versions
                        .iter()
                        .filter_map(|v| v.version.strip_prefix(own.as_str())),
                )
                .is_some()
            }));
    follows.then_some(own)
}
