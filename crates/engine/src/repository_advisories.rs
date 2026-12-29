//! The advisories the source repositories of container images publish, for
//! the images with an update waiting.
use super::lookup::DIGEST_FAN_OUT;
use super::*;
use futures_util::{StreamExt, stream};
use patchula_datasource::{AdvisoryQuery, REPOSITORY_ECOSYSTEM, RepositoryAdvisories};
use std::sync::Mutex;

/// The input a repository's published advisories are recorded as.
pub(crate) fn repository_query(repository: &str) -> AdvisoryQuery {
    AdvisoryQuery {
        ecosystem: REPOSITORY_ECOSYSTEM.into(),
        package: repository.to_owned(),
        version: String::new(),
    }
}

impl Engine {
    /// Finds the source repository of every image whose catalog holds a
    /// newer tag, reads the advisories it publishes, and files those that
    /// affect the tag in use as the dependency's own, for evaluation to
    /// treat as it does OSV's.
    pub(super) async fn read_repository_advisories(
        &self,
        work: &mut [Work],
        lookups: &mut Lookups,
        sboms: &ImageSboms,
        sent: &Mutex<SentImages>,
    ) {
        if !self.advisories {
            return;
        }
        // The package, its tag, and its pinned or already read digest.
        type Image = (String, String, Option<String>);
        let mut waiting: Vec<(usize, usize, Image, AdvisoryQuery)> = Vec::new();
        let mut images: BTreeMap<Image, bool> = BTreeMap::new();
        for (r, repo) in work.iter().enumerate() {
            if repo.evaluator.is_none()
                || !repo.config.as_ref().is_some_and(|c| c.security.advisories)
            {
                continue;
            }
            for (d, dep) in repo.dependencies.iter().enumerate() {
                if dep.needs.ignored || !dep.needs.versions {
                    continue;
                }
                let Some(Ok(catalog)) = dep
                    .needs
                    .catalog_key
                    .as_ref()
                    .and_then(|key| lookups.catalogs.get(key))
                else {
                    continue;
                };
                let Some(query) = patchula_lookup::image_query(&dep.dependency, catalog) else {
                    continue;
                };
                // The image lane has usually read an unpinned tag's digest.
                let tag = (dep.package.clone(), dep.current.clone());
                let digest = dep
                    .digest
                    .as_ref()
                    .or_else(|| lookups.image_digests.get(&tag)?.as_ref().ok());
                let image = (tag.0, tag.1, digest.cloned());
                *images.entry(image.clone()).or_default() |= dep.needs.revalidate;
                waiting.push((r, d, image, query));
            }
        }
        if waiting.is_empty() {
            return;
        }
        let fresh = self.sources.revalidating();
        let sources = self
            .read_each(
                images.clone(),
                &fresh,
                DIGEST_FAN_OUT,
                false,
                sent,
                |sources, (package, tag, pinned): Image| {
                    (package.clone(), async move {
                        let source = sources
                            .image_repository(&package, &tag, pinned.as_deref())
                            .await;
                        ((package, tag, pinned), source)
                    })
                },
            )
            .await;
        let mut repositories: BTreeMap<String, bool> = BTreeMap::new();
        for (image, source) in &sources {
            if let Ok(Some(repository)) = source {
                *repositories.entry(repository.clone()).or_default() |= images[image];
            }
        }
        crate::inputs::read(|reads| {
            reads
                .advisories
                .extend(repositories.keys().map(|r| repository_query(r)));
        });
        let fresh = &fresh;
        let published: BTreeMap<String, patchula_datasource::Result<RepositoryAdvisories>> =
            stream::iter(repositories)
                .map(|(repository, revalidate)| async move {
                    let sources = if revalidate { fresh } else { &self.sources };
                    let read = sources.repository_advisories(&repository).await;
                    (repository, read)
                })
                .buffer_unordered(DIGEST_FAN_OUT)
                .collect()
                .await;
        for (repository, read) in &published {
            if let Ok(read) = read {
                let query = repository_query(repository);
                lookups
                    .advisory_observed
                    .insert(query.clone(), read.fetched_at);
                lookups.advisory_listing.insert(query, read.listing());
            }
        }
        for (r, d, image, query) in waiting {
            let repo = &mut work[r];
            let dep = &mut repo.dependencies[d];
            let repository = match &sources[&image] {
                Ok(Some(repository)) => repository,
                Ok(None) => continue,
                Err(error) => {
                    repo.report.warnings.push(package_warning(
                        &dep.dependency,
                        format!("cannot read which repository the image is built from: {error}"),
                    ));
                    continue;
                }
            };
            lookups
                .repository_queries
                .entry(repo.report.repository.clone())
                .or_default()
                .insert(repository_query(repository));
            let read = match &published[repository] {
                Ok(read) => read,
                Err(error) => {
                    repo.report.warnings.push(package_warning(
                        &dep.dependency,
                        format!("cannot read the advisories {repository} publishes: {error}"),
                    ));
                    continue;
                }
            };
            let Some(Ok(catalog)) = dep
                .needs
                .catalog_key
                .as_ref()
                .and_then(|key| lookups.catalogs.get(key))
            else {
                continue;
            };
            let configured = &repo
                .config
                .as_ref()
                .expect("image configuration")
                .security
                .image_platforms;
            let pin = dep.digest.as_ref().filter(|_| dep.needs.sboms);
            let fallback = pin.and_then(|old| image_fallback(sboms, &dep.package, old, configured));
            let includes = |ecosystem: &str, name: &str| {
                pin.is_some_and(|digest| {
                    configured.iter().chain(&fallback).any(|platform| {
                        let key = (dep.package.clone(), digest.clone(), platform.clone());
                        matches!(sboms.get(&key), Some(Ok(patchula_datasource::ImageSbom::Found(sbom)))
                            if sbom.libraries.iter().any(|q| q.ecosystem == ecosystem && q.package == name))
                    })
                })
            };
            let found = patchula_lookup::image_advisories(
                &query,
                catalog,
                repository,
                &read.advisories,
                includes,
            );
            if !found.is_empty() {
                dep.needs.image_matches = Some(found);
                dep.needs.advisory = Some(query);
            }
        }
    }
}
