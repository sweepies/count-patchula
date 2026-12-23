//! Evaluate one catalog. Admission reads each version once, ranking asks
//! for dates in track order, and writing can fall back to a lower version.
use super::*;
use std::collections::BTreeSet;

pub(super) struct Scan<'a> {
    evaluator: &'a Evaluator,
    dep: &'a Dependency,
    catalog: &'a Catalog,
    scheme: Ecosystem,
    now: DateTime<Utc>,
    overrides: &'a BTreeSet<(String, String)>,
    fixes: &'a dyn Fn(&str) -> Vec<String>,
    wanted: BTreeSet<String>,
    held_back: Vec<HeldBack>,
    unread: Vec<(String, Update)>,
}

struct Policies<'a> {
    routine: Vec<(Update, Effective<'a>)>,
    secured: Vec<(Update, Effective<'a>)>,
    unfiltered: Vec<(Update, Effective<'a>)>,
}

/// A security alternative ranked by the number of advisories it resolves.
struct FixCandidate<'v> {
    parsed: Parsed,
    version: &'v Version,
    normalized: String,
    kind: Update,
    fixed: usize,
}

struct Admission<'v, 'p> {
    admitted: Vec<Admitted<'v, 'p>>,
    fix_candidates: Vec<FixCandidate<'v>>,
    rejected: Vec<patchula_report::RejectedVersion>,
    pin: Result<Option<(&'v Version, &'p Effective<'p>)>>,
}

struct Ranking<'v, 'p> {
    tracks: Vec<Vec<usize>>,
    checked: Vec<Option<Check>>,
    best: Vec<Admitted<'v, 'p>>,
}

impl<'a> Scan<'a> {
    pub(super) fn new(
        evaluator: &'a Evaluator,
        dep: &'a Dependency,
        catalog: &'a Catalog,
        now: DateTime<Utc>,
        overrides: &'a BTreeSet<(String, String)>,
        fixes: &'a dyn Fn(&str) -> Vec<String>,
    ) -> Self {
        Self {
            evaluator,
            dep,
            catalog,
            scheme: Ecosystem::of(dep.scheme, dep.source),
            now,
            overrides,
            fixes,
            wanted: BTreeSet::new(),
            held_back: Vec::new(),
            unread: Vec::new(),
        }
    }

    fn want(&mut self, version: &Version) {
        self.wanted.insert(version.version.clone());
    }

    fn require_dates(&mut self) -> std::result::Result<(), EvaluationError> {
        if self.wanted.is_empty() {
            Ok(())
        } else {
            Err(EvaluationError::NeedsDates(std::mem::take(
                &mut self.wanted,
            )))
        }
    }
    // `candidate_order`, reading a pending release's date only where it
    // breaks a tie: between two releases of the same text.
    fn ordered(&mut self, a: &Parsed, av: &Version, b: &Parsed, bv: &Version) -> Ordering {
        let scheme = self.scheme;
        if (av.pending || bv.pending) && av.version == bv.version && scheme.order(a, b).is_eq() {
            for version in [av, bv].into_iter().filter(|v| v.pending) {
                self.want(version);
            }
        }
        candidate_order(scheme, a, av, b, bv)
    }
    // The release channel's part of eligibility, which reads no date.
    fn channel_admits(&self, selected: &str, effective: &Effective<'_>) -> Result<bool> {
        let scheme = self.scheme;
        let catalog = self.catalog;
        // A lock-only update of `lts` stays on what it selects.
        let selects_lts =
            self.dep.proposing().written == Written::Request && self.dep.current == "lts";
        if effective.policy.channel == ReleaseChannel::Lts || selects_lts {
            let lts = catalog
                .dist_tags
                .get("lts")
                .and_then(|v| scheme.parse(v).ok())
                .ok_or_else(|| "catalog has no LTS channel evidence".to_owned())?;
            return Ok(scheme
                .parse(selected)
                .is_ok_and(|v| v.0.major == lts.0.major));
        }
        Ok(true)
    }
    // A check that reads no date but fails for a pending release fails
    // only if the release exists, so the failure asks for it instead.
    fn guarded(&mut self, version: &Version, checked: Result<bool>) -> Result<bool> {
        match checked {
            Err(_) if version.pending => {
                self.want(version);
                Ok(false)
            }
            checked => checked,
        }
    }
    fn eligible(
        &mut self,
        version: &Version,
        selected: &str,
        kind: Update,
        effective: &Effective<'_>,
    ) -> Result<Check> {
        let overrides = self.overrides;
        let now = self.now;
        match self.channel_admits(selected, effective) {
            Ok(false) => return Ok(Check::Ineligible),
            // Whether a pending release fails the check rests on it
            // existing.
            Err(error) if !version.pending => return Err(error),
            _ => {}
        }
        // A pending release may not exist, so it is wanted whatever
        // the wait: eager dating would have dropped one the source
        // cannot describe.
        if version.pending {
            self.want(version);
            return Ok(Check::Pending);
        }
        // The gate chooses proposals; it never removes extracted/current releases.
        // A dashboard tick narrows the wait to a committed cooldown's:
        // what the repository commits, the Count cannot waive.
        let gated = overrides.contains(&(selected.into(), kind.to_string()));
        let wait = if gated {
            effective.floor.as_ref().map_or(0, |(_, c)| c.hours)
        } else {
            effective.policy.wait_hours
        };
        // An unchecked release's date is unknown, not absent: it waits
        // until a lookup reads it, never skips the wait.
        if version.unchecked && wait > 0 {
            self.unread.push((selected.into(), kind));
            return Ok(Check::Ineligible);
        }
        let Some(published) = version.published_at.filter(|_| wait > 0) else {
            return Ok(Check::Eligible);
        };
        let published = published.at();
        let until = eligible_at(published, wait);
        if until <= now {
            return Ok(Check::Eligible);
        }
        self.held_back.push(HeldBack {
            version: selected.into(),
            versions: vec![selected.into()],
            update_type: kind,
            published_at: timestamp(published),
            eligible_at: timestamp(until),
            target_eligible_at: Some(timestamp(until)),
            // A hold reports the cooldown only when the floor decides
            // the wait: always once ticked, otherwise when the cooldown
            // is the longer of the two.
            cooldown: effective
                .floor
                .as_ref()
                .filter(|(rules, cooldown)| gated || cooldown.hours >= *rules)
                .map(|(_, cooldown)| patchula_report::Cooldown {
                    hours: cooldown.hours,
                    file: cooldown.file.clone(),
                }),
        });
        Ok(Check::Ineligible)
    }

    pub(super) fn evaluate(mut self) -> EvaluationResult {
        let dep = self.dep;
        let catalog = self.catalog;
        let scheme = self.scheme;
        let proposing = dep.proposing();
        if dep.source == Source::Nix {
            return self.flake();
        }
        let extractor = self.evaluator.extractor(dep)?;
        let normalize =
            |text: &str| -> Option<String> { extracted(extractor.as_ref(), text).map(Into::into) };
        let resolved = self.evaluator.resolved_current_version(dep, catalog)?;
        let current = resolved
            .as_deref()
            .or(dep.resolved.as_deref())
            .unwrap_or(&dep.current);
        let current = normalize(current).unwrap_or_else(|| current.into());
        // Dist-tags and mise's latest are intentionally floating values. Exact
        // policy can pin them without pretending a resolved version was known.
        let latest = if dep.kind == DependencyKind::Tool && dep.current == "latest" {
            self.evaluator
                .latest_target(dep, catalog, scheme, &normalize)?
        } else {
            None
        };
        let tag_target = catalog
            .dist_tags
            .get(&dep.current)
            .and_then(|v| normalize(v))
            .or(latest);
        // A lockfile already says which release `latest` is: only an exact
        // policy writes it into the manifest.
        let locked = proposing.written == Written::Request
            && dep.resolved.is_some()
            && self.evaluator.effective(dep, Update::Pin)?.policy.versions != VersionPolicy::Exact;
        if let Some(target) = tag_target.filter(|_| !locked) {
            return self.tag(target, resolved, normalize);
        }
        let baseline = scheme
            .parse(&current)
            .ok()
            .or_else(|| scheme.floor(&dep.current, &current));
        // Branch and opaque refs are preserved. Their digest is proposed through
        // digest_proposal after the engine resolves that same ref.
        if baseline.is_none() && (proposing.unversioned.opaque || scheme == Ecosystem::Docker) {
            return Ok(Evaluation {
                resolved_current: Some(resolved),
                ..Default::default()
            });
        }
        let baseline = baseline
            .or_else(|| {
                catalog
                    .dist_tags
                    .get(&dep.current)
                    .and_then(|v| scheme.parse(v).ok())
            })
            .ok_or_else(|| {
                format!(
                    "{}: cannot classify current value {}",
                    dep.name, dep.current
                )
            })?;
        // The current version is a prerelease by its syntax, or because its
        // source marks it one.
        let marked = |v: &&Version| {
            v.prerelease && normalize(&v.version).as_deref() == Some(current.as_str())
        };
        let current_prerelease = !baseline.0.pre.is_empty()
            || catalog
                .versions
                .iter()
                .filter(|v| !v.pending)
                .any(|v| marked(&v));
        // Only a pending release says so: whether it exists decides.
        if !current_prerelease {
            for version in catalog.versions.iter().filter(|v| v.pending).filter(marked) {
                self.want(version);
            }
            self.require_dates()?;
        }

        let policies = self.policies()?;
        let Admission {
            admitted,
            fix_candidates,
            rejected,
            pin,
        } = self.admit(&baseline, current_prerelease, extractor.as_ref(), &policies)?;
        let ranking = self.rank(
            &baseline,
            &admitted,
            current_prerelease,
            fix_candidates,
            &policies,
        )?;
        let (updates, not_proposed) = self.proposals(&baseline, &admitted, ranking, pin)?;
        Ok(self.finish(updates, not_proposed, resolved, &policies.routine, rejected))
    }

    fn flake(mut self) -> EvaluationResult {
        let dep = self.dep;
        let catalog = self.catalog;
        let now = self.now;
        // A flake input follows whatever its reference resolves to now, so its
        // only update is a new locked revision, dated by that commit.
        let effective = self.evaluator.effective(dep, Update::Digest)?;
        let Some((version, digest)) = catalog
            .versions
            .first()
            .and_then(|v| Some((v, v.digest.as_deref()?.to_owned())))
            .filter(|(_, digest)| effective.policy.active && dep.digest.as_deref() != Some(digest))
        else {
            return Ok(Evaluation::default());
        };
        match self.eligible(version, &digest, Update::Digest, &effective)? {
            Check::Eligible => {}
            Check::Pending => return Err(EvaluationError::NeedsDates(self.wanted)),
            Check::Ineligible => {
                return Ok(Evaluation {
                    updates: Vec::new(),
                    held_back: self.held_back,
                    ..Default::default()
                });
            }
        }
        let mut update =
            self.evaluator
                .proposal(None, None, Some(digest), Update::Digest, &effective.policy);
        update.release_age = release_age(version, now);
        Ok(Evaluation {
            updates: vec![update],
            held_back: self.held_back,
            ..Default::default()
        })
    }

    fn tag(
        mut self,
        target: String,
        resolved: Option<String>,
        normalize: impl Fn(&str) -> Option<String>,
    ) -> EvaluationResult {
        let dep = self.dep;
        let catalog = self.catalog;
        let scheme = self.scheme;
        let now = self.now;

        let effective = self.evaluator.effective(dep, Update::Pin)?;
        if effective.policy.active
            && effective.policy.versions == VersionPolicy::Exact
            && permitted_matches(effective.permitted, scheme, &target)?
        {
            let ceiling = scheme.parse(&target).map_err(|e| e.to_string())?;
            let mut candidates: Vec<_> = catalog
                .versions
                .iter()
                .filter(|v| !v.yanked && !v.deprecated)
                .filter_map(|v| {
                    let text = normalize(&v.version)?;
                    let parsed = scheme.parse(&text).ok()?;
                    Some((v, text, parsed))
                })
                .filter(|(_, _, p)| scheme.order(p, &ceiling) != Ordering::Greater)
                .collect();
            candidates.sort_by(|a, b| self.ordered(&b.2, b.0, &a.2, a.0));
            let mut selected = None;
            for (version, value, parsed) in candidates {
                if !self.guarded(
                    version,
                    effective.permits_release(
                        scheme,
                        &value,
                        &parsed,
                        version,
                        !ceiling.0.pre.is_empty(),
                    ),
                )? {
                    continue;
                }
                match self.eligible(version, &value, Update::Pin, &effective)? {
                    Check::Eligible => {
                        selected = Some((version, value));
                        break;
                    }
                    Check::Pending => break,
                    Check::Ineligible => {}
                }
            }
            self.require_dates()?;
            let Some((version, target)) = selected else {
                return Ok(Evaluation {
                    updates: Vec::new(),
                    held_back: summarize(self.held_back, scheme),
                    resolved_current: Some(resolved),
                    ..Default::default()
                });
            };
            let mut update = self.evaluator.proposal(
                Some(
                    scheme
                        .new_range(&dep.current, &target, VersionPolicy::Exact)
                        .map_err(|e| e.to_string())?,
                ),
                Some(target),
                None,
                Update::Pin,
                &effective.policy,
            );
            update.release_age = release_age(version, now);
            return Ok(Evaluation {
                updates: vec![update],
                held_back: summarize(self.held_back, scheme),
                resolved_current: Some(resolved),
                ..Default::default()
            });
        }
        Ok(Evaluation {
            resolved_current: Some(resolved),
            ..Default::default()
        })
    }

    fn policies(&self) -> Result<Policies<'a>> {
        let dep = self.dep;
        let policies = Update::ALL
            .iter()
            .copied()
            .filter(|kind| *kind != Update::Digest)
            .map(|kind| {
                self.evaluator
                    .effective(dep, kind)
                    .map(|effective| (kind, effective))
            })
            .collect::<Result<Vec<_>>>()?;
        let secured = policies
            .iter()
            .cloned()
            .map(|(kind, effective)| (kind, self.evaluator.secured(effective)))
            .collect::<Vec<_>>();
        // The lowest fix answers to neither `permitted` nor `channel`.
        let unfiltered = secured
            .iter()
            .cloned()
            .map(|(kind, mut effective)| {
                effective.permitted = None;
                effective.policy.channel = patchula_words::ReleaseChannel::Stable;
                (kind, effective)
            })
            .collect::<Vec<_>>();

        Ok(Policies {
            routine: policies,
            secured,
            unfiltered,
        })
    }

    /// A satisfying release can pin an npm range. A version already
    /// resolved in the lock need only exist, regardless of its age.
    fn range_pin(
        &mut self,
        version: &Version,
        range: &patchula_versioning::Requirement,
        effective: &Effective<'_>,
    ) -> Result<Option<Parsed>> {
        if !effective.policy.active
            || version.deprecated
            || version.yanked
            || !self.guarded(
                version,
                permitted_matches(effective.permitted, self.scheme, &version.version),
            )?
        {
            return Ok(None);
        }
        let Ok(parsed) = self.scheme.parse(&version.version) else {
            return Ok(None);
        };
        if !self.guarded(
            version,
            range.satisfies(&version.version).map_err(|e| e.to_string()),
        )? {
            return Ok(None);
        }
        if self.dep.resolved.as_deref() == Some(version.version.as_str()) {
            if version.pending {
                self.want(version);
                return Ok(None);
            }
            return Ok(Some(parsed));
        }
        let check = self.eligible(version, &version.version, Update::Pin, effective)?;
        Ok((check == Check::Eligible).then_some(parsed))
    }

    fn admit<'p>(
        &mut self,
        baseline: &Parsed,
        current_prerelease: bool,
        extractor: Option<&Regex>,
        policy: &'p Policies<'a>,
    ) -> std::result::Result<Admission<'a, 'p>, EvaluationError> {
        let dep = self.dep;
        let scheme = self.scheme;
        let catalog = self.catalog;
        let proposing = dep.proposing();
        let fixes = self.fixes;
        let normalize = |text: &str| extracted(extractor, text).map(str::to_owned);
        let policies = &policy.routine;
        let secured = &policy.secured;
        let pinned = &policies
            .iter()
            .find(|(kind, _)| *kind == Update::Pin)
            .expect("Pin is among the policies")
            .1;
        let mut fix_candidates = Vec::new();
        // Releases past every filter that reads no date, in catalog order;
        // their dates are read below, newest first per track, and only as
        // far as a decision needs them.
        let mut admitted: Vec<Admitted<'_, '_>> = Vec::new();
        // `lookup_evidence`'s rejected releases, gathered in the same pass:
        // it compares against the declared current version, not `baseline`.
        let evidence_baseline = scheme
            .parse(dep.resolved.as_deref().unwrap_or(&dep.current))
            .ok();
        let mut rejected = Vec::new();
        // An npm range under exact versions is also pinned to its highest
        // satisfying release, which this same pass looks for. A declared
        // value that is no npm range at all is an evaluation error; it, or
        // the first error the pin's search meets, is reported where the
        // search's answer is used, after everything that comes before it.
        let pins_range = scheme == Ecosystem::Npm
            && pinned.policy.versions == VersionPolicy::Exact
            && scheme.parse(&dep.current).is_err();
        let pin_range = pins_range
            .then(|| scheme.requirement(&dep.current).ok())
            .flatten();
        let mut pin_error = pins_range
            .then(|| scheme.satisfies(&dep.current, "0.0.0").err())
            .flatten()
            .map(|e| e.to_string());
        let pin_secure = secured
            .iter()
            .find(|(kind, _)| *kind == Update::Pin)
            .map(|(_, policy)| policy);
        let mut pin_selected: Option<(&Version, Parsed, &Effective<'_>)> = None;
        // The policy a release the declared range allows moves the lock
        // under, where the dependency has a lock to move.
        let relocks = proposing
            .lock
            .locked(dep.resolved.as_deref())
            .and_then(|_| policies.iter().find(|(kind, _)| *kind == Update::Lockfile))
            .map(|(_, effective)| effective.policy.versions)
            .filter(|versions| *versions != VersionPolicy::Exact);
        // A catalog its source sorted newest first under this scheme lists
        // nothing this pass reads after its first release at or below both
        // baselines, so the pass stops there. An extraction pattern reads
        // other text than the sort did, and the pin's search reads every
        // release.
        let stop_at = (catalog.sorted.scheme() == Some(scheme)
            && extractor.is_none()
            && !pins_range)
            .then(|| match &evidence_baseline {
                Some(evidence) if scheme.order(evidence, baseline).is_lt() => evidence,
                _ => baseline,
            });
        let past = |parsed: &Parsed| {
            stop_at.is_some_and(|stop| scheme.order(parsed, stop) != Ordering::Greater)
        };
        for version in &catalog.versions {
            if let Some(range) = &pin_range
                && pin_error.is_none()
            {
                let effective = match pin_secure {
                    Some(secure) if !fixes(&version.version).is_empty() => secure,
                    _ => pinned,
                };
                match self.range_pin(version, range, effective) {
                    Ok(Some(parsed)) => {
                        if pin_selected.as_ref().is_none_or(|(previous, p, _)| {
                            candidate_order(scheme, &parsed, version, p, previous).is_gt()
                        }) {
                            pin_selected = Some((version, parsed, effective));
                        }
                    }
                    Ok(None) => {}
                    Err(error) => pin_error = Some(error),
                }
            }
            if version.yanked || version.deprecated {
                if let Some(value) = extracted(extractor, &version.version)
                    && let Some(baseline) = &evidence_baseline
                    && let Ok(v) = scheme.parse(value)
                {
                    if scheme.order(&v, baseline).is_gt() {
                        rejected.push(rejected_version(version, value));
                    } else if past(&v) {
                        break;
                    }
                }
                continue;
            }
            let Some(normalized) = normalize(&version.version) else {
                continue;
            };
            let Ok(parsed) = scheme.parse(&normalized) else {
                continue;
            };
            if scheme.order(&parsed, baseline) != Ordering::Greater {
                if past(&parsed) {
                    break;
                }
                continue;
            }
            // Only Actions float a short tag such as v4 along its release line;
            // an APM tag names one release.
            if proposing.short_tags == ShortTags::Floating
                && numeric_fields(&dep.current).is_some_and(|n| n < 3)
                && numeric_prefix(&dep.current, &normalized)
            {
                // The same floating alias changes only its digest. Emitting a
                // patch/minor as well duplicates that update and can invent a
                // zero-filled baseline when no full tag matches the pinned SHA.
                continue;
            }
            if !scheme.same_release_line(
                baseline,
                baseline.2.as_deref().unwrap_or(&dep.current),
                &parsed,
                &normalized,
            ) {
                continue;
            }
            let fixed = fixes(&normalized).len();
            let kind = if pin_range
                .as_ref()
                .is_some_and(|range| range.matches(&parsed).unwrap_or(false))
            {
                Update::Pin
            } else if let Some(versions) = relocks
                // A security fix keeps its own class, so rules that turn
                // lockfile updates off or delay them do not hold it.
                && fixed == 0
                && self
                    .written(version, &normalized, versions)
                    .is_ok_and(|value| value.as_ref() == Some(&dep.current))
            {
                Update::Lockfile
            } else {
                scheme.classify(baseline, &parsed)
            };
            if fixed > 0 && self.evaluator.config.security.lowest_fix {
                fix_candidates.push(FixCandidate {
                    parsed: parsed.clone(),
                    version,
                    normalized: normalized.clone(),
                    kind,
                    fixed,
                });
            }
            let effective = &if fixed == 0 { policies } else { secured }
                .iter()
                .find(|(update, _)| *update == kind)
                .expect("version classification")
                .1;
            if !effective.policy.active
                || !self.guarded(
                    version,
                    effective.permits_release(
                        scheme,
                        &normalized,
                        &parsed,
                        version,
                        current_prerelease,
                    ),
                )?
            {
                continue;
            }
            if proposing.range == Range::Support
                && effective.policy.versions == VersionPolicy::Preserve
            {
                // A supported runtime interval is not an installed-version
                // pin. Widening its ceiling needs compatibility evidence.
                continue;
            }
            if !self.guarded(version, self.channel_admits(&normalized, effective))? {
                continue;
            }
            admitted.push(Admitted {
                parsed,
                version,
                normalized,
                kind,
                effective,
            });
        }
        // A range pin's search asked for dates as it went.
        self.require_dates()?;

        let pin = match pin_error {
            Some(error) => Err(error),
            None => Ok(pin_selected.map(|(v, _, policy)| (v, policy))),
        };
        Ok(Admission {
            admitted,
            fix_candidates,
            rejected,
            pin,
        })
    }

    fn check_at(
        &mut self,
        candidate: &Admitted<'_, '_>,
        checked: &mut Option<Check>,
    ) -> Result<Check> {
        if let Some(check) = checked {
            return Ok(*check);
        }
        let check = self.eligible(
            candidate.version,
            &candidate.normalized,
            candidate.kind,
            candidate.effective,
        )?;
        *checked = Some(check);
        Ok(check)
    }

    fn rank<'p>(
        &mut self,
        baseline: &Parsed,
        admitted: &[Admitted<'a, 'p>],
        current_prerelease: bool,
        mut fix_candidates: Vec<FixCandidate<'a>>,
        policies: &'p Policies<'a>,
    ) -> std::result::Result<Ranking<'a, 'p>, EvaluationError> {
        let scheme = self.scheme;
        let fixes = self.fixes;
        let proposing = self.dep.proposing();
        let unfiltered = &policies.unfiltered;
        // Tracks (`same_track`) in order of first appearance, each newest
        // first; a stable sort keeps catalog order among equals, so the
        // first eligible release of a track is the one an eager pass over
        // every release would have kept as its best.
        let mut tracks: Vec<Vec<usize>> = Vec::new();
        for (index, candidate) in admitted.iter().enumerate() {
            let track = tracks.iter_mut().find(|track| {
                let first = &admitted[track[0]];
                same_track(
                    baseline,
                    (&first.parsed, first.kind),
                    (&candidate.parsed, candidate.kind),
                )
            });
            match track {
                Some(track) => track.push(index),
                None => tracks.push(vec![index]),
            }
        }
        for track in &mut tracks {
            track.sort_by(|&a, &b| {
                let (a, b) = (&admitted[a], &admitted[b]);
                self.ordered(&b.parsed, b.version, &a.parsed, a.version)
            });
        }
        // Each admitted release's check, once made: a release is checked at
        // most once, so its hold is reported once, as an eager pass would.
        let mut checked: Vec<Option<Check>> = vec![None; admitted.len()];
        // Each track's best: its first eligible release. The newer ones are
        // checked on the way, so their holds are reported; the older ones
        // are checked only when a decision below reads them. A pending
        // release stops its track this round, with a window of the pending
        // releases after it as long as the holds already met, so a long
        // run of fresh releases takes few rounds.
        let mut best = Vec::with_capacity(3);
        for track in &tracks {
            let mut held = 0;
            for (position, &index) in track.iter().enumerate() {
                match self.check_at(&admitted[index], &mut checked[index])? {
                    Check::Eligible => {
                        best.push(admitted[index].clone());
                        break;
                    }
                    Check::Ineligible => held += 1,
                    Check::Pending => {
                        for &next in track[position + 1..]
                            .iter()
                            .filter(|&&next| admitted[next].version.pending)
                            .take(held)
                        {
                            self.want(admitted[next].version);
                        }
                        break;
                    }
                }
            }
        }
        self.require_dates()?;
        // When no proposal fixes as much as some release could, also propose
        // the lowest release that fixes the most.
        let covered = best
            .iter()
            .map(|candidate| fixes(&candidate.normalized).len())
            .max()
            .unwrap_or(0);
        // Whether the pass runs can rest on a pending candidate existing.
        let fixes_more = fix_candidates
            .iter()
            .any(|c| c.fixed > covered && !c.version.pending);
        if !fixes_more {
            for candidate in fix_candidates.iter().filter(|c| c.fixed > covered) {
                self.want(candidate.version);
            }
            self.require_dates()?;
        }
        if fixes_more {
            fix_candidates.sort_by(|a, b| {
                b.fixed
                    .cmp(&a.fixed)
                    .then_with(|| scheme.order(&a.parsed, &b.parsed))
            });
            for FixCandidate {
                parsed,
                version,
                normalized,
                kind,
                ..
            } in fix_candidates
            {
                let effective = &unfiltered
                    .iter()
                    .find(|(update, _)| *update == kind)
                    .expect("version classification")
                    .1;
                if !effective.policy.active
                    || (prerelease(&parsed, version) && !current_prerelease)
                    || (proposing.range == Range::Support
                        && effective.policy.versions == VersionPolicy::Preserve)
                {
                    continue;
                }
                match self.eligible(version, &normalized, kind, effective)? {
                    Check::Eligible => {
                        best.push(Admitted {
                            parsed,
                            version,
                            normalized,
                            kind,
                            effective,
                        });
                        break;
                    }
                    Check::Pending => break,
                    Check::Ineligible => {}
                }
            }
            self.require_dates()?;
        }

        Ok(Ranking {
            tracks,
            checked,
            best,
        })
    }

    /// None means the declaration is compound and needs a human edit.
    fn written(
        &self,
        version: &Version,
        target: &str,
        policy: VersionPolicy,
    ) -> Result<Option<String>> {
        let dep = self.dep;
        let proposing = dep.proposing();
        let current = &dep.current;
        let scheme = self.scheme;
        match proposing.written {
            Written::TagAtPrecision => return Ok(Some(action_value(current, &version.version))),
            Written::VersionAtPrecision => return Ok(Some(action_value(current, target))),
            Written::Tag => return Ok(Some(version.version.clone())),
            Written::Request if policy != VersionPolicy::Exact => {
                return Ok(Some(if patchula_mise::request::allows(current, target) {
                    current.clone()
                } else {
                    action_value(current, target)
                }));
            }
            Written::Range | Written::Request => {}
        }
        let widen = proposing.range == Range::Peer && policy == VersionPolicy::Widen;
        if widen || proposing.keeps_satisfied {
            let parsed = scheme.parse(target).map_err(|e| e.to_string())?;
            if scheme.matches(current, &parsed).unwrap_or(false) {
                return Ok(Some(current.clone()));
            }
            if widen {
                let major = parsed.0.major;
                let minor = if major == 0 { parsed.0.minor } else { 0 };
                let patch = if major == 0 && minor == 0 {
                    parsed.0.patch
                } else {
                    0
                };
                return Ok(Some(format!("{current} || ^{major}.{minor}.{patch}")));
            }
        }
        match scheme.new_range(current, target, policy) {
            Ok(value) => Ok(Some(value)),
            Err(patchula_versioning::Error::Compound(_)) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn proposals(
        &mut self,
        baseline: &Parsed,
        admitted: &[Admitted<'_, '_>],
        ranking: Ranking<'_, '_>,
        pin: Result<Option<(&Version, &Effective<'_>)>>,
    ) -> std::result::Result<(Vec<Proposal>, Vec<NotProposed>), EvaluationError> {
        let Ranking {
            tracks,
            mut checked,
            best,
        } = ranking;
        let dep = self.dep;
        let scheme = self.scheme;
        let now = self.now;
        let proposing = dep.proposing();
        let fixes = self.fixes;
        let mut not_proposed = Vec::new();
        let mut result = Vec::with_capacity(best.len() + 1);
        // Each best release, then the eligible releases of its track below
        // it, newest first: the ones tried when its declaration cannot be
        // rewritten for it. They are checked only when reached.
        'tracks: for top in best {
            let mut reported = false;
            let track = tracks
                .iter()
                .find(|track| {
                    let first = &admitted[track[0]];
                    same_track(
                        baseline,
                        (&top.parsed, top.kind),
                        (&first.parsed, first.kind),
                    )
                })
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut lower = track.iter();
            let mut first = Some((top.version, top.normalized, top.kind, top.effective));
            loop {
                // The best first; past it, the next eligible release below
                // it, found only when the one before was not proposed.
                let entry = match first.take() {
                    Some(entry) => Some(entry),
                    None => {
                        let mut found = None;
                        for &index in lower.by_ref() {
                            let candidate = &admitted[index];
                            if !self
                                .ordered(
                                    &candidate.parsed,
                                    candidate.version,
                                    &top.parsed,
                                    top.version,
                                )
                                .is_lt()
                            {
                                continue;
                            }
                            match self.check_at(&admitted[index], &mut checked[index])? {
                                Check::Eligible => {
                                    found = Some((
                                        candidate.version,
                                        candidate.normalized.clone(),
                                        candidate.kind,
                                        candidate.effective,
                                    ));
                                    break;
                                }
                                Check::Pending => break,
                                Check::Ineligible => {}
                            }
                        }
                        found
                    }
                };
                let Some((version, normalized, kind, effective)) = entry else {
                    break;
                };
                let Some(new_value) =
                    self.written(version, &normalized, effective.policy.versions)?
                else {
                    // Report the newest unwriteable release once and try its predecessors.
                    if !reported {
                        reported = true;
                        not_proposed.push(NotProposed {
                            version: normalized,
                            reason: format!("the constraint `{}` cannot be rewritten to allow it without guessing", dep.current),
                        });
                    }
                    continue;
                };
                // A release the declared range already allows leaves the manifest
                // alone. With a committed lockfile it still moves the lock to the
                // target; without one there is nothing to change.
                let in_range = new_value == dep.current;
                let lock_only = in_range
                    && proposing.lock.locked(dep.resolved.as_deref()).is_some()
                    && effective.policy.versions != VersionPolicy::Exact;
                if in_range
                    && !lock_only
                    && (proposing.lock.keeps_ranges
                        || matches!(scheme, Ecosystem::Maven | Ecosystem::Nuget)
                        || proposing.runtime_toolchain)
                {
                    // The daily refresh moves the lock, when there is one.
                    continue 'tracks;
                }
                let mut update = self.evaluator.proposal(
                    (!lock_only).then_some(new_value),
                    Some(normalized),
                    if (effective.digest || proposing.pin.checksum) && proposing.pin.from_catalog {
                        version.digest.as_deref().map(str::to_owned)
                    } else {
                        None
                    },
                    kind,
                    &effective.policy,
                );
                update.release_age = release_age(version, now);
                update.fixes = fixes(update.new_version.as_deref().unwrap_or_default());
                // A fix inside the repository's cooldown was held by nothing;
                // the report names the hold it bypassed so the lockfile run
                // lets Cargo take it.
                update.cooldown = inside_cooldown(dep, version.published_at, now);
                result.push(update);
                break;
            }
        }
        self.require_dates()?;
        if let Some((v, effective)) = pin? {
            let value = scheme
                .new_range(&dep.current, &v.version, VersionPolicy::Exact)
                .map_err(|e| e.to_string())?;
            if !result
                .iter()
                .any(|p| p.new_version.as_deref() == Some(&v.version))
            {
                let mut update = self.evaluator.proposal(
                    Some(value),
                    Some(v.version.clone()),
                    None,
                    Update::Pin,
                    &effective.policy,
                );
                update.release_age = release_age(v, now);
                update.fixes = fixes(&v.version);
                update.cooldown = inside_cooldown(dep, v.published_at, now);
                result.push(update);
            }
        }
        result.sort();
        result.dedup();
        // The releases no decision read yet. Each one's hold or unread
        // date is reported unless a proposal of its class supersedes it, so
        // only those are checked; an eager pass would have checked them all
        // and dropped the rest below.
        for index in 0..admitted.len() {
            if checked[index].is_none()
                && !superseded(
                    scheme,
                    &result,
                    &admitted[index].normalized,
                    admitted[index].kind,
                )
            {
                self.check_at(&admitted[index], &mut checked[index])?;
            }
        }
        self.require_dates()?;

        Ok((result, not_proposed))
    }

    fn finish(
        self,
        result: Vec<Proposal>,
        mut not_proposed: Vec<NotProposed>,
        resolved: Option<String>,
        policies: &[(Update, Effective<'_>)],
        rejected: Vec<patchula_report::RejectedVersion>,
    ) -> Evaluation {
        let Self {
            mut held_back,
            unread,
            scheme,
            dep,
            now,
            ..
        } = self;
        // A lockfile update the daily refresh carries has no PR of its own to
        // hold: the refresh waits for it.
        let refreshed = policies
            .iter()
            .any(|(kind, effective)| *kind == Update::Lockfile && carried(effective));
        // Only report releases newer than the eligible proposal of their class.
        let unreported = |version: &str, kind: Update| {
            superseded(scheme, &result, version, kind) || (refreshed && kind == Update::Lockfile)
        };
        held_back.retain(|held| !unreported(&held.version, held.update_type));
        held_back.sort();
        held_back.dedup();
        // Likewise for releases held because their date could not be read.
        not_proposed.extend(
            unread
                .into_iter()
                .filter(|(version, kind)| !unreported(version, *kind))
                .map(|(version, _)| crate::unread_date(version)),
        );
        not_proposed.sort();
        not_proposed.dedup();
        // The report's lookup evidence, from the releases and class policies
        // read above. A digest rule that fails leaves it to the report, which
        // warns about the error as `lookup_evidence` does.
        let lookup_evidence = self
            .evaluator
            .effective(dep, Update::Digest)
            .ok()
            .map(|digest| {
                let disabled_updates = Update::ALL
                    .iter()
                    .copied()
                    .filter(|kind| {
                        let effective = match kind {
                            Update::Digest => &digest,
                            Update::Major
                            | Update::Minor
                            | Update::Patch
                            | Update::Lockfile
                            | Update::Pin => {
                                &policies
                                    .iter()
                                    .find(|(update, _)| update == kind)
                                    .expect("every other class is among the policies")
                                    .1
                            }
                        };
                        !effective.policy.active || (*kind == Update::Digest && !effective.digest)
                    })
                    .collect();
                patchula_report::LookupEvidence {
                    evaluated_at: timestamp(now),
                    disabled_updates,
                    rejected: sorted_rejected(rejected),
                    catalog: None,
                }
            });
        Evaluation {
            updates: result,
            held_back: summarize(held_back, scheme),
            not_proposed,
            resolved_current: Some(resolved),
            lookup_evidence,
            ..Default::default()
        }
    }
}
/// What checking one release's eligibility found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
    Eligible,
    /// Held back, its date unread, or outside the release channel.
    Ineligible,
    /// Pending: its date must be read first (`EvaluationError::NeedsDates`).
    Pending,
}
/// A release past every filter that reads no date, as `evaluate_catalog`
/// classified it.
#[derive(Clone)]
struct Admitted<'v, 'e> {
    parsed: Parsed,
    version: &'v Version,
    normalized: String,
    kind: Update,
    effective: &'e Effective<'e>,
}
