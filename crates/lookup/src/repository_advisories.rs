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
    includes: impl Fn(&str, &str) -> bool,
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
            let mut affected = false;
            for vulnerability in &advisory.vulnerabilities {
                if !matches_product(&query.package, repository, vulnerability, &includes) {
                    continue;
                }
                // Keep every interval for this product. A later release line
                // may introduce the same flaw again at the proposed target.
                // An unreadable row for this product could cover the target,
                // even if another row clearly identifies a fix.
                let interval = Interval::read(&vulnerability.affected, &vulnerability.patched)?;
                affected |= interval.contains(&current)
                    && tags.iter().any(|tag| {
                        tag.2 == current.2 && SCHEME.order(tag, &interval.fix.0).is_eq()
                    });
                ranges.push(interval.range());
            }
            if !affected {
                return None;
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
            Some(Arc::new(advisory))
        })
        .collect()
}

/// A source label identifies the repository, not which of its products
/// this image ships. A nested Go module also needs evidence from the image.
fn matches_product(
    image: &str,
    repository: &str,
    vulnerability: &RepositoryVulnerability,
    includes: &impl Fn(&str, &str) -> bool,
) -> bool {
    let name = vulnerability.package.name.trim();
    let leaf = image.rsplit('/').next().unwrap_or_default();
    let root = repository
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .eq_ignore_ascii_case(leaf);
    match vulnerability.package.ecosystem.as_str() {
        "other" | "" => {
            !name.is_empty()
                && (name.eq_ignore_ascii_case(leaf)
                    || name.eq_ignore_ascii_case(image)
                    || (root && name.eq_ignore_ascii_case(repository)))
        }
        "go" => {
            let module = format!("github.com/{repository}");
            (root && name.eq_ignore_ascii_case(&module))
                || (name
                    .to_ascii_lowercase()
                    .starts_with(&format!("{module}/").to_ascii_lowercase())
                    && includes("Go", name))
        }
        _ => false,
    }
}

/// One product row describes one interval. Separate release lines must
/// supply their own rows. Never infer where a backport stops applying.
struct Interval {
    lower: Option<(Parsed, String, bool)>,
    upper: Option<(Parsed, bool)>,
    fix: (Parsed, String),
}

impl Interval {
    fn read(affected: &str, patched: &str) -> Option<Self> {
        let patched = patched.trim();
        let fix = release(patched.strip_prefix(">=").unwrap_or(patched))?;
        let mut rest = affected.trim();
        if rest.is_empty() {
            return None;
        }
        let mut lower = None;
        let mut upper = None;
        if let Some((start, end)) = rest.split_once(" - ") {
            let (v, text) = release(start)?;
            lower = Some((v, text, true));
            upper = Some((release(end)?.0, true));
            rest = "";
        }
        while !rest.is_empty() {
            let (op, after) = rest.split_at(rest.find(|c| !matches!(c, '<' | '>' | '='))?);
            let after = after.trim_start();
            let (text, after) = after.split_at(
                after
                    .find(|c: char| c.is_whitespace() || matches!(c, ',' | '<' | '>' | '='))
                    .unwrap_or(after.len()),
            );
            let (v, text) = release(text)?;
            match op {
                ">" | ">=" if lower.is_none() => lower = Some((v, text, op == ">=")),
                "<" | "<=" if upper.is_none() => upper = Some((v, op == "<=")),
                "" | "=" | "==" if lower.is_none() && upper.is_none() && after.is_empty() => {
                    upper = Some((v.clone(), true));
                    lower = Some((v, text, true));
                }
                _ => return None,
            }
            rest = after.trim_start();
            if let Some(next) = rest.strip_prefix(',') {
                rest = next.trim_start();
                if rest.is_empty() {
                    return None;
                }
            }
        }
        if let Some((high, inclusive)) = &upper {
            if SCHEME.order(high, &fix.0).is_gt()
                || (*inclusive && SCHEME.order(high, &fix.0).is_eq())
            {
                return None;
            }
            if let Some((low, _, closed)) = &lower {
                match SCHEME.order(low, high) {
                    Ordering::Greater => return None,
                    Ordering::Equal if !(*closed && *inclusive) => return None,
                    _ => {}
                }
            }
        }
        if lower
            .as_ref()
            .is_some_and(|(low, ..)| !SCHEME.order(low, &fix.0).is_lt())
        {
            return None;
        }
        Some(Self { lower, upper, fix })
    }

