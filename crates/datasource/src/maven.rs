//! Maven repositories: `maven-metadata.xml` lists versions, and each
//! candidate's POM `Last-Modified` dates it for the release-age wait.
use super::*;
use patchula_config::split_package;

/// `group:artifact`, optionally prefixed by `repository-url|`, with the
/// repository it is looked up in by default (`patchula_config::maven_default`).
fn coordinates(package: &str) -> Result<(String, String, String)> {
    let (repository, coordinate) = match split_package(package) {
        Some((repository, coordinate)) => (Some(repository), coordinate),
        None => (None, package),
    };
    let (group, artifact) = coordinate.split_once(':').ok_or(Error::Invalid)?;
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    if !valid(group) || !valid(artifact) || group.split('.').any(|p| p.is_empty() || p == "..") {
        return Err(Error::Invalid);
    }
    let repository = match repository {
        Some(url) if url.starts_with("https://") && !url.contains(['?', '#', ' ']) => {
            url.trim_end_matches('/').to_string()
        }
        Some(_) => return Err(Error::Invalid),
        None => patchula_config::maven_default(coordinate).into(),
    };
    Ok((repository, group.into(), artifact.into()))
}

fn versions(
    body: &mut dyn std::io::Read,
) -> std::result::Result<Vec<u8>, patchula_http::CacheError> {
    let mut text = String::new();
    body.read_to_string(&mut text)
        .map_err(|_| patchula_http::CacheError::Document)?;
    let text = text.as_str();
    let block = text
        .split_once("<versions>")
        .and_then(|(_, rest)| rest.split_once("</versions>"))
        .map_or("", |(block, _)| block);
    let versions: Vec<String> = block
        .split("<version>")
        .skip(1)
        .filter_map(|part| part.split_once("</version>"))
        .map(|(v, _)| v.trim().to_string())
        .filter(|v| !v.is_empty() && !v.to_ascii_uppercase().ends_with("-SNAPSHOT"))
        .collect();
    serde_json::to_vec(&versions).map_err(|_| patchula_http::CacheError::Document)
}
pub(crate) const MAVEN_METADATA: patchula_http::Derived<patchula_http::CacheError> =
    patchula_http::Derived::new("maven-metadata", 6, versions);

/// `url` when the Count can request it as a repository: https, with
/// nothing to expand and no user, query or fragment.
fn requestable(url: &str) -> Option<&str> {
    (url.starts_with("https://")
        && !url.contains(['?', '#', ' ', '$', '{', '(', '@'])
        && patchula_http::url_prefix(url).is_some())
    .then(|| url.trim_end_matches('/'))
}

impl Client {
    /// The versions of `package` from the first of `repositories` whose
    /// `maven-metadata.xml` lists it, tried in order as Maven and Gradle
    /// try them; without a list, from the repository the package names or
    /// its default one. A repository that answers anything but not found
    /// (401, 403, 5xx, a transport error) fails the lookup rather than let
    /// a later one answer, and so does one the Count cannot request.
    pub(crate) async fn maven(
        &self,
        repositories: Option<&[String]>,
        package: &str,
    ) -> Result<Catalog> {
        let (default, group, artifact) = coordinates(package)?;
        let path = format!("{}/{artifact}", group.replace('.', "/"));
        let Some(repositories) = repositories else {
            return self.maven_in(&format!("{default}/{path}"), &artifact).await;
        };
        let mut missing = None;
        for repository in repositories {
            let Some(repository) = requestable(repository) else {
                return Err(Error::Registry(format!(
                    "cannot look up {group}:{artifact} in the repository {repository}, which the Count cannot request"
                )));
            };
            match self
                .maven_in(&format!("{repository}/{path}"), &artifact)
                .await
            {
                Err(Error::Http(patchula_http::CacheError::Status(status @ (404 | 410)))) => {
                    missing = Some(status);
                }
                answer => return answer,
            }
        }
        Err(match missing {
            Some(status) => Error::Http(patchula_http::CacheError::Status(status)),
            None => Error::Registry(format!(
                "no repository the build declares serves {group}:{artifact}"
            )),
        })
    }

