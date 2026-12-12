//! rubygems.org: published versions with their dates. Yanked versions are not
//! listed; platform-specific builds of one version collapse into it.
//!
//! Any other gem source is read through the compact index Bundler reads
//! (`info/<gem>`), which gem servers such as Gemstash, Artifactory and
//! Gemfury serve too. It lists each published version, dated where the
//! server records when it was pushed.
use super::*;

/// The versions a compact index `info/<gem>` file lists: one line per build
/// after the `---` line, `version[-platform] dependencies|requirements`,
/// where the requirements may date the build (`created_at:`). A version's
/// date is its plain build's, else its first build's.
fn info(body: &mut dyn std::io::Read) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    let mut text = String::new();
    body.read_to_string(&mut text)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Err(patchula_http::CacheError::Document);
    }
    let mut versions = Vec::<Version>::new();
    for line in lines {
        let build = line.split(' ').next().unwrap_or_default();
        // A RubyGems version has no `-`; what follows one is the platform.
        let (version, platform) = match build.split_once('-') {
            Some((version, platform)) => (version, Some(platform)),
            None => (build, None),
        };
        if version.is_empty() {
            return Err(patchula_http::CacheError::Document);
        }
        let created = line.split_once('|').and_then(|(_, requirements)| {
            requirements
                .split(',')
                .find_map(|r| r.strip_prefix("created_at:"))
        });
        match versions.iter_mut().find(|v| &*v.version == version) {
            // The plain build's date replaces a platform build's.
            Some(seen) if platform.is_none() => {
                *seen = Version::new(version.to_owned()).dated(created);
            }
            Some(_) => {}
            None => versions.push(Version::new(version.to_owned()).dated(created)),
        }
    }
    serde_json::to_vec(&versions).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const RUBYGEMS_INFO: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("rubygems-info", 5, info);

fn versions(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    /// One published build; other fields are skipped.
    #[derive(Deserialize)]
    struct Build {
        number: Option<String>,
        platform: Option<String>,
        created_at: Option<String>,
    }
    let builds: Vec<Build> = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let mut seen = BTreeMap::<String, Version>::new();
    for build in builds {
        let Some(number) = build.number else {
            continue;
        };
        let ruby = build.platform.as_deref() == Some("ruby");
        // Prefer the plain `ruby` platform's date for a version.
        if ruby || !seen.contains_key(&number) {
            let version = Version::new(number.clone()).dated(build.created_at.as_deref());
            seen.insert(number, version);
        }
    }
    serde_json::to_vec(&seen.into_values().collect::<Vec<_>>())
        .map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const RUBYGEMS_VERSIONS: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("rubygems-versions", 9, versions);

impl Client {
    pub(crate) async fn rubygems(&self, package: &str) -> Result<Catalog> {
        gem_name(package)?;
        let response = self
            .http
            .get_derived(
                &format!("https://rubygems.org/api/v1/versions/{package}.json"),
                "application/json",
                &RUBYGEMS_VERSIONS,
            )
            .await?;
        let versions: Vec<Version> = serde_json::from_slice(&response.body)?;
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        catalog.sort(Ecosystem::Rubygems);
        Ok(catalog)
    }
    /// A gem's versions from the gem source `source`, an https URL, read
    /// through its compact index as Bundler reads it.
    pub(crate) async fn rubygems_source(&self, source: &str, package: &str) -> Result<Catalog> {
        gem_name(package)?;
        let response = self
            .http
            .get_derived(
                &format!("{}/info/{package}", source.trim_end_matches('/')),
                "text/plain",
                &RUBYGEMS_INFO,
            )
            .await?;
        let versions: Vec<Version> = serde_json::from_slice(&response.body)?;
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        catalog.sort(Ecosystem::Rubygems);
        Ok(catalog)
    }
}

/// A gem name, which stays in its place in a URL path.
fn gem_name(package: &str) -> Result<()> {
    let plain = package
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    if !plain || package.is_empty() || package.starts_with('.') {
        return Err(Error::Invalid);
    }
    Ok(())
}
