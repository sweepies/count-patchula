//! Which listed versions a lookup must describe: the versions policy can
//! read a date or flag of. Sources that date one version per request (Go's
//! `.info`, a Maven POM, a NuGet registration page) ask only about these;
//! every other version is listed unchecked. A release newer than every
//! dependency's baseline is always among them, wherever it sorts, so a patch
//! release on an older line is dated like a new major. A lookup also says
//! whether it lists names no version scheme reads, such as the image tags
//! `latest` or `commit-<sha>`: only an `extract` pattern can make a version
//! of one, so every other lookup lets the source drop them.
use crate::Catalog;
use patchula_versioning::{Ecosystem, Parsed};
use patchula_words::{Scheme, Source};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The versions a lookup describes. The default is every version, and
/// every name no version scheme reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidates {
    floor: Option<Floor>,
    /// Whether the lookup lists names no version scheme reads.
    unversioned: bool,
}
impl Default for Candidates {
    fn default() -> Self {
        Self::all()
    }
}

/// Versions newer than `after` in the order of the scheme `scheme` and
/// `source` select, prereleases among them only when `prereleases` is set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Floor {
    scheme: Scheme,
    source: Source,
    after: String,
    prereleases: bool,
}
impl Floor {
    fn ecosystem(&self) -> Ecosystem {
        Ecosystem::of(self.scheme, self.source)
    }
}

impl Candidates {
    /// Every listed version, and every name no version scheme reads.
    pub fn all() -> Self {
        Self {
            floor: None,
            unversioned: true,
        }
    }
    /// Every listed version, without the names no version scheme reads.
    pub fn versions() -> Self {
        Self {
            floor: None,
            unversioned: false,
        }
    }
    /// Versions newer than `after` in the order of the scheme `scheme` and
    /// `source` select, prereleases only when `prereleases` is set, without
    /// the names no version scheme reads. A floor that scheme cannot parse
    /// is every version.
    pub fn after(scheme: Scheme, source: Source, after: &str, prereleases: bool) -> Self {
        if Ecosystem::of(scheme, source).parse(after).is_err() {
            return Self::versions();
        }
        Self {
            floor: Some(Floor {
                scheme,
                source,
                after: after.to_owned(),
                prereleases,
            }),
            unversioned: false,
        }
    }
    /// Whether this is every version.
    pub fn is_all(&self) -> bool {
        self.floor.is_none()
    }
    /// Whether the lookup lists names no version scheme reads. A source
    /// may drop them otherwise.
    pub fn unversioned(&self) -> bool {
        self.unversioned
    }
    /// Whether `version` is among the versions described.
    pub fn describes(&self, version: &str) -> bool {
        self.wanted().contains(version)
    }
    /// The floor, parsed once, for testing many versions against it.
    pub(crate) fn wanted(&self) -> Wanted {
        Wanted(self.floor.as_ref().and_then(|floor| {
            let scheme = floor.ecosystem();
            Some((scheme, scheme.parse(&floor.after).ok()?, floor.prereleases))
        }))
    }
    /// Widen to also cover `other`: the lower floor, prereleases when either
    /// wants them, every version when either does or their schemes differ,
    /// and the names no scheme reads when either lists them.
    pub fn widen(&mut self, other: &Self) {
        self.unversioned |= other.unversioned;
        let (Some(mine), Some(theirs)) = (&mut self.floor, &other.floor) else {
            self.floor = None;
            return;
        };
        let scheme = mine.ecosystem();
        if scheme != theirs.ecosystem() {
            self.floor = None;
            return;
        }
        let (Ok(a), Ok(b)) = (scheme.parse(&mine.after), scheme.parse(&theirs.after)) else {
            self.floor = None;
            return;
        };
        if scheme.order(&b, &a).is_lt() {
            mine.after.clone_from(&theirs.after);
        }
        mine.prereleases |= theirs.prereleases;
    }
    /// Whether every version `other` wants is one this wants too, so a
    /// catalog described for this serves a lookup for `other`.
    pub fn covers(&self, other: &Self) -> bool {
        let mut widened = self.clone();
        widened.widen(other);
        widened == *self
    }
    /// Drop from `catalog` the releases no lookup these candidates cover
    /// reads: those older than the floor, for a registry whose versions
    /// name nothing but themselves (npm, PyPI, crates.io, Composer). An
    /// image's or a forge's tags are kept whole, since a floating tag or a
    /// digest is matched against older ones. The floor and every release
    /// that ties it stay, since policy reads the current release's own
    /// flags, as do a release a dist-tag names and any name the scheme
    /// cannot read. A lookup these candidates cover has a floor at or
    /// above this one, so what is dropped is never read.
    pub fn prune(&self, catalog: &mut Catalog) {
        let Some(floor) = &self.floor else {
            return;
        };
        if !matches!(
            floor.source,
            Source::Npm | Source::Pypi | Source::Crates | Source::Packagist
        ) {
            return;
        }
        let scheme = floor.ecosystem();
        let Ok(after) = scheme.parse(&floor.after) else {
            return;
        };
        let tagged: BTreeSet<&str> = catalog.dist_tags.values().map(String::as_str).collect();
        catalog.versions.retain(|version| {
            tagged.contains(version.version.as_str())
                || scheme
                    .parse(&version.version)
                    .map_or(true, |parsed| scheme.order(&parsed, &after).is_ge())
        });
    }
}

