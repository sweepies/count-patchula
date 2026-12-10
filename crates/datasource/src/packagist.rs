//! Composer repositories. Packagist's `p2/<vendor>/<package>.json` lists
//! tagged (non-dev) releases with their release times, and so does the
//! `metadata-url` of any repository that speaks Composer 2's protocol. A
//! repository without one lists its packages in its root `packages.json`
//! and the files it includes.
use super::*;
use std::collections::BTreeSet;

/// The releases of each package a Composer 2 metadata document lists, by
/// its key in the document, expanded as Composer expands a `composer/2.0`
/// minified list: each entry carries over the fields of the one before
/// unless it sets or `__unset`s them.
fn versions(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    /// The document's packages' releases; other fields are skipped.
    #[derive(Deserialize)]
    struct Document {
        #[serde(default)]
        packages: BTreeMap<String, Vec<BTreeMap<String, Value>>>,
        minified: Option<String>,
    }
    let document: Document = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let minified = document.minified.as_deref() == Some("composer/2.0");
    let mut listed = Listed::new();
    for (name, entries) in document.packages {
        let mut carried = BTreeMap::<String, Value>::new();
        let mut versions = Vec::new();
        for entry in entries {
            if !minified {
                carried.clear();
            }
            for (key, value) in entry {
                if value.as_str() == Some("__unset") {
                    carried.remove(&key);
                } else {
                    carried.insert(key, value);
                }
            }
            if let Some(version) = release(&carried) {
                versions.push(version);
            }
        }
        listed.insert(name, versions);
    }
    serde_json::to_vec(&listed).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const PACKAGIST_P2: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("packagist-p2", 9, versions);

/// One package version's metadata as a release: its version and time, and
/// none for a branch (`dev-…` or `….x-dev`), which no tag pins.
fn release(fields: &BTreeMap<String, Value>) -> Option<Version> {
    let version = fields.get("version")?.as_str()?;
    if version.starts_with("dev-") || version.ends_with("-dev") {
        return None;
    }
    Some(Version::new(version.to_owned()).dated(fields.get("time").and_then(Value::as_str)))
}

/// Packages a document lists in full, by lowercased name: Composer 1's
/// `packages` map of versions, or a list of versions per package.
type Listed = BTreeMap<String, Vec<Version>>;

fn listed(packages: Option<Value>) -> std::result::Result<Listed, patchula_http::CacheError> {
    let mut out = Listed::new();
    let Some(packages) = packages else {
        return Ok(out);
    };
    // Packagist's own root lists `"packages": []`.
    if packages.as_array().is_some_and(Vec::is_empty) {
        return Ok(out);
    }
    let packages: BTreeMap<String, Value> =
        serde_json::from_value(packages).map_err(|_| patchula_http::CacheError::Document)?;
    for (name, versions) in packages {
        let entries: Vec<BTreeMap<String, Value>> = match versions {
            Value::Object(by_version) => by_version
                .into_values()
                .map(serde_json::from_value)
                .collect::<std::result::Result<_, _>>(),
            other => serde_json::from_value(other),
        }
        .map_err(|_| patchula_http::CacheError::Document)?;
        out.entry(name.to_ascii_lowercase())
            .or_default()
            .extend(entries.iter().filter_map(release));
    }
    Ok(out)
}

/// What a Composer repository's root `packages.json` says about finding a
/// package in it.
#[derive(Serialize, Deserialize)]
struct Root {
    /// Composer 2's per-package metadata URL, with `%package%` in it.
    metadata_url: Option<String>,
    /// The packages a Composer 2 repository says it has, when it says so:
    /// names, and patterns with `*`.
    available: Option<Vec<String>>,
    patterns: Option<Vec<String>>,
    /// Packages listed in the root itself.
    inline: Listed,
    /// Files whose packages Composer 1's protocol reads in full.
    includes: Vec<String>,
    /// Whether it uses Composer 1's lazy provider protocol.
    providers: bool,
}
fn root(body: &mut dyn std::io::Read) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    #[derive(Deserialize)]
    struct Document {
        #[serde(rename = "metadata-url")]
        metadata_url: Option<String>,
        #[serde(rename = "available-packages")]
        available: Option<Vec<String>>,
        #[serde(rename = "available-package-patterns")]
        patterns: Option<Vec<String>>,
        packages: Option<Value>,
        // Composer skips a null `includes`.
        includes: Option<Keys>,
        #[serde(rename = "providers-url")]
        providers_url: Option<Value>,
        #[serde(rename = "provider-includes")]
        provider_includes: Option<Value>,
        #[serde(rename = "providers-lazy-url")]
        providers_lazy_url: Option<Value>,
    }
    let doc: Document = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let root = Root {
        providers: doc.providers_url.is_some()
            || doc.provider_includes.is_some()
            || doc.providers_lazy_url.is_some(),
        metadata_url: doc.metadata_url,
        available: doc.available,
        patterns: doc.patterns,
        inline: listed(doc.packages)?,
        includes: doc.includes.map(|keys| keys.0).unwrap_or_default(),
    };
    serde_json::to_vec(&root).map_err(|_| patchula_http::CacheError::Document)
}
/// The keys of a JSON object in the document's order, each once, as
/// Composer walks `includes`; a list's keys are its indexes. Anything else
/// makes Composer fail.
struct Keys(Vec<String>);
impl<'de> Deserialize<'de> for Keys {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = Keys;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Keys, A::Error> {
                let mut keys: Vec<String> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    map.next_value::<serde::de::IgnoredAny>()?;
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                Ok(Keys(keys))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Keys, A::Error> {
                let mut keys = Vec::new();
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    keys.push(keys.len().to_string());
                }
                Ok(Keys(keys))
            }
        }
        deserializer.deserialize_any(Visit)
    }
}
pub(crate) const COMPOSER_ROOT: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("composer-root", 5, root);

