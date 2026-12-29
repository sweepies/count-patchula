//! Which of the advisories a container image's source repository publishes
//! affect the image. Maintainers write the versions by hand, about the
//! project's releases, so an advisory counts only when its versions can be
//! read and one of its fixed releases is a tag of the image.
use patchula_datasource::{
    Advisory, AdvisoryQuery, Affected, Catalog, Event, REPOSITORY_ECOSYSTEM, Range,
    RepositoryAdvisory, RepositoryVulnerability,
};
use patchula_manager::Dependency;
use patchula_versioning::{Ecosystem, Parsed};
use patchula_words::Source;
use std::{cmp::Ordering, sync::Arc};

const SCHEME: Ecosystem = Ecosystem::Docker;

/// The query an image's repository advisories are filed under, when its
/// source repository is worth reading: `catalog` holds a newer tag of the
/// same variant, and the tag in use names one release. A tag the publisher
/// also tags more precisely (`3` beside `3.4.0`) moves between releases, so
/// it doesn't say which one runs.
pub fn image_query(dep: &Dependency, catalog: &Catalog) -> Option<AdvisoryQuery> {
    if dep.source != Source::Docker || Ecosystem::of(dep.scheme, dep.source) != SCHEME {
        return None;
    }
    let current = SCHEME.parse(&dep.current).ok()?;
    let line = format!("{}.", number(&dep.current));
    let mut newer = false;
    for version in &catalog.versions {
        let Ok(parsed) = SCHEME.parse(&version.version) else {
            continue;
        };
        if number(&version.version).starts_with(&line) {
            return None;
        }
        newer |= parsed.2 == current.2 && SCHEME.order(&parsed, &current) == Ordering::Greater;
    }
    newer.then(|| AdvisoryQuery {
        ecosystem: REPOSITORY_ECOSYSTEM.into(),
        package: dep.package.clone(),
        version: dep.current.clone(),
    })
}

/// A tag's release number, without its `v` and suffix.
fn number(tag: &str) -> &str {
    let tag = tag.trim_start_matches('v');
    let end = tag
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(tag.len());
    &tag[..end]
}

/// The advisories among `published`, `repository`'s own, that affect the
/// tag `query` names.
pub fn image_advisories(
    query: &AdvisoryQuery,
    catalog: &Catalog,
    repository: &str,
    published: &[RepositoryAdvisory],
) -> Vec<Arc<Advisory>> {
    let Ok(current) = SCHEME.parse(&query.version) else {
        return Vec::new();
    };
    let tags: Vec<Parsed> = catalog
        .versions
        .iter()
        .filter_map(|v| SCHEME.parse(&v.version).ok())
        .collect();
    published
        .iter()
        .filter_map(|advisory| {
            let mut ranges = Vec::new();
            for vulnerability in &advisory.vulnerabilities {
                // One product nobody can read leaves the advisory undecided.
                let (events, patched) = events(vulnerability)?;
                // A product whose fix the image never shipped is another one.
                if patched.iter().any(|fixed| {
                    SCHEME.order(fixed, &current) == Ordering::Greater
                        && tags
                            .iter()
                            .any(|tag| SCHEME.order(tag, fixed) == Ordering::Equal)
                }) {
                    ranges.push(Range {
                        kind: "ECOSYSTEM".into(),
                        events,
                    });
                }
            }
            let advisory = Advisory {
                id: advisory.id.clone(),
                url: format!(
                    "https://github.com/{repository}/security/advisories/{}",
                    advisory.id
                ),
                modified: advisory.modified.clone(),
                aliases: advisory.cve.iter().cloned().collect(),
                summary: Some(advisory.summary.clone()).filter(|s| !s.trim().is_empty()),
                severity: advisory.severity,
                affected: vec![Affected {
                    ecosystem: query.ecosystem.clone(),
                    package: query.package.clone(),
                    ranges,
                    versions: Vec::new(),
                }],
            };
            (crate::affects(&advisory, query, SCHEME, &query.version) == Some(true))
                .then(|| Arc::new(advisory))
        })
        .collect()
}

/// What a product's hand-written versions say, as range events, and its
/// fixed releases in order; `None` when either text can't be read. Every
/// release from the lowest one named affected up to the last fix is
/// affected, except those at or past a fix on that fix's own minor line:
/// `< 2.0.1` fixed in `1.2.3, 2.0.1` leaves 1.2.4 fixed and 1.3.0 affected.
fn events(vulnerability: &RepositoryVulnerability) -> Option<(Vec<Event>, Vec<Parsed>)> {
    let mut patched = vulnerability
        .patched
        .split(',')
        .map(|text| release(text.trim().trim_start_matches(">=")))
        .collect::<Option<Vec<_>>>()?;
    patched.sort_by(|(a, _), (b, _)| SCHEME.order(a, b));
    let last = patched.last()?;
    let introduced = introduced(&vulnerability.affected, &last.0)?;
    let mut events = vec![Event::Introduced(
        introduced.map_or_else(|| "0".into(), |(_, text)| text),
    )];
    for (at, (fixed, text)) in patched.iter().enumerate() {
        events.push(Event::Fixed(text.clone()));
        if let Some((next, _)) = patched.get(at + 1) {
            let line = format!("{}.{}", fixed.0.major, fixed.0.minor + 1);
            if SCHEME.order(&SCHEME.parse(&line).ok()?, next) == Ordering::Less {
                events.push(Event::Introduced(line));
            }
        }
    }
    Some((
        events,
        patched.into_iter().map(|(fixed, _)| fixed).collect(),
    ))
}

