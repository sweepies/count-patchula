//! Flake inputs as nix resolves them: the revision a reference points at now
//! and when that commit was made. GitHub answers both for its repositories
//! and NixOS's channel server for its channels; `nix flake prefetch` reports
//! them for every other input, but downloads and unpacks its source tree to
//! do so.
use super::*;
use reqwest::Url;
use std::{future::Future, pin::Pin, sync::Arc};

/// Runs `nix flake prefetch --json` for one flake reference and returns its
/// output. The lockfile runner implements it with the Count's pinned nix and
/// private store; `token` is for github.com only.
pub trait Flakes: Send + Sync {
    fn prefetch<'a>(
        &'a self,
        reference: &'a str,
        token: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Vec<u8>, String>> + Send + 'a>>;
}

#[derive(Serialize)]
struct PrefetchScope {
    reference: String,
    credential_scope: String,
}
#[derive(Serialize, Deserialize)]
struct Resolved {
    fetched_at: i64,
    revision: String,
    last_modified: Option<i64>,
}
impl FetchedAt for Resolved {
    fn fetched_at(&self) -> i64 {
        self.fetched_at
    }
}
impl State for Resolved {
    const NAMESPACE: &'static str = "nix-prefetch";
    const VERSION: u32 = 1;
    type Scope = PrefetchScope;
}

impl Client {
    /// Where nix runs. Without it (an in-memory cache has no tool store) only
    /// github.com's flake inputs can be looked up.
    pub fn with_nix(mut self, flakes: Arc<dyn Flakes>) -> Self {
        self.nix = Some(flakes);
        self
    }
    /// One version: the revision the reference resolves to, or the NAR hash
    /// of an input without one, dated by its `lastModified`.
    pub(super) async fn nix(&self, reference: &str) -> Result<Catalog> {
        let scope = PrefetchScope {
            reference: reference.into(),
            credential_scope: self.github.credential_scope().into(),
        };
        let now = patchula_cache::clock::unix_ms();
        let resolved = match self.fresh_state::<Resolved>(&scope).await? {
            Some(saved) => saved,
            None => {
                let resolved = match github_input(reference) {
                    Some((repository, commit)) => {
                        let (revision, committed) = self.commit(repository, commit).await?;
                        Resolved {
                            fetched_at: now,
                            revision,
                            last_modified: committed.map(|at| at.at().timestamp()),
                        }
                    }
                    None => match self.channel(reference, now).await {
                        Some(resolved) => resolved,
                        None => self.prefetched(reference, now).await?,
                    },
                };
                self.cache.set_state(&scope, &resolved).await?;
                resolved
            }
        };
        Ok(Catalog {
            versions: vec![Version {
                published_at: resolved
                    .last_modified
                    .and_then(|t| chrono::DateTime::<chrono::Utc>::from_timestamp(t, 0))
                    .and_then(Published::from_datetime),
                digest: Some(resolved.revision.clone().into_boxed_str()),
                ..Version::new(resolved.revision)
            }],
            dist_tags: BTreeMap::new(),
            ..Default::default()
        })
    }

    /// The revision of a NixOS channel's tarball, which the channel server
    /// names with its date on the redirect to the release: nix locks what
    /// such a `Link` says (its "lockable HTTP tarball protocol"). `None` when
    /// it doesn't say both, for nix to find out.
    async fn channel(&self, reference: &str, fetched_at: i64) -> Option<Resolved> {
        let url = reference.strip_prefix("tarball+")?;
        if !url.starts_with(CHANNELS) {
            return None;
        }
        let response = self.http.head_unfollowed(url).await.ok()?;
        let (revision, last_modified) = response
            .headers
            .get_all("link")
            .iter()
            .filter_map(|link| link.to_str().ok())
            .find_map(immutable_link)?;
        Some(Resolved {
            fetched_at,
            revision,
            last_modified: Some(last_modified),
        })
    }