/// What an included file lists: the packages it lists in full, and the
/// files it includes in turn, which Composer reads from the same base.
#[derive(Serialize, Deserialize)]
struct Included {
    listed: Listed,
    includes: Vec<String>,
}
fn include(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    #[derive(Deserialize)]
    struct Document {
        packages: Option<Value>,
        includes: Option<Keys>,
    }
    let doc: Document = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let included = Included {
        listed: listed(doc.packages)?,
        includes: doc.includes.map(|keys| keys.0).unwrap_or_default(),
    };
    serde_json::to_vec(&included).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const COMPOSER_INCLUDE: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("composer-include", 5, include);

/// Whether `url` names Packagist's repository.
fn packagist_url(url: &str) -> bool {
    matches!(
        url.trim_end_matches('/').to_ascii_lowercase().as_str(),
        "https://repo.packagist.org" | "https://packagist.org"
    )
}

impl Client {
    pub(crate) async fn packagist(&self, package: &str) -> Result<Catalog> {
        let versions = self.packagist_listed(package).await?.unwrap_or_default();
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        catalog.sort(Ecosystem::Composer);
        Ok(catalog)
    }
    /// A package's releases on Packagist: none when its metadata document
    /// does not list it.
    async fn packagist_listed(&self, package: &str) -> Result<Option<Vec<Version>>> {
        let (vendor, name) = composer_name(package)?;
        self.composer_metadata(
            &format!("https://repo.packagist.org/p2/{vendor}/{name}.json"),
            &format!("{vendor}/{name}"),
        )
        .await
    }
    /// The releases the Composer 2 metadata document at `url` lists for
    /// `full`, a lowercased name: none when the document has no entry under
    /// that key, as Composer reads only the entry it asked for.
    async fn composer_metadata(&self, url: &str, full: &str) -> Result<Option<Vec<Version>>> {
        let response = self
            .http
            .get_derived(url, "application/json", &PACKAGIST_P2)
            .await?;
        let mut listed: Listed = serde_json::from_slice(&response.body)?;
        Ok(listed.remove(full))
    }
    /// A package's versions from the Composer repositories `repositories`
    /// records: one repository's URL, or a `composer: ` list, asked in turn
    /// as Composer asks them. The first canonical repository that has the
    /// package is the last one asked; a non-canonical one adds its versions
    /// and Composer goes on, an earlier repository's version winning over a
    /// later one's. A repository the Count cannot read, or whose root or
    /// included files cannot be fetched, fails the lookup when Composer
    /// would ask it, as it fails `composer update`.
    pub(crate) async fn composer_repositories(
        &self,
        repositories: &str,
        package: &str,
    ) -> Result<Catalog> {
        composer_name(package)?;
        let entries: Vec<(&str, bool)> = match repositories.strip_prefix(patchula_config::COMPOSER)
        {
            Some(list) => list
                .split(", ")
                .map(
                    |entry| match entry.strip_suffix(patchula_config::NOT_CANONICAL) {
                        Some(url) => (url, false),
                        None => (entry, true),
                    },
                )
                .collect(),
            None => vec![(repositories, true)],
        };
        let mut versions: Vec<Version> = Vec::new();
        let mut found = false;
        let mut missing = None;
        for (entry, canonical) in entries {
            if !requestable(entry) {
                return Err(Error::Registry(format!(
                    "Composer would look for {package} in {entry}, which the Count cannot read"
                )));
            }
            // Packagist is asked only for the package's metadata document,
            // which may be missing; any other repository's missing root or
            // include is an error from `composer_repository`.
            let listed = if packagist_url(entry) {
                match self.packagist_listed(package).await {
                    Err(error) if not_there(&error) => {
                        missing.get_or_insert(error);
                        None
                    }
                    listed => listed?,
                }
            } else {
                self.composer_repository(entry, package).await?
            };
            if let Some(listed) = listed {
                found = true;
                for version in listed {
                    if !versions.iter().any(|v| v.version == version.version) {
                        versions.push(version);
                    }
                }
                if canonical {
                    break;
                }
            }
        }
        if !found {
            return Err(missing.unwrap_or_else(|| {
                Error::Registry(format!(
                    "no Composer repository the project names has {package}"
                ))
            }));
        }
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        catalog.sort(Ecosystem::Composer);
        Ok(catalog)
    }
    /// A package's releases in the Composer repository at `url`, read as
    /// Composer 2 reads it: none when the repository does not have it. A
    /// root or included file that cannot be fetched, even one that is not
    /// there, is an error: Composer stops there.
    async fn composer_repository(&self, url: &str, package: &str) -> Result<Option<Vec<Version>>> {
        let (vendor, name) = composer_name(package)?;
        let full = format!("{vendor}/{name}");
        let url = url.trim_end_matches('/');
        // Composer reads a URL whose path names a `.json` file as the root
        // file itself, and anything else as the folder holding
        // `packages.json`.
        let path = reqwest::Url::parse(url).map_err(|_| Error::Invalid)?;
        let root_url = if path.path().contains(".json") {
            url.to_owned()
        } else {
            format!("{url}/packages.json")
        };
        let base = composer_base(url);
        let refused = |why: &str| {
            Error::Registry(format!(
                "cannot look up {package} in the Composer repository {url}: {why}"
            ))
        };
        // A missing root or include is the repository failing, not the
        // package being absent.
        let unfetched = |file: &str, error: patchula_http::CacheError| match error {
            patchula_http::CacheError::Status(status @ (404 | 410)) => {
                refused(&format!("Composer cannot fetch {file} (HTTP {status})"))
            }
            error => error.into(),
        };
        let root: Root = serde_json::from_slice(
            &self
                .http
                .get_derived(&root_url, "application/json", &COMPOSER_ROOT)
                .await
                .map_err(|error| unfetched(&root_url, error))?
                .body,
        )?;
        // Beside a metadata URL, Composer reads packages the root lists
        // itself by rules the Count does not reproduce.
        let inline = root.inline.get(&full);
        if inline.is_some() && root.metadata_url.is_some() {
            return Err(refused(
                "its root lists the package beside a metadata URL, which the Count does not read",
            ));
        }
        if let Some(metadata) = &root.metadata_url {
            // A repository that lists what it has is asked only for those;
            // Composer ignores an empty list.
            let lists = root.available.as_ref().is_some_and(|l| !l.is_empty())
                || root.patterns.as_ref().is_some_and(|l| !l.is_empty());
            let has = root
                .available
                .iter()
                .flatten()
                .any(|n| n.eq_ignore_ascii_case(&full))
                || root
                    .patterns
                    .iter()
                    .flatten()
                    .any(|p| patchula_config::composer_pattern(p, &full));
            if lists && !has {
                return Ok(None);
            }
            let metadata = metadata.replace("%package%", &full);
            let metadata = match metadata.strip_prefix('/') {
                Some(path) => {
                    let origin = path_origin(url).ok_or(Error::Invalid)?;
                    format!("{origin}/{path}")
                }
                None => metadata,
            };
            if patchula_http::url_prefix(&metadata).is_none() {
                return Err(refused("its metadata URL is not an https URL"));
            }
            // A metadata document that is not there lists no versions.
            return match self.composer_metadata(&metadata, &full).await {
                Err(error) if not_there(&error) => Ok(None),
                listed => listed,
            };
        }
        if root.providers {
            return match inline {
                Some(listed) => Ok(Some(listed.clone())),
                None => Err(refused(
                    "it serves Composer 1's provider protocol, which the Count does not read",
                )),
            };
        }
        // Composer reads the root's own packages and every file it
        // includes, depth first in the order they are listed, an include's
        // own includes from the same base, and takes the package's versions
        // from all of them; a version listed twice is the first one's.
        let mut found = inline.cloned();
        // Files still to read, each with how many includes deep it is; the
        // files that include the one being read; and the files read so far.
        let mut pending: Vec<(usize, String)> = root
            .includes
            .iter()
            .rev()
            .map(|name| (0, name.clone()))
            .collect();
        let mut path: Vec<String> = Vec::new();
        let mut read = BTreeSet::new();
        while let Some((depth, name)) = pending.pop() {
            path.truncate(depth);
            if path.contains(&name) {
                return Err(refused(
                    "its included files include each other, which Composer reads without end",
                ));
            }
            // A file read once adds nothing when another includes it again.
            if !read.insert(name.clone()) {
                continue;
            }
            let include = include_url(&base, &name);
            if patchula_http::url_prefix(&include).is_none() {
                return Err(refused("it includes a file that is not at an https URL"));
            }
            let included: Included = serde_json::from_slice(
                &self
                    .http
                    .get_derived(&include, "application/json", &COMPOSER_INCLUDE)
                    .await
                    .map_err(|error| unfetched(&include, error))?
                    .body,
            )?;
            if let Some(listed) = included.listed.get(&full) {
                let versions = found.get_or_insert_with(Vec::new);
                for version in listed {
                    if !versions.iter().any(|v| v.version == version.version) {
                        versions.push(version.clone());
                    }
                }
            }
            path.push(name);
            pending.extend(included.includes.into_iter().rev().map(|n| (depth + 1, n)));
        }
        Ok(found)
    }
}

/// The base a Composer repository's includes are relative to: its URL
/// without a trailing `/<file>.json`, as Composer's `baseUrl`.
fn composer_base(url: &str) -> String {
    let base = match url.rsplit_once('/') {
        Some((base, file))
            if file.len() > ".json".len() && file.ends_with(".json") && !file.contains('\\') =>
        {
            base
        }
        _ => url,
    };
    base.trim_end_matches('/').to_owned()
}

/// Where Composer fetches an included file: always the base, a `/`, and
/// the name as the repository writes it, even a name that starts with `/`
/// or is a URL of its own. Composer escapes the first `$`, which Satis puts
/// in its file names.
fn include_url(base: &str, name: &str) -> String {
    format!("{base}/{}", name.replacen('$', "%24", 1))
}

/// `scheme://host[:port]` of `url`, which a metadata URL starting with `/`
/// is relative to.
fn path_origin(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    Some(url.origin().ascii_serialization())
}

/// A Composer package name, `vendor/name`, lowercased, each part safe in a
/// URL path.
fn composer_name(package: &str) -> Result<(String, String)> {
    let (vendor, name) = package.split_once('/').ok_or(Error::Invalid)?;
    let valid = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    if !valid(vendor) || !valid(name) {
        return Err(Error::Invalid);
    }
    Ok((vendor.to_ascii_lowercase(), name.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    /// The releases `versions` derives for `name` from `body`.
    fn derived(body: &[u8], name: &str) -> Vec<super::Version> {
        let mut listed: super::Listed =
            serde_json::from_slice(&super::versions(&mut &body[..]).unwrap()).unwrap();
        listed.remove(name).unwrap_or_default()
    }

    #[test]
    fn p2_releases_keep_versions_and_times() {
        let body = br#"{"packages":{"monolog/monolog":[{"name":"monolog/monolog","version":"3.7.0","version_normalized":"3.7.0.0","time":"2024-06-28T09:40:51+00:00"},{"version":"3.6.0","time":"2024-04-12T21:02:21+00:00"}]},"minified":"composer/2.0"}"#;
        let versions = derived(body, "monolog/monolog");
        assert_eq!(versions.len(), 2);
        assert_eq!(&*versions[0].version, "3.7.0");
        assert_eq!(
            versions[1].published_at,
            crate::Published::parse("2024-04-12T21:02:21+00:00")
        );
    }

    /// A minified entry keeps the fields of the one before it unless it
    /// unsets them; an unminified list carries nothing over, and nothing
    /// carries over from one package's list to the next.
    #[test]
    fn minified_entries_carry_fields_over() {
        let body = br#"{"packages":{"acme/a":[{"version":"2.0.0","time":"2026-02-01T00:00:00+00:00"},{"version":"1.0.0"},{"version":"0.9.0","time":"__unset"}],"acme/b":[{"version":"1.0.0"}]},"minified":"composer/2.0"}"#;
        let times: Vec<_> = derived(body, "acme/a")
            .into_iter()
            .map(|v| v.published_at)
            .collect();
        let feb = crate::Published::parse("2026-02-01T00:00:00+00:00");
        assert_eq!(times, [feb, feb, None]);
        assert_eq!(derived(body, "acme/b")[0].published_at, None);
        let body = br#"{"packages":{"acme/a":[{"version":"2.0.0","time":"2026-02-01T00:00:00+00:00"},{"version":"1.0.0"}]}}"#;
        assert_eq!(derived(body, "acme/a")[1].published_at, None);
    }
}
