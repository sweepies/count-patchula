//! The shape every catalog transform compacts a registry document into:
//! `Catalog`/`Version` and the ordering `sort` writes, plus `sha256_hex` for
//! digest-addressed derived bodies. `tests/derived-versions.tsv` hashes this
//! file into every transform whose bytes it feeds.
use patchula_cache::Release;
use patchula_versioning::{Ecosystem, Parsed};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub versions: Vec<Version>,
    pub dist_tags: BTreeMap<String, String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Version {
    pub version: String,
    pub published_at: Option<String>,
    pub digest: Option<String>,
    pub deprecated: bool,
    pub yanked: bool,
    /// The source marks this release a prerelease, whatever its version
    /// syntax says (a GitHub release flagged as one, listed through mise).
    #[serde(default)]
    pub prerelease: bool,
    /// The source was not asked for this release's date and flags, or the
    /// request failed: `published_at`, `deprecated` and `yanked` say
    /// nothing. Policy holds such a release instead of reading it as
    /// undated, so a missing answer never skips the release-age wait.
    #[serde(default)]
    pub unchecked: bool,
}
impl Version {
    /// A listed version with no date or digest, neither deprecated nor
    /// yanked: the source has been asked and has nothing more to say.
    pub fn new(version: String) -> Self {
        Self {
            version,
            published_at: None,
            digest: None,
            deprecated: false,
            yanked: false,
            prerelease: false,
            unchecked: false,
        }
    }
    /// A listed version whose date and flags the source was not asked for.
    pub fn unchecked(version: String) -> Self {
        Self {
            unchecked: true,
            ..Self::new(version)
        }
    }
}
impl From<Release> for Version {
    fn from(r: Release) -> Self {
        Self {
            published_at: r.published_at,
            digest: r.digest,
            ..Self::new(r.version)
        }
    }
}

pub(crate) fn sort(versions: &mut [Version], scheme: Ecosystem) {
    // Parse once per release, not once per comparator, and keep keys only
    // for releases that parse: an image can list hundreds of thousands of
    // tags that are no version at all. Newest first; the rest keep their
    // order after them.
    let mut keyed: Vec<(Parsed, usize)> = versions
        .iter()
        .enumerate()
        .filter_map(|(i, v)| Some((scheme.parse(&v.version).ok()?, i)))
        .collect();
    keyed.sort_by(|(a, _), (b, _)| scheme.order(b, a));
    let sorted: Vec<usize> = keyed.into_iter().map(|(_, i)| i).collect();
    let mut placed = vec![false; versions.len()];
    for &i in &sorted {
        placed[i] = true;
    }
    let order = sorted
        .into_iter()
        .chain((0..versions.len()).filter(|i| !placed[*i]));
    // Move each release to its place in the slice itself: `dest[i]` is
    // where the release now at `i` belongs.
    let mut dest = vec![0; versions.len()];
    for (place, from) in order.enumerate() {
        dest[from] = place;
    }
    for i in 0..versions.len() {
        while dest[i] != i {
            let j = dest[i];
            versions.swap(i, j);
            dest.swap(i, j);
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod sort_tests {
    use super::*;

    /// Releases sort newest first, ties and unparsable tags keeping their
    /// order, exactly as sorting decorated copies would.
    #[test]
    fn sorting_in_place_matches_a_stable_sort_of_parsed_copies() {
        let tags = [
            "commit-aa",
            "1.2.0",
            "latest",
            "1.10.0",
            "v2.0.0",
            "1.2.0-rc.1",
            "commit-bb",
            "0.9.0",
            "1.2",
            "2.0.0",
            "nightly",
            "1.2.0",
        ];
        for scheme in [Ecosystem::Docker, Ecosystem::Npm, Ecosystem::Loose] {
            let mut versions: Vec<Version> =
                tags.iter().map(|t| Version::new((*t).into())).collect();
            let mut expected: Vec<(Option<Parsed>, String)> = tags
                .iter()
                .map(|t| (scheme.parse(t).ok(), (*t).to_owned()))
                .collect();
            expected.sort_by(|(a, _), (b, _)| match (a, b) {
                (Some(a), Some(b)) => scheme.order(b, a),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                _ => std::cmp::Ordering::Equal,
            });
            sort(&mut versions, scheme);
            let got: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
            let want: Vec<&str> = expected.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(got, want, "{scheme:?}");
        }
    }
}