/// A parsed floor: which version texts a lookup describes.
pub(crate) struct Wanted(Option<(Ecosystem, Parsed, bool)>);
impl Wanted {
    /// Whether `version` is described. A version the floor's scheme cannot
    /// parse is described, since nothing proves policy will not read it.
    pub(crate) fn contains(&self, version: &str) -> bool {
        let Some((scheme, floor, prereleases)) = &self.0 else {
            return true;
        };
        let Ok(parsed) = scheme.parse(version) else {
            return true;
        };
        scheme.order(&parsed, floor).is_gt() && (*prereleases || parsed.0.pre.is_empty())
    }
    /// Whether some version newer than `upper` may be described: `false`
    /// only when `upper` is at or below the floor.
    pub(crate) fn reaches_above(&self, upper: &str) -> bool {
        let Some((scheme, floor, _)) = &self.0 else {
            return true;
        };
        scheme
            .parse(upper)
            .map_or(true, |upper| scheme.order(&upper, floor).is_gt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A floor describes newer releases only; prereleases only on request;
    /// a version its scheme cannot parse is described anyway.
    #[test]
    fn a_floor_describes_newer_releases_wherever_they_sort() {
        let wanted = Candidates::after(Scheme::Go, Source::Go, "v1.2.3", false).wanted();
        // A patch release on the current line, and a new major.
        assert!(wanted.contains("v1.2.4"));
        assert!(wanted.contains("v2.0.0"));
        assert!(!wanted.contains("v1.2.3"));
        assert!(!wanted.contains("v1.1.9"));
        assert!(!wanted.contains("v1.3.0-rc.1"));
        assert!(wanted.contains("not-a-version"));
        let pre = Candidates::after(Scheme::Go, Source::Go, "v1.2.3", true).wanted();
        assert!(pre.contains("v1.3.0-rc.1"));
        assert!(Candidates::all().wanted().contains("v0.0.1"));
        // A floor its scheme cannot read is every version.
        assert!(Candidates::after(Scheme::Go, Source::Go, "latest", false).is_all());
    }

    /// Widening keeps the lower floor and any prerelease request; a view
    /// described for a wider set covers a narrower one, never the reverse.
    #[test]
    fn widening_and_covering_follow_the_lowest_floor() {
        let low = Candidates::after(Scheme::Maven, Source::Maven, "1.2.3", false);
        let high = Candidates::after(Scheme::Maven, Source::Maven, "1.5", true);
        let mut both = high.clone();
        both.widen(&low);
        assert_eq!(
            both,
            Candidates::after(Scheme::Maven, Source::Maven, "1.2.3", true)
        );
        assert!(both.covers(&low) && both.covers(&high));
        assert!(!high.covers(&low));
        assert!(!low.covers(&high), "low has no prereleases");
        assert!(Candidates::all().covers(&low));
        assert!(!low.covers(&Candidates::all()));
        let mut mixed = low.clone();
        mixed.widen(&Candidates::after(Scheme::Go, Source::Go, "v1.0.0", false));
        assert!(mixed.is_all(), "schemes that differ describe every version");
    }

    /// Only a lookup that lists unversioned names covers one that needs
    /// them; widening with one lists them.
    #[test]
    fn unversioned_names_are_listed_only_on_request() {
        let floor = Candidates::after(Scheme::Docker, Source::Docker, "1.0", false);
        assert!(!floor.unversioned() && !Candidates::versions().unversioned());
        assert!(Candidates::all().unversioned() && Candidates::default().unversioned());
        assert!(Candidates::versions().covers(&floor));
        assert!(!Candidates::versions().covers(&Candidates::all()));
        assert!(Candidates::all().covers(&Candidates::versions()));
        let mut widened = floor.clone();
        widened.widen(&Candidates::all());
        assert_eq!(widened, Candidates::all());
        assert_eq!(
            Candidates::after(Scheme::Docker, Source::Docker, "latest", false),
            Candidates::versions()
        );
    }
}

#[cfg(test)]
mod prune_tests {
    use super::*;
    use crate::Version;

    fn catalog(versions: &[&str], tags: &[(&str, &str)]) -> Catalog {
        Catalog {
            versions: versions.iter().map(|v| Version::new((*v).into())).collect(),
            dist_tags: tags
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            ..Default::default()
        }
    }
    fn kept(catalog: &Catalog) -> Vec<&str> {
        catalog
            .versions
            .iter()
            .map(|v| v.version.as_str())
            .collect()
    }

    /// A registry catalog loses only what sorts below the floor: the floor
    /// itself, what ties it, newer prereleases, dist-tag targets and names
    /// the scheme cannot read stay.
    #[test]
    fn pruning_drops_only_releases_below_the_floor() {
        let mut npm = catalog(
            &[
                "2.0.0",
                "1.3.0-rc.1",
                "1.2.3",
                "1.2.3+build",
                "1.2.2",
                "1.2.3-rc.1",
                "0.9.0",
                "garbage",
            ],
            &[("legacy", "0.9.0")],
        );
        Candidates::after(Scheme::Semver, Source::Npm, "1.2.3", false).prune(&mut npm);
        assert_eq!(
            kept(&npm),
            [
                "2.0.0",
                "1.3.0-rc.1",
                "1.2.3",
                "1.2.3+build",
                "0.9.0",
                "garbage"
            ]
        );
        let mut pypi = catalog(&["2.0", "1.0.post1", "1.0", "1.0rc1", "0.5"], &[]);
        Candidates::after(Scheme::Pep440, Source::Pypi, "1.0", false).prune(&mut pypi);
        assert_eq!(kept(&pypi), ["2.0", "1.0.post1", "1.0"]);
        let mut composer = catalog(&["v2.0.0", "v1.5.0", "v1.4.0"], &[]);
        Candidates::after(Scheme::Composer, Source::Packagist, "1.5.0", false).prune(&mut composer);
        assert_eq!(kept(&composer), ["v2.0.0", "v1.5.0"]);
        let mut crates = catalog(&["0.2.0", "0.1.1", "0.1.0"], &[]);
        Candidates::after(Scheme::Semver, Source::Crates, "0.1.1", true).prune(&mut crates);
        assert_eq!(kept(&crates), ["0.2.0", "0.1.1"]);
    }

    /// Every version, an image's tags and a forge's tags are kept whole.
    #[test]
    fn pruning_leaves_tags_and_unfloored_lookups_whole() {
        let all = ["2.0.0", "1.0.0", "0.1.0"];
        for candidates in [
            Candidates::all(),
            Candidates::versions(),
            Candidates::after(Scheme::Docker, Source::Docker, "1.0.0", false),
            Candidates::after(Scheme::Semver, Source::GithubTags, "1.0.0", false),
            Candidates::after(Scheme::Go, Source::Go, "v1.0.0", false),
        ] {
            let mut tags = catalog(&all, &[]);
            candidates.prune(&mut tags);
            assert_eq!(kept(&tags), all, "{candidates:?}");
        }
    }
}