    fn contains(&self, version: &Parsed) -> bool {
        SCHEME.order(version, &self.fix.0).is_lt()
            && self.lower.as_ref().is_none_or(|(bound, _, inclusive)| {
                match SCHEME.order(version, bound) {
                    Ordering::Less => false,
                    Ordering::Equal => *inclusive,
                    Ordering::Greater => true,
                }
            })
            && self.upper.as_ref().is_none_or(|(bound, inclusive)| {
                match SCHEME.order(version, bound) {
                    Ordering::Less => true,
                    Ordering::Equal => *inclusive,
                    Ordering::Greater => false,
                }
            })
    }

    /// A target in the gap between the last named affected release and
    /// the first known fix doesn't count as a fix.
    fn range(self) -> Range {
        Range {
            kind: "ECOSYSTEM".into(),
            events: vec![
                Event::Introduced(self.lower.map_or_else(|| "0".into(), |(_, text, _)| text)),
                Event::Fixed(self.fix.1),
            ],
        }
    }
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

    #[test]
    fn a_nested_module_must_be_part_of_this_image() {
        let mut product = RepositoryVulnerability {
            package: Default::default(),
            affected: "< 3.5.0".into(),
            patched: "3.5.0".into(),
        };
        product.package.ecosystem = "go".into();
        product.package.name = "github.com/spec/app/backend".into();
        let matches = |name: &str| {
            matches_product("ghcr.io/spec/app", "spec/app", &product, &|eco, package| {
                eco == "Go" && package == name
            })
        };
        assert!(matches("github.com/spec/app/backend"));
        assert!(!matches("github.com/spec/app/worker"));
        assert!(!matches("github.com/spec/app"));
    }

    #[test]
    fn only_the_named_interval_is_affected() {
        for (range, patched, version, expected) in [
            ("<= 3.4.0", "3.5.0", "3.4.0", true),
            ("<= 3.4.0", "3.5.0", "3.4.1", false),
            ("<=v3.4.0", "v.3.5.0", "v3.4.0-distroless", true),
            ("< 3.5.0", ">= 3.5.0", "3.5.0-alpine", false),
            ("3.4.0", "3.5.0", "3.4.1", false),
            (">= 2.0.0 <=2.3.0", "2.4.0", "1.9.0", false),
            (">= 2.0.0, < 2.4.0", "2.4.0", "2.1.0", true),
            ("> 1.0.0", "2.0.0", "1.0.0", false),
            ("< 2.0.0", "2.0.0", "2.0.0-rc.1", true),
            ("<= 41.0", "42.0", "v41.0", true),
            ("v2.6.0 - v.2.8.0", "2.9.0", "2.7.0", true),
        ] {
            let interval = Interval::read(range, patched).unwrap();
            assert_eq!(
                interval.contains(&SCHEME.parse(version).unwrap()),
                expected,
                "{range} {version}"
            );
        }
    }

    #[test]
    fn do_not_fill_gaps_or_guess_backport_lines() {
        for (range, patched) in [
            ("<= 1.4.0, >= 1.6.0", "2.0.0"),
            (">=1.0.0, <1.2.3, >=2.0.0, <2.0.1", "1.2.3, 2.0.1"),
            ("< 2.0.1", "1.2.3, 2.0.1"),
            ("<= 3.4.0", ""),
            ("<= 3.4.0", "None"),
            ("", "3.5.0"),
            ("<=latest", "3.5.0"),
            ("3.4.x", "3.5.0"),
            ("3.4.0 and below", "3.5.0"),
            ("< 3.4.0-r2", "3.5.0"),
            ("<= 3.5.0", "3.5.0"),
        ] {
            assert!(
                Interval::read(range, patched).is_none(),
                "{range} {patched}"
            );
        }
    }
}
