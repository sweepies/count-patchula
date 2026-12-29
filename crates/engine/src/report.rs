//! Report assembly: one report row per dependency of each repository, with
//! digest-pinned proposals, image checks, advisories and lookup evidence.
use super::*;
use chrono::{DateTime, Utc};
use patchula_manager::flux_bundle::{self, ControllerFix};
use std::sync::Mutex;

/// What report assembly reads for every dependency of a repository.
#[derive(Clone, Copy)]
struct ReportCtx<'a> {
    eval: Option<&'a Evaluator>,
    /// The digest keys the repository asked for, all its report reads.
    reads: &'a DigestReads,
    config: Option<&'a Config>,
    lookups: &'a Lookups,
    sent: &'a Mutex<SentImages>,
    now: DateTime<Utc>,
    /// The repository's `security.quietImages`: each image pattern and the
    /// reason its warnings are silenced.
    quiet_images: &'a [(&'a patchula_config::Pattern, &'a str)],
}

impl Engine {
    /// Stage: report — one report row per dependency of each repository.
    pub(super) async fn assemble_reports(
        &self,
        work: &mut [Work],
        lookups: &Lookups,
        sent: &Mutex<SentImages>,
        now: DateTime<Utc>,
    ) {
        for repo in work {
            #[cfg(not(feature = "testing"))]
            self.assemble_repository(repo, lookups, sent, now).await;
            // The completeness guard for the report: every digest a
            // repository's report reads is one of its own inputs.
            #[cfg(feature = "testing")]
            {
                let ((), reads) =
                    crate::inputs::logged(self.assemble_repository(repo, lookups, sent, now)).await;
                if let Some(inputs) = &repo.inputs {
                    let missing = crate::inputs::uncovered(&reads, inputs.iter());
                    assert!(
                        missing.is_empty(),
                        "{}'s report read what its inputs do not list: {missing:#?}",
                        repo.report.repository
                    );
                }
            }
        }
    }

    async fn assemble_repository(
        &self,
        repo: &mut Work,
        lookups: &Lookups,
        sent: &Mutex<SentImages>,
        now: DateTime<Utc>,
    ) {
        let mut files: BTreeMap<String, Vec<ReportDependency>> = BTreeMap::new();
        let quiet_images: Vec<_> = repo
            .config
            .iter()
            .flat_map(|config| &config.security.quiet_images)
            .map(|(pattern, reason)| (pattern, reason.as_str()))
            .collect();
        let ctx = ReportCtx {
            eval: repo.evaluator.as_ref(),
            reads: &repo.digest_reads,
            config: repo.config.as_ref(),
            lookups,
            sent,
            now,
            quiet_images: &quiet_images,
        };
        let mut bundle_fixes: BTreeMap<String, Vec<ControllerFix>> = BTreeMap::new();
        for dep in repo.dependencies.iter_mut() {
            let (value, dropped) = self.report_dependency(&mut repo.report, dep, &ctx).await;
            if !dropped.is_empty() {
                bundle_fixes
                    .entry(dep.file.clone())
                    .or_default()
                    .extend(dropped);
            }
            files.entry(dep.file.clone()).or_default().push(value);
        }
        self.secure_bundles(
            &mut repo.report,
            &repo.dependencies,
            &repo.controls,
            &mut files,
            bundle_fixes,
            &ctx,
        )
        .await;
        repo.report.package_files = files
            .into_iter()
            .map(|(path, dependencies)| PackageFile {
                path,
                dependencies: patchula_report::normalize_dependencies(dependencies),
            })
            .collect();
        repo.report.warnings.sort();
        repo.report.warnings.dedup();
        repo.report.lookup_failures.sort();
        repo.report.lookup_failures.dedup();
    }