/// The lowest release `range` names as affected, `None` inside for no lower
/// bound. The outer `None` is a range that isn't comparisons, or one that
/// reaches past `last`, the last fix. `>` is read as `>=`.
#[allow(clippy::option_option)]
fn introduced(range: &str, last: &Parsed) -> Option<Option<(Parsed, String)>> {
    let mut lowest: Option<(Parsed, String)> = None;
    let mut unbounded = false;
    // A lower bound waiting for the upper one that closes it.
    let mut open = false;
    let mut rest = range.trim_start();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let (operator, after) = rest.split_at(
            rest.find(|c| !matches!(c, '<' | '>' | '='))
                .unwrap_or(rest.len()),
        );
        let after = after.trim_start();
        let (text, after) = after.split_at(
            after
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | '<' | '>' | '='))
                .unwrap_or(after.len()),
        );
        let (bound, text) = release(text)?;
        let below = SCHEME.order(&bound, last);
        let (lower, reaches_last) = match operator {
            ">" | ">=" | "=>" => (true, false),
            "<" => (false, below == Ordering::Greater),
            "<=" | "=<" => (false, below != Ordering::Less),
            "" | "=" | "==" => (true, below != Ordering::Less),
            _ => return None,
        };
        if reaches_last {
            return None;
        }
        if lower {
            if lowest
                .as_ref()
                .is_none_or(|(l, _)| SCHEME.order(&bound, l) == Ordering::Less)
            {
                lowest = Some((bound, text));
            }
            open = operator.contains('>');
        } else {
            unbounded |= !open;
            open = false;
        }
        rest = after.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
    }
    Some(lowest.filter(|_| !unbounded))
}

/// A release number as an advisory writes it, `v3.5.0`, `v.3.5.0` or
/// `3.5.0-rc.1`, and its text without the prefix.
fn release(text: &str) -> Option<(Parsed, String)> {
    let text = text.trim();
    let text = text
        .strip_prefix("v.")
        .or_else(|| text.strip_prefix('v'))
        .unwrap_or(text);
    let parsed = SCHEME.parse(text).ok()?;
    parsed
        .2
        .as_deref()
        .is_none_or(str::is_empty)
        .then(|| (parsed, text.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `version` is affected, by a product's two texts.
    fn affected(range: &str, patched: &str, version: &str) -> Option<bool> {
        let (events, _) = events(&RepositoryVulnerability {
            affected: range.into(),
            patched: patched.into(),
        })?;
        let query = AdvisoryQuery {
            ecosystem: REPOSITORY_ECOSYSTEM.into(),
            package: "app".into(),
            version: version.into(),
        };
        let advisory = Advisory {
            id: "GHSA-1".into(),
            url: String::new(),
            modified: String::new(),
            aliases: Vec::new(),
            summary: None,
            severity: None,
            affected: vec![Affected {
                ecosystem: query.ecosystem.clone(),
                package: query.package.clone(),
                ranges: vec![Range {
                    kind: "ECOSYSTEM".into(),
                    events,
                }],
                versions: Vec::new(),
            }],
        };
        crate::affects(&advisory, &query, SCHEME, version)
    }

    #[test]
    fn hand_written_ranges_are_read_or_left_undecided() {
        for (range, patched, version, expected) in [
            ("<= 3.4.0", "3.5.0", "3.4.0", Some(true)),
            ("<= 3.4.0", "3.5.0", "v3.5.0", Some(false)),
            ("<=v3.4.0", "v.3.5.0", "v3.4.0-distroless", Some(true)),
            ("< 3.5.0", ">= 3.5.0", "3.5.0-alpine", Some(false)),
            // A bare version is where the report starts; its fix ends it.
            ("3.4.0", "3.5.0", "3.4.0", Some(true)),
            ("3.4.0", "3.5.0", "3.3.0", Some(false)),
            (">= 2.0.0 <=2.3.0", "2.4.0", "1.9.0", Some(false)),
            (">= 2.0.0, < 2.4.0", "2.4.0", "2.1.0", Some(true)),
            ("=>2.0.0, <= 2.3.0", "2.4.0", "2.0.0", Some(true)),
            // Each fix covers its own minor line.
            ("< 1.2.3, < 2.0.1", "1.2.3, 2.0.1", "1.2.4", Some(false)),
            ("< 1.2.3, < 2.0.1", "1.2.3, 2.0.1", "1.3.0", Some(true)),
            ("< 1.2.3", "2.0.1, 1.2.3", "2.0.0", Some(true)),
            ("< 1.2.3", "1.2.3, 2.0.1", "2.0.1", Some(false)),
            // A prerelease of the fix comes before it.
            ("< 2.0.0", "2.0.0", "2.0.0-rc.1", Some(true)),
            ("<= 41.0", "42.0", "v41.0", Some(true)),
            // No fix, or text that isn't comparisons.
            ("<= 3.4.0", "", "3.4.0", None),
            ("<= 3.4.0", "None", "3.4.0", None),
            ("", "3.5.0", "3.4.0", None),
            ("<=latest", "3.5.0", "3.4.0", None),
            ("v2.6.0 - v2.8.0", "2.9.0", "2.7.0", None),
            ("3.4.x", "3.5.0", "3.4.0", None),
            ("3.4.0 and below", "3.5.0", "3.4.0", None),
            ("< 3.4.0-r2", "3.5.0", "3.3.0", None),
            // A range that covers its own fix contradicts itself.
            ("<= 3.5.0", "3.5.0", "3.4.0", None),
        ] {
            assert_eq!(
                affected(range, patched, version),
                expected,
                "{version} in {range:?}, fixed in {patched:?}"
            );
        }
    }
}
