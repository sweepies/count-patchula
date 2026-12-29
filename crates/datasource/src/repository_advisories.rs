//! The advisories a GitHub repository publishes on itself. Many never reach
//! GitHub's reviewed database, and so not OSV.dev either: a project that
//! ships only a container image has no package the database could file them
//! under.
use crate::{Client, FetchedAt, Result};
use patchula_cache::State;
use patchula_words::{LookupErrorKind, Severity};
use serde::{Deserialize, Deserializer, Serialize};

/// The ecosystem a query about a repository's own advisories is made under,
/// beside OSV's names.
pub const REPOSITORY_ECOSYSTEM: &str = "GitHub repository";

/// One published advisory, as its maintainers wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryAdvisory {
    #[serde(rename = "ghsa_id")]
    pub id: String,
    #[serde(rename = "cve_id")]
    pub cve: Option<String>,
    #[serde(default, rename = "updated_at", deserialize_with = "or_default")]
    pub modified: String,
    #[serde(default, deserialize_with = "or_default")]
    pub summary: String,
    #[serde(default, deserialize_with = "patchula_words::severity")]
    pub severity: Option<Severity>,
    #[serde(default, deserialize_with = "or_default")]
    pub vulnerabilities: Vec<RepositoryVulnerability>,
}
/// The affected package as the publisher identified it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Product {
    #[serde(default, deserialize_with = "or_default")]
    pub ecosystem: String,
    #[serde(default, deserialize_with = "or_default")]
    pub name: String,
}
/// One product with its hand-written affected and patched versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryVulnerability {
    #[serde(default, deserialize_with = "or_default")]
    pub package: Product,
    #[serde(
        default,
        rename = "vulnerable_version_range",
        deserialize_with = "or_default"
    )]
    pub affected: String,
    #[serde(default, rename = "patched_versions", deserialize_with = "or_default")]
    pub patched: String,
}
fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    value: D,
) -> std::result::Result<T, D::Error> {
    Ok(Option::deserialize(value)?.unwrap_or_default())
}

/// A repository's published advisories, and when GitHub answered, in Unix
/// milliseconds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepositoryAdvisories {
    pub fetched_at: i64,
    pub advisories: Vec<RepositoryAdvisory>,
}
impl RepositoryAdvisories {
    /// Every advisory's ID and modification time, as OSV's listings hold
    /// them: what a watch row hashes.
    pub fn listing(&self) -> Vec<(String, String)> {
        self.advisories
            .iter()
            .map(|a| (a.id.clone(), a.modified.clone()))
            .collect()
    }
}
#[derive(Serialize)]
pub struct RepositoryScope {
    repository: String,
    credential_scope: String,
}
impl FetchedAt for RepositoryAdvisories {
    fn fetched_at(&self) -> i64 {
        self.fetched_at
    }
}
impl State for RepositoryAdvisories {
    const NAMESPACE: &'static str = "repository-advisories";
    const VERSION: u32 = 2;
    type Scope = RepositoryScope;
}

impl Client {
    /// The GitHub repository (`owner/repo`) an image says it is built from,
    /// read at `pinned`, whose config never changes, or at the digest `tag`
    /// has now when nothing is pinned or the registry has pruned the pin.
    /// Registries don't count the digest read as a pull. A chart has none:
    /// its versions aren't its application's.
    pub async fn image_repository(
        &self,
        package: &str,
        tag: &str,
        pinned: Option<&str>,
    ) -> Result<Option<String>> {
        let read = match pinned {
            Some(pinned) => match self.image_source(package, pinned).await {
                Err(error) if error.kind() == LookupErrorKind::NotFound => None,
                read => Some(read?),
            },
            None => None,
        };
        let source = match read {
            Some(source) => source,
            None => {
                let digest = self.registry_digest(package, tag).await?;
                self.image_source(package, &digest).await?
            }
        };
        Ok(source
            .filter(|source| !source.chart_sources)
            .and_then(|source| source.github))
    }

    /// The advisories `repository` (`owner/repo`) publishes, reused inside
    /// the advisory freshness window unless this client revalidates. They
    /// are kept per credential, as every GitHub read is. A repository this
    /// run cannot see has none.
    pub async fn repository_advisories(&self, repository: &str) -> Result<RepositoryAdvisories> {
        crate::github::repository(repository)?;
        let scope = RepositoryScope {
            repository: repository.to_owned(),
            credential_scope: self.github.credential_scope().to_owned(),
        };
        if let Some(saved) = self
            .fresh_state_within::<RepositoryAdvisories>(&scope, self.http.advisory_freshness())
            .await?
        {
            return Ok(saved);
        }
        let path = format!("repos/{repository}/security-advisories?per_page=100&state=published");
        let mut advisories: Vec<RepositoryAdvisory> =
            match self.github.rest_pages(&path, |_| false).await {
                Err(patchula_github::Error::Status(404)) => Vec::new(),
                read => read?,
            };
        advisories.sort_by(|a, b| a.id.cmp(&b.id));
        let read = RepositoryAdvisories {
            fetched_at: patchula_cache::clock::unix_ms(),
            advisories,
        };
        self.cache.set_state(&scope, &read).await?;
        Ok(read)
    }
}