    async fn prefetched(&self, reference: &str, fetched_at: i64) -> Result<Resolved> {
        let flakes = self.nix.as_ref().ok_or(Error::NoNix)?;
        let token = self.run_tool_token().await;
        let output = flakes
            .prefetch(reference, token.as_deref())
            .await
            .map_err(Error::Nix)?;
        let value: Value = serde_json::from_slice(&output)?;
        let locked = &value["locked"];
        Ok(Resolved {
            fetched_at,
            revision: locked["rev"]
                .as_str()
                .or_else(|| value["hash"].as_str())
                .ok_or(Error::Invalid)?
                .to_owned(),
            last_modified: locked["lastModified"].as_i64(),
        })
    }
}

const CHANNELS: &str = "https://channels.nixos.org/";

/// The `rev` and `lastModified` of a `Link: <url>; rel="immutable"`.
fn immutable_link(link: &str) -> Option<(String, i64)> {
    let (url, attributes) = link.trim().strip_prefix('<')?.split_once('>')?;
    if !attributes.contains("rel=\"immutable\"") {
        return None;
    }
    let url = Url::parse(url).ok()?;
    let of = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let revision =
        of("rev").filter(|rev| rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Some((revision, of("lastModified")?.parse().ok()?))
}

/// The repository and ref of a `github:` flake reference on github.com. nix
/// resolves one through the same endpoint, `commits/{ref}`, where no ref is
/// `HEAD`, and dates it by the archive's timestamp, the commit's. `dir` only
/// picks the flake inside the tree; any other attribute is nix's to read.
fn github_input(reference: &str) -> Option<(&str, &str)> {
    let input = reference.strip_prefix("github:")?;
    let (path, query) = input.split_once('?').unwrap_or((input, ""));
    if !query
        .split('&')
        .all(|pair| pair.is_empty() || pair.starts_with("dir="))
    {
        return None;
    }
    let (owner, rest) = path.split_once('/')?;
    let (name, commit) = rest.split_once('/').unwrap_or((rest, "HEAD"));
    let repository = &path[..owner.len() + 1 + name.len()];
    (super::github::repository(repository).is_ok() && !commit.is_empty())
        .then_some((repository, commit))
}

#[cfg(test)]
mod tests {
    use super::{github_input, immutable_link};

    #[test]
    fn an_immutable_link_names_a_revision_only_with_its_date() {
        let rev = "1e69be93f90631933f1b6cb823bc985c152d2575";
        let link = |query: &str, rel: &str| {
            immutable_link(&format!(
                "<https://releases.nixos.org/a/nixexprs.tar.xz?{query}>; rel=\"{rel}\""
            ))
        };
        let dated = format!("rev={rev}&lastModified=1797493581");
        assert_eq!(
            link(&dated, "immutable"),
            Some((rev.to_owned(), 1_797_493_581))
        );
        assert_eq!(link(&dated, "next"), None);
        assert_eq!(link(&format!("rev={rev}&revCount=7"), "immutable"), None);
        assert_eq!(link("lastModified=1797493581", "immutable"), None);
    }

    #[test]
    fn only_references_github_resolves_alone_skip_nix() {
        for (reference, expected) in [
            ("github:NixOS/nixpkgs", Some(("NixOS/nixpkgs", "HEAD"))),
            (
                "github:NixOS/nixpkgs/nixos-unstable",
                Some(("NixOS/nixpkgs", "nixos-unstable")),
            ),
            ("github:o/r/feature/x", Some(("o/r", "feature/x"))),
            ("github:o/r/main?dir=nix", Some(("o/r", "main"))),
            ("github:o/r/main?host=ghe.example.com", None),
            ("github:o/r?dir=nix&host=ghe.example.com", None),
            ("github:o/r?ref=main&rev=abc", None),
            ("github:o/r/", None),
            ("github:o", None),
            ("gitlab:o/r", None),
            ("flake:nixpkgs", None),
            ("git+https://github.com/o/r?ref=main", None),
        ] {
            assert_eq!(github_input(reference), expected, "{reference}");
        }
    }
}
