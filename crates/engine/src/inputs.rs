//! What a complete run read, as the server's watch and input rows record
//! it: every catalog, OSV query, git ref, mutable tag and image tag the
//! repository's answer was computed from, with a hash of what was read.
//!
//! The inputs are built from the repository's [`RepoHint`], the record the
//! next run's prefetch hint is saved from, and its `DigestReads`, the digests
//! its own dependencies asked for, which are also the only ones its report
//! reads: one definition of what a run read. Test builds check it: every
//! read the lookup stages send to a source, and every digest each
//! repository's report reads, is logged, and a run whose repositories'
//! inputs miss one fails (see [`uncovered`]).
use super::lookup::RepoHint;
use super::*;
use chrono::{DateTime, Utc};
use patchula_cache::watch::{Input, Kind};
use patchula_datasource::AdvisoryQuery;

/// The reads the lookup stages sent to a source: catalogs looked up rather
/// than reused, OSV queries, git refs and image tags. The speculative
/// digest prefetch is not among them. A replay books what it missed in
/// the same shape.
#[derive(Debug, Default)]
pub(crate) struct Reads {
    pub catalogs: BTreeSet<LookupKey>,
    pub advisories: BTreeSet<AdvisoryQuery>,
    pub git: BTreeSet<DigestKey>,
    pub images: BTreeSet<DigestKey>,
}

#[cfg(feature = "testing")]
tokio::task_local! {
    static READS: std::cell::RefCell<Reads>;
}

/// Logs a read into the current run's [`Reads`]. Only test builds keep the
/// log; elsewhere this does nothing.
#[cfg_attr(not(feature = "testing"), allow(unused_variables))]
pub(crate) fn read(log: impl FnOnce(&mut Reads)) {
    #[cfg(feature = "testing")]
    let _ = READS.try_with(|reads| log(&mut reads.borrow_mut()));
}

/// Runs `work`, returning what it read.
#[cfg(feature = "testing")]
pub(crate) async fn logged<F: std::future::Future>(work: F) -> (F::Output, Reads) {
    READS
        .scope(std::cell::RefCell::new(Reads::default()), async {
            let output = work.await;
            (output, READS.with(|reads| reads.take()))
        })
        .await
}

pub(crate) fn catalog_key(key: &LookupKey) -> String {
    serde_json::to_string(key).expect("a catalog key serializes")
}
pub(crate) fn advisory_key(query: &AdvisoryQuery) -> String {
    serde_json::json!([query.ecosystem, query.package, query.version]).to_string()
}
pub(crate) fn digest_key(key: &DigestKey) -> String {
    serde_json::to_string(key).expect("a digest key serializes")
}

/// The reads `reads` logged that no input in `inputs` lists, each named
/// by its kind and key. Refs and mutable tags are one family: the same
/// digest key read either way is covered by either.
pub(crate) fn uncovered<'a>(reads: &Reads, inputs: impl Iterator<Item = &'a Input>) -> Vec<String> {
    let family = |kind: Kind| match kind {
        Kind::Tag => Kind::Ref,
        kind => kind,
    };
    let listed: BTreeSet<(Kind, &str)> = inputs
        .map(|input| (family(input.kind), input.key.as_str()))
        .collect();
    let mut missing = Vec::new();
    let mut check = |kind: Kind, key: String| {
        if !listed.contains(&(kind, key.as_str())) {
            missing.push(format!("{} {key}", kind.name()));
        }
    };
    for key in &reads.catalogs {
        check(Kind::Catalog, catalog_key(key));
    }
    for query in &reads.advisories {
        check(Kind::Advisory, advisory_key(query));
    }
    for key in &reads.git {
        check(Kind::Ref, digest_key(key));
    }
    for key in &reads.images {
        check(Kind::Image, digest_key(key));
    }
    missing
}

/// The completeness guard's finding: the reads `reads` logged that no
/// repository in `work` lists. Every repository that reads anything has
/// inputs whatever its status, so a failed repository exempts nothing.
#[cfg(feature = "testing")]
pub(crate) fn unlisted(reads: &Reads, work: &[Work]) -> Vec<String> {
    uncovered(reads, work.iter().flat_map(|w| w.inputs.iter().flatten()))
}

