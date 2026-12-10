//! Typed deserialization skips unused registry fields without building a JSON
//! tree for README, dependencies, attestations or artifact metadata. The
//! derived bodies are postcard: a fraction of the JSON's size, and read back
//! without parsing text.
use super::{Catalog, Version};
use patchula_http::{CacheError, Derived, conditional};
use patchula_versioning::Ecosystem;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

fn encode(catalog: Catalog) -> Result<Vec<u8>, CacheError> {
    postcard::to_stdvec(&catalog).map_err(|_| CacheError::Document)
}
/// A catalog these transforms derived. Bytes that are not exactly one
/// postcard catalog are an error.
pub(super) fn decode(bytes: &[u8]) -> Result<Catalog, CacheError> {
    match postcard::take_from_bytes(bytes) {
        Ok((catalog, [])) => Ok(catalog),
        _ => Err(CacheError::Document),
    }
}

#[derive(Deserialize)]
struct Npm {
    versions: BTreeMap<String, NpmVersion>,
    #[serde(default)]
    time: BTreeMap<String, String>,
    #[serde(rename = "dist-tags")]
    dist_tags: BTreeMap<String, String>,
}
#[derive(Deserialize)]
struct NpmVersion {
    #[serde(default)]
    deprecated: Option<Deprecated>,
}
/// npm writes a deprecation message, but some publishers wrote a boolean
/// (react has `"deprecated": false` on a few versions).
#[derive(Deserialize)]
#[serde(untagged)]
enum Deprecated {
    Message(String),
    Flag(bool),
}
impl Deprecated {
    fn active(&self) -> bool {
        match self {
            Deprecated::Message(text) => !text.is_empty(),
            Deprecated::Flag(flag) => *flag,
        }
    }
}

pub(super) fn npm(body: &mut dyn std::io::Read) -> Result<Vec<u8>, CacheError> {
    let document: Npm = conditional::json_document(body).map_err(|_| CacheError::Document)?;
    let kept = without_superseded_prereleases(document.versions, &document.dist_tags);
    // `kept` and `time` are both in key order, so one walk over `time` dates
    // every kept version, skipping the dropped ones and `created`/`modified`.
    let mut times = document.time.into_iter().peekable();
    let versions = kept
        .into_iter()
        // npm's integrity and shasum are not consumed by lookup, so no
        // digest is kept.
        .map(|(version, deprecated)| {
            while times.next_if(|(key, _)| *key < version).is_some() {}
            let published = times
                .next_if(|(key, _)| *key == version)
                .map(|(_, time)| time);
            Version {
                deprecated,
                ..Version::new(version)
            }
            .dated(published.as_deref())
        })
        .collect();
    let mut catalog = Catalog {
        dist_tags: document.dist_tags,
        versions,
        ..Default::default()
    };
    catalog.sort(Ecosystem::Npm);
    encode(catalog)
}
/// The npm catalog's derived representation; tests read the cache key from it.
pub const NPM_CATALOG: Derived<CacheError> = Derived::new("npm-catalog-v2", 10, npm);