    /// One dependency's report row.
    async fn report_dependency(
        &self,
        report: &mut Repository,
        dep: &mut Dep,
        ctx: &ReportCtx<'_>,
    ) -> (ReportDependency, Vec<ControllerFix>) {
        let ReportCtx {
            eval,
            reads,
            config,
            lookups,
            sent,
            now,
            quiet_images,
        } = *ctx;
        let mut proposals = std::mem::take(&mut dep.evaluation.updates);
        for warning in std::mem::take(&mut dep.evaluation.warnings) {
            report
                .warnings
                .push(package_warning(&dep.dependency, warning));
        }
        // The dependency's catalog, when its read succeeded.
        let catalog = dep
            .needs
            .catalog_key
            .as_ref()
            .and_then(|key| lookups.evaluated(key))
            .and_then(|c| c.as_deref().ok());
        if let Some(eval) = eval
            && dep.needs.image
            && !dep.needs.ignored
        {
            for proposal in &mut proposals {
                if eval.needs_digest(&dep.dependency, proposal)
                    && let Some(tag) = patchula_lookup::digest_ref(&dep.dependency, proposal)
                {
                    let tag = tag.to_owned();
                    match lookups.image_digest(reads, &(dep.package.clone(), tag.clone())) {
                        Some(Ok(digest)) => proposal.new_digest = Some(digest.clone()),
                        Some(Err(e)) => report.lookup_failures.push(lookup_failure(
                            &dep.dependency,
                            e,
                            format!("digest of {tag}: {e}"),
                        )),
                        None => {}
                    }
                }
            }
            if let Some(result) =
                lookups.image_digest(reads, &(dep.package.clone(), dep.current.clone()))
            {
                match result {
                    Ok(digest) => match eval.digest_proposal(&dep.dependency, digest) {
                        Ok(Some(p)) => proposals.push(p),
                        Err(e) => report.warnings.push(package_warning(&dep.dependency, e)),
                        Ok(None) => {}
                    },
                    Err(e) => report.lookup_failures.push(lookup_failure(
                        &dep.dependency,
                        e,
                        format!("digest of {}: {e}", dep.current),
                    )),
                }
            }
        }
        if let Some(eval) = eval
            && dep.proposing().pin.commit
            && !dep.needs.ignored
        {
            for proposal in &mut proposals {
                if eval.needs_digest(&dep.dependency, proposal)
                    && let Some(reference) = patchula_lookup::digest_ref(&dep.dependency, proposal)
                {
                    let reference = reference.to_owned();
                    match lookups.digest(reads, &(dep.package.clone(), reference.clone())) {
                        Some(Ok(sha)) => proposal.new_digest = Some(sha.clone()),
                        Some(Err(e)) => {
                            proposal.new_digest = None;
                            report.lookup_failures.push(lookup_failure(
                                &dep.dependency,
                                e,
                                format!("cannot pin {reference} to a digest: {e}"),
                            ));
                        }
                        None => {}
                    }
                }
            }
            // The tag the lookup checked the pin against, if any.
            if let Some(reference) = dep.evaluation.current_tag.as_deref()
                && let Some(result) =
                    lookups.digest(reads, &(dep.package.clone(), reference.to_owned()))
            {
                match result {
                    Ok(sha) => {
                        match eval.digest_proposal_with_catalog(&dep.dependency, sha, catalog) {
                            Ok(Some(proposal)) => proposals.push(proposal),
                            Err(e) => report.warnings.push(package_warning(&dep.dependency, e)),
                            Ok(None) => {}
                        }
                    }
                    Err(e) => report.lookup_failures.push(lookup_failure(
                        &dep.dependency,
                        e,
                        format!("cannot resolve the digest of {reference}: {e}"),
                    )),
                }
            }
        }
        let advisory = dep
            .needs
            .found(&lookups.advisories)
            .filter(|(_, found)| !found.is_empty());
        if let (Some(eval), Some((query, found))) = (eval, advisory) {
            // A transitive fix's marker asks whether its target sits inside
            // the committed cooldown, which only the catalog can date.
            match eval.transitive_fix(&dep.dependency, (query, found), catalog, now) {
                Ok(mut fix) => {
                    proposals.append(&mut fix.updates);
                    dep.evaluation.held_back.append(&mut fix.held_back);
                    dep.evaluation.not_proposed.append(&mut fix.not_proposed);
                }
                Err(e) => report.warnings.push(package_warning(&dep.dependency, e)),
            }
        }
        if let Some((query, found)) = advisory {
            let label = config
                .map(|c| c.security.label.as_str())
                .unwrap_or_default();
            for proposal in &mut proposals {
                let Some(target) = proposal
                    .new_version
                    .as_ref()
                    .or(proposal.new_value.as_ref())
                else {
                    continue;
                };
                let fixes = patchula_lookup::fixes(&dep.dependency, query, found, target);
                // A target may have changed since evaluation. Recompute
                // its version fixes before adding independent SBOM fixes.
                proposal
                    .fixes
                    .retain(|id| !found.iter().any(|a| a.id == *id));
                if !fixes.is_empty() {
                    security_label(&mut proposal.policy, label);
                }
                proposal.fixes.extend(fixes);
            }
        }
        let mut advisories = advisory
            .map(|(query, found)| patchula_lookup::report_advisories(&dep.dependency, query, found))
            .unwrap_or_default();
        let mut image_advisories = Vec::new();
        let mut current_image = None;
        if dep.needs.sboms
            && let (Some(eval), Some(config)) = (eval, config)
            && let Some(old) = dep.dependency.digest.as_ref()
        {
            let configured = &config.security.image_platforms;
            let mut platforms = configured.clone();
            let digests =
                std::iter::once(old).chain(proposals.iter().filter_map(|p| p.new_digest.as_ref()));
            for digest in digests {
                if let Some(platform) =
                    image_fallback(&lookups.image_sboms, &dep.package, digest, configured)
                    && !platforms.contains(&platform)
                {
                    platforms.push(platform);
                }
            }
            let platforms = &platforms;
            // Every key the sides below read, absent ones included, must
            // hold an answer the digest alone decides for the sweep to skip
            // on it: a referrer, a cosign tag or a missing SBOM can appear
            // or change under the same digest.
            dep.sboms_fixed = std::iter::once(old)
                .chain(proposals.iter().filter_map(|p| p.new_digest.as_ref()))
                .all(|digest| {
                    platforms.iter().all(|platform| {
                        let key = (dep.package.clone(), digest.clone(), platform.clone());
                        matches!(
                            lookups.image_sboms.get(&key),
                            Some(Ok(patchula_datasource::ImageSbom::Found(
                                patchula_datasource::Sbom {
                                    source: patchula_words::SbomSource::Attestation,
                                    ..
                                }
                            ))) | Some(Ok(patchula_datasource::ImageSbom::NoPlatform(_)))
                        )
                    })
                });
            let before = image_side(&lookups.image_sboms, &dep.package, old, platforms);
            let silenced = quiet_images
                .iter()
                .find(|(pattern, _)| pattern.admits_any(&dep.package, &dep.name))
                .map(|(_, reason)| (*reason).to_owned());
            let silence = |mut check: patchula_report::ImageCheck| {
                if check.state.warns() {
                    check.silenced.clone_from(&silenced);
                }
                check
            };
            for proposal in &mut proposals {
                let Some(new) = proposal.new_digest.clone().filter(|new| new != old) else {
                    continue;
                };
                let after = image_side(&lookups.image_sboms, &dep.package, &new, platforms);
                let Some(mut check) = patchula_lookup::images::compare(
                    (old, &before),
                    (&new, &after),
                    &lookups.image_listing,
                ) else {
                    continue;
                };
                if let Some(failure) = &lookups.osv_failure
                    && (!patchula_lookup::images::image_queries(&before).is_empty()
                        || !patchula_lookup::images::image_queries(&after).is_empty())
                {
                    check.state = patchula_report::ImageState::Unreadable;
                    check.detail = Some(failure.clone());
                }
                let (verified, introduced) =
                    patchula_lookup::images::advisories(&check, &lookups.image_found);
                if check.state != patchula_report::ImageState::Unreadable && !verified.is_empty() {
                    // A release fix already has its own security policy. An
                    // SBOM alone can promote the update only for a serious fix.
                    // Keep the full comparison and records at every severity.
                    let priority = !proposal.fixes.is_empty()
                        || (verified.iter().any(urgent_image_fix)
                            && eval.secure(&dep.dependency, proposal).unwrap_or_else(|e| {
                                report.warnings.push(package_warning(&dep.dependency, e));
                                false
                            }));
                    if priority {
                        proposal.fixes.extend(verified.iter().map(|a| a.id.clone()));
                        security_label(&mut proposal.policy, &config.security.label);
                    }
                    image_advisories.extend(verified);
                }
                if check.state != patchula_report::ImageState::Unreadable {
                    check.introduced_details = introduced;
                }
                proposal.image = Some(Box::new(silence(check)));
            }
            current_image = patchula_lookup::images::image_state(&before).map(silence);
        }
        image_advisories.sort();
        image_advisories.dedup();
        if !image_advisories.is_empty() {
            merge_image_advisories(&mut advisories, image_advisories, &mut proposals);
        }
        proposals.sort();
        proposals.dedup();
        let mut held_back = std::mem::take(&mut dep.evaluation.held_back);
        let mut dropped_fixes = Vec::new();
        // The lookup worked; only the declaration cannot be rewritten to allow
        // the release, so it is a notice rather than a failure.
        for missed in std::mem::take(&mut dep.evaluation.not_proposed) {
            let compare_url = dep.resolved.as_deref().and_then(|resolved| {
                patchula_notes::compare_url(dep.source, &dep.package, resolved, &missed.version)
            });
            report.notices.push(notice(
                dep,
                missed.version,
                compare_url,
                Some(missed.reason),
            ));
        }
        if let patchula_manager::Edits::ReportOnly(reason) = dep.proposing().edits {
            // Report the newest eligible release and propose nothing to
            // edit. Only copier update applies a template; anything else
            // says why it is not proposed.
            let rank = |kind: UpdateKind| match kind {
                UpdateKind::Major => 0,
                UpdateKind::Minor => 1,
                UpdateKind::Patch => 2,
                UpdateKind::Lockfile | UpdateKind::Digest | UpdateKind::Pin => 3,
            };
            if let Some(available) = proposals
                .iter()
                .min_by_key(|p| rank(p.update_type))
                .and_then(|p| p.new_version.clone())
            {
                let compare_url =
                    patchula_notes::compare_url(dep.source, &dep.package, &dep.current, &available);
                let reason = (dep.kind != patchula_words::DependencyKind::Template)
                    .then(|| reason.to_owned());
                report
                    .notices
                    .push(notice(dep, available, compare_url, reason));
            }
            // What a generated bundle's controller would have fixed moves
            // to the bundle's Flux release (`secure_bundles`).
            if matches!(dep.form, patchula_manager::EditForm::Generated { .. }) {
                dropped_fixes = proposals
                    .iter()
                    .filter(|p| !p.fixes.is_empty())
                    .map(|p| ControllerFix {
                        image: dep.package.clone(),
                        tag: p.new_version.clone().unwrap_or_else(|| dep.current.clone()),
                        advisories: p.fixes.clone(),
                    })
                    .collect();
            }
            proposals.clear();
            held_back.clear();
        }
        let stale: BTreeMap<String, i64> = if dep.needs.image {
            let mut stale = self.sources.registry_stale(&dep.package).await;
            stale.retain(|key, _| {
                *key == patchula_datasource::StaleKey::CATALOG
                    || key.is_manifest_of(&dep.current)
                    || proposals.iter().any(|p| {
                        patchula_lookup::digest_ref(&dep.dependency, p)
                            .is_some_and(|v| key.is_manifest_of(v))
                    })
            });
            stale
                .into_iter()
                .map(|(key, at)| (key.to_string(), at))
                .collect()
        } else {
            BTreeMap::new()
        };
        if !stale.is_empty() {
            report.warnings.push(package_warning(
                &dep.dependency,
                format!(
                    "stale cached registry lookup after rate limiting ({})",
                    stale.keys().cloned().collect::<Vec<_>>().join(", ")
                ),
            ));
        }
        if dep.proposing().pin.commit && catalog.is_some_and(|c| c.versions.is_empty()) {
            report.warnings.push(package_warning(
                &dep.dependency,
                "registry returned an empty tag catalog; version lookup is unavailable",
            ));
        }
        // Evaluation already resolved the current version against this
        // catalog when it got that far; otherwise it is asked here.
        let resolved = match dep.evaluation.resolved_current.take() {
            Some(resolved) => resolved,
            None => catalog.and_then(|c| {
                eval.and_then(|eval| {
                    eval.resolved_current_version(&dep.dependency, c)
                        .ok()
                        .flatten()
                })
            }),
        };
        let resolution = resolved.as_ref().or(dep.resolved.as_ref()).map(|version| {
            let kind = if dep.proposing().pin.comment {
                if dep.digest.is_some() {
                    ResolutionKind::PinnedCommit
                } else {
                    ResolutionKind::FloatingRef
                }
            } else if dep.proposing().lock.reported(&dep.dependency) {
                ResolutionKind::Lockfile
            } else if resolved.is_some()
                && (matches!(dep.kind, DependencyKind::Tool)
                    || (dep.kind == DependencyKind::Toolchain
                        && !patchula_versioning::Ecosystem::of(dep.scheme, dep.source)
                            .supports_ranges()))
            {
                ResolutionKind::ReleaseLine
            } else if resolved.is_some() && dep.kind == DependencyKind::Toolchain {
                ResolutionKind::SupportedRange
            } else {
                ResolutionKind::Declared
            };
            patchula_report::Resolution {
                kind,
                version: version.clone(),
            }
        });
        // Evaluation gathers the lookup evidence in its own pass over the
        // catalog when it can; otherwise it is read below.
        let evaluated_evidence = dep.evaluation.lookup_evidence.take();
        // Each proposed tag and the reference its digest is read under, the
        // same key the proposal's pin above was read with: a tag at a
        // shorter precision (`v5`) is read under its full version.
        let proposals_refs: BTreeMap<String, String> = proposals
            .iter()
            .filter_map(|p| {
                let tag = p.new_value.clone()?;
                let reference = patchula_lookup::digest_ref(&dep.dependency, p)?.to_owned();
                Some((tag, reference))
            })
            .collect();
        let row = ReportDependency {
            manager: dep.manager,
            name: dep.name.clone(),
            occurrence: None,
            package: dep.package.clone(),
            registry: dep.registry.as_ref().map(|r| r.recorded().to_owned()),
            current: Current {
                value: Some(dep.current.clone()),
                version: resolved
                    .clone()
                    .or_else(|| dep.resolved.clone())
                    .or_else(|| {
                        let scheme = patchula_versioning::Ecosystem::of(dep.scheme, dep.source);
                        (dep.kind != patchula_words::DependencyKind::Runner)
                            .then(|| scheme.parse(&dep.current).ok())
                            .flatten()
                            .map(|v| v.0.to_string())
                    }),
                digest: dep.digest.clone(),
            },
            updates: proposals,
            metadata: Some(patchula_report::DependencyMetadata {
                tag_digests: if dep.proposing().pin.commit {
                    catalog
                        .into_iter()
                        .flat_map(|c| &c.versions)
                        // A tag whose commit this run read again holds
                        // that commit, the one its proposal pins; a tag the
                        // run asked about without an answer holds none. Only
                        // a tag no read touched keeps the catalog's commit.
                        .filter_map(|v| {
                            let reference = proposals_refs.get(&v.version)?;
                            match lookups.digest(reads, &(dep.package.clone(), reference.clone())) {
                                Some(Ok(digest)) => Some(digest.as_str()),
                                Some(Err(_)) => None,
                                None => v.digest.as_deref(),
                            }
                            .map(|digest| (v.version.clone(), digest.to_owned()))
                        })
                        .collect()
                } else {
                    BTreeMap::new()
                },
                source: dep.source,
                kinds: dep.kinds(),
                locations: vec![dep.location.clone().into()],
                via: dep.via.clone(),
                held_back,
                stale,
                lookup: eval.and_then(|eval| {
                    let evidence = match evaluated_evidence {
                        Some(evidence) => Ok(evidence),
                        None => eval.lookup_evidence(&dep.dependency, catalog, now),
                    };
                    match evidence {
                        Ok(mut evidence) => {
                            evidence.catalog = dep
                                .needs
                                .catalog_key
                                .as_ref()
                                .and_then(|key| lookups.evidence.get(key))
                                .cloned();
                            Some(evidence)
                        }
                        Err(e) => {
                            report.warnings.push(package_warning(&dep.dependency, e));
                            None
                        }
                    }
                }),
                resolution,
                advisories,
                image: current_image,
                credentialed: dep
                    .needs
                    .catalog_key
                    .as_ref()
                    .is_some_and(|key| lookups.credentialed.contains(key))
                    || (matches!(dep.source, Source::Docker | Source::Oci)
                        && sent.lock().expect("sent packages").contains(&dep.package)),
                deprecated: catalog.and_then(|c| c.deprecated.clone()),
            }),
        };
        (row, dropped_fixes)
    }

