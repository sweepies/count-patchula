//! NuGet v3 feeds: the flat container lists versions; the registration
//! pages date them and mark unlisted (yanked) and deprecated releases. A
//! page is read when it may hold a version the lookup's candidates name.
//! nuget.org's resources are known; any other feed names its own in its
//! service index, and one without registrations lists undated versions.
use super::*;
use futures_util::{StreamExt, stream};

/// Registration pages read at once.
const PAGE_FAN_OUT: usize = 4;

#[derive(Serialize, Deserialize)]
struct Entry {
    version: String,
    published: Option<String>,
    listed: bool,
    deprecated: bool,
}

fn listing(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    #[derive(Deserialize)]
    struct Index {
        versions: Vec<String>,
    }
    let index: Index = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    serde_json::to_vec(&index.versions).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const NUGET_FLAT: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("nuget-flat", 8, listing);

/// A registration leaf: one version's catalog entry. Only the fields the
/// catalog keeps are read.
#[derive(Deserialize)]
struct Leaf {
    #[serde(rename = "catalogEntry")]
    entry: Option<CatalogEntry>,
}
#[derive(Deserialize)]
struct CatalogEntry {
    version: Option<String>,
    published: Option<String>,
    listed: Option<bool>,
    /// Present and not null on a deprecated version; its contents are not
    /// read.
    #[serde(default)]
    deprecation: Option<serde::de::IgnoredAny>,
}
fn entries(items: Vec<Leaf>) -> Vec<Entry> {
    items
        .into_iter()
        .filter_map(|item| {
            let entry = item.entry?;
            Some(Entry {
                version: entry.version?,
                // Unlisted packages report a 1900 publication date.
                published: entry.published.filter(|p| !p.starts_with("1900-")),
                listed: entry.listed.unwrap_or(true),
                deprecated: entry.deprecation.is_some(),
            })
        })
        .collect()
}
/// A registration page as the index describes it: its entries inline, or a
/// link, with the range of versions it holds.
#[derive(Serialize, Deserialize)]
struct Page {
    #[serde(default)]
    entries: Vec<Entry>,
    page: Option<String>,
    lower: Option<String>,
    upper: Option<String>,
}
/// The registration index: every page, its entries inline or as a link,
/// with its version bounds.
fn registration(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    #[derive(Deserialize)]
    struct Index {
        items: Vec<IndexPage>,
    }
    #[derive(Deserialize)]
    struct IndexPage {
        #[serde(rename = "@id")]
        id: Option<String>,
        lower: Option<String>,
        upper: Option<String>,
        items: Option<Vec<Leaf>>,
    }
    let index: Index = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let pages: Vec<Page> = index
        .items
        .into_iter()
        .map(|page| match page.items {
            Some(items) => Page {
                entries: entries(items),
                page: None,
                lower: page.lower,
                upper: page.upper,
            },
            None => Page {
                entries: Vec::new(),
                page: page.id,
                lower: page.lower,
                upper: page.upper,
            },
        })
        .collect();
    serde_json::to_vec(&pages).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const NUGET_REGISTRATION: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("nuget-registration", 8, registration);
fn page(body: &mut dyn std::io::Read) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    #[derive(Deserialize)]
    struct Linked {
        #[serde(default)]
        items: Vec<Leaf>,
    }
    let page: Linked = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    serde_json::to_vec(&entries(page.items)).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const NUGET_REGISTRATION_PAGE: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("nuget-registration-page", 8, page);

/// The resources of a feed's service index the Count reads: the flat
/// container's base, and the registrations' base when the feed has one.
#[derive(Serialize, Deserialize)]
struct Resources {
    flat: String,
    registrations: Option<String>,
}
fn service_index(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    #[derive(Deserialize)]
    struct Index {
        resources: Vec<Resource>,
    }
    #[derive(Deserialize)]
    struct Resource {
        #[serde(rename = "@id")]
        id: String,
        #[serde(rename = "@type")]
        kind: String,
    }
    let index: Index = patchula_http::conditional::json_document(body)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let find = |kinds: &[&str]| {
        kinds.iter().find_map(|kind| {
            index
                .resources
                .iter()
                .find(|resource| resource.kind == *kind)
                .map(|resource| resource.id.clone())
        })
    };
    // NuGet's client prefers the SemVer 2.0.0 registrations, which list
    // every version.
    let resources = Resources {
        flat: find(&["PackageBaseAddress/3.0.0"]).ok_or(patchula_http::CacheError::Document)?,
        registrations: find(&[
            "RegistrationsBaseUrl/3.6.0",
            "RegistrationsBaseUrl/Versioned",
            "RegistrationsBaseUrl/3.4.0",
            "RegistrationsBaseUrl/3.0.0-rc",
            "RegistrationsBaseUrl/3.0.0-beta",
            "RegistrationsBaseUrl",
        ]),
    };
    serde_json::to_vec(&resources).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const NUGET_SERVICE_INDEX: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("nuget-service-index", 4, service_index);

/// nuget.org's service index, which the public lookup does not read: its
/// resources are known.
const NUGET_ORG_INDEX: &str = "https://api.nuget.org/v3/index.json";

/// The origin of `url` (scheme, host and port), which a registration page
/// must share with the registrations it is linked from.
fn origin(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    Some(url.origin().ascii_serialization())
}

/// How a version is matched between the flat container and the
/// registration: case-insensitive and without build metadata, which the
/// flat container leaves out.
fn identity(version: &str) -> String {
    version
        .split_once('+')
        .map_or(version, |(version, _)| version)
        .to_ascii_lowercase()
}

impl Client {
    pub(crate) async fn nuget(&self, package: &str) -> Result<Catalog> {
        self.nuget_catalog(
            "https://api.nuget.org/v3-flatcontainer/",
            Some("https://api.nuget.org/v3/registration5-gz-semver2/"),
            package,
        )
        .await
    }
    /// A package's versions from the feeds `feeds` records: one v3 feed's
    /// service index, or a `merged: ` list of them, every version any of
    /// them lists, as NuGet's restore takes a version from any source that
    /// has it. A feed that fails fails the lookup.
    pub(crate) async fn nuget_feeds(&self, feeds: &str, package: &str) -> Result<Catalog> {
        let entries = merged_entries(feeds);
        if !entries.iter().all(|feed| requestable(feed)) {
            return Err(unreachable_registry(package, feeds));
        }
        let mut versions: Vec<Version> = Vec::new();
        let mut missing = None;
        let mut found = false;
        for feed in entries {
            let catalog = if feed.eq_ignore_ascii_case(NUGET_ORG_INDEX) {
                self.nuget(package).await
            } else {
                self.nuget_feed(feed, package).await
            };
            match catalog {
                Ok(catalog) => {
                    found = true;
                    for version in catalog.versions {
                        let same = identity(&version.version);
                        if !versions.iter().any(|v| identity(&v.version) == same) {
                            versions.push(version);
                        }
                    }
                }
                Err(error) if not_there(&error) => {
                    missing.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        if !found {
            return Err(missing.unwrap_or(Error::Invalid));
        }
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        catalog.sort(Ecosystem::Nuget);
        Ok(catalog)
    }
    /// A package's versions from the v3 feed whose service index is `index`.
    async fn nuget_feed(&self, index: &str, package: &str) -> Result<Catalog> {
        let resources: Resources = serde_json::from_slice(
            &self
                .http
                .get_derived(index, "application/json", &NUGET_SERVICE_INDEX)
                .await?
                .body,
        )?;
        let https = |url: &String| patchula_http::url_prefix(url).is_some();
        if !https(&resources.flat) || !resources.registrations.as_ref().is_none_or(https) {
            return Err(Error::Registry(format!(
                "the NuGet feed {index} names a resource that is not an https URL"
            )));
        }
        self.nuget_catalog(&resources.flat, resources.registrations.as_deref(), package)
            .await
    }
    /// A package's versions from the flat container at `flat`, dated and
    /// flagged from the registrations at `registrations` when the feed has
    /// them. Both are base URLs the package's lowercased ID follows.
    async fn nuget_catalog(
        &self,
        flat: &str,
        registrations: Option<&str>,
        package: &str,
    ) -> Result<Catalog> {
        if !package
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(Error::Invalid);
        }
        let id = package.to_ascii_lowercase();
        let base = |url: &str| format!("{}/{id}/index.json", url.trim_end_matches('/'));
        let response = self
            .http
            .get_derived(&base(flat), "application/json", &NUGET_FLAT)
            .await?;
        let listed: Vec<String> = serde_json::from_slice(&response.body)?;
        let Some(registrations) = registrations else {
            let versions: Vec<Version> = listed.into_iter().map(Version::new).collect();
            let mut catalog = Catalog {
                versions,
                dist_tags: BTreeMap::new(),
                ..Default::default()
            };
            catalog.sort(Ecosystem::Nuget);
            return Ok(catalog);
        };
        let pages: Vec<Page> = serde_json::from_slice(
            &self
                .http
                .get_derived(
                    &base(registrations),
                    "application/json",
                    &NUGET_REGISTRATION,
                )
                .await?
                .body,
        )?;
        let home = origin(registrations).ok_or(Error::Invalid)?;
        // A page holds 64 versions counted from the oldest, so an older
        // line's new patch release, or an unlisted one, can sit on any of
        // them. A linked page is read unless its upper bound is at or below
        // the candidates' floor, so it holds no candidate; its versions are
        // listed unchecked. A page without bounds is always read. A page
        // that fails fails the lookup rather than leave its versions looking
        // listed.
        let wanted = self.candidates.wanted();
        let pages: Vec<Result<Vec<Entry>>> = stream::iter(pages)
            .filter(|page| {
                let read = page.page.is_none()
                    || page
                        .upper
                        .as_deref()
                        .is_none_or(|upper| wanted.reaches_above(upper));
                std::future::ready(read)
            })
            .map(|page| {
                let home = &home;
                async move {
                    let Some(url) = page.page else {
                        return Ok(page.entries);
                    };
                    // A page lives with the registrations that link it.
                    if origin(&url).as_deref() != Some(home.as_str()) {
                        return Err(Error::Invalid);
                    }
                    Ok(serde_json::from_slice::<Vec<Entry>>(
                        &self
                            .http
                            .get_derived(&url, "application/json", &NUGET_REGISTRATION_PAGE)
                            .await?
                            .body,
                    )?)
                }
            })
            .buffered(PAGE_FAN_OUT)
            .collect()
            .await;
        let mut metadata = Vec::new();
        for page in pages {
            metadata.extend(page?);
        }
        let known: BTreeMap<String, Entry> = metadata
            .into_iter()
            .map(|e| (identity(&e.version), e))
            .collect();
        let versions: Vec<Version> = listed
            .into_iter()
            .map(|version| {
                // A version the registration does not describe yet (it
                // trails the flat container) is unchecked, which policy holds.
                match known.get(&identity(&version)) {
                    Some(entry) => Version {
                        deprecated: entry.deprecated,
                        yanked: !entry.listed,
                        ..Version::new(version)
                    }
                    .dated(entry.published.as_deref()),
                    None => Version::unchecked(version),
                }
            })
            .collect();
        let mut catalog = Catalog {
            versions,
            dist_tags: BTreeMap::new(),
            ..Default::default()
        };
        catalog.sort(Ecosystem::Nuget);
        Ok(catalog)
    }
}
