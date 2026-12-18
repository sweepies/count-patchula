//! Ecosystem version semantics. npm ranges are deliberately not Cargo requirements.
#![forbid(unsafe_code)]

use patchula_words::{Scheme, Source, Update, VersionPolicy};
use semver::{Version, VersionReq};
use std::cmp::Ordering;
mod composer;
mod extended;
mod maven;
mod nuget;
mod rubygems;
pub use extended::docker_release;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Ecosystem {
    Npm,
    Cargo,
    Loose,
    Go,
    Docker,
    Pep440,
    /// Poetry constraints: PEP 440 versions with `^`/`~` ranges and `||`.
    Poetry,
    /// Maven's version order; bare versions are exact requirements.
    Maven,
    /// NuGet's SemVer 2 with an optional fourth release number.
    Nuget,
    /// RubyGems versions and `~>` requirements.
    Rubygems,
    /// Composer versions and constraints.
    Composer,
    Hashicorp,
}

impl Ecosystem {
    /// The version semantics a dependency's declared scheme and source select.
    pub fn of(scheme: Scheme, source: Source) -> Self {
        match scheme {
            Scheme::Semver => {
                if source == Source::Crates {
                    Self::Cargo
                } else {
                    Self::Npm
                }
            }
            Scheme::Go => Self::Go,
            Scheme::Loose => Self::Loose,
            Scheme::Docker => Self::Docker,
            Scheme::Pep440 => Self::Pep440,
            Scheme::Poetry => Self::Poetry,
            Scheme::Maven => Self::Maven,
            Scheme::Nuget => Self::Nuget,
            Scheme::Rubygems => Self::Rubygems,
            Scheme::Composer => Self::Composer,
            Scheme::Hashicorp => Self::Hashicorp,
        }
    }
    /// Whether `matches` evaluates a range for this ecosystem. Loose, Go and
    /// Docker compare one exact version, so a range filter cannot apply.
    pub fn supports_ranges(&self) -> bool {
        !matches!(self, Self::Loose | Self::Go | Self::Docker)
    }
    /// Whether `range` is a requirement this scheme can evaluate, without a
    /// candidate version: it is evaluated against the scheme's floor version,
    /// which surfaces syntax errors and nothing else.
    pub fn check_range(&self, range: &str) -> Result<()> {
        let floor = self.parse("0.0.0").or_else(|_| self.parse("0"))?;
        self.matches(range, &floor).map(|_| ())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid version or requirement: {0}")]
    Invalid(String),
    #[error("cannot safely preserve this compound requirement: {0}; use exact or widen")]
    Compound(String),
    /// nodejs-semver reports every parse failure with this one message; a
    /// declared requirement that is not an npm range surfaces it verbatim.
    #[error("Invalid semantic version or range")]
    Semver,
}
pub type Result<T> = std::result::Result<T, Error>;

/// Parsed once, reused while sorting/filtering a package's releases. The
/// last field is the scheme's compare key, read from the text once, so
/// ordering and matching never tokenise the version again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed(
    pub Version,
    pub Option<pep440_rs::Version>,
    pub Option<String>,
    Keyed,
);

/// The compare key of a scheme whose order is not semver's or PEP 440's.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Keyed {
    None,
    Maven(maven::Key),
    Nuget(nuget::Key),
    Rubygems(rubygems::Key),
    Composer(composer::Key),
}

impl Parsed {
    fn maven(&self) -> Option<&maven::Key> {
        match &self.3 {
            Keyed::Maven(key) => Some(key),
            _ => None,
        }
    }
    fn nuget(&self) -> Option<&nuget::Key> {
        match &self.3 {
            Keyed::Nuget(key) => Some(key),
            _ => None,
        }
    }
    fn rubygems(&self) -> Option<&rubygems::Key> {
        match &self.3 {
            Keyed::Rubygems(key) => Some(key),
            _ => None,
        }
    }
    fn composer(&self) -> Option<&composer::Key> {
        match &self.3 {
            Keyed::Composer(key) => Some(key),
            _ => None,
        }
    }
}

/// A requirement read once, to ask about many versions: npm's range and
/// Cargo's requirement are parsed when it is made; every other scheme reads
/// its text per version, against the compare key the version carries.
#[derive(Clone, Debug)]
pub struct Requirement {
    scheme: Ecosystem,
    compiled: Compiled,
}
#[derive(Clone, Debug)]
enum Compiled {
    Npm(nodejs_semver::Range),
    Cargo(VersionReq),
    Text(String),
}

impl Requirement {
    /// Whether `version` satisfies the requirement, as [`Ecosystem::matches`]
    /// answers.
    pub fn matches(&self, version: &Parsed) -> Result<bool> {
        match &self.compiled {
            Compiled::Npm(range) => Ok(range.satisfies(&npm_version(&version.0)?)),
            Compiled::Cargo(requirement) => Ok(requirement.matches(&version.0)),
            Compiled::Text(range) => self.scheme.matches(range, version),
        }
    }
    /// Whether the release `candidate` (its source text, as the registry
    /// published it) satisfies the requirement, as [`Ecosystem::satisfies`]
    /// answers.
    pub fn satisfies(&self, candidate: &str) -> Result<bool> {
        if let Compiled::Npm(range) = &self.compiled {
            return Ok(nodejs_semver::Version::parse(candidate).is_ok_and(|v| range.satisfies(&v)));
        }
        let Ok(version) = self.scheme.parse(candidate) else {
            return Ok(false);
        };
        self.matches(&version)
    }
}