    /// A generated Flux bundle whose controller images have fixes they may
    /// not take on their own: a Flux release that ships those controllers
    /// at or past their fixing releases takes the fixes, as a security
    /// update under `security.apply`. Which controller releases a Flux
    /// release ships is read from its own manifests, for each release a fix
    /// could propose; a fix no proposable release ships stays with the
    /// controller, reported there.
    async fn secure_bundles(
        &self,
        report: &mut Repository,
        dependencies: &[Dep],
        controls: &patchula_update::dashboard::Controls,
        files: &mut BTreeMap<String, Vec<ReportDependency>>,
        bundle_fixes: BTreeMap<String, Vec<ControllerFix>>,
        ctx: &ReportCtx<'_>,
    ) {
        let Some(eval) = ctx.eval else {
            return;
        };
        for (file, controller_fixes) in bundle_fixes {
            let Some(dep) = dependencies.iter().find(|d| {
                d.file == file
                    && d.package == flux_bundle::PACKAGE
                    && d.proposing().edits == patchula_manager::Edits::Regenerate
            }) else {
                continue;
            };
            let Some(catalog) = dep
                .needs
                .catalog_key
                .as_ref()
                .and_then(|key| ctx.lookups.evaluated(key))
                .and_then(|c| c.as_ref().ok())
            else {
                continue;
            };
            let scheme = patchula_versioning::Ecosystem::of(dep.scheme, dep.source);
            let same = |a: &str, b: &str| match (scheme.parse(a), scheme.parse(b)) {
                (Ok(a), Ok(b)) => scheme.order(&a, &b).is_eq(),
                _ => false,
            };
            // The dashboard ticks the routine evaluation took, which the
            // security evaluation keeps.
            let overrides =
                match eval.evaluate_with(&dep.dependency, catalog, ctx.now, &BTreeSet::new(), None)
                {
                    Ok(routine) => {
                        crate::lookup::age_overrides(controls, &dep.dependency, &routine.held_back)
                            .0
                    }
                    Err(e) => {
                        report.warnings.push(package_warning(&dep.dependency, e));
                        continue;
                    }
                };
            // The releases a fix could propose, if each fixed everything.
            let every: Vec<String> = controller_fixes
                .iter()
                .flat_map(|fix| fix.advisories.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let candidates: BTreeSet<String> = match eval.evaluate_bundle_fix(
                &dep.dependency,
                catalog,
                ctx.now,
                &overrides,
                &|_| every.clone(),
            ) {
                Ok(evaluation) => evaluation
                    .updates
                    .iter()
                    .filter(|u| !u.fixes.is_empty())
                    .filter_map(|u| u.new_version.as_deref())
                    .filter_map(|version| {
                        // The tag as the catalog, and so Git, spells it.
                        catalog
                            .versions
                            .iter()
                            .find(|v| same(&v.version, version))
                            .map(|v| v.version.clone())
                    })
                    .collect(),
                Err(e) => {
                    report.warnings.push(package_warning(&dep.dependency, e));
                    continue;
                }
            };
            let components: BTreeSet<&str> = controller_fixes
                .iter()
                .filter_map(|fix| flux_bundle::component(&fix.image))
                .collect();
            let paths: Vec<String> = components
                .iter()
                .map(|c| flux_bundle::kustomization(c))
                .collect();
            let mut verified: Vec<(String, Vec<String>)> = Vec::new();
            for release in candidates {
                let texts = match self
                    .sources
                    .texts_at(flux_bundle::REPOSITORY, &release, &paths)
                    .await
                {
                    Ok(texts) => texts,
                    Err(e) => {
                        report.warnings.push(package_warning(
                            &dep.dependency,
                            format!("cannot read which controllers Flux {release} ships: {e}"),
                        ));
                        continue;
                    }
                };
                let shipped: BTreeMap<String, String> = components
                    .iter()
                    .filter_map(|c| {
                        let text = texts.get(&flux_bundle::kustomization(c))?;
                        Some(((*c).to_owned(), flux_bundle::shipped(text, c)?))
                    })
                    .collect();
                let fixes = flux_bundle::verified(&controller_fixes, &shipped);
                if !fixes.is_empty() {
                    verified.push((release, fixes));
                }
            }
            if verified.is_empty() {
                continue;
            }
            let fixes: Vec<String> = verified
                .iter()
                .flat_map(|(_, fixes)| fixes.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let evaluation = match eval.evaluate_bundle_fix(
                &dep.dependency,
                catalog,
                ctx.now,
                &overrides,
                &|version| {
                    verified
                        .iter()
                        .find(|(release, _)| same(release, version))
                        .map(|(_, fixes)| fixes.clone())
                        .unwrap_or_default()
                },
            ) {
                Ok(evaluation) => evaluation,
                Err(e) => {
                    report.warnings.push(package_warning(&dep.dependency, e));
                    continue;
                }
            };
            // A release `security.apply` refuses leaves the routine
            // proposals as they were.
            if evaluation.updates.iter().all(|u| u.fixes.is_empty()) {
                continue;
            }
            let rows = files.entry(file).or_default();
            let advisories: Vec<_> = rows
                .iter()
                .filter_map(|row| row.metadata.as_ref())
                .flat_map(|metadata| &metadata.advisories)
                .filter(|advisory| fixes.contains(&advisory.id))
                .cloned()
                .collect();
            let Some(row) = rows.iter_mut().find(|row| {
                row.manager == dep.manager
                    && row.package == dep.package
                    && row.current.value.as_deref() == Some(dep.current.as_str())
            }) else {
                continue;
            };
            let label = ctx
                .config
                .map(|c| c.security.label.as_str())
                .unwrap_or_default();
            row.updates = evaluation.updates;
            for update in &mut row.updates {
                if !update.fixes.is_empty() {
                    security_label(&mut update.policy, label);
                }
            }
            if let Some(metadata) = &mut row.metadata {
                metadata.held_back = evaluation.held_back;
                for advisory in advisories {
                    if !metadata.advisories.contains(&advisory) {
                        metadata.advisories.push(advisory);
                    }
                }
            }
        }
    }
}

/// Only applies to packages inside images. The publisher's own release
/// advisories and direct dependency advisories qualify at any severity.
fn urgent_image_fix(advisory: &patchula_report::Advisory) -> bool {
    use patchula_words::Severity;
    match advisory.severity {
        Some(Severity::Critical | Severity::High) => true,
        Some(Severity::Moderate | Severity::Low) | None => false,
    }
}

/// Give a security fix the configured `label`, once.
fn security_label(policy: &mut Option<std::sync::Arc<patchula_report::UpdatePolicy>>, label: &str) {
    if let Some(policy) = policy
        && !label.is_empty()
        && !policy.labels.iter().any(|l| l == label)
    {
        std::sync::Arc::make_mut(policy)
            .labels
            .push(label.to_owned());
    }
}

/// A notice that `available` is out for `dep` without a proposal for it.
fn notice(
    dep: &Dep,
    available: String,
    compare_url: Option<String>,
    reason: Option<String>,
) -> patchula_report::Notice {
    patchula_report::Notice {
        manager: dep.manager,
        path: dep.file.clone(),
        line: Some(dep.location.line),
        name: dep.name.clone(),
        package: dep.package.clone(),
        current: dep.current.clone(),
        compare_url,
        available,
        reason,
    }
}

/// Repository and OSV records may describe one vulnerability under
/// different IDs. Prefer the repository record with its fixed tag, keeping
/// OSV's package-level IDs on the comparison for inspection.
fn merge_image_advisories(
    advisories: &mut Vec<patchula_report::Advisory>,
    images: Vec<patchula_report::Advisory>,
    proposals: &mut [patchula_report::Update],
) {
    let mut canonical = BTreeMap::new();
    for image in images {
        if let Some(existing) = advisories.iter_mut().find(|a| {
            a.id == image.id
                || a.aliases.contains(&image.id)
                || image.aliases.contains(&a.id)
                || same_cve(&a.aliases, &image.aliases)
        }) {
            canonical.insert(image.id.clone(), existing.id.clone());
            for alias in std::iter::once(image.id).chain(image.aliases) {
                if alias != existing.id && !existing.aliases.contains(&alias) {
                    existing.aliases.push(alias);
                }
            }
            existing.severity = existing.severity.or(image.severity);
            existing.summary = existing.summary.take().or(image.summary);
        } else {
            advisories.push(image);
        }
    }
    for proposal in proposals {
        for id in &mut proposal.fixes {
            if let Some(replacement) = canonical.get(id) {
                id.clone_from(replacement);
            }
        }
        proposal.fixes.sort();
        proposal.fixes.dedup();
    }
    advisories.sort();
}

/// A distribution notice covering several CVEs is not an alias for
/// every other advisory that references one of them.
fn same_cve(left: &[String], right: &[String]) -> bool {
    fn single(aliases: &[String]) -> Option<&str> {
        let mut cves = aliases.iter().filter(|id| id.starts_with("CVE-"));
        let first = cves.next()?;
        cves.next().is_none().then_some(first)
    }
    single(left).is_some_and(|id| single(right) == Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_ids_and_aliases_count_once_across_checks_and_updates() {
        let advisory = |id: &str, aliases: &[&str]| patchula_report::Advisory {
            id: id.into(),
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
            fixed_in: None,
            severity: None,
            url: String::new(),
            summary: None,
        };
        let mut source = vec![advisory("GHSA-A", &["CVE-1"])];
        source[0].fixed_in = Some("3.5.0".into());
        let images = vec![
            advisory("GHSA-A", &[]),
            advisory("GO-A", &["CVE-1"]),
            advisory("DSA-B", &["CVE-1", "CVE-2"]),
            advisory("GO-C", &["GHSA-C"]),
        ];
        let proposal = |fixes: &[&str]| {
            serde_json::from_value::<patchula_report::Update>(serde_json::json!({
                "updateType":"patch", "fixes": fixes
            }))
            .unwrap()
        };
        let mut updates = [proposal(&["GHSA-A", "GO-A", "DSA-B"]), proposal(&["GO-C"])];
        merge_image_advisories(&mut source, images, &mut updates);
        assert_eq!(source.len(), 3);
        assert_eq!(updates[0].fixes, ["DSA-B", "GHSA-A"]);
        assert_eq!(updates[1].fixes, ["GO-C"]);
        let merged = source.iter().find(|a| a.id == "GHSA-A").unwrap();
        assert_eq!(merged.fixed_in.as_deref(), Some("3.5.0"));
        assert!(merged.aliases.iter().any(|id| id == "GO-A"));
        let mut routine = proposal(&[]);
        routine.image = Some(Box::new(patchula_report::ImageCheck {
            state: patchula_report::ImageState::Checked,
            fixed: vec![patchula_report::ImageAdvisory {
                id: "GO-A".into(),
                ..Default::default()
            }],
            ..Default::default()
        }));
        assert!(routine.fixes_advisory(merged));
        assert!(!routine.fixes_advisory(source.iter().find(|a| a.id == "DSA-B").unwrap()));
    }
}