    /// The text of the POM of `group:artifact:version` from the first of
    /// `repositories` that has it, tried in order as Maven tries them for
    /// a parent POM; none when every one answers not found. A repository
    /// that answers anything else, or that the Count cannot request, fails
    /// the fetch rather than let a later one answer.
    pub async fn maven_pom(
        &self,
        repositories: &[String],
        group: &str,
        artifact: &str,
        version: &str,
    ) -> Result<Option<String>> {
        let (_, group, artifact) = coordinates(&format!("{group}:{artifact}"))?;
        let plain = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
        };
        if !plain(version) || version.starts_with('.') {
            return Err(Error::Invalid);
        }
        let path = format!(
            "{}/{artifact}/{version}/{artifact}-{version}.pom",
            group.replace('.', "/")
        );
        for repository in repositories {
            let Some(repository) = requestable(repository) else {
                return Err(Error::Registry(format!(
                    "cannot fetch {group}:{artifact}:{version} from the repository {repository}, which the Count cannot request"
                )));
            };
            match self
                .http
                .get(&format!("{repository}/{path}"), "application/xml")
                .await
            {
                Ok(response) => {
                    return String::from_utf8(response.body).map(Some).map_err(|_| {
                        Error::Registry(format!(
                            "the POM of {group}:{artifact}:{version} is not UTF-8"
                        ))
                    });
                }
                Err(patchula_http::CacheError::Status(404 | 410)) => {}
                Err(error) => return Err(Error::Http(error)),
            }
        }
        Ok(None)
    }

    /// The versions `maven-metadata.xml` under `base`, an artifact's folder
    /// in one repository, lists, each candidate dated by its POM.
    async fn maven_in(&self, base: &str, artifact: &str) -> Result<Catalog> {
        let response = self
            .http
            .get_derived(
                &format!("{base}/maven-metadata.xml"),
                "application/xml",
                &MAVEN_METADATA,
            )
            .await?;
        let listed: Vec<String> = serde_json::from_slice(&response.body)?;
        let mut versions: Vec<Version> = listed.into_iter().map(Version::new).collect();
        sort(&mut versions, Ecosystem::Maven);
        // Each candidate version is dated once, by its POM's
        // `Last-Modified`, which Maven Central and the repository managers
        // that stand in for it send, and the answer kept: a new release on
        // an older line is dated like a new major. A POM without the header
        // leaves its version undated. A version without a POM is not
        // resolvable and is dropped; a failed request — a 429 the retries
        // did not clear included — leaves the version unchecked, which
        // policy holds. The POM is read the way the metadata was, through
        // an operator mirror when one stands in, and the answer is kept
        // under the entry that gave it and the repository it came from.
        let scope = dates::DatesScope {
            source: Source::Maven,
            package: base.to_owned(),
            credential: self
                .http
                .plain_credential(&format!("{base}/"))
                .map(|entry| entry.scope().to_owned()),
        };
        self.date_versions(&scope, &mut versions, |version| {
            let url = format!("{base}/{version}/{artifact}-{version}.pom");
            async move {
                match self
                    .http
                    .uncached(reqwest::Method::HEAD, &url, "application/xml")
                    .await
                {
                    Ok(response) => Some(dates::Dated::At(
                        response
                            .headers
                            .get("last-modified")
                            .and_then(|modified| modified.to_str().ok())
                            .and_then(|modified| {
                                chrono::DateTime::parse_from_rfc2822(modified).ok()
                            })
                            .map(|t| {
                                t.to_utc()
                                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                            }),
                    )),
                    Err(patchula_http::CacheError::Status(404 | 410)) => {
                        Some(dates::Dated::Missing)
                    }
                    Err(_) => None,
                }
            }
        })
        .await?;
        Ok(Catalog {
            versions,
            dist_tags: BTreeMap::new(),
        })
    }
}