fn npm_range(range: &str) -> Result<nodejs_semver::Range> {
    nodejs_semver::Range::parse(range).map_err(|_| Error::Invalid(range.into()))
}
fn cargo_requirement(range: &str) -> Result<VersionReq> {
    VersionReq::parse(range).map_err(|_| Error::Invalid(range.into()))
}
/// `version` as nodejs-semver reads its text. A plain release is built from
/// its numbers; one with a prerelease or build metadata, or a number past
/// what npm reads, goes through the text.
fn npm_version(version: &Version) -> Result<nodejs_semver::Version> {
    if version.pre.is_empty()
        && version.build.is_empty()
        && [version.major, version.minor, version.patch]
            .iter()
            .all(|n| *n <= nodejs_semver::MAX_SAFE_INTEGER)
    {
        return Ok(nodejs_semver::Version::new(
            version.major,
            version.minor,
            version.patch,
            Vec::new(),
            Vec::new(),
        ));
    }
    let text = version.to_string();
    nodejs_semver::Version::parse(&text).map_err(|_| Error::Invalid(text))
}

impl Ecosystem {
    pub fn parse(&self, value: &str) -> Result<Parsed> {
        if *self == Self::Maven {
            return maven::parse(value);
        }
        if *self == Self::Nuget {
            return nuget::parse(value);
        }
        if *self == Self::Rubygems {
            return rubygems::parse(value);
        }
        if *self == Self::Composer {
            return composer::parse(value);
        }
        if matches!(
            self,
            Self::Docker | Self::Pep440 | Self::Poetry | Self::Hashicorp
        ) {
            return extended::parse(*self, value);
        }
        let value = value.trim();
        let value = match self {
            Self::Cargo => value,
            Self::Go => value
                .strip_prefix('v')
                .ok_or_else(|| Error::Invalid(value.into()))?,
            Self::Npm
            | Self::Loose
            | Self::Docker
            | Self::Pep440
            | Self::Poetry
            | Self::Maven
            | Self::Nuget
            | Self::Rubygems
            | Self::Composer
            | Self::Hashicorp => value.trim_start_matches('v'),
        };
        let normalized;
        let value = if matches!(self, Self::Loose) && !value.contains(['-', '+']) {
            let components: Vec<_> = value
                .split('.')
                .map(|v| v.parse::<u64>())
                .collect::<std::result::Result<_, _>>()
                .map_err(|_| Error::Invalid(value.into()))?;
            let fields = components.len();
            let value = components
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(".");
            normalized = match fields {
                1 => format!("{value}.0.0"),
                2 => format!("{value}.0"),
                _ => value,
            };
            normalized.as_str()
        } else {
            value
        };
        Version::parse(value)
            .map(|v| Parsed(v, None, None, Keyed::None))
            .map_err(|_| Error::Invalid(value.into()))
    }
    pub fn order(&self, left: &Parsed, right: &Parsed) -> Ordering {
        match (self, &left.3, &right.3) {
            (Self::Maven, Keyed::Maven(a), Keyed::Maven(b)) => return maven::order(a, b),
            (Self::Nuget, Keyed::Nuget(a), Keyed::Nuget(b)) => return a.cmp(b),
            (Self::Rubygems, Keyed::Rubygems(a), Keyed::Rubygems(b)) => {
                return rubygems::order(a, b);
            }
            (Self::Composer, Keyed::Composer(a), Keyed::Composer(b)) => return a.cmp(b),
            _ => {}
        }
        if let (Some(a), Some(b)) = (&left.1, &right.1) {
            // A Docker tag's release numbers come first, then its semver
            // prerelease: 1.0.0-rc.2 sorts below 1.0.0. A PEP 440 version
            // carries its prerelease inside `.1`, so this tie never splits it.
            return a.cmp(b).then_with(|| left.0.pre.cmp(&right.0.pre));
        }
        // SemVer precedence ignores build metadata, including Go +incompatible.
        left.0.cmp_precedence(&right.0)
    }
    pub fn matches(&self, range: &str, version: &Parsed) -> Result<bool> {
        match self {
            Self::Npm => Ok(npm_range(range)?.satisfies(&npm_version(&version.0)?)),
            Self::Cargo => Ok(cargo_requirement(range)?.matches(&version.0)),
            Self::Maven => maven::matches(range, version),
            Self::Nuget => nuget::matches(range, version),
            Self::Rubygems => rubygems::matches(range, version),
            Self::Composer => composer::matches(range, version),
            Self::Docker | Self::Pep440 | Self::Poetry | Self::Hashicorp => {
                extended::matches(*self, range, version)
            }
            Self::Loose | Self::Go => self
                .parse(range)
                .map(|v| self.order(&v, version) == Ordering::Equal),
        }
    }
    /// `range` read once, for [`Requirement::matches`] over many versions. A
    /// requirement npm or Cargo cannot parse fails here, with the error
    /// [`Ecosystem::matches`] gives; other schemes read the text per
    /// version, so theirs fail there.
    pub fn requirement(&self, range: &str) -> Result<Requirement> {
        let compiled = match self {
            Self::Npm => Compiled::Npm(npm_range(range)?),
            Self::Cargo => Compiled::Cargo(cargo_requirement(range)?),
            Self::Loose
            | Self::Go
            | Self::Docker
            | Self::Pep440
            | Self::Poetry
            | Self::Maven
            | Self::Nuget
            | Self::Rubygems
            | Self::Composer
            | Self::Hashicorp => Compiled::Text(range.to_owned()),
        };
        Ok(Requirement {
            scheme: *self,
            compiled,
        })
    }
    pub fn classify(&self, current: &Parsed, target: &Parsed) -> Update {
        let (a, b) = (&current.0, &target.0);
        if current
            .1
            .as_ref()
            .zip(target.1.as_ref())
            .is_some_and(|(a, b)| a.epoch() != b.epoch())
            || a.major != b.major
            || (*self == Self::Cargo
                && a.major == 0
                && (a.minor != b.minor || (a.minor == 0 && a.patch != b.patch)))
        {
            Update::Major
        } else if a.minor != b.minor {
            Update::Minor
        } else {
            Update::Patch
        }
    }
    pub fn new_range(&self, current: &str, target: &str, policy: VersionPolicy) -> Result<String> {
        if *self == Self::Rubygems {
            return rubygems::new_range(current, target, policy);
        }
        if *self == Self::Composer {
            return composer::new_range(current, target, policy);
        }
        if matches!(self, Self::Maven | Self::Nuget) {
            // A bare Maven or NuGet version is an exact (soft) requirement. Ranges keep
            // themselves when satisfied and are never rewritten.
            let parsed = self.parse(target)?;
            if !current.trim_start().starts_with(['[', '(']) || policy == VersionPolicy::Exact {
                return Ok(target.into());
            }
            if self.matches(current, &parsed)? {
                return Ok(current.into());
            }
            // The widened interval has to allow the target: a target below the
            // lower bound is not reached by moving the upper one.
            return match maven::widen(current, target) {
                Some(widened)
                    if policy == VersionPolicy::Widen && self.matches(&widened, &parsed)? =>
                {
                    Ok(widened)
                }
                _ => Err(Error::Compound(current.into())),
            };
        }
        if matches!(
            self,
            Self::Docker | Self::Pep440 | Self::Poetry | Self::Hashicorp
        ) {
            return extended::new_range(*self, current, target, policy);
        }
        let parsed = self.parse(target)?;
        let prefix = if current.starts_with('v') { "v" } else { "" };
        let exact = if *self == Self::Cargo {
            format!("={}", parsed.0)
        } else {
            format!("{prefix}{}", parsed.0)
        };
        if policy == VersionPolicy::Exact || matches!(self, Self::Loose | Self::Go) {
            return Ok(exact);
        }
        if self.matches(current, &parsed)? {
            return Ok(current.into());
        }
        if policy == VersionPolicy::Widen {
            return match self {
                Self::Npm => Ok(format!("{current} || {exact}")),
                Self::Cargo => {
                    // A conjunction cannot express disjoint Cargo intervals. Expand
                    // the upper bound while retaining the original minimum.
                    let req =
                        VersionReq::parse(current).map_err(|_| Error::Invalid(current.into()))?;
                    let minimum = req
                        .comparators
                        .iter()
                        .filter(|c| {
                            matches!(
                                c.op,
                                semver::Op::Caret
                                    | semver::Op::Tilde
                                    | semver::Op::GreaterEq
                                    | semver::Op::Exact
                                    | semver::Op::Wildcard
                            )
                        })
                        .map(|c| (c.major, c.minor.unwrap_or(0), c.patch.unwrap_or(0)))
                        .min()
                        .ok_or_else(|| Error::Compound(current.into()))?;
                    let maximum = (parsed.0.major, parsed.0.minor, parsed.0.patch);
                    let minimum = minimum.min(maximum);
                    let upper = if parsed.0.major > 0 {
                        format!("{}.0.0", parsed.0.major + 1)
                    } else if parsed.0.minor > 0 {
                        format!("0.{}.0", parsed.0.minor + 1)
                    } else {
                        format!("0.0.{}", parsed.0.patch + 1)
                    };
                    Ok(format!(
                        ">={}.{}.{}, <{upper}",
                        minimum.0, minimum.1, minimum.2
                    ))
                }
                Self::Loose
                | Self::Go
                | Self::Docker
                | Self::Pep440
                | Self::Poetry
                | Self::Maven
                | Self::Nuget
                | Self::Rubygems
                | Self::Composer
                | Self::Hashicorp => {
                    unreachable!("only npm and Cargo widen a range here")
                }
            };
        }
        let text = current.trim();
        let operator = if text.starts_with(['^', '~', '=']) {
            &text[..1]
        } else {
            ""
        };
        let body = text
            .strip_prefix(operator)
            .unwrap_or(text)
            .trim_start()
            .trim_start_matches('v');
        if body.contains([' ', ',', '|', '>', '<']) {
            return Err(Error::Compound(current.into()));
        }
        let fields: Vec<_> = body.split('.').collect();
        let mut out = format!("{operator}{prefix}{}", parsed.0.major);
        if fields.len() >= 2 {
            out.push('.');
            out.push_str(if matches!(fields[1], "x" | "X" | "*") {
                fields[1]
            } else {
                ""
            });
            if !matches!(fields[1], "x" | "X" | "*") {
                // A bare Cargo requirement already includes compatible newer
                // releases. Across numeric majors start at that major's floor.
                let minor = if *self == Self::Cargo
                    && operator.is_empty()
                    && fields.len() == 2
                    && parsed.0.major > 0
                {
                    0
                } else {
                    parsed.0.minor
                };
                out.push_str(&minor.to_string());
            }
        }
        if fields.len() >= 3 {
            out.push('.');
            if matches!(fields[2], "x" | "X" | "*") {
                out.push_str(fields[2]);
            } else {
                out.push_str(&parsed.0.patch.to_string());
                if !parsed.0.pre.is_empty() {
                    out.push('-');
                    out.push_str(parsed.0.pre.as_str());
                }
            }
        }
        if !self.matches(&out, &parsed)? {
            return Err(Error::Compound(current.into()));
        }
        Ok(out)
    }
    /// The lowest version the requirement can name, to classify updates
    /// when the current value is not a version: npm floors its declared
    /// requirement; the other ranged schemes floor the resolved text's
    /// first bound — a bracketed interval's first bound, or a range's
    /// first alternative's first bound — and Cargo falls back to a loose
    /// version. `declared` is the requirement as written, `current` the
    /// value the evaluation resolved it to.
    pub fn floor(&self, declared: &str, current: &str) -> Option<Parsed> {
        if *self == Self::Npm {
            return nodejs_semver::Range::parse(declared)
                .ok()?
                .min_version()
                .and_then(|v| self.parse(&v.to_string()).ok());
        }
        if !self.supports_ranges() {
            return None;
        }
        // A bracketed interval starts at its first bound that names a
        // version: `[1.0,2.0)` at 1.0, `(,2.0)` at 2.0.
        if matches!(self, Self::Maven | Self::Nuget) && current.trim_start().starts_with(['[', '('])
        {
            let first = current
                .trim_start()
                .trim_start_matches(['[', '('])
                .split([']', ')'])
                .next()?
                .split(',')
                .map(str::trim)
                .find(|bound| !bound.is_empty())?;
            return self.parse(first).ok();
        }
        // A range's lowest version only classifies the update; it is never
        // reported as what is installed. `^5.4 || ^6.0` and `>=1.0 <2.0`
        // start at their first alternative's first bound.
        let first = current
            .split([',', '|'])
            .next()?
            .trim()
            .trim_start_matches(['=', '>', '<', '~', '^', '!', ' '])
            .split_whitespace()
            .next()?;
        self.parse(first).ok().or_else(|| {
            (*self == Self::Cargo)
                .then(|| Self::Loose.parse(first).ok())
                .flatten()
        })
    }
    /// Whether `candidate` is a release on `baseline`'s line: Maven keeps
    /// the published variant, Docker keeps the tag's variant and precision
    /// (its prerelease is not part of the line: 1.0.0-rc.1 moves to 1.0.0).
    /// `baseline_text` and `candidate_text` are the source texts the parsed
    /// versions came from.
    pub fn same_release_line(
        &self,
        baseline: &Parsed,
        baseline_text: &str,
        candidate: &Parsed,
        candidate_text: &str,
    ) -> bool {
        match self {
            // Keep the published variant: 33.x-android never becomes
            // 33.x-jre.
            Self::Maven => match (candidate.maven(), baseline.maven()) {
                (Some(candidate), Some(baseline)) => candidate.variant == baseline.variant,
                _ => maven::variant(candidate_text) == maven::variant(baseline_text),
            },
            Self::Docker => {
                // A floating 3.22 tag tracks the 3.22 line, not 3.22.0.
                // Mixing precisions also turns date tags into bogus majors.
                candidate.2 == baseline.2
                    && candidate.1.as_ref().map(|v| v.release().len())
                        == baseline.1.as_ref().map(|v| v.release().len())
            }
            Self::Npm
            | Self::Cargo
            | Self::Loose
            | Self::Go
            | Self::Pep440
            | Self::Poetry
            | Self::Nuget
            | Self::Rubygems
            | Self::Composer
            | Self::Hashicorp => true,
        }
    }
    /// Whether the release `candidate` (its source text, as the registry
    /// published it) satisfies `requirement`. A candidate the scheme cannot
    /// read does not satisfy it. Unlike [`Ecosystem::matches`], a
    /// requirement that does not parse is the parser's own error, surfaced
    /// to the report verbatim.
    pub fn satisfies(&self, requirement: &str, candidate: &str) -> Result<bool> {
        if *self == Self::Npm {
            let range = nodejs_semver::Range::parse(requirement).map_err(|_| Error::Semver)?;
            return Requirement {
                scheme: *self,
                compiled: Compiled::Npm(range),
            }
            .satisfies(candidate);
        }
        let Ok(version) = self.parse(candidate) else {
            return Ok(false);
        };
        self.matches(requirement, &version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn npm_documented_ranges() {
        for (range, version, expected) in [
            ("^0.2.3", "0.2.9", true),
            ("^0.2.3", "0.3.0", false),
            ("^0.0.3", "0.0.4", false),
            ("~1.2.3", "1.3.0", false),
            ("1.2.x", "1.2.9", true),
            ("1.x || >=2.5.0", "2.6.0", true),
            ("1.2.3 - 2.3", "2.3.99", true),
            ("^1.2.3", "1.3.0-beta.1", false),
            ("^1.2.3-beta.1", "1.2.3-beta.2", true),
            ("1.2.3", "1.2.3+build.8", true),
        ] {
            assert_eq!(
                Ecosystem::Npm
                    .matches(range, &Ecosystem::Npm.parse(version).unwrap())
                    .unwrap(),
                expected,
                "{range} {version}"
            );
        }
    }
    #[test]
    fn cargo_is_not_npm() {
        let v = Ecosystem::Cargo.parse("1.9.0").unwrap();
        assert!(Ecosystem::Cargo.matches("1.2.3", &v).unwrap());
        assert!(!Ecosystem::Npm.matches("1.2.3", &v).unwrap());
        assert_eq!(
            Ecosystem::Cargo.classify(
                &Ecosystem::Cargo.parse("0.2.3").unwrap(),
                &Ecosystem::Cargo.parse("0.3.0").unwrap()
            ),
            Update::Major
        );
        assert_eq!(
            Ecosystem::Npm.classify(
                &Ecosystem::Npm.parse("0.2.3").unwrap(),
                &Ecosystem::Npm.parse("0.3.0").unwrap()
            ),
            Update::Minor
        );
        assert!(
            !Ecosystem::Cargo
                .matches("*", &Ecosystem::Cargo.parse("1.0.0-alpha").unwrap())
                .unwrap()
        );
    }
    #[test]
    fn precedence_and_range_edits() {
        use VersionPolicy::*;
        assert_eq!(
            Ecosystem::Npm.order(
                &Ecosystem::Npm.parse("1.0.0+a").unwrap(),
                &Ecosystem::Npm.parse("1.0.0+b").unwrap()
            ),
            Ordering::Equal
        );
        for (scheme, old, new, policy, expected) in [
            (Ecosystem::Npm, "^0.2.3", "0.3.1", Preserve, "^0.3.1"),
            (Ecosystem::Npm, "1.2.x", "2.3.4", Preserve, "2.3.x"),
            (Ecosystem::Npm, "~1.2", "2.4.0", Preserve, "~2.4"),
            (Ecosystem::Npm, "^1.0.0", "2.0.0", Widen, "^1.0.0 || 2.0.0"),
            (Ecosystem::Cargo, "1.2", "2.3.4", Exact, "=2.3.4"),
            (Ecosystem::Go, "v1.2.3", "v1.3.0", Exact, "v1.3.0"),
        ] {
            assert_eq!(scheme.new_range(old, new, policy).unwrap(), expected);
        }
        assert!(
            Ecosystem::Npm
                .new_range(">=1 <2", "3.0.0", Preserve)
                .is_err()
        );
        assert!(
            Ecosystem::Go
                .parse("v0.0.0-20240101000000-abcdef123456")
                .is_ok()
        );
    }
    #[test]
    fn widen_extends_where_the_syntax_can_express_it() {
        use VersionPolicy::Widen;
        for (scheme, old, new, expected) in [
            (Ecosystem::Composer, "^1.2", "3.0.1", "^1.2 || ^3.0"),
            (
                Ecosystem::Composer,
                "^1.2 || ^3.0",
                "4.2.0",
                "^1.2 || ^3.0 || ^4.2",
            ),
            (Ecosystem::Composer, "^0.3", "0.5.2", "^0.3 || ^0.5"),
            (
                Ecosystem::Composer,
                ">=1.0 <2.0",
                "3.1.0",
                ">=1.0 <2.0 || ^3.1",
            ),
            (Ecosystem::Composer, "^1.2", "1.9.0", "^1.2"),
            (Ecosystem::Poetry, "^1.2", "3.0.1", "^1.2 || ^3.0"),
            (Ecosystem::Poetry, ">=1.2, <2", "2.4.0", ">=1.2, <2 || ^2.4"),
            (Ecosystem::Poetry, "^0.2.3", "0.4.1", "^0.2.3 || ^0.4"),
            (Ecosystem::Poetry, "^1.2", "1.9.0", "^1.2"),
            (Ecosystem::Maven, "[1.0,2.0)", "3.1", "[1.0,3.1]"),
            (Ecosystem::Maven, "(,2.0)", "2.5", "(,2.5]"),
            (Ecosystem::Maven, "[1.0]", "1.5", "[1.0,1.5]"),
            (Ecosystem::Maven, "[1.0,2.0)", "1.5", "[1.0,2.0)"),
            (Ecosystem::Nuget, "[2.9.0,3.0)", "3.2.0", "[2.9.0,3.2.0]"),
            (Ecosystem::Nuget, "(1.0,2.0]", "2.1.0", "(1.0,2.1.0]"),
        ] {
            let extended = scheme.new_range(old, new, Widen).unwrap();
            assert_eq!(extended, expected, "{scheme:?} {old} -> {new}");
            assert!(
                scheme
                    .matches(&extended, &scheme.parse(new).unwrap())
                    .unwrap(),
                "{scheme:?} {extended} must allow {new}"
            );
        }
        // A target below the lower bound is not reached by moving the upper one.
        for (scheme, old, new) in [
            (Ecosystem::Maven, "[2.0,3.0)", "1.5"),
            (Ecosystem::Nuget, "[2.0.0,3.0.0)", "1.5.0"),
        ] {
            assert!(scheme.new_range(old, new, Widen).is_err(), "{old} -> {new}");
        }
        // Several intervals have no one bound to move.
        for scheme in [Ecosystem::Maven, Ecosystem::Nuget] {
            assert!(scheme.new_range("(,1.0],[1.2,1.5)", "2.0", Widen).is_err());
        }
        // A single declared version has nothing to extend: these schemes write
        // the same text under `widen` as under `preserve`.
        for (scheme, old, new) in [
            (Ecosystem::Rubygems, "~> 7.1", "8.0.2"),
            (Ecosystem::Rubygems, ">= 1.2, < 2", "3.0.0"),
            (Ecosystem::Docker, "3.20-alpine", "3.21-alpine"),
            (Ecosystem::Go, "v1.2.3", "v1.3.0"),
            (Ecosystem::Loose, "1.2.3", "1.3.0"),
        ] {
            assert_eq!(
                scheme.new_range(old, new, Widen).ok(),
                scheme.new_range(old, new, VersionPolicy::Preserve).ok(),
                "{scheme:?} {old} -> {new}"
            );
        }
    }

    /// An epoch outranks every release, so an alternative or a ceiling that leaves
    /// it out would exclude the target it was written for.
    #[test]
    fn poetry_ranges_carry_the_epoch_of_their_target() {
        let poetry = Ecosystem::Poetry;
        let target = poetry.parse("1!2.4.0").unwrap();
        for (old, policy, expected) in [
            ("^1.2", VersionPolicy::Widen, "^1.2 || ^1!2.4"),
            ("^1!2.0", VersionPolicy::Preserve, "^1!2.0"),
            ("^0!1.2", VersionPolicy::Preserve, "^1!2.4"),
        ] {
            let out = poetry.new_range(old, "1!2.4.0", policy).unwrap();
            assert_eq!(out, expected, "{old}");
            assert!(poetry.matches(&out, &target).unwrap(), "{out}");
        }
        // A caret on an epoch version is bounded inside that epoch.
        assert!(poetry.matches("^1!2.0", &target).unwrap());
        assert!(
            !poetry
                .matches("^1!2.0", &poetry.parse("1!3.0.0").unwrap())
                .unwrap()
        );
        assert!(
            !poetry
                .matches("^1!2.0", &poetry.parse("2.4.0").unwrap())
                .unwrap()
        );
    }

    #[test]
    fn shifted_ranges_keep_the_declared_precision() {
        use VersionPolicy::Preserve;
        for (scheme, old, new, expected) in [
            (Ecosystem::Pep440, "~=2.28.1", "2.32.3", "~=2.32.3"),
            (Ecosystem::Pep440, "<=2.28", "2.32.3", "<=2.32.3"),
            (Ecosystem::Pep440, "~=2.28", "3.1.4", "~=3.1"),
            (Ecosystem::Pep440, "~=2.28.1", "2.29.3", "~=2.29.3"),
            (Ecosystem::Pep440, "==2.28", "2.32.3", "==2.32.3"),
            (Ecosystem::Pep440, "~=2.28", "3.0.0rc1", "~=3.0.0rc1"),
            (Ecosystem::Hashicorp, "~> 6.0", "7.1.2", "~> 7.1"),
            (Ecosystem::Hashicorp, "~> 1.2.0", "1.3.4", "~> 1.3.4"),
            (Ecosystem::Hashicorp, "= 1.2", "2.4.7", "= 2.4.7"),
            (Ecosystem::Hashicorp, "~> 1", "2.4.7", "~> 2"),
        ] {
            assert_eq!(
                scheme.new_range(old, new, Preserve).unwrap(),
                expected,
                "{scheme:?} {old} -> {new}"
            );
        }
        // A bound the new version cannot satisfy is not rewritten by guessing.
        assert!(
            Ecosystem::Pep440
                .new_range("<2", "3.1.4", Preserve)
                .is_err()
        );
    }

    /// npm floors its declared requirement; every other ranged scheme floors
    /// the resolved text's first bound, and the version-less schemes have no
    /// floor at all.
    #[test]
    fn requirement_floors() {
        let floor =
            |scheme: Ecosystem, declared: &str, current: &str| scheme.floor(declared, current);
        for (declared, current, expected) in [
            ("^1.2.3", "^1.2.3", "1.2.3"),
            (">=1.0 <2.0", ">=1.0 <2.0", "1.0.0"),
            // The declared requirement is floored, not the resolved text.
            ("^9.9.9", "1.0.0", "9.9.9"),
        ] {
            assert_eq!(
                floor(Ecosystem::Npm, declared, current),
                Ecosystem::Npm.parse(expected).ok(),
                "{declared}"
            );
        }
        for unparseable in ["latest", "not a range", "github:org/repo"] {
            assert_eq!(floor(Ecosystem::Npm, unparseable, unparseable), None);
        }
        // A bracketed interval floors at its first bound that names a
        // version; the resolved text is floored, not the declaration.
        for (scheme, current, expected) in [
            (Ecosystem::Maven, "[1.0,2.0)", "1.0"),
            (Ecosystem::Maven, "(,2.0)", "2.0"),
            (Ecosystem::Maven, "[1.0]", "1.0"),
            (Ecosystem::Nuget, "[2.9.0,3.0)", "2.9.0"),
        ] {
            assert_eq!(
                floor(scheme, "9.9.9", current),
                scheme.parse(expected).ok(),
                "{scheme:?} {current}"
            );
        }
        // A range starts at its first alternative's first bound; Cargo
        // falls back to a loose version when its requirement syntax is too
        // short for semver.
        for (scheme, current, expected) in [
            (Ecosystem::Cargo, ">=1.2, <2", "1.2.0"),
            (Ecosystem::Cargo, "2", "2.0.0"),
            (Ecosystem::Pep440, ">=1.2", "1.2"),
            (Ecosystem::Poetry, "^1.2 || ^3.0", "1.2"),
            (Ecosystem::Rubygems, "~> 7.1", "7.1"),
            (Ecosystem::Composer, "^3.0", "3.0"),
            (Ecosystem::Hashicorp, "~> 1.2", "1.2"),
            (Ecosystem::Nuget, ">=1.0", "1.0"),
        ] {
            assert_eq!(
                floor(scheme, "9.9.9", current),
                scheme.parse(expected).ok(),
                "{scheme:?} {current}"
            );
        }
        // Loose, Go and Docker compare one exact version: no floor.
        for scheme in [Ecosystem::Loose, Ecosystem::Go, Ecosystem::Docker] {
            assert_eq!(floor(scheme, "1.2.3", "1.2.3"), None);
        }
    }

    /// A candidate outside the baseline's release line is not comparable:
    /// Maven keeps its published variant, Docker the tag's suffix and
    /// precision, and every other scheme has the one line.
    #[test]
    fn release_lines_are_compared_per_scheme() {
        let same = |scheme: Ecosystem, baseline: &str, candidate: &str| {
            let parsed = scheme.parse(baseline).unwrap();
            let candidate_parsed = scheme.parse(candidate).unwrap();
            scheme.same_release_line(&parsed, baseline, &candidate_parsed, candidate)
        };
        for (baseline, candidate, expected) in [
            ("33.7.2-jre", "33.8.0-jre", true),
            ("33.7.2-jre", "33.8.0-android", false),
            ("33.7.2-jre", "34.0.0", false),
            ("33.7.2", "33.8.0", true),
            ("2.0-rc1", "2.1.0", true),
        ] {
            assert_eq!(
                same(Ecosystem::Maven, baseline, candidate),
                expected,
                "{baseline} {candidate}"
            );
        }
        for (baseline, candidate, expected) in [
            ("3.20-alpine", "3.21-alpine", true),
            ("3.20-alpine", "3.21.0-alpine", false),
            ("3.20", "3.20.0", false),
            ("3.20-alpine", "3.21-bookworm", false),
            ("0.12.0-rc.1", "0.12.0-rc.2", true),
            ("0.12.0-rc.1", "0.12.0", true),
            ("0.11.1", "0.12.0-rc.1", true),
            ("1.0.0-rc.1-alpine", "1.0.0-alpine", true),
            ("1.0.0-rc.1-alpine", "1.0.0", false),
            ("1.2.3", "1.2.4", true),
            ("2024.01.01", "2024.02.02", true),
        ] {
            assert_eq!(
                same(Ecosystem::Docker, baseline, candidate),
                expected,
                "{baseline} {candidate}"
            );
        }
        for scheme in [
            Ecosystem::Npm,
            Ecosystem::Cargo,
            Ecosystem::Loose,
            Ecosystem::Go,
            Ecosystem::Pep440,
            Ecosystem::Poetry,
            Ecosystem::Nuget,
            Ecosystem::Rubygems,
            Ecosystem::Composer,
            Ecosystem::Hashicorp,
        ] {
            let (baseline, candidate) = if scheme == Ecosystem::Go {
                ("v1.2.3", "v2.0.0")
            } else {
                ("1.2.3", "2.0.0")
            };
            let parsed = scheme.parse(baseline).unwrap();
            let candidate_parsed = scheme.parse(candidate).unwrap();
            assert!(scheme.same_release_line(&parsed, baseline, &candidate_parsed, candidate));
        }
    }

    /// npm satisfies over the declared range with the parser's own error;
    /// every other scheme answers through `matches`.
    #[test]
    fn satisfies_surfaces_the_requirement_error() {
        let npm = Ecosystem::Npm;
        for (range, version, expected) in [
            ("^1.2.3", "1.5.0", true),
            ("^1.2.3", "2.0.0", false),
            ("1.x || >=2.5.0", "2.6.0", true),
            // nodejs-semver reads the published text: one `v` at most.
            ("^1.2.3", "v1.2.3", true),
            ("^1.2.3", "vv1.2.3", false),
        ] {
            assert_eq!(
                npm.satisfies(range, version).unwrap(),
                expected,
                "{range} {version}"
            );
        }
        for unparseable in ["not a range", "latest"] {
            let error = npm.satisfies(unparseable, "1.0.0").unwrap_err();
            assert_eq!(error.to_string(), "Invalid semantic version or range");
        }
        for (scheme, range, version, expected) in [
            (Ecosystem::Cargo, ">=1.0", "1.5.0", true),
            (Ecosystem::Maven, "[1.0,2.0)", "1.5", true),
            (Ecosystem::Maven, "[1.0,2.0)", "2.5", false),
        ] {
            assert_eq!(
                scheme.satisfies(range, version).unwrap(),
                expected,
                "{scheme:?} {range} {version}"
            );
        }
        assert!(!Ecosystem::Cargo.satisfies("<1", "1.5.0").unwrap());
    }

    /// A requirement read once answers every version as its text does,
    /// errors included.
    #[test]
    fn requirements_read_once_answer_as_their_text() {
        let cases: &[(Ecosystem, &[&str], &[&str])] = &[
            (
                Ecosystem::Npm,
                &["^1.2.3", "1.x || >=2.5.0", ">=1.0.0-rc.1 <2", "not a range"],
                &[
                    "1.2.3",
                    "1.9.0",
                    "2.6.0",
                    "1.0.0-rc.2",
                    "1.2.3+build.5",
                    "9007199254740992.0.0",
                ],
            ),
            (
                Ecosystem::Cargo,
                &["^1.2", ">=1.0, <2", "=1.2.3", "not a range"],
                &["1.2.3", "1.9.0", "2.0.0", "1.3.0-rc.1"],
            ),
            (
                Ecosystem::Maven,
                &["[1.0,2.0)", "1.0", "(,1.0],[1.2,)", "[1.0"],
                &["1.0", "1.0.0", "1.1", "1.5", "2.0", "1.0-rc1"],
            ),
            (
                Ecosystem::Nuget,
                &["[8.0,9.0)", "8.0.11", "(,8.0]"],
                &["8.0.11", "8.0", "9.0.0", "9.0.0-rc.1"],
            ),
            (
                Ecosystem::Rubygems,
                &["~> 7.1", ">= 1.2, < 2", "!= 7.1.0", "bogus"],
                &["7.1.0", "7.9.0", "8.0.0", "1.9", "1.0.0.rc1"],
            ),
            (
                Ecosystem::Composer,
                &["^1.2", "1.0 - 2.0", ">=1.0 <2.0", "~1.2.3", "1.2.*", "^x"],
                &["1.9.0", "2.0.9", "2.1.0", "v1.2.4", "1.0.0-RC1"],
            ),
            (
                Ecosystem::Pep440,
                &[">=1.0,<2", "~=1.2", "==1.*"],
                &["1.0", "1.2.5", "2.0rc1"],
            ),
            (Ecosystem::Go, &["v1.2.3"], &["v1.2.3", "v1.2.4"]),
        ];
        for (scheme, ranges, versions) in cases {
            for range in *ranges {
                let requirement = scheme.requirement(range);
                for text in *versions {
                    if let Ok(version) = scheme.parse(text) {
                        let read = requirement
                            .as_ref()
                            .map_err(ToString::to_string)
                            .and_then(|r| r.matches(&version).map_err(|e| e.to_string()));
                        let direct = scheme.matches(range, &version).map_err(|e| e.to_string());
                        assert_eq!(read, direct, "{scheme:?} {range} {text}");
                    }
                    if let Ok(requirement) = &requirement {
                        assert_eq!(
                            requirement.satisfies(text).ok(),
                            scheme.satisfies(range, text).ok(),
                            "{scheme:?} {range} {text}"
                        );
                    }
                }
            }
        }
    }

    /// A version is handed to nodejs-semver as its text would read: a
    /// plain release built from its numbers, anything else through the
    /// text, which npm refuses past its largest safe integer.
    #[test]
    fn npm_versions_are_built_as_their_text_reads() {
        for text in [
            "1.2.3",
            "0.0.0",
            "1.2.3-rc.1",
            "1.2.3+build.5",
            "9007199254740991.0.0",
            "9007199254740992.0.0",
            "1.2.9007199254740992",
            "1.0.0-alpha.9007199254740992",
        ] {
            let version = Version::parse(text).unwrap();
            let built = npm_version(&version).ok().map(|v| v.to_string());
            let read = nodejs_semver::Version::parse(version.to_string())
                .ok()
                .map(|v| v.to_string());
            assert_eq!(built, read, "{text}");
        }
    }
}