/// The listed versions in key order, each with whether it is deprecated,
/// less each prerelease that a stable release on its `major.minor` line has
/// passed: one whose patch is above the prerelease's. Some packages publish
/// a prerelease per commit (`@grafana/data` lists about 15,000 versions, all
/// but about 450 of them such prereleases), and lookup never proposes one: a
/// dependency on a prerelease moves to the newest release it may take, which
/// is at least that stable one. A deprecated stable release passes nothing,
/// since lookup skips it, and a prerelease a dist-tag names is kept. Each
/// version is parsed once, and nothing is built for the ones dropped.
fn without_superseded_prereleases(
    versions: BTreeMap<String, NpmVersion>,
    dist_tags: &BTreeMap<String, String>,
) -> Vec<(String, bool)> {
    let scheme = Ecosystem::Npm;
    // Each version's line, patch and whether it is a prerelease, when it
    // parses.
    let listed: Vec<_> = versions
        .into_iter()
        .map(|(version, node)| {
            let parsed = scheme.parse(&version).ok().map(|parsed| {
                let semver = &parsed.0;
                (
                    (semver.major, semver.minor),
                    semver.patch,
                    !semver.pre.is_empty(),
                )
            });
            (version, node.deprecated.is_some_and(|d| d.active()), parsed)
        })
        .collect();
    // The highest patch of a stable, undeprecated release on each line.
    let mut stable: HashMap<(u64, u64), u64> = HashMap::new();
    for (_, deprecated, parsed) in &listed {
        if let (false, Some((line, patch, false))) = (deprecated, parsed) {
            let highest = stable.entry(*line).or_default();
            *highest = (*highest).max(*patch);
        }
    }
    let tagged: BTreeSet<&str> = dist_tags.values().map(String::as_str).collect();
    listed
        .into_iter()
        .filter(|(version, _, parsed)| {
            let Some((line, patch, prerelease)) = parsed else {
                return true;
            };
            !prerelease
                || tagged.contains(version.as_str())
                || stable.get(line).is_none_or(|highest| highest <= patch)
        })
        .map(|(version, deprecated, _)| (version, deprecated))
        .collect()
}

#[derive(Deserialize)]
struct CrateVersion {
    vers: String,
    pubtime: Option<String>,
    yanked: bool,
}
pub(super) fn crates(body: &mut dyn std::io::Read) -> Result<Vec<u8>, CacheError> {
    use std::io::BufRead;
    let mut catalog = Catalog::default();
    for line in std::io::BufReader::new(body).lines() {
        let line = line.map_err(|_| CacheError::Document)?;
        if line.is_empty() {
            continue;
        }
        let node: CrateVersion = serde_json::from_str(&line).map_err(|_| CacheError::Document)?;
        catalog.versions.push(
            Version {
                yanked: node.yanked,
                ..Version::new(node.vers)
            }
            .dated(node.pubtime.as_deref()),
        );
    }
    catalog.versions.reverse(); // Sparse index is append-only publication order.
    encode(catalog)
}
pub(crate) const CRATES_CATALOG: Derived<CacheError> =
    Derived::new("crates-catalog-v2", 10, crates);