/// The bound of a vulnerable dependency's catalog: the catalog's `bound`,
/// or the advisory window when shorter. A window of 0 reuses nothing, so
/// the catalog is read live.
fn vulnerable_bound(bound: i64, advisory: i64) -> i64 {
    bound.min(advisory).max(0)
}

/// A digest read's content: the digest, or nothing for a failed read.
fn digest_content(found: Option<&std::result::Result<String, Failure>>) -> Option<String> {
    found.and_then(|result| result.as_ref().ok()).cloned()
}

impl Engine {
    /// The scope digest a scoped input or OSV row is kept under: the
    /// credential scope and the operator registry entries it was read with.
    pub fn input_scope(&self) -> String {
        patchula_manager::hash(
            format!(
                "{}\n{}",
                self.github.credential_scope(),
                self.registry_scope
            )
            .as_bytes(),
        )
    }

    /// The bound of every watched input: the freshness interval,
    /// `server.freshnessSecs` (its default outside a server).
    pub(crate) fn poll_bound(&self) -> i64 {
        self.watch
            .map_or(crate::DEFAULT_FRESH_MS, |watch| watch.fresh_ms)
    }

    /// The bound of a catalog input: one poll interval, whatever its
    /// dependents wait, mise listings and flake inputs included.
    pub(crate) fn catalog_bound(&self, _key: &LookupKey) -> i64 {
        self.poll_bound()
    }

    /// EXPERIMENT: a demand-based catalog bound, on when
    /// `PATCHULA_EXP_DEMAND_BOUNDS` is set: a dependent that waits needs the
    /// catalog only every `reuse_hours(wait)`; one that does not, every F.
    pub(crate) fn exp_demand_bound(&self, key: &LookupKey, wait_hours: u32) -> i64 {
        match crate::catalogs::reuse_hours(wait_hours) {
            Some(hours) if std::env::var_os("PATCHULA_EXP_DEMAND_BOUNDS").is_some() => {
                i64::from(hours) * 3_600_000
            }
            _ => self.catalog_bound(key),
        }
    }

    /// The bound of a catalog a dependency with an open advisory reads:
    /// [`Engine::catalog_bound`], or `http.advisoryFreshnessSecs` when that
    /// is shorter, so a fix release is seen as soon as a new advisory is.
    pub(crate) fn vulnerable_bound(&self, key: &LookupKey) -> i64 {
        vulnerable_bound(
            self.catalog_bound(key),
            self.http.advisory_freshness().as_millis() as i64,
        )
    }

