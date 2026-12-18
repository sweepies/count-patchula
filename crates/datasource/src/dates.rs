//! Per-version release dates for sources whose listing carries none (Go's
//! `.info` and `.mod`, a Maven POM's `Last-Modified`), kept per package so each version
//! is asked about once. A version whose request failed is marked unchecked
//! and asked about again by the next lookup. The requests bypass the HTTP
//! cache, since the answers are kept here.
//!
//! Maven dates the versions the lookup's `Candidates` name as it lists them
//! (`date_versions`). Go lists every version pending (`Version::pending`)
//! and dates only those policy asks for (`settle_dates`), newest first per
//! track: most of a module's versions are never read.
use super::*;
use futures_util::{StreamExt, stream};

/// Per-version date requests a lookup has in flight at once.
const FAN_OUT: usize = 8;

/// What the source said about one version.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Dated {
    /// The version exists; its publication time, when the source gives one.
    At(Option<String>),
    /// The source lists the version but cannot serve it, or serves it under
    /// another name (a Go module whose `go.mod` declares another path): not
    /// installable.
    Missing,
}
/// The answers kept for one package, by version.
#[derive(Default, Serialize, Deserialize)]
struct Dates(BTreeMap<String, Dated>);
#[derive(Serialize)]
pub(crate) struct DatesScope {
    pub(crate) source: Source,
    pub(crate) package: String,
    /// The operator registry entry's scope when one answered, so a date read
    /// with a credential is only reused under the same one.
    pub(crate) credential: Option<String>,
}
impl State for Dates {
    const NAMESPACE: &'static str = "release-dates";
    const VERSION: u32 = 2;
    type Scope = DatesScope;
}

impl Client {
    /// Date the versions in `versions` the lookup's candidates name that
    /// have no date yet, asking `ask` only about versions the store has no
    /// answer for. `ask` returns `None` when the request failed: that
    /// version is marked unchecked and nothing is stored for it. A version
    /// the store has no answer for and that was not asked about is unchecked
    /// too. Missing versions are dropped.
    pub(crate) async fn date_versions<F, Fut>(
        &self,
        scope: &DatesScope,
        versions: &mut Vec<Version>,
        ask: F,
    ) -> Result<()>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Option<Dated>>,
    {
        let candidates = self.candidates.wanted();
        let mut dates = self.cache.state::<Dates>(scope).await?.unwrap_or_default();
        let wanted: Vec<String> = versions
            .iter()
            .filter(|v| {
                v.published_at.is_none()
                    && !dates.0.contains_key(&*v.version)
                    && candidates.contains(&v.version)
            })
            .map(|v| v.version.to_string())
            .collect();
        let answers: Vec<(String, Option<Dated>)> = stream::iter(wanted)
            .map(|version| {
                let answer = ask(version.clone());
                async move { (version, answer.await) }
            })
            .buffer_unordered(FAN_OUT)
            .collect()
            .await;
        let mut failed = std::collections::HashSet::new();
        let mut learned = false;
        for (version, answer) in answers {
            match answer {
                Some(dated) => {
                    dates.0.insert(version, dated);
                    learned = true;
                }
                None => {
                    failed.insert(version);
                }
            }
        }
        versions.retain_mut(|version| {
            if failed.contains(&*version.version) {
                version.unchecked = true;
                return true;
            }
            match dates.0.get(&*version.version) {
                Some(Dated::Missing) => false,
                Some(Dated::At(time)) => {
                    if version.published_at.is_none() {
                        version.date(time.as_deref());
                    }
                    true
                }
                // Not asked about: the source said nothing of it.
                None => {
                    version.unchecked |= version.published_at.is_none();
                    true
                }
            }
        });
        if learned {
            self.cache.set_state(scope, &dates).await?;
        }
        Ok(())
    }
}

impl Client {
    /// Settle the pending versions in `versions` as `date_versions` would
    /// have dated them, but asking only about `wanted`: each one the store
    /// has an answer for takes it; one outside the client's candidates, or
    /// dated by the listing itself, settles as it is (undated ones
    /// unchecked); and each one in `wanted` with no answer is asked about
    /// through `ask`. A failed request marks the version unchecked and
    /// stores nothing; a Missing version is dropped. The rest, candidates
    /// nobody asked for, stay pending. Returns whether a request failed.
    pub(crate) async fn settle_dates<F, Fut>(
        &self,
        scope: &DatesScope,
        versions: &mut Vec<Version>,
        wanted: &std::collections::BTreeSet<String>,
        ask: F,
    ) -> Result<bool>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Option<Dated>>,
    {
        let candidates = self.candidates.wanted();
        let mut dates = self.cache.state::<Dates>(scope).await?.unwrap_or_default();
        let asked: Vec<String> = versions
            .iter()
            .filter(|v| {
                v.pending
                    && v.published_at.is_none()
                    && !dates.0.contains_key(&*v.version)
                    && candidates.contains(&v.version)
                    && wanted.contains(&*v.version)
            })
            .map(|v| v.version.to_string())
            .collect();
        let answers: Vec<(String, Option<Dated>)> = stream::iter(asked)
            .map(|version| {
                let answer = ask(version.clone());
                async move { (version, answer.await) }
            })
            .buffer_unordered(FAN_OUT)
            .collect()
            .await;
        let mut failed = std::collections::HashSet::new();
        let mut learned = false;
        for (version, answer) in answers {
            match answer {
                Some(dated) => {
                    dates.0.insert(version, dated);
                    learned = true;
                }
                None => {
                    failed.insert(version);
                }
            }
        }
        // The same reading of an answer as `date_versions`.
        versions.retain_mut(|version| {
            if !version.pending {
                return true;
            }
            if failed.contains(&*version.version) {
                version.pending = false;
                version.unchecked = true;
                return true;
            }
            match dates.0.get(&*version.version) {
                Some(Dated::Missing) => false,
                Some(Dated::At(time)) => {
                    version.pending = false;
                    if version.published_at.is_none() {
                        version.date(time.as_deref());
                    }
                    true
                }
                None if version.published_at.is_some()
                    || !candidates.contains(&version.version) =>
                {
                    version.pending = false;
                    version.unchecked |= version.published_at.is_none();
                    true
                }
                None => true,
            }
        });
        if learned {
            self.cache.set_state(scope, &dates).await?;
        }
        Ok(!failed.is_empty())
    }
}