#[derive(Deserialize)]
struct Pypi {
    releases: BTreeMap<String, Vec<PypiFile>>,
}
#[derive(Deserialize)]
struct PypiFile {
    upload_time_iso_8601: Option<String>,
    #[serde(default)]
    yanked: bool,
}
pub(super) fn pypi(body: &mut dyn std::io::Read) -> Result<Vec<u8>, CacheError> {
    let document: Pypi = conditional::json_document(body).map_err(|_| CacheError::Document)?;
    let mut catalog = Catalog::default();
    for (version, files) in document.releases {
        if files.is_empty() {
            continue;
        }
        let yanked = files.iter().all(|file| file.yanked);
        let mut release = Version {
            yanked,
            ..Version::new(version)
        };
        // The earliest upload dates the release.
        for time in files
            .iter()
            .filter_map(|file| file.upload_time_iso_8601.as_deref())
        {
            release.date_earliest(time);
        }
        catalog.versions.push(release);
    }
    catalog.sort(Ecosystem::Pep440);
    encode(catalog)
}
pub(crate) const PYPI_CATALOG: Derived<CacheError> = Derived::new("pypi-catalog-v2", 10, pypi);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Published;

    #[test]
    fn pypi_keeps_earliest_upload_and_requires_all_files_yanked() {
        let bytes = pypi(&mut &br#"{"releases":{"0.1":[],"1.0":[{"upload_time_iso_8601":"2026-01-02T00:00:00Z","yanked":true},{"upload_time_iso_8601":"2026-01-01T00:00:00Z","yanked":false}],"2.0":[{"upload_time_iso_8601":null,"yanked":true}]},"info":{"description":"unused"}}"#[..]).unwrap();
        let catalog = decode(&bytes).unwrap();
        assert_eq!(catalog.versions.len(), 2);
        assert!(catalog.versions[0].yanked);
        assert_eq!(catalog.versions[0].published_at, None);
        assert!(!catalog.versions[1].yanked);
        assert_eq!(
            catalog.versions[1].published_at,
            Published::parse("2026-01-01T00:00:00Z")
        );
    }

    /// A release time that does not parse is unknown, not absent: the
    /// release is unchecked, so a release-age wait holds it.
    #[test]
    fn an_unparsable_release_time_leaves_the_release_unchecked() {
        let bytes = pypi(&mut &br#"{"releases":{"1.0":[{"upload_time_iso_8601":"2026-01-01T00:00:00Z"},{"upload_time_iso_8601":"yesterday"}]}}"#[..]).unwrap();
        let release = &decode(&bytes).unwrap().versions[0];
        assert!(release.unchecked && release.published_at.is_none());
        let body = br#"{"dist-tags":{"latest":"1.0.0"},"time":{"1.0.0":"not a date"},"versions":{"1.0.0":{}}}"#;
        let release = &decode(&npm(&mut &body[..]).unwrap()).unwrap().versions[0];
        assert!(release.unchecked && release.published_at.is_none());
    }

    /// Prereleases a stable release on their `major.minor` line passed are
    /// dropped; the rest stay: those for the line's newest patch or newer,
    /// those on a line with no stable release, those only a deprecated
    /// stable release passed, and those a dist-tag names.
    #[test]
    fn npm_drops_only_prereleases_a_stable_release_passed() {
        let body = br#"{"dist-tags":{"latest":"2.1.3","canary":"1.0.0-canary.4"},"time":{"2.1.0-rc.1":"2026-01-01T00:00:00.123Z"},"versions":{
            "1.0.0-canary.3":{},"1.0.0-canary.4":{},"1.0.1":{},
            "2.1.0-rc.1":{},"2.1.0":{},"2.1.2-pre.7":{},"2.1.3-rc.1":{},"2.1.3":{},
            "2.1.4-rc.1":{},"2.2.0-alpha.1":{},"3.0.0-beta.1":{},
            "4.0.0-rc.1":{},"4.0.1":{"deprecated":"broken"}}}"#;
        let catalog = decode(&npm(&mut &body[..]).unwrap()).unwrap();
        let kept: Vec<&str> = catalog.versions.iter().map(|v| &*v.version).collect();
        assert_eq!(
            kept,
            [
                "4.0.1",
                "4.0.0-rc.1",
                "3.0.0-beta.1",
                "2.2.0-alpha.1",
                "2.1.4-rc.1",
                "2.1.3",
                "2.1.3-rc.1",
                "2.1.0",
                "1.0.1",
                "1.0.0-canary.4",
            ]
        );
        assert_eq!(catalog.dist_tags["canary"], "1.0.0-canary.4");
    }

    /// A derived body is one postcard catalog: anything else, JSON or
    /// trailing bytes, does not decode.
    #[test]
    fn derived_catalogs_are_postcard_and_fail_closed() {
        let body = br#"{"dist-tags":{"latest":"1.0.0"},"time":{"1.0.0":"2026-01-01T00:00:00Z"},"versions":{"1.0.0":{}}}"#;
        let bytes = npm(&mut &body[..]).unwrap();
        let catalog = decode(&bytes).unwrap();
        assert_eq!(&*catalog.versions[0].version, "1.0.0");
        let json = serde_json::to_vec(&catalog).unwrap();
        assert!(bytes.len() < json.len());
        assert!(decode(&json).is_err());
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
    }
}

#[cfg(test)]
mod npm_tests {
    #[test]
    fn npm_deprecation_flags_and_messages() {
        let body = br#"{"dist-tags":{"latest":"2.0.0"},"time":{},"versions":{"1.0.0":{"deprecated":false},"1.1.0":{"deprecated":true},"1.2.0":{"deprecated":"use 2"},"1.3.0":{"deprecated":""},"2.0.0":{}}}"#;
        let stored = super::decode(&super::npm(&mut &body[..]).unwrap()).unwrap();
        let deprecated: Vec<_> = stored
            .versions
            .iter()
            .filter(|v| v.deprecated)
            .map(|v| &*v.version)
            .collect();
        assert_eq!(deprecated, ["1.2.0", "1.1.0"]);
    }
}
