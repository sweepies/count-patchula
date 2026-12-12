//! Pkl packages: the releases of the GitHub repository that publishes each
//! package, narrowed to that package's own tags and read as versions. The
//! engine reads each repository once in its release batches and derives
//! every package's catalog from it here.
//!
//! Pkl hosts list no versions. A package on a host whose URI does not name
//! its repository is found through its declared version's metadata, whose
//! `packageZipUrl` downloads from a GitHub release; its catalog then holds
//! only the versions the host itself serves metadata for, each with that
//! metadata's checksum. A URI that pins a checksum is looked up the same
//! way, so every version it may move to carries the checksum to write.
use super::*;
use crate::pkl_metadata::{PKL_METADATA, PklMetadata};
use futures_util::{StreamExt, TryStreamExt, stream};
use patchula_config::{PklPackage, pkl_uri_path};
use patchula_http::CacheError;
use patchula_words::Scheme;

/// Metadata documents one lookup reads at once.
const METADATA_FAN_OUT: usize = 8;

/// `package`'s catalog from its repository's release catalog: only the
/// releases tagged as this package, each under its version. A monorepo such
/// as `apple/pkl-pantry` tags every package's releases in one repository.
pub fn pkl_catalog(package: &PklPackage, releases: Catalog) -> Catalog {
    Catalog {
        versions: releases
            .versions
            .into_iter()
            .filter_map(|release| {
                let version = package.version(&release.version)?.to_owned();
                Some(Version { version, ..release })
            })
            .collect(),
        dist_tags: BTreeMap::new(),
        ..Default::default()
    }
}

impl Client {
    /// `package`'s metadata at `version`, read from where Pkl reads it.
    pub async fn pkl_metadata(&self, package: &str, version: &str) -> Result<PklMetadata> {
        let url = format!("https://{}", pkl_uri_path(package, version));
        let response = self
            .http
            .get_derived(&url, "application/json", &PKL_METADATA)
            .await?;
        Ok(serde_json::from_slice(&response.body)?)
    }

    /// The release stream of `package`, found through its metadata at
    /// `version`: the GitHub release its `packageZipUrl` downloads from.
    /// A package published anywhere else has no versions the Count can
    /// list, which fails the lookup.
    pub async fn pkl_released(&self, package: &str, version: &str) -> Result<PklPackage> {
        let metadata = self.pkl_metadata(package, version).await?;
        metadata
            .package_zip_url
            .as_deref()
            .and_then(|url| PklPackage::released(url, version))
            .ok_or_else(|| {
                Error::Registry(format!(
                    "Pkl hosts list no versions, and the metadata of {package}@{version} \
                     downloads from no GitHub release whose tag holds the version"
                ))
            })
    }

    /// `catalog`, `package`'s releases, as its host serves them to a lookup
    /// that starts at `declared`: the declared release, and each newer one
    /// this lookup describes whose metadata the host serves for that very
    /// version, carrying the metadata's checksum. A release the host
    /// answers 404 or 410 for is not published there; any other failure
    /// fails the lookup rather than hide a release. Older releases are left
    /// out: nothing proposes them, and the host was not asked about them.
    pub async fn pkl_served(
        &self,
        package: &str,
        declared: &str,
        catalog: Catalog,
    ) -> Result<Catalog> {
        let scheme = Ecosystem::of(Scheme::Semver, Source::Pkl);
        let floor = scheme.parse(declared).map_err(|_| Error::Invalid)?;
        let mut versions = Vec::new();
        let mut newer = Vec::new();
        for release in catalog.versions {
            if release.version == declared {
                versions.push(release);
            } else if scheme
                .parse(&release.version)
                .is_ok_and(|parsed| scheme.order(&parsed, &floor).is_gt())
                && self.candidates.describes(&release.version)
            {
                newer.push(release);
            }
        }
        let served: Vec<Option<Version>> = stream::iter(newer)
            .map(|release| async move {
                match self.pkl_metadata(package, &release.version).await {
                    Ok(metadata) if metadata.version.as_deref() == Some(&release.version) => {
                        Ok(Some(Version {
                            digest: Some(metadata.checksum.into()),
                            ..release
                        }))
                    }
                    // A document for another version is no release of this one.
                    Ok(_) | Err(Error::Http(CacheError::Status(404 | 410))) => Ok(None),
                    Err(e) => Err(e),
                }
            })
            .buffer_unordered(METADATA_FAN_OUT)
            .try_collect()
            .await?;
        versions.extend(served.into_iter().flatten());
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        catalog.sort(scheme);
        Ok(catalog)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_keeps_only_its_own_tags() {
        let releases = Catalog {
            versions: [
                "pkl.toml@1.0.3",
                "k8s@1.2.0",
                "pkl.toml@1.1.0-rc.1",
                "pkl.toml@x",
            ]
            .into_iter()
            .map(|tag| Version {
                prerelease: tag.contains("rc"),
                ..Version::new(tag.into())
            })
            .collect(),
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        let package = PklPackage::parse("pkg.pkl-lang.org/pkl-pantry/pkl.toml").unwrap();
        let catalog = pkl_catalog(&package, releases);
        let versions: Vec<_> = catalog
            .versions
            .iter()
            .map(|v| (v.version.as_str(), v.prerelease))
            .collect();
        assert_eq!(versions, [("1.0.3", false), ("1.1.0-rc.1", true)]);
    }
}
