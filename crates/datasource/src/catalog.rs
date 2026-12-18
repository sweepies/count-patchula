//! The shape every catalog transform compacts a registry document into:
//! `Catalog`/`Version` and the ordering `sort` writes, plus `sha256_hex` for
//! digest-addressed derived bodies. `tests/derived-versions.tsv` hashes this
//! file into every transform whose bytes it feeds.
use chrono::{DateTime, SecondsFormat, Utc};
use patchula_cache::Release;
use patchula_versioning::{Ecosystem, Parsed};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroI64;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub versions: Vec<Version>,
    pub dist_tags: BTreeMap<String, String>,
    /// The source marks the whole package deprecated, with its message.
    /// Only mise sets it, from its registry.
    #[serde(default)]
    pub deprecated: Option<String>,
    /// The scheme [`Catalog::sort`] put `versions` in order under, which
    /// nothing else can set.
    #[serde(default)]
    pub sorted: Sorted,
}
/// The scheme a catalog's versions are sorted newest first under, every
/// version it reads ahead of the rest, as [`Catalog::sort`] leaves them.
/// Only that sort sets it; a catalog built any other way is `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sorted(Option<Ecosystem>);
impl Sorted {
    pub fn scheme(self) -> Option<Ecosystem> {
        self.0
    }
}
impl Catalog {
    /// Sort the versions newest first under `scheme`, as [`sort`] does, and
    /// mark the catalog sorted under it. Versions already in that order keep
    /// it.
    pub fn sort(&mut self, scheme: Ecosystem) {
        sort(&mut self.versions, scheme);
        self.sorted = Sorted(Some(scheme));
    }
}
/// When a release was published, to the nanosecond: eight bytes, with no
/// date at all (`Option<Published>`) in the same eight, in place of an RFC
/// 3339 string on the heap for each of the hundreds of thousands of releases
/// a run holds. It covers what nanoseconds since the Unix epoch in an `i64`
/// do, 1677 to 2262, but for that range's first instant; a timestamp outside
/// it, or one that is not RFC 3339, does not parse. Serialized as those
/// nanoseconds.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "i64", try_from = "i64")]
pub struct Published(
    /// The nanoseconds with the sign bit flipped, so only `i64::MIN`, which
    /// is never kept, is zero.
    NonZeroI64,
);
impl Published {
    /// `text`, an RFC 3339 timestamp, or `None` when it is not one.
    pub fn parse(text: &str) -> Option<Self> {
        Self::from_datetime(DateTime::parse_from_rfc3339(text).ok()?.with_timezone(&Utc))
    }
    /// `at`, or `None` when it falls outside the range kept.
    pub fn from_datetime(at: DateTime<Utc>) -> Option<Self> {
        Self::from_nanos(at.timestamp_nanos_opt()?)
    }
    fn from_nanos(nanos: i64) -> Option<Self> {
        NonZeroI64::new(nanos ^ i64::MIN).map(Self)
    }
    fn nanos(self) -> i64 {
        self.0.get() ^ i64::MIN
    }
    /// The instant itself.
    pub fn at(self) -> DateTime<Utc> {
        DateTime::from_timestamp_nanos(self.nanos())
    }
}
impl Ord for Published {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.nanos().cmp(&other.nanos())
    }
}
impl PartialOrd for Published {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl From<Published> for i64 {
    fn from(published: Published) -> Self {
        published.nanos()
    }
}
impl TryFrom<i64> for Published {
    type Error = &'static str;
    fn try_from(nanos: i64) -> Result<Self, Self::Error> {
        Self::from_nanos(nanos).ok_or("release time out of range")
    }
}
impl std::fmt::Debug for Published {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Published({self})")
    }
}
/// RFC 3339 in UTC, with as many fractional digits as the instant needs.
impl std::fmt::Display for Published {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.at().to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Version {
    pub version: String,
    pub published_at: Option<Published>,
    pub digest: Option<Box<str>>,
    pub deprecated: bool,
    pub yanked: bool,
    /// The source marks this release a prerelease, whatever its version
    /// syntax says (a GitHub release flagged as one, listed through mise).
    #[serde(default)]
    pub prerelease: bool,
    /// The source was not asked for this release's date and flags, the
    /// request failed, or the date it gave does not parse: `published_at`,
    /// `deprecated` and `yanked` say nothing. Policy holds such a release
    /// instead of reading it as undated, so a missing answer never skips
    /// the release-age wait.
    #[serde(default)]
    pub unchecked: bool,
    /// The source can date this release one request at a time and has not
    /// yet: it may also turn out not to exist (Go's proxy lists versions it
    /// cannot describe). Policy reads nothing of it, not even that it is
    /// listed, without asking for it first (`Evaluation::dates_wanted`);
    /// the caller dates it through `Client::date_pending` and evaluates
    /// again. Only a source whose per-version request yields nothing but a
    /// date and existence lists one.
    #[serde(default)]
    pub pending: bool,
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
            pending: false,
        }
    }
    /// A listed version whose date and flags the source was not asked for.
    pub fn unchecked(version: String) -> Self {
        Self {
            unchecked: true,
            ..Self::new(version)
        }
    }
    /// This version dated by the source's `text`, when it gave one.
    pub fn dated(mut self, text: Option<&str>) -> Self {
        self.date(text);
        self
    }
    /// Date this version by the source's `text`, when it gave one. A date
    /// that does not parse is unknown, not absent: the version is marked
    /// unchecked, so policy holds it rather than skipping the wait.
    pub fn date(&mut self, text: Option<&str>) {
        let Some(text) = text else {
            return;
        };
        match Published::parse(text) {
            Some(published) => self.published_at = Some(published),
            None => {
                self.published_at = None;
                self.unchecked = true;
            }
        }
    }
    /// Date this version by the earliest of the times its files give, fed
    /// one at a time. A time that does not parse leaves it unchecked.
    pub fn date_earliest(&mut self, text: &str) {
        if self.unchecked {
            return;
        }
        match Published::parse(text) {
            Some(at) => {
                if self.published_at.is_none_or(|earliest| at < earliest) {
                    self.published_at = Some(at);
                }
            }
            None => self.date(Some(text)),
        }
    }
}
impl From<Release> for Version {
    fn from(r: Release) -> Self {
        Self {
            digest: r.digest.map(String::into_boxed_str),
            ..Self::new(r.version)
        }
        .dated(r.published_at.as_deref())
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
            let mut catalog = Catalog {
                versions: versions.clone(),
                ..Default::default()
            };
            sort(&mut versions, scheme);
            let got: Vec<&str> = versions.iter().map(|v| &*v.version).collect();
            let want: Vec<&str> = expected.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(got, want, "{scheme:?}");
            // A catalog sorts the same way, and only its sort marks it.
            assert_eq!(catalog.sorted.scheme(), None);
            catalog.sort(scheme);
            let got: Vec<&str> = catalog
                .versions
                .iter()
                .map(|v| v.version.as_str())
                .collect();
            assert_eq!(got, want, "{scheme:?}");
            assert_eq!(catalog.sorted.scheme(), Some(scheme));
        }
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    /// A release keeps its date in eight bytes, none included, and its
    /// digest in sixteen: the whole release in 56 bytes, down from 80.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_release_is_compact() {
        assert_eq!(size_of::<Option<Published>>(), 8);
        assert_eq!(size_of::<Version>(), 56);
    }

    /// A date reads RFC 3339 at any offset and precision, orders by the
    /// instant, writes back in UTC with the fraction it needs, and
    /// round-trips through its serialized nanoseconds; the epoch itself is
    /// a date like any other.
    #[test]
    fn published_dates_keep_their_instant() {
        let at = |text| Published::parse(text).unwrap();
        assert_eq!(at("2026-01-01T02:00:00+02:00"), at("2026-01-01T00:00:00Z"));
        assert_eq!(
            at("2026-01-01T02:00:00+02:00").to_string(),
            "2026-01-01T00:00:00Z"
        );
        assert_eq!(
            at("2016-02-10T19:04:26.371Z").to_string(),
            "2016-02-10T19:04:26.371Z"
        );
        assert_eq!(
            at("2023-01-01T12:34:56.789012Z").to_string(),
            "2023-01-01T12:34:56.789012Z"
        );
        assert!(at("1969-12-31T23:59:59Z") < at("1970-01-01T00:00:00Z"));
        assert!(at("1970-01-01T00:00:00Z") < at("2026-01-01T00:00:00Z"));
        assert_eq!(
            at("1970-01-01T00:00:00Z").to_string(),
            "1970-01-01T00:00:00Z"
        );
        for text in [
            "1900-01-01T00:00:00Z",
            "1970-01-01T00:00:00Z",
            "2099-12-31T23:59:59.5Z",
        ] {
            let json = serde_json::to_string(&at(text)).unwrap();
            assert_eq!(serde_json::from_str::<Published>(&json).unwrap(), at(text));
        }
        assert_eq!(
            serde_json::to_string(&at("1970-01-01T00:00:01Z")).unwrap(),
            "1000000000"
        );
        assert!(serde_json::from_str::<Published>(&i64::MIN.to_string()).is_err());
        for bad in [
            "2026-01-01",
            "yesterday",
            "1500-01-01T00:00:00Z",
            "2300-01-01T00:00:00Z",
        ] {
            assert_eq!(Published::parse(bad), None, "{bad}");
        }
    }

    /// A date that does not parse marks the release unchecked; no date
    /// leaves it as it was; the earliest of several dates wins unless one
    /// does not parse.
    #[test]
    fn dating_a_release_fails_closed() {
        let release = Version::new("1.0.0".into());
        assert!(!release.clone().dated(None).unchecked);
        let dated = release.clone().dated(Some("2026-01-01T00:00:00Z"));
        assert!(!dated.unchecked && dated.published_at.is_some());
        let bad = release.clone().dated(Some("2026-01-01"));
        assert!(bad.unchecked && bad.published_at.is_none());
        let mut earliest = release.clone();
        earliest.date_earliest("2026-01-02T00:00:00Z");
        earliest.date_earliest("2026-01-01T00:00:00Z");
        earliest.date_earliest("2026-01-03T00:00:00Z");
        assert_eq!(
            earliest.published_at,
            Published::parse("2026-01-01T00:00:00Z")
        );
        earliest.date_earliest("not a date");
        earliest.date_earliest("2025-01-01T00:00:00Z");
        assert!(earliest.unchecked && earliest.published_at.is_none());
    }
}
