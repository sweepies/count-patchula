//! Typed deserialization skips unused registry fields without building a JSON
//! tree for README, dependencies, attestations or artifact metadata. The
//! derived bodies are postcard: a fraction of the JSON's size, and read back
//! without parsing text.
use super::{Catalog, Version, sort};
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
    let mut document: Npm = conditional::json_document(body).map_err(|_| CacheError::Document)?;
    let mut catalog = Catalog {
        dist_tags: document.dist_tags,
        versions: document
            .versions
            .into_iter()
            // npm's integrity and shasum are not consumed by lookup, so no
            // digest is kept.
            .map(|(version, node)| {
                let published = document.time.remove(&version);
                Version {
                    deprecated: node.deprecated.is_some_and(|d| d.active()),
                    ..Version::new(version)
                }
                .dated(published.as_deref())
            })
            .collect(),
    };
    drop_superseded_prereleases(&mut catalog);
    sort(&mut catalog.versions, Ecosystem::Npm);
    encode(catalog)
}
/// The npm catalog's derived representation; tests read the cache key from it.
pub const NPM_CATALOG: Derived<CacheError> = Derived::new("npm-catalog-v2", 7, npm);

/// Drops each npm prerelease that a stable release on its `major.minor`
/// line has passed: one whose patch is above the prerelease's. Some packages
/// publish a prerelease per commit (`@grafana/data` lists about 15,000
/// versions, all but about 450 of them such prereleases), and lookup never
/// proposes one: a dependency on a prerelease moves to the newest release
/// it may take, which is at least that stable one. A deprecated stable
/// release passes nothing, since lookup skips it, and a prerelease a
/// dist-tag names is kept.
fn drop_superseded_prereleases(catalog: &mut Catalog) {
    let scheme = Ecosystem::Npm;
    // The highest patch of a stable, undeprecated release on each line.
    let mut stable: HashMap<(u64, u64), u64> = HashMap::new();
    for version in &catalog.versions {
        if version.deprecated {
            continue;
        }
        if let Ok(parsed) = scheme.parse(&version.version)
            && parsed.0.pre.is_empty()
        {
            let patch = stable.entry((parsed.0.major, parsed.0.minor)).or_default();
            *patch = (*patch).max(parsed.0.patch);
        }
    }
    let tagged: BTreeSet<&str> = catalog.dist_tags.values().map(String::as_str).collect();
    let keep: Vec<bool> = catalog
        .versions
        .iter()
        .map(|version| {
            let Ok(parsed) = scheme.parse(&version.version) else {
                return true;
            };
            parsed.0.pre.is_empty()
                || tagged.contains(&*version.version)
                || stable
                    .get(&(parsed.0.major, parsed.0.minor))
                    .is_none_or(|&patch| patch <= parsed.0.patch)
        })
        .collect();
    let mut keep = keep.into_iter();
    catalog.versions.retain(|_| keep.next().unwrap_or(true));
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
pub(crate) const CRATES_CATALOG: Derived<CacheError> = Derived::new("crates-catalog-v2", 7, crates);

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
    sort(&mut catalog.versions, Ecosystem::Pep440);
    encode(catalog)
}
pub(crate) const PYPI_CATALOG: Derived<CacheError> = Derived::new("pypi-catalog-v2", 7, pypi);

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