    /// Each repository's inputs, by repository, from its plan record, the
    /// digests its own dependencies asked for and what the lookup read. An input is public (no
    /// scope) only where [`Engine::public_read`] says what it read is.
    pub(super) fn run_inputs(
        &self,
        hints: &[RepoHint],
        work: &[Work],
        lookups: &Lookups,
        sent: &BTreeSet<Sent>,
        now: DateTime<Utc>,
    ) -> BTreeMap<String, Vec<Input>> {
        let scope = self.input_scope();
        let now = now.timestamp_millis();
        let advisory_bound = self.http.advisory_freshness().as_millis() as i64;
        let mut catalog_contents: BTreeMap<&LookupKey, Option<String>> = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        for hint in hints {
            let Some(repo) = work
                .iter()
                .find(|repo| repo.report.repository == hint.repository)
            else {
                continue;
            };
            let mut rows = Vec::new();
            // The plan's catalogs, the lockfile packages a vulnerability
            // promoted and the second pass's vulnerable catalogs: every key a
            // dependency holds once the fetch stage ends, with the shortest
            // bound among the repository's dependencies on it. A dependency
            // with an open advisory reads its catalog under the vulnerable
            // bound.
            let mut catalogs: BTreeMap<&LookupKey, i64> = BTreeMap::new();
            for dep in &repo.dependencies {
                if let Some(key) = dep.needs.catalog_key.as_ref() {
                    let vulnerable = dep
                        .needs
                        .advisory
                        .as_ref()
                        .and_then(|query| lookups.advisories.get(query))
                        .is_some_and(|found| !found.is_empty());
                    let bound = if vulnerable {
                        self.vulnerable_bound(key)
                    } else {
                        self.exp_demand_bound(key, dep.needs.wait_hours)
                    };
                    catalogs
                        .entry(key)
                        .and_modify(|known| *known = (*known).min(bound))
                        .or_insert(bound);
                }
            }
            for (key, bound) in catalogs {
                let content = catalog_contents
                    .entry(key)
                    .or_insert_with(|| match lookups.catalogs.get(key) {
                        Some(Ok(catalog)) => patchula_manager::hash_json(catalog).ok(),
                        _ => None,
                    })
                    .clone();
                rows.push(Input {
                    kind: Kind::Catalog,
                    scope: (!lookups.public.contains(key)).then(|| scope.clone()),
                    key: catalog_key(key),
                    source: key.1.source.as_str().to_owned(),
                    name: key.1.name.clone(),
                    observed_at: content
                        .as_ref()
                        .and_then(|_| lookups.observed.get(key).copied()),
                    content,
                    max_age_ms: bound,
                });
            }
            // An advisory input hashes the listing as OSV gave it, the same
            // answer the poller reads.
            let listed = |query: &AdvisoryQuery| {
                patchula_manager::hash_json(&lookups.advisory_listing.get(query))
                    .expect("advisory IDs serialize")
            };
            let advisory = |query: &AdvisoryQuery, public: bool, content: Option<String>| Input {
                kind: Kind::Advisory,
                scope: (!public).then(|| scope.clone()),
                key: advisory_key(query),
                source: query.ecosystem.clone(),
                name: query.package.clone(),
                observed_at: content
                    .as_ref()
                    .and_then(|_| lookups.advisory_observed.get(query).copied()),
                content,
                max_age_ms: advisory_bound,
            };
            for query in &hint.advisories {
                let content = (!lookups.advisories_failed).then(|| listed(query));
                rows.push(advisory(query, lookups.advisories_public, content));
            }
            let sbom_queries = lookups
                .image_queries
                .get(&hint.repository)
                .into_iter()
                .flatten()
                .filter(|query| !hint.advisories.contains(*query));
            for query in sbom_queries {
                let content = lookups.osv_failure.is_none().then(|| listed(query));
                rows.push(advisory(query, lookups.image_listing_public, content));
            }
            // A run reads its digests live; the poller re-reads them every
            // poll interval, for the replay. A forge ref is answered from its
            // forge's tag catalog, which carries the bound, so its own row is
            // not polled.
            let forge = Source::ForgeTags.as_str();
            let digest =
                |kind: Kind, scope: Option<String>, key: &DigestKey, source: &str, found| {
                    let content = digest_content(found);
                    Input {
                        kind,
                        scope,
                        key: digest_key(key),
                        source: source.into(),
                        name: key.0.clone(),
                        observed_at: content.as_ref().map(|_| now),
                        content,
                        max_age_ms: if source == forge {
                            0
                        } else {
                            self.poll_bound()
                        },
                    }
                };
            // Exactly the digests the repository's own dependencies asked
            // for, which are all its report reads (`Lookups::digest`). A git
            // key is a mutable tag when every dependency that asked for it
            // reads a GitHub tag catalog this repository's run may reuse
            // under its wait, so its next run reads the tag through the
            // batched tag read; a forge ref, answered from its forge's tag
            // catalog, is a ref. Dependencies that only share the package
            // name, from another source, have no say.
            for (key, askers) in &repo.digest_reads.git {
                let tag = askers
                    .iter()
                    .all(|asker| asker.catalog == Some(Source::GithubTags))
                    && askers
                        .iter()
                        .map(|asker| asker.wait_hours)
                        .min()
                        .and_then(crate::catalogs::reuse_hours)
                        .is_some();
                // A forge ref only when every asker reads it from its
                // forge's tag catalog: any other asker needs the ref polled.
                let source = if askers
                    .iter()
                    .all(|asker| asker.catalog == Some(Source::ForgeTags))
                {
                    forge
                } else {
                    askers
                        .iter()
                        .filter_map(|asker| asker.catalog)
                        .find(|catalog| *catalog != Source::ForgeTags)
                        .map_or("github", Source::as_str)
                };
                rows.push(digest(
                    if tag { Kind::Tag } else { Kind::Ref },
                    Some(scope.clone()),
                    key,
                    source,
                    lookups.digests.get(key),
                ));
            }
            for key in &repo.digest_reads.images {
                let scope = sent
                    .contains(&Sent::Image(key.0.clone()))
                    .then(|| scope.clone());
                rows.push(digest(
                    Kind::Image,
                    scope,
                    key,
                    "image",
                    lookups.image_digests.get(key),
                ));
            }
            inputs.insert(hint.repository.clone(), rows);
        }
        inputs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vulnerable_catalog_takes_the_shorter_bound_and_a_zero_window_reads_live() {
        let hour = 3_600_000;
        assert_eq!(vulnerable_bound(hour, 1_800_000), 1_800_000);
        assert_eq!(vulnerable_bound(hour, 2 * hour), hour);
        assert_eq!(vulnerable_bound(hour, 0), 0, "advisoryFreshnessSecs = 0");
    }

    fn input(kind: Kind, key: String) -> Input {
        Input {
            kind,
            scope: None,
            key,
            source: String::new(),
            name: String::new(),
            content: None,
            observed_at: None,
            max_age_ms: 0,
        }
    }

    #[test]
    fn a_read_the_inputs_do_not_list_is_uncovered() {
        let catalog: LookupKey = (
            false,
            PackageId::public(Source::Npm, "left-pad"),
            MiseAccess::Run,
        );
        let query = AdvisoryQuery {
            ecosystem: "npm".into(),
            package: "left-pad".into(),
            version: "1.0.0".into(),
        };
        let tag: DigestKey = ("actions/checkout".into(), "v4".into());
        let image: DigestKey = ("library/node".into(), "22".into());
        let reads = Reads {
            catalogs: BTreeSet::from([catalog.clone()]),
            advisories: BTreeSet::from([query.clone()]),
            git: BTreeSet::from([tag.clone()]),
            images: BTreeSet::from([image.clone()]),
        };
        let mut inputs = vec![
            input(Kind::Catalog, catalog_key(&catalog)),
            input(Kind::Advisory, advisory_key(&query)),
            // A mutable tag covers the same key read as a ref.
            input(Kind::Tag, digest_key(&tag)),
            input(Kind::Image, digest_key(&image)),
        ];
        assert!(uncovered(&reads, inputs.iter()).is_empty());
        // A deliberately unlisted read fails the check, named by kind and key.
        let unlisted = inputs.remove(3);
        assert_eq!(
            uncovered(&reads, inputs.iter()),
            vec![format!("image {}", unlisted.key)]
        );
        // The same key under another kind does not cover it.
        inputs.push(input(Kind::Ref, unlisted.key.clone()));
        assert_eq!(uncovered(&reads, inputs.iter()).len(), 1);
    }

    /// A batch with a failed repository is still checked: its reads are
    /// covered by its own inputs, and a read no repository lists fails.
    #[cfg(feature = "testing")]
    #[test]
    fn a_failed_repository_does_not_exempt_the_batch() {
        let key = |package: &str| -> LookupKey {
            (
                false,
                PackageId::public(Source::Npm, package),
                MiseAccess::Run,
            )
        };
        let repository = |name: &str, status: Status, package: &str| {
            let mut work = Work::empty(repo_report(name, status, None), None);
            work.inputs = Some(vec![input(Kind::Catalog, catalog_key(&key(package)))]);
            work
        };
        let work = [
            repository("demo/failed", Status::Error, "left-pad"),
            repository("demo/complete", Status::Complete, "right-pad"),
        ];
        let mut reads = Reads {
            catalogs: BTreeSet::from([key("left-pad"), key("right-pad")]),
            ..Reads::default()
        };
        assert!(unlisted(&reads, &work).is_empty());
        reads.catalogs.insert(key("centre-pad"));
        assert_eq!(
            unlisted(&reads, &work),
            vec![format!("catalog {}", catalog_key(&key("centre-pad")))]
        );
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn only_reads_inside_a_logged_run_are_kept() {
        read(|reads| {
            reads.git.insert(("a".into(), "b".into()));
        });
        let ((), reads) = logged(async {
            read(|reads| {
                reads.git.insert(("c".into(), "d".into()));
            });
        })
        .await;
        assert_eq!(reads.git, BTreeSet::from([("c".into(), "d".into())]));
    }
}
