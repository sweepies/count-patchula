//! Ordered repository policy evaluated over looked-up, batch-shared catalogs.
#![forbid(unsafe_code)]
mod advisories;
pub use advisories::{advisory_query, affects, fixes, report_advisories};
pub mod images;
mod pins;
mod repository;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use patchula_config::{Config, Filter, Policy};
use patchula_datasource::{Candidates, Catalog, Published, Version};
use patchula_manager::{Dependency, Range, ShortTags, Written};
use patchula_report::{HeldBack, ReleaseAge, Update as Proposal, UpdatePolicy};
use patchula_versioning::{Ecosystem, Parsed};
use patchula_words::{DependencyKind, ReleaseChannel, Source, Update, VersionPolicy};
use regex::Regex;
pub use repository::declared_repository;
use std::cmp::Ordering;

pub type Result<T> = std::result::Result<T, String>;
/// When a release published at `published` clears a `wait_hours` release-age
/// gate. An absurd wait holds the release forever rather than erroring.
pub fn eligible_at(published: DateTime<Utc>, wait_hours: u32) -> DateTime<Utc> {
    published
        .checked_add_signed(Duration::hours(i64::from(wait_hours)))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}
#[derive(Default)]
pub struct Evaluation {
    pub updates: Vec<Proposal>,
    pub held_back: Vec<HeldBack>,
    /// Releases that were found and eligible, but whose declaration cannot be
    /// rewritten to allow them without guessing.
    pub not_proposed: Vec<NotProposed>,
    /// What `Evaluator::resolved_current_version` answers for the evaluated
    /// catalog, when evaluation got that far; `None` leaves the caller to
    /// ask.
    pub resolved_current: Option<Option<String>>,
    /// What `Evaluator::lookup_evidence` answers for the evaluated catalog,
    /// without catalog evidence, when evaluation scanned every release and
    /// read every class's policy; `None` leaves the caller to ask.
    pub lookup_evidence: Option<patchula_report::LookupEvidence>,
    /// For a commit pin with a version comment, the tag its commit was
    /// named by in the catalog, as the catalog spells it: the engine checks
    /// the pin against that tag's commit. `None` when evaluation named no
    /// tag, and for a pin without a comment, which its tag names by
    /// definition.
    pub current_tag: Option<String>,
    /// What evaluation found wrong without failing, such as a version
    /// comment that names another release than its pin.
    pub warnings: Vec<String>,
    /// The catalog's pending releases (see `Version::pending`) whose date
    /// or existence this evaluation had to read, as the catalog spells
    /// them. When it is not empty the rest of the evaluation is empty: the
    /// caller dates these and evaluates again. A caller that cannot must
    /// not use the evaluation.
    pub dates_wanted: std::collections::BTreeSet<String>,
}
impl Evaluation {
    /// An evaluation that stopped to ask for the dates of `wanted`.
    fn wanting(wanted: std::collections::BTreeSet<String>) -> Self {
        Self {
            dates_wanted: wanted,
            ..Self::default()
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NotProposed {
    pub version: String,
    pub reason: String,
}
/// What the evaluator reads from the repository beyond its configuration.
#[derive(Default)]
pub struct Context<'a> {
    /// Workflow paths the repository's `actions.lock` lists, when it has
    /// one: the pinning decision reads them.
    pub locked_workflows: std::collections::BTreeSet<String>,
    /// Every dependency extracted from the repository: the built-in Pkl
    /// repository group reads which of them share a GitHub repository.
    pub dependencies: Vec<&'a Dependency>,
}
pub struct Evaluator {
    config: Config,
    /// Workflow paths the repository's `actions.lock` lists, when it has
    /// one: the pinning decision reads them.
    locked_workflows: std::collections::BTreeSet<String>,
    /// The built-in Pkl repository groups and who may join them.
    groups: repository::Groups,
    /// `dep.extract` patterns, compiled once per distinct pattern.
    extractors: std::sync::Mutex<std::collections::BTreeMap<String, Result<Regex>>>,
    /// The update policies proposals carry, one shared value per distinct
    /// effective policy: a repository's rules give its many proposals a
    /// few policies.
    policies: std::sync::Mutex<Vec<std::sync::Arc<UpdatePolicy>>>,
}
/// The advisories affecting a dependency's current version, with the query
/// that found them.
pub type Advisories<'a> = (
    &'a patchula_datasource::AdvisoryQuery,
    &'a [std::sync::Arc<patchula_datasource::Advisory>],
);
#[derive(Clone)]
struct Effective<'a> {
    policy: Policy,
    digest: bool,
    permitted: Option<&'a Filter>,
    /// The committed Cargo cooldown folded into `policy.wait_hours`, beside
    /// the wait the rules asked for: a security fix answers to the rules'
    /// wait alone, and the dashboard's tick narrows the wait to the
    /// cooldown's, never below it.
    floor: Option<(u32, patchula_manager::Cooldown)>,
}
impl<'a> Effective<'a> {
    fn apply(&mut self, o: &'a patchula_config::Overrides) {
        let p = &mut self.policy;
        macro_rules! replace {($($field:ident),*)=>{$(if let Some(v)=&o.$field {p.$field=v.clone();})*};}
        replace!(
            active,
            versions,
            channel,
            merge,
            labels,
            commit_prefix,
            release_notes,
            body_notes,
            wait_hours,
            windows
        );
        // `""` stays set: an explicit "no group" must outrank the built-in
        // repository group, and `proposal` drops it from the update.
        if let Some(group) = &o.group {
            p.group = Some(group.clone());
        }
        if let Some(digest) = o.digest {
            self.digest = digest;
        }
        if let Some(permitted) = &o.permitted {
            self.permitted = Some(permitted);
        }
    }
}
impl Evaluator {
    /// `effective` under `security.apply`. A security fix answers to the
    /// wait the rules set, not the committed cooldown: the vulnerability
    /// does not wait the repository's age out.
    fn secured<'s>(&'s self, mut effective: Effective<'s>) -> Effective<'s> {
        if let Some((wait, _)) = effective.floor.take() {
            effective.policy.wait_hours = wait;
        }
        effective.apply(&self.config.security.apply);
        effective
    }
    /// Shared catalogs use the shortest active update-class wait. A zero-age
    /// rule keeps normal freshness even if another class waits longer. A rule
    /// error is the error, never a wait of 0.
    pub fn catalog_wait_hours(&self, dep: &Dependency) -> Result<u32> {
        let mut shortest = None;
        for kind in Update::ALL.iter().copied() {
            let effective = self.effective(dep, kind)?;
            if effective.policy.active {
                shortest = Some(shortest.map_or(effective.policy.wait_hours, |w: u32| {
                    w.min(effective.policy.wait_hours)
                }));
            }
        }
        Ok(shortest.unwrap_or(0))
    }
    /// Every group an update of `dep` may join, under the rules or under
    /// `security.apply`, whatever its lookup found: a grouped PR's
    /// membership is read from it, failed lookups included.
    pub fn groups(&self, dep: &Dependency) -> Result<std::collections::BTreeSet<String>> {
        let mut groups = std::collections::BTreeSet::new();
        for kind in Update::ALL.iter().copied() {
            let effective = self.effective(dep, kind)?;
            groups.extend(effective.policy.group.clone());
            groups.extend(self.secured(effective).policy.group);
        }
        groups.retain(|group| !group.is_empty());
        Ok(groups)
    }
    /// Effective class exclusions, including digest policy, are report evidence.
    pub fn disabled_updates(&self, dep: &Dependency) -> Result<Vec<Update>> {
        let mut disabled = Vec::new();
        for kind in Update::ALL.iter().copied() {
            let effective = self.effective(dep, kind)?;
            if self.ignored(dep)
                || !effective.policy.active
                || (kind == Update::Digest && !effective.digest)
            {
                disabled.push(kind);
            }
        }
        Ok(disabled)
    }
    /// The compiled pattern of `dep`'s `extract` field, compiled once per
    /// distinct pattern. A pattern that fails to compile is an evaluation
    /// error, not a non-match.
    fn extractor(&self, dep: &Dependency) -> Result<Option<Regex>> {
        let Some(pattern) = dep.extract.as_deref() else {
            return Ok(None);
        };
        let mut cache = self.extractors.lock().expect("extractor cache");
        if let Some(compiled) = cache.get(pattern) {
            return compiled.clone().map(Some);
        }
        let compiled = Regex::new(pattern).map_err(|e| e.to_string());
        cache.insert(pattern.to_owned(), compiled.clone());
        compiled.map(Some)
    }
    /// A proposal under `policy`, carrying the shared value of its update
    /// policy.
    fn proposal(
        &self,
        value: Option<String>,
        version: Option<String>,
        digest: Option<String>,
        update: Update,
        policy: &Policy,
    ) -> Proposal {
        Proposal {
            new_value: value,
            new_version: version,
            new_digest: digest,
            update_type: update,
            group: policy.group.clone().filter(|g| !g.is_empty()),
            policy: Some(self.update_policy(policy)),
            release_age: None,
            fixes: Vec::new(),
            image: None,
            cooldown: None,
        }
    }
    /// The shared update policy `policy` gives a proposal, made on first
    /// use.
    fn update_policy(&self, policy: &Policy) -> std::sync::Arc<UpdatePolicy> {
        let same = |shared: &UpdatePolicy| {
            let UpdatePolicy {
                versions,
                channel,
                wait_hours,
                windows,
                merge,
                labels,
                commit_prefix,
                release_notes,
                body_notes,
            } = shared;
            *versions == Some(policy.versions)
                && *channel == Some(policy.channel)
                && *wait_hours == policy.wait_hours
                && *windows == policy.windows
                && *merge == policy.merge
                && *labels == policy.labels
                && *commit_prefix == policy.commit_prefix
                && *release_notes == policy.release_notes
                && *body_notes == policy.body_notes
        };
        let mut policies = self.policies.lock().expect("update policies");
        if let Some(shared) = policies.iter().find(|shared| same(shared)) {
            return shared.clone();
        }
        let shared = std::sync::Arc::new(UpdatePolicy {
            versions: Some(policy.versions),
            channel: Some(policy.channel),
            wait_hours: policy.wait_hours,
            windows: policy.windows.clone(),
            merge: policy.merge,
            labels: policy.labels.clone(),
            commit_prefix: policy.commit_prefix.clone(),
            release_notes: policy.release_notes,
            body_notes: policy.body_notes.clone(),
        });
        policies.push(shared.clone());
        shared
    }
    pub fn lookup_evidence(
        &self,
        dep: &Dependency,
        catalog: Option<&Catalog>,
        now: DateTime<Utc>,
    ) -> Result<patchula_report::LookupEvidence> {
        let scheme = Ecosystem::of(dep.scheme, dep.source);
        let current = dep.resolved.as_deref().unwrap_or(&dep.current);
        let baseline = scheme.parse(current).ok();
        let extract = self.extractor(dep)?;
        let mut rejected = Vec::new();
        for version in catalog.into_iter().flat_map(|c| &c.versions) {
            if !version.deprecated && !version.yanked {
                continue;
            }
            let Some(value) = extracted(extract.as_ref(), &version.version) else {
                continue;
            };
            if let Some(baseline) = &baseline
                && scheme
                    .parse(value)
                    .is_ok_and(|v| scheme.order(&v, baseline).is_gt())
            {
                rejected.push(rejected_version(version, value));
            }
        }
        Ok(patchula_report::LookupEvidence {
            evaluated_at: timestamp(now),
            disabled_updates: self.disabled_updates(dep)?,
            rejected: sorted_rejected(rejected),
            catalog: None,
        })
    }
    pub fn new(config: &Config, context: Context<'_>) -> Result<Self> {
        let mut evaluator = Self {
            config: config.clone(),
            locked_workflows: context.locked_workflows,
            groups: Default::default(),
            extractors: Default::default(),
            policies: Default::default(),
        };
        let groups = repository::Groups::collect(context.dependencies, |dep, kind| {
            evaluator
                .ruled(dep, kind)
                .ok()
                .map(|effective| evaluator.candidate(dep, &effective))
        });
        evaluator.groups = groups;
        Ok(evaluator)
    }
    fn candidate(&self, dep: &Dependency, effective: &Effective<'_>) -> repository::Candidate {
        repository::Candidate {
            ungrouped: !self.ignored(dep)
                && !matches!(
                    dep.proposing().edits,
                    patchula_manager::Edits::ReportOnly(_)
                )
                && effective.policy.active
                && effective.policy.group.is_none(),
            commit_prefix: effective.policy.commit_prefix.clone(),
        }
    }
    pub fn ignored(&self, dep: &Dependency) -> bool {
        let config = &self.config;
        (!config.ignore.is_empty() && config.ignore.matches_any(&dep.name, &dep.package))
            || (!config.exclude.is_empty() && config.exclude.matches(&dep.file))
    }
    /// Whether a vulnerable `dep`'s fix reads its catalog: it is not ignored,
    /// `security.apply` leaves some version update class active (it may turn
    /// on one the rules turned off), and its fix is evaluated at all. A
    /// lockfile-only package's fix is evaluated only when its lock can move.
    pub fn security_fix_reads_catalog(&self, dep: &Dependency) -> bool {
        if self.ignored(dep)
            || (dep.kind == DependencyKind::Runner && dep.current == "latest")
            || (dep.kind == DependencyKind::Transitive && !dep.proposing().lock.transitive_movable)
        {
            return false;
        }
        [Update::Major, Update::Minor, Update::Patch, Update::Pin]
            .into_iter()
            .any(|kind| {
                self.effective(dep, kind)
                    .map(|effective| self.secured(effective).policy.active)
                    .unwrap_or(true)
            })
    }
    pub fn needs_lookup(&self, dep: &Dependency) -> bool {
        if (dep.kind == DependencyKind::Runner && dep.current == "latest")
            || dep.kind == DependencyKind::Transitive
        {
            return false;
        }
        if dep.source == Source::Nix {
            // A policy that cannot be evaluated still gets looked up, so the
            // evaluation reports the configuration error.
            return !self.ignored(dep)
                && self
                    .effective(dep, Update::Digest)
                    .map(|effective| effective.policy.active)
                    .unwrap_or(true);
        }
        if self.ignored(dep)
            || ![Update::Major, Update::Minor, Update::Patch, Update::Pin]
                .into_iter()
                .any(|k| {
                    self.effective(dep, k)
                        .map(|effective| effective.policy.active)
                        .unwrap_or(true)
                })
        {
            return false;
        }
        // A branch ref has no version to compare; only tags are looked up.
        // A commit pin without a version comment is looked up to find the
        // tag at its commit.
        if dep.proposing().unversioned.looked_up {
            return unnamed_pin(dep) || Ecosystem::Loose.parse(ref_version(dep)).is_ok();
        }
        true
    }
    /// The catalog versions policy may read a date or flag of for `dep`,
    /// which a source dating one version per request (Go, Maven, NuGet, the
    /// versions host's tags) then describes: the releases newer than the
    /// baseline `evaluate_with` compares against, prereleases among them only
    /// when the current version is one or a `permitted` filter, which may
    /// ask for them, is set. Every version when the baseline cannot be told
    /// without the catalog: an `extract` pattern, a runtime toolchain's
    /// resolved range, or a current value that is no version (a dist-tag or
    /// a floating `latest`, whose target may sit below any baseline). Only
    /// an `extract` pattern reads names no version scheme reads, such as an
    /// image's `latest` or `commit-<sha>` tags, so only its lookup lists
    /// them.
    pub fn candidates(&self, dep: &Dependency) -> Candidates {
        let scheme = Ecosystem::of(dep.scheme, dep.source);
        if dep.extract.is_some() {
            return Candidates::all();
        }
        if dep.proposing().runtime_toolchain || dep.source == Source::Nix {
            return Candidates::versions();
        }
        if scheme.parse(&dep.current).is_err() && scheme.floor(&dep.current, &dep.current).is_none()
        {
            return Candidates::versions();
        }
        let current = dep.resolved.as_deref().unwrap_or(&dep.current);
        let Some((floor, baseline)) = floor_text(scheme, &dep.current, current) else {
            return Candidates::versions();
        };
        // A lockfile-only package's fix may be a prerelease.
        let mut prereleases = !baseline.0.pre.is_empty() || dep.kind == DependencyKind::Transitive;
        for kind in [Update::Major, Update::Minor, Update::Patch, Update::Pin] {
            let Ok(effective) = self.effective(dep, kind) else {
                return Candidates::versions();
            };
            prereleases |=
                effective.permitted.is_some() || self.secured(effective).permitted.is_some();
        }
        Candidates::after(dep.scheme, dep.source, &floor, prereleases)
    }
    /// A forge action's digest comes only from its tag catalog, so the catalog
    /// is needed whenever its tag pin can change, even with version updates off.
    pub fn needs_forge_catalog(&self, dep: &Dependency) -> bool {
        dep.proposing().pin.commit
            && dep.source == Source::ForgeTags
            && !(dep.digest.is_some() && dep.resolved.is_none())
            && Ecosystem::Loose.parse(ref_version(dep)).is_ok()
            && self.digest_policy_applies(dep)
    }
    /// The policy for one update of `dep`: defaults, then rules, then the
    /// built-in Pkl repository group when nothing set a group. A caller
    /// layers `security.apply` on top, so an advisory fix keeps its own PR.
    fn effective(&self, dep: &Dependency, update: Update) -> Result<Effective<'_>> {
        let mut effective = self.ruled(dep, update)?;
        if effective.policy.group.is_none() {
            let group = self.groups.group(dep, update, |kind| {
                if kind == update {
                    Some(self.candidate(dep, &effective))
                } else {
                    self.ruled(dep, kind)
                        .ok()
                        .map(|other| self.candidate(dep, &other))
                }
            });
            effective.policy.group = group;
        }
        Ok(effective)
    }
    /// The policy for one update of `dep` from defaults and rules alone.
    fn ruled(&self, dep: &Dependency, update: Update) -> Result<Effective<'_>> {
        let mut effective = Effective {
            policy: self.config.defaults.clone(),
            digest: if matches!(
                dep.kind,
                DependencyKind::ContainerImage | DependencyKind::Chart
            ) {
                self.config.defaults.image_digests
            } else {
                self.config.defaults.action_digests
            },
            permitted: self.config.defaults.permitted.as_ref(),
            floor: None,
        };
        // Runtime constraints describe supported versions, rather than an
        // installed package version. Explicit rules can still
        // request exact pinning for a repository that wants it.
        if dep.proposing().range == Range::Support {
            effective.policy.versions = VersionPolicy::Preserve;
        }
        let scheme = Ecosystem::of(dep.scheme, dep.source);
        let current = dep.resolved.as_deref().unwrap_or(&dep.current);
        for rule in &self.config.rules {
            let s = &rule.select;
            if !s.packages.matches_any(&dep.package, dep.bare_package())
                || !s.dependencies.matches(&dep.name)
                || !s.files.matches(&dep.file)
                || !any(&s.managers, dep.manager)
                || !any(&s.sources, dep.source)
                || !(s.kinds.is_empty() || dep.kinds().iter().any(|kind| s.kinds.contains(kind)))
                || !any(&s.updates, update)
            {
                continue;
            }
            if let Some(filter) = &s.current
                && !filter.matches(scheme, current)?
            {
                continue;
            }
            effective.apply(&rule.apply);
        }
        // Peers express consumer compatibility, even when installed packages
        // use exact versions. Exact peer declarations still bump in place.
        if dep.proposing().range == Range::Peer {
            effective.policy.versions = if Ecosystem::Npm.parse(&dep.current).is_ok() {
                VersionPolicy::Exact
            } else {
                VersionPolicy::Widen
            };
        }
        // A committed Cargo publish-age cooldown is a floor on the wait the
        // rules set: the effective wait is the larger of the two, and the
        // rules' wait is kept beside it so a security fix or a dashboard
        // tick still answers to it.
        effective.floor = dep.cooldown.clone().map(|cooldown| {
            let wait = effective.policy.wait_hours;
            effective.policy.wait_hours = wait.max(cooldown.hours);
            (wait, cooldown)
        });
        Ok(effective)
    }
    /// Whether a step-level action gets no new SHA pin: its workflow is
    /// one `actions.lock` lists, so the owner's plain `gh actions-lock`
    /// would unpin what the Count pinned. An existing pin still moves
    /// with its update, and the lock does not cover `jobs.<id>.uses`,
    /// so reusable workflows keep pinning.
    fn pin_suppressed(&self, dep: &Dependency) -> bool {
        dep.digest.is_none()
            && dep.kind == DependencyKind::Action
            && self.locked_workflows.contains(&dep.file)
    }
    /// Whether a proposal for `dep` needs the target's digest: when digests
    /// are on for it, or always for a checksum the declaration pins.
    pub fn needs_digest(&self, dep: &Dependency, proposal: &Proposal) -> bool {
        let update = proposal.update_type;
        let pin = dep.proposing().pin;
        pin.needs_digest
            && !self.pin_suppressed(dep)
            && (pin.checksum
                || self
                    .effective(dep, update)
                    .map(|effective| effective.digest)
                    // A policy that cannot be evaluated still gets its digest
                    // looked up, so the evaluation reports the error.
                    .unwrap_or(true))
    }
    /// Put an image rebuild under `security.apply` once its SBOMs show it
    /// fixes an advisory. Like a package fix, it is refused, and the proposal
    /// left as it was, when `security.apply` turns off updates or digests for
    /// the image or does not permit the tag it moves to.
    pub fn secure(&self, dep: &Dependency, update: &mut Proposal) -> Result<bool> {
        let kind = update.update_type;
        let effective = self.secured(self.effective(dep, kind)?);
        let scheme = Ecosystem::of(dep.scheme, dep.source);
        let tag = update
            .new_version
            .as_deref()
            .filter(|_| !matches!(kind, Update::Digest | Update::Pin));
        if !effective.policy.active || !effective.digest {
            return Ok(false);
        }
        if let Some(tag) = tag
            && !permitted_matches(effective.permitted, scheme, tag)?
        {
            return Ok(false);
        }
        let secured = self.proposal(None, None, None, Update::Digest, &effective.policy);
        update.policy = secured.policy;
        update.group = secured.group;
        Ok(true)
    }
    /// The effective policy a digest change answers to, when digest updates
    /// are on for it: `Digest` when the dependency already pins one, `Pin`
    /// otherwise.
    fn digest_effective(&self, dep: &Dependency) -> Result<Option<(Update, Effective<'_>)>> {
        if self.pin_suppressed(dep) {
            return Ok(None);
        }
        let update = if dep.digest.is_some() {
            Update::Digest
        } else {
            Update::Pin
        };
        let effective = self.effective(dep, update)?;
        Ok((effective.policy.active && effective.digest).then_some((update, effective)))
    }
    /// Whether proposing a digest change for `dep` would pass policy: the
    /// dependency is not ignored, is not a runner, and its digest update class
    /// is active with digests enabled.
    pub fn digest_policy_applies(&self, dep: &Dependency) -> bool {
        !self.ignored(dep)
            && dep.kind != DependencyKind::Runner
            && self
                .digest_effective(dep)
                .map(|effective| effective.is_some())
                // A policy that cannot be evaluated still gets its digest
                // looked up, so the evaluation reports the error.
                .unwrap_or(true)
    }
    pub fn digest_proposal(&self, dep: &Dependency, new_digest: &str) -> Result<Option<Proposal>> {
        if self.ignored(dep)
            || dep.kind == DependencyKind::Runner
            || dep.digest.as_deref() == Some(new_digest)
        {
            return Ok(None);
        }
        let Some((update, effective)) = self.digest_effective(dep)? else {
            return Ok(None);
        };
        Ok(Some(self.proposal(
            dep.resolved.clone().or_else(|| Some(dep.current.clone())),
            dep.resolved.clone(),
            Some(new_digest.into()),
            update,
            &effective.policy,
        )))
    }
    pub fn digest_proposal_with_catalog(
        &self,
        dep: &Dependency,
        new_digest: &str,
        catalog: Option<&Catalog>,
    ) -> Result<Option<Proposal>> {
        let Some(mut proposal) = self.digest_proposal(dep, new_digest)? else {
            return Ok(None);
        };
        if dep.proposing().pin.commit
            && let Some(catalog) = catalog
        {
            // The digest is the tag's the pin is named by, which may not be
            // the comment's (`pins::name`): the edit writes the comment for
            // it, so a stale one is corrected by the move.
            if let Some(comment) = dep.resolved.as_deref()
                && let Ok(Some(named)) = pins::name(dep, catalog)
            {
                proposal.new_value = Some(named.written(Some(comment), &named.tag));
            }
            let mut target = dep.clone();
            target.digest = Some(new_digest.into());
            if let Some(version) = self.resolved_current_version(&target, catalog)? {
                proposal.new_version = Some(version);
            }
        }
        Ok(Some(proposal))
    }
    /// The newest non-prerelease release a floating `latest` tool tag resolves
    /// to, under the Pin policy's `permitted` filter.
    fn latest_target(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
        scheme: Ecosystem,
        normalize: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<String>> {
        let effective = self.effective(dep, Update::Pin)?;
        let mut best: Option<(Parsed, String)> = None;
        for version in &catalog.versions {
            if version.yanked || version.deprecated {
                continue;
            }
            let Some(value) = normalize(&version.version) else {
                continue;
            };
            let Ok(parsed) = scheme.parse(&value) else {
                continue;
            };
            if prerelease(&parsed, version)
                || !permitted_matches(effective.permitted, scheme, &value)?
            {
                continue;
            }
            let newer = best
                .as_ref()
                .is_none_or(|(b, bv)| scheme.order(&parsed, b).then_with(|| value.cmp(bv)).is_gt());
            if newer {
                best = Some((parsed, value));
            }
        }
        Ok(best.map(|(_, value)| value))
    }
    /// The release-age wait a Cargo lockfile job holds crates it newly locks
    /// to when no update names them — the crates a `--precise` update
    /// resolves past, and everything lockfile maintenance re-resolves: the
    /// strictest effective wait the rules give the repository's crates.io
    /// dependencies, over every update class. A rule error is the error,
    /// named for its dependency, never a wait of 0.
    pub fn lockfile_wait_hours(&self, deps: &[&Dependency]) -> Result<u32> {
        let mut strictest = 0;
        for dep in deps
            .iter()
            .copied()
            .filter(|dep| dep.source == Source::Crates)
        {
            for kind in Update::ALL.iter().copied() {
                let effective = self
                    .effective(dep, kind)
                    .map_err(|error| format!("{}: {error}", dep.name))?;
                if effective.policy.active {
                    strictest = strictest.max(effective.policy.wait_hours);
                }
            }
        }
        Ok(strictest)
    }
    /// The wait a rebuilt routine Cargo job holds the crates it newly locks
    /// to: the effective wait the rules give `dep` for the update's own
    /// kind — a batched minor waits as a minor, not the strictest wait any
    /// kind carries — as `security_wait_hours` answers for a fix.
    pub fn routine_wait_hours(&self, dep: &Dependency, kind: Update) -> Result<u32> {
        self.effective(dep, kind)
            .map(|effective| effective.policy.wait_hours)
    }
    /// The wait a security fix of `kind` for `dep` runs under in Cargo:
    /// `security.apply` over the rules, with the Cargo cooldown floor lifted
    /// as it is for every fix. A batch's rebuilt update records no policy,
    /// so its fix job takes this rather than the strictest routine wait,
    /// which Cargo would hold a fresh fix against.
    pub fn security_wait_hours(&self, dep: &Dependency, kind: Update) -> Result<u32> {
        self.effective(dep, kind)
            .map(|effective| self.secured(effective).policy.wait_hours)
    }
    /// A lockfile-only package's one update: the lowest fixed release that
    /// fixes the most of its advisories without a breaking change, under
    /// `security.apply`. Only locks whose tool moves one package to an exact
    /// version and re-checks its dependents' ranges propose one: Cargo's
    /// and npm's `package-lock.json`. A dated target still inside `security.apply`'s wait is
    /// held back, as the direct path holds its targets, rather than proposed
    /// so Cargo refuses it every run.
    pub fn transitive_fix(
        &self,
        dep: &Dependency,
        advisories: Advisories<'_>,
        catalog: Option<&Catalog>,
        now: DateTime<Utc>,
    ) -> Result<Evaluation> {
        let (query, found) = advisories;
        if !dep.proposing().lock.transitive_movable || self.ignored(dep) {
            return Ok(Evaluation::default());
        }
        let scheme = Ecosystem::of(dep.scheme, dep.source);
        let Ok(current) = scheme.parse(&dep.current) else {
            return Ok(Evaluation::default());
        };
        let fix_index = crate::advisories::Fixes::new(dep, query, found);
        let fixed = found
            .iter()
            .filter_map(|a| crate::advisories::fixed_in(a, query, scheme, &current))
            .filter_map(|v| Some((scheme.parse(&v).ok()?, v)))
            // The lock can only move within what the dependents already allow.
            .filter(|(parsed, _)| scheme.classify(&current, parsed) != Update::Major)
            .map(|(parsed, v)| {
                let fixes = fix_index.of(&v);
                (parsed, v, fixes)
            })
            .filter(|(_, _, fixes)| !fixes.is_empty())
            .max_by(|a, b| {
                a.2.len()
                    .cmp(&b.2.len())
                    .then_with(|| scheme.order(&b.0, &a.0))
            })
            .map(|(_, v, fixes)| (v, fixes));
        let Some((target, fixes)) = fixed else {
            return Ok(Evaluation::default());
        };
        let Ok(target_parsed) = scheme.parse(&target) else {
            return Ok(Evaluation::default());
        };
        let kind = scheme.classify(&current, &target_parsed);
        let effective = self.secured(self.effective(dep, kind)?);
        if !effective.policy.active {
            return Ok(Evaluation::default());
        }
        let released = catalog.and_then(|catalog| {
            catalog
                .versions
                .iter()
                .find(|version| version.version == target)
        });
        if let Some(version) = released.filter(|version| version.pending) {
            return Ok(Evaluation::wanting([version.version.clone()].into()));
        }
        // The fix answers to `security.apply`'s wait as a direct target does
        // to its own, so the proposal and Cargo's `deny` agree instead of the
        // branch failing each run until the fix ages.
        let wait = effective.policy.wait_hours;
        if wait > 0
            && let Some(version) = released
            && let Some(published) = version.published_at
        {
            let published = published.at();
            let until = eligible_at(published, wait);
            if until > now {
                return Ok(Evaluation {
                    updates: Vec::new(),
                    held_back: vec![HeldBack {
                        version: target.clone(),
                        versions: vec![target],
                        update_type: kind,
                        published_at: timestamp(published),
                        eligible_at: timestamp(until),
                        target_eligible_at: Some(timestamp(until)),
                        cooldown: None,
                    }],
                    ..Default::default()
                });
            }
        }
        let mut update = self.proposal(None, Some(target.clone()), None, kind, &effective.policy);
        update.fixes = fixes;
        // The runner moves the transitive package by Cargo's own resolve:
        // `allow` waives the check for every crate the resolve touches, so
        // the fix is marked only when the catalog dates its target inside
        // the repository's cooldown, like the direct-fix paths. A target
        // the catalog cannot date is denied like any other release.
        update.cooldown =
            inside_cooldown(dep, released.and_then(|version| version.published_at), now);
        Ok(Evaluation {
            updates: vec![update],
            ..Default::default()
        })
    }
    /// `security.apply` governs every candidate that fixes one of the current
    /// version's advisories, so a fix can skip the wait the rules would impose.
    pub fn evaluate_with(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
        now: DateTime<Utc>,
        overrides: &std::collections::BTreeSet<(String, String)>,
        advisories: Option<Advisories<'_>>,
    ) -> Result<Evaluation> {
        // Parsed once: `fixes` is asked about every candidate version.
        let fix_index =
            advisories.map(|(query, found)| crate::advisories::Fixes::new(dep, query, found));
        self.evaluate_fixing(dep, catalog, now, overrides, &|version: &str| {
            fix_index
                .as_ref()
                .map(|index| index.of(version))
                .unwrap_or_default()
        })
    }
    /// A generated Flux bundle's release, with `fixes` naming the advisories
    /// each release's shipped controllers fix: a release that fixes some
    /// answers to `security.apply`, as a package fix does.
    pub fn evaluate_bundle_fix(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
        now: DateTime<Utc>,
        overrides: &std::collections::BTreeSet<(String, String)>,
        fixes: &dyn Fn(&str) -> Vec<String>,
    ) -> Result<Evaluation> {
        self.evaluate_fixing(dep, catalog, now, overrides, fixes)
    }
    /// [`Self::evaluate_with`], with `fixes` naming the advisories each
    /// candidate version fixes.
    fn evaluate_fixing(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
        now: DateTime<Utc>,
        overrides: &std::collections::BTreeSet<(String, String)>,
        fixes: &dyn Fn(&str) -> Vec<String>,
    ) -> Result<Evaluation> {
        let proposing = dep.proposing();
        if self.ignored(dep) {
            return Ok(Evaluation::default());
        }
        // A lockfile-only package never takes part in routine evaluation
        // (`needs_lookup` is false for it): the catalog its advisories fetch
        // exists to date `transitive_fix`'s target, nothing else.
        if dep.kind == DependencyKind::Transitive {
            return Ok(Evaluation::default());
        }
        // A commit pin is evaluated as the tag its commit carries, within
        // the tag family the pin's releases are tagged in (`pins::name`);
        // the edit writes its version comment.
        if proposing.pin.commit && dep.digest.is_some() {
            return match pins::name(dep, catalog)? {
                Some(named) => self.evaluate_named(dep, &named, catalog, now, overrides, fixes),
                None => Ok(Evaluation {
                    current_tag: dep.resolved.clone(),
                    ..self.evaluate_catalog(dep, catalog, now, overrides, fixes)?
                }),
            };
        }
        self.evaluate_catalog(dep, catalog, now, overrides, fixes)
    }
    /// [`Self::evaluate_catalog`] of the commit pin `dep` as `named`, the
    /// tag its commit carries: over that tag's family, with each proposal
    /// naming its target tag as the catalog spells it and writing the
    /// comment as the pin's own is spelled.
    fn evaluate_named(
        &self,
        dep: &Dependency,
        named: &pins::Named,
        catalog: &Catalog,
        now: DateTime<Utc>,
        overrides: &std::collections::BTreeSet<(String, String)>,
        fixes: &dyn Fn(&str) -> Vec<String>,
    ) -> Result<Evaluation> {
        let target = Dependency {
            current: named.tag.clone(),
            resolved: Some(named.tag.clone()),
            ..dep.clone()
        };
        let family = named.view.as_ref().unwrap_or(catalog);
        let prefix = &named.prefix;
        // The dashboard overrides name the catalog's tags, as the held
        // releases this evaluation reports do; the family's lack the prefix.
        let overrides = overrides
            .iter()
            .filter_map(|(version, kind)| {
                Some((
                    version.strip_prefix(prefix.as_str())?.to_owned(),
                    kind.clone(),
                ))
            })
            .collect();
        let mut evaluation = self.evaluate_catalog(&target, family, now, &overrides, fixes)?;
        for update in &mut evaluation.updates {
            if let Some(version) = &mut update.new_version {
                version.insert_str(0, prefix);
            }
            if let Some(value) = &mut update.new_value {
                *value = named.written(dep.resolved.as_deref(), value);
            }
        }
        // Every release the evaluation names is the catalog's tag, so held
        // and refused releases match what an update to them would name.
        for held in &mut evaluation.held_back {
            for version in std::iter::once(&mut held.version).chain(&mut held.versions) {
                version.insert_str(0, prefix);
            }
        }
        for skipped in &mut evaluation.not_proposed {
            skipped.version.insert_str(0, prefix);
        }
        if let Some(evidence) = &mut evaluation.lookup_evidence {
            for rejected in &mut evidence.rejected {
                rejected.version.insert_str(0, prefix);
            }
        }
        if let Some(Some(current)) = &mut evaluation.resolved_current {
            current.insert_str(0, prefix);
        }
        evaluation.current_tag = dep
            .resolved
            .as_ref()
            .map(|_| format!("{prefix}{}", named.tag));
        evaluation.warnings.extend(named.warnings.iter().cloned());
        Ok(evaluation)
    }
    /// [`Self::evaluate_fixing`] past the checks that apply to every
    /// dependency, of `dep` as named.
    fn evaluate_catalog(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
        now: DateTime<Utc>,
        overrides: &std::collections::BTreeSet<(String, String)>,
        fixes: &dyn Fn(&str) -> Vec<String>,
    ) -> Result<Evaluation> {
        let proposing = dep.proposing();
        let scheme = Ecosystem::of(dep.scheme, dep.source);
        let mut held_back = Vec::new();
        let mut not_proposed = Vec::new();
        // Releases held because their source could not be asked for a date.
        let mut unread: Vec<(String, Update)> = Vec::new();
        // Pending releases (`Version::pending`) whose date or existence a
        // decision below reads; a phase that wants some returns them alone.
        let wanted = std::cell::RefCell::new(std::collections::BTreeSet::<String>::new());
        let want = |version: &Version| {
            wanted.borrow_mut().insert(version.version.clone());
        };
        // `candidate_order`, reading a pending release's date only where it
        // breaks a tie: between two releases of the same text.
        let ordered = |a: &Parsed, av: &Version, b: &Parsed, bv: &Version| {
            if (av.pending || bv.pending) && av.version == bv.version && scheme.order(a, b).is_eq()
            {
                for version in [av, bv].into_iter().filter(|v| v.pending) {
                    want(version);
                }
            }
            candidate_order(scheme, a, av, b, bv)
        };
        // The release channel's part of eligibility, which reads no date.
        let channel_admits = |selected: &str, effective: &Effective<'_>| -> Result<bool> {
            if effective.policy.channel == ReleaseChannel::Lts {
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
        };
        // A check that reads no date but fails for a pending release fails
        // only if the release exists, so the failure asks for it instead.
        let guarded = |version: &Version, checked: Result<bool>| -> Result<bool> {
            match checked {
                Err(_) if version.pending => {
                    want(version);
                    Ok(false)
                }
                checked => checked,
            }
        };
        let mut eligible = |version: &Version,
                            selected: &str,
                            kind: Update,
                            effective: &Effective<'_>|
         -> Result<Check> {
            match channel_admits(selected, effective) {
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
                want(version);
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
                unread.push((selected.into(), kind));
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
            held_back.push(HeldBack {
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
        };
        // A flake input follows whatever its reference resolves to now, so its
        // only update is a new locked revision, dated by that commit.
        if dep.source == Source::Nix {
            let effective = self.effective(dep, Update::Digest)?;
            let Some((version, digest)) = catalog
                .versions
                .first()
                .and_then(|v| Some((v, v.digest.as_deref()?.to_owned())))
                .filter(|(_, digest)| {
                    effective.policy.active && dep.digest.as_deref() != Some(digest)
                })
            else {
                return Ok(Evaluation::default());
            };
            match eligible(version, &digest, Update::Digest, &effective)? {
                Check::Eligible => {}
                Check::Pending => return Ok(Evaluation::wanting(wanted.take())),
                Check::Ineligible => {
                    return Ok(Evaluation {
                        updates: Vec::new(),
                        held_back,
                        ..Default::default()
                    });
                }
            }
            let mut update =
                self.proposal(None, None, Some(digest), Update::Digest, &effective.policy);
            update.release_age = release_age(version, now);
            return Ok(Evaluation {
                updates: vec![update],
                held_back,
                ..Default::default()
            });
        }
        let extractor = self.extractor(dep)?;
        let normalize =
            |text: &str| -> Option<String> { extracted(extractor.as_ref(), text).map(Into::into) };
        let resolved = self.resolved_current_version(dep, catalog)?;
        let current = resolved
            .as_deref()
            .or(dep.resolved.as_deref())
            .unwrap_or(&dep.current);
        let current = normalize(current).unwrap_or_else(|| current.into());
        // Dist-tags and mise's latest are intentionally floating values. Exact
        // policy can pin them without pretending a resolved version was known.
        let latest = if dep.kind == DependencyKind::Tool && dep.current == "latest" {
            self.latest_target(dep, catalog, scheme, &normalize)?
        } else {
            None
        };
        let tag_target = catalog
            .dist_tags
            .get(&dep.current)
            .and_then(|v| normalize(v))
            .or(latest);
        if let Some(target) = tag_target {
            let effective = self.effective(dep, Update::Pin)?;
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
                        Some((
                            v,
                            normalize(&v.version)?,
                            scheme.parse(&normalize(&v.version)?).ok()?,
                        ))
                    })
                    .filter(|(v, _, p)| {
                        scheme.order(p, &ceiling) != Ordering::Greater
                            && (!prerelease(p, v) || !ceiling.0.pre.is_empty())
                    })
                    .collect();
                candidates.sort_by(|a, b| ordered(&b.2, b.0, &a.2, a.0));
                let mut selected = None;
                for (version, value, _) in candidates {
                    if !guarded(
                        version,
                        permitted_matches(effective.permitted, scheme, &value),
                    )? {
                        continue;
                    }
                    match eligible(version, &value, Update::Pin, &effective)? {
                        Check::Eligible => {
                            selected = Some((version, value));
                            break;
                        }
                        Check::Pending => break,
                        Check::Ineligible => {}
                    }
                }
                if !wanted.borrow().is_empty() {
                    return Ok(Evaluation::wanting(wanted.take()));
                }
                let Some((version, target)) = selected else {
                    return Ok(Evaluation {
                        updates: Vec::new(),
                        held_back: summarize(held_back, scheme),
                        resolved_current: Some(resolved),
                        ..Default::default()
                    });
                };
                let mut update = self.proposal(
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
                    held_back: summarize(held_back, scheme),
                    resolved_current: Some(resolved),
                    ..Default::default()
                });
            }
            return Ok(Evaluation {
                resolved_current: Some(resolved),
                ..Default::default()
            });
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
                want(version);
            }
            if !wanted.borrow().is_empty() {
                return Ok(Evaluation::wanting(wanted.take()));
            }
        }
        let policies = [Update::Major, Update::Minor, Update::Patch, Update::Pin]
            .into_iter()
            .map(|kind| self.effective(dep, kind).map(|effective| (kind, effective)))
            .collect::<Result<Vec<_>>>()?;
        let pinned = &policies
            .iter()
            .find(|(kind, _)| *kind == Update::Pin)
            .expect("Pin is among the policies")
            .1;
        let secured = policies
            .iter()
            .cloned()
            .map(|(kind, effective)| (kind, self.secured(effective)))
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
        let mut fix_candidates: Vec<(Parsed, &Version, String, Update, usize)> = Vec::new();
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
        let pin_secure = pins_range.then(|| self.secured(pinned.clone()));
        let mut pin_selected: Option<(&Version, Parsed, &Effective<'_>)> = None;
        // A catalog its source sorted newest first under this scheme lists
        // nothing this pass reads after its first release at or below both
        // baselines, so the pass stops there. An extraction pattern reads
        // other text than the sort did, and the pin's search reads every
        // release.
        let stop_at = (catalog.sorted.scheme() == Some(scheme)
            && extractor.is_none()
            && !pins_range)
            .then(|| match &evidence_baseline {
                Some(evidence) if scheme.order(evidence, &baseline).is_lt() => evidence,
                _ => &baseline,
            });
        let past = |parsed: &Parsed| {
            stop_at.is_some_and(|stop| scheme.order(parsed, stop) != Ordering::Greater)
        };
        for version in &catalog.versions {
            if let Some(range) = &pin_range
                && pin_error.is_none()
            {
                let effective = match &pin_secure {
                    Some(secure) if !fixes(&version.version).is_empty() => secure,
                    _ => pinned,
                };
                let found: Result<Option<Parsed>> = 'found: {
                    if !effective.policy.active || version.deprecated || version.yanked {
                        break 'found Ok(None);
                    }
                    match guarded(
                        version,
                        permitted_matches(effective.permitted, scheme, &version.version),
                    ) {
                        Ok(true) => {}
                        Ok(false) => break 'found Ok(None),
                        Err(error) => break 'found Err(error),
                    }
                    let Ok(parsed) = scheme.parse(&version.version) else {
                        break 'found Ok(None);
                    };
                    match guarded(
                        version,
                        range.satisfies(&version.version).map_err(|e| e.to_string()),
                    ) {
                        Ok(true) => {}
                        Ok(false) => break 'found Ok(None),
                        Err(error) => break 'found Err(error),
                    }
                    if dep.resolved.as_deref() == Some(version.version.as_str()) {
                        // Taken without a date, but only if it exists.
                        if version.pending {
                            want(version);
                            break 'found Ok(None);
                        }
                        break 'found Ok(Some(parsed));
                    }
                    eligible(version, &version.version, Update::Pin, effective)
                        .map(|check| (check == Check::Eligible).then_some(parsed))
                };
                match found {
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
                if let Some(value) = extracted(extractor.as_ref(), &version.version)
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
            if scheme.order(&parsed, &baseline) != Ordering::Greater {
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
                &baseline,
                baseline.2.as_deref().unwrap_or(&dep.current),
                &parsed,
                &normalized,
            ) {
                continue;
            }
            let kind = if pin_range
                .as_ref()
                .is_some_and(|range| range.matches(&parsed).unwrap_or(false))
            {
                Update::Pin
            } else {
                scheme.classify(&baseline, &parsed)
            };
            let fixed = fixes(&normalized).len();
            if fixed > 0 && self.config.security.lowest_fix {
                fix_candidates.push((parsed.clone(), version, normalized.clone(), kind, fixed));
            }
            let effective = &if fixed == 0 { &policies } else { &secured }
                .iter()
                .find(|(update, _)| *update == kind)
                .expect("version classification")
                .1;
            if !effective.policy.active
                || !guarded(
                    version,
                    permitted_matches(effective.permitted, scheme, &normalized),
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
            // Prereleases require a prerelease current or a permitted filter
            // that asks for them; one that only narrows or excludes does not.
            if prerelease(&parsed, version)
                && !current_prerelease
                && !asks_for_prerelease(effective.permitted, scheme, &normalized, &parsed)
            {
                continue;
            }
            if !guarded(version, channel_admits(&normalized, effective))? {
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
        if !wanted.borrow().is_empty() {
            return Ok(Evaluation::wanting(wanted.take()));
        }
        // Tracks (`same_track`) in order of first appearance, each newest
        // first; a stable sort keeps catalog order among equals, so the
        // first eligible release of a track is the one an eager pass over
        // every release would have kept as its best.
        let mut tracks: Vec<Vec<usize>> = Vec::new();
        for (index, candidate) in admitted.iter().enumerate() {
            let track = tracks.iter_mut().find(|track| {
                let first = &admitted[track[0]];
                same_track(
                    &baseline,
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
                ordered(&b.parsed, b.version, &a.parsed, a.version)
            });
        }
        // Each admitted release's check, once made: a release is checked at
        // most once, so its hold is reported once, as an eager pass would.
        let mut checked: Vec<Option<Check>> = vec![None; admitted.len()];
        macro_rules! check_at {
            ($index:expr) => {{
                let index = $index;
                match checked[index] {
                    Some(check) => check,
                    None => {
                        let candidate = &admitted[index];
                        let check = eligible(
                            candidate.version,
                            &candidate.normalized,
                            candidate.kind,
                            candidate.effective,
                        )?;
                        checked[index] = Some(check);
                        check
                    }
                }
            }};
        }
        // Each track's best: its first eligible release. The newer ones are
        // checked on the way, so their holds are reported; the older ones
        // are checked only when a decision below reads them. A pending
        // release stops its track this round, with a window of the pending
        // releases after it as long as the holds already met, so a long
        // run of fresh releases takes few rounds.
        let mut best: Vec<(Parsed, &Version, String, Update, &Effective<'_>)> =
            Vec::with_capacity(3);
        for track in &tracks {
            let mut held = 0;
            for (position, &index) in track.iter().enumerate() {
                match check_at!(index) {
                    Check::Eligible => {
                        let top = &admitted[index];
                        best.push((
                            top.parsed.clone(),
                            top.version,
                            top.normalized.clone(),
                            top.kind,
                            top.effective,
                        ));
                        break;
                    }
                    Check::Ineligible => held += 1,
                    Check::Pending => {
                        for &next in track[position + 1..]
                            .iter()
                            .filter(|&&next| admitted[next].version.pending)
                            .take(held)
                        {
                            want(admitted[next].version);
                        }
                        break;
                    }
                }
            }
        }
        if !wanted.borrow().is_empty() {
            return Ok(Evaluation::wanting(wanted.take()));
        }
        // When no proposal fixes as much as some release could, also propose
        // the lowest release that fixes the most.
        let covered = best
            .iter()
            .map(|(_, _, normalized, _, _)| fixes(normalized).len())
            .max()
            .unwrap_or(0);
        // Whether the pass runs can rest on a pending candidate existing.
        let fixes_more = fix_candidates.iter().any(|c| c.4 > covered && !c.1.pending);
        if !fixes_more {
            for candidate in fix_candidates.iter().filter(|c| c.4 > covered) {
                want(candidate.1);
            }
            if !wanted.borrow().is_empty() {
                return Ok(Evaluation::wanting(wanted.take()));
            }
        }
        if fixes_more {
            fix_candidates.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| scheme.order(&a.0, &b.0)));
            for (parsed, version, normalized, kind, _) in fix_candidates {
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
                match eligible(version, &normalized, kind, effective)? {
                    Check::Eligible => {
                        best.push((parsed, version, normalized, kind, effective));
                        break;
                    }
                    Check::Pending => break,
                    Check::Ineligible => {}
                }
            }
            if !wanted.borrow().is_empty() {
                return Ok(Evaluation::wanting(wanted.take()));
            }
        }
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
                    same_track(&baseline, (&top.0, top.3), (&first.parsed, first.kind))
                })
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut lower = track.iter();
            let mut first = Some((top.1, top.2.clone(), top.3, top.4));
            loop {
                // The best first; past it, the next eligible release below
                // it, found only when the one before was not proposed.
                let entry = match first.take() {
                    Some(entry) => Some(entry),
                    None => {
                        let mut found = None;
                        for &index in lower.by_ref() {
                            let candidate = &admitted[index];
                            if !ordered(&candidate.parsed, candidate.version, &top.0, top.1).is_lt()
                            {
                                continue;
                            }
                            match check_at!(index) {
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
                let new_value = match proposing.written {
                    Written::TagAtPrecision => action_value(&dep.current, &version.version),
                    Written::VersionAtPrecision => action_value(&dep.current, &normalized),
                    Written::Tag => version.version.clone(),
                    Written::Range => {
                        let value = if proposing.range == Range::Peer
                            && effective.policy.versions == VersionPolicy::Widen
                        {
                            if scheme
                                .matches(
                                    &dep.current,
                                    &scheme.parse(&normalized).map_err(|e| e.to_string())?,
                                )
                                .unwrap_or(false)
                            {
                                dep.current.clone()
                            } else {
                                let target =
                                    scheme.parse(&normalized).map_err(|e| e.to_string())?;
                                let minor = if target.0.major == 0 {
                                    target.0.minor
                                } else {
                                    0
                                };
                                let patch = if target.0.major == 0 && minor == 0 {
                                    target.0.patch
                                } else {
                                    0
                                };
                                format!(
                                    "{} || ^{}.{}.{}",
                                    dep.current, target.0.major, minor, patch
                                )
                            }
                        } else if proposing.keeps_satisfied
                            && scheme
                                .matches(
                                    &dep.current,
                                    &scheme.parse(&normalized).map_err(|e| e.to_string())?,
                                )
                                .unwrap_or(false)
                        {
                            dep.current.clone()
                        } else {
                            match scheme.new_range(
                                &dep.current,
                                &normalized,
                                effective.policy.versions,
                            ) {
                                Ok(value) => value,
                                // The lookup worked; the declaration is what cannot be edited.
                                Err(patchula_versioning::Error::Compound(_)) => {
                                    // Report the newest release once, then try the older
                                    // ones the same track displaced.
                                    if !reported {
                                        reported = true;
                                        not_proposed.push(NotProposed {
                                    version: normalized,
                                    reason: format!(
                                        "the constraint `{}` cannot be rewritten to allow it without guessing",
                                        dep.current
                                    ),
                                });
                                    }
                                    continue;
                                }
                                Err(e) => return Err(e.to_string()),
                            }
                        };
                        // Preserve aliases and packageManager identity via extraction
                        // location metadata, while current/newValue describe the version.
                        value
                    }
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
                    // Lockfile maintenance is a separate, explicitly enabled operation.
                    continue 'tracks;
                }
                let mut update = self.proposal(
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
        if !wanted.borrow().is_empty() {
            return Ok(Evaluation::wanting(wanted.take()));
        }
        if pins_range {
            // Pin a range even when its highest satisfying release is unchanged.
            if let Some(error) = pin_error {
                return Err(error);
            }
            if let Some((v, _, effective)) = pin_selected {
                let value = scheme
                    .new_range(&dep.current, &v.version, VersionPolicy::Exact)
                    .map_err(|e| e.to_string())?;
                if !result
                    .iter()
                    .any(|p| p.new_version.as_deref() == Some(&v.version))
                {
                    let mut update = self.proposal(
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
                check_at!(index);
            }
        }
        if !wanted.borrow().is_empty() {
            return Ok(Evaluation::wanting(wanted.take()));
        }
        // Only report releases newer than the eligible proposal of their class.
        held_back.retain(|held| !superseded(scheme, &result, &held.version, held.update_type));
        held_back.sort();
        held_back.dedup();
        // Likewise for releases held because their date could not be read.
        not_proposed.extend(
            unread
                .into_iter()
                .filter(|(version, kind)| !superseded(scheme, &result, version, *kind))
                .map(|(version, _)| NotProposed {
                    version,
                    reason: "the registry did not answer for its release date, so it waits until a later lookup reads one".into(),
                }),
        );
        not_proposed.sort();
        not_proposed.dedup();
        // The report's lookup evidence, from the releases and class policies
        // read above. A digest rule that fails leaves it to the report, which
        // warns about the error as `lookup_evidence` does.
        let lookup_evidence = self.effective(dep, Update::Digest).ok().map(|digest| {
            let disabled_updates = Update::ALL
                .iter()
                .copied()
                .filter(|kind| {
                    let effective = match kind {
                        Update::Digest => &digest,
                        _ => {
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
        Ok(Evaluation {
            updates: result,
            held_back: summarize(held_back, scheme),
            not_proposed,
            resolved_current: Some(resolved),
            lookup_evidence,
            ..Default::default()
        })
    }
    /// Resolve an extracted version to its source identity without applying
    /// proposal filters. mise lists versions without tag prefixes; the
    /// extraction pattern strips them for sources that list raw tags, such as
    /// GitHub Actions.
    pub fn resolved_tool_version(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
    ) -> Result<Option<String>> {
        if !dep.proposing().selector_resolved {
            return Ok(None);
        }
        let scheme = Ecosystem::of(dep.scheme, dep.source);
        let Some(current_text) = dep.resolved.as_deref() else {
            return Ok(None);
        };
        let Ok(current) = scheme.parse(current_text) else {
            return Ok(None);
        };
        let extract = self.extractor(dep)?;
        Ok(catalog
            .versions
            .iter()
            .filter_map(|version| {
                let value = extracted(extract.as_ref(), &version.version)?.to_owned();
                let parsed = scheme.parse(&value).ok()?;
                let matches = if numeric_fields(current_text).is_some_and(|n| n < 3) {
                    numeric_prefix(current_text, &value) && parsed.0.pre.is_empty()
                } else {
                    scheme.order(&parsed, &current).is_eq()
                };
                matches.then_some((parsed, value))
            })
            .max_by(|(a, av), (b, bv)| scheme.order(a, b).then_with(|| av.cmp(bv)))
            .map(|(_, value)| value))
    }
    /// Resolve floating action aliases by their commit and mise numeric
    /// selectors by their release line. Never infer a pinned action's version
    /// from a different commit, or use release-age policy to rewrite the
    /// observed current version.
    pub fn resolved_current_version(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
    ) -> Result<Option<String>> {
        if dep.proposing().runtime_toolchain {
            let scheme = Ecosystem::of(dep.scheme, dep.source);
            // A range that does not parse matches nothing.
            let Ok(range) = scheme.requirement(&dep.current) else {
                return Ok(None);
            };
            return Ok(catalog
                .versions
                .iter()
                .filter(|v| !v.yanked && !v.deprecated)
                .filter_map(|v| Some((scheme.parse(&v.version).ok()?, &v.version)))
                .filter(|(parsed, _)| {
                    parsed.0.pre.is_empty() && range.matches(parsed).unwrap_or(false)
                })
                .max_by(|(a, av), (b, bv)| scheme.order(a, b).then_with(|| av.cmp(bv)))
                .map(|(_, version)| version.trim_start_matches('v').into()));
        }
        if dep.proposing().selector_resolved {
            return self.resolved_tool_version(dep, catalog);
        }
        if dep.proposing().short_tags != ShortTags::Floating {
            return Ok(None);
        }
        let current = dep.resolved.as_deref().unwrap_or(&dep.current);
        let Some(n) = numeric_fields(current) else {
            return Ok(None);
        };
        if n >= 3 {
            return Ok(Some(current.into()));
        }
        let digest = dep.digest.as_deref().or_else(|| {
            catalog
                .versions
                .iter()
                .find(|v| v.version == current)
                .and_then(|v| v.digest.as_deref())
        });
        Ok(catalog
            .versions
            .iter()
            .filter(|v| {
                numeric_fields(&v.version).is_some_and(|n| n == 3)
                    && numeric_prefix(current, &v.version)
                    && digest.is_some_and(|d| v.digest.as_deref() == Some(d))
            })
            .filter_map(|v| Some((Ecosystem::Loose.parse(&v.version).ok()?, &v.version)))
            .max_by(|(a, av), (b, bv)| Ecosystem::Loose.order(a, b).then_with(|| av.cmp(bv)))
            .map(|(_, v)| v.clone()))
    }
}
/// The baseline `evaluate_with` reads for `current` when no catalog
/// resolves it, as a text `scheme` parses back to the same version: the
/// version itself, or the floor of the declared range.
fn floor_text(scheme: Ecosystem, declared: &str, current: &str) -> Option<(String, Parsed)> {
    if let Ok(parsed) = scheme.parse(current) {
        return Some((current.to_owned(), parsed));
    }
    let parsed = scheme.floor(declared, current)?;
    let text = parsed
        .2
        .clone()
        .or_else(|| parsed.1.as_ref().map(ToString::to_string))
        .unwrap_or_else(|| parsed.0.to_string());
    let back = scheme.parse(&text).ok()?;
    scheme
        .order(&back, &parsed)
        .is_eq()
        .then_some((text, parsed))
}
/// The committed cooldown a proposed target still sits inside, when `dep`
/// carries one: only a security fix the floor did not hold can be marked —
/// anything else inside the cooldown is held back, not proposed.
fn inside_cooldown(
    dep: &Dependency,
    published_at: Option<Published>,
    now: DateTime<Utc>,
) -> Option<Box<patchula_report::Cooldown>> {
    let cooldown = dep.cooldown.as_ref()?;
    let inside =
        published_at.is_some_and(|published| eligible_at(published.at(), cooldown.hours) > now);
    inside.then(|| {
        Box::new(patchula_report::Cooldown {
            hours: cooldown.hours,
            file: cooldown.file.clone(),
        })
    })
}
fn summarize(mut releases: Vec<HeldBack>, scheme: Ecosystem) -> Vec<HeldBack> {
    releases.sort();
    releases.dedup();
    // Keyed by word, not the enum, so classes come out in the words'
    // alphabetical order, which reports are written in.
    let mut groups = std::collections::BTreeMap::<&'static str, HeldBack>::new();
    for release in releases {
        if let Some(summary) = groups.get_mut(release.update_type.as_str()) {
            if scheme
                .parse(&release.version)
                .ok()
                .zip(scheme.parse(&summary.version).ok())
                .is_some_and(|(a, b)| scheme.order(&a, &b).is_gt())
            {
                summary.version.clone_from(&release.version);
                summary
                    .target_eligible_at
                    .clone_from(&release.target_eligible_at);
            }
            if release.eligible_at < summary.eligible_at {
                summary.eligible_at = release.eligible_at;
                summary.published_at = release.published_at;
            }
            if summary.cooldown.is_none() {
                summary.cooldown = release.cooldown;
            }
            summary.versions.push(release.version);
        } else {
            groups.insert(release.update_type.as_str(), release);
        }
    }
    groups.into_values().collect()
}
/// A yanked or deprecated release `lookup_evidence` reports, as `value`.
fn rejected_version(version: &Version, value: &str) -> patchula_report::RejectedVersion {
    patchula_report::RejectedVersion {
        version: value.into(),
        reason: if version.yanked {
            "yanked"
        } else {
            "deprecated"
        }
        .into(),
    }
}
/// Rejected releases in report order, each once.
fn sorted_rejected(
    mut rejected: Vec<patchula_report::RejectedVersion>,
) -> Vec<patchula_report::RejectedVersion> {
    rejected.sort_by(|a, b| a.version.cmp(&b.version).then(a.reason.cmp(&b.reason)));
    rejected.dedup();
    rejected
}
/// The version an `extract` pattern's `version` group captures from `text`,
/// or `text` itself without a pattern. A text the pattern does not match has
/// no version.
fn extracted<'t>(extract: Option<&Regex>, text: &'t str) -> Option<&'t str> {
    match extract {
        Some(regex) => regex.captures(text)?.name("version").map(|m| m.as_str()),
        None => Some(text),
    }
}
/// Whether a proposal of the same class already reaches `version`, so a
/// hold on it says nothing the proposal does not.
fn superseded(scheme: Ecosystem, proposals: &[Proposal], version: &str, kind: Update) -> bool {
    let Ok(version) = scheme.parse(version) else {
        return false;
    };
    proposals
        .iter()
        .filter(|u| u.update_type == kind)
        .filter_map(|u| u.new_version.as_deref().and_then(|v| scheme.parse(v).ok()))
        .any(|v| scheme.order(&version, &v) != Ordering::Greater)
}
fn any<T: PartialEq>(values: &[T], value: T) -> bool {
    values.is_empty() || values.contains(&value)
}
/// Whether `text` passes the `permitted` filter, when one is set.
/// Whether a release is a prerelease: by its version syntax, or because its
/// source marks it one (a GitHub release flagged as a prerelease).
fn prerelease(parsed: &Parsed, version: &Version) -> bool {
    !parsed.0.pre.is_empty() || version.prerelease
}
/// Whether `permitted`, which `text` already satisfies, deliberately admits
/// the prerelease `text` (see `Filter::asks_for_prerelease`). Without a
/// filter, nothing asks.
fn asks_for_prerelease(
    permitted: Option<&Filter>,
    scheme: Ecosystem,
    text: &str,
    parsed: &Parsed,
) -> bool {
    let Some(filter) = permitted else {
        return false;
    };
    filter.asks_for_prerelease(scheme, || without_prerelease(scheme, text, parsed))
}
/// `text` without its prerelease part: the longest prefix, cut before a
/// separator or where digits and letters meet, that parses as a release
/// (`2.2.0` for `2.2.0-rc.1`, `3.0` for `3.0rc1`, `1.5` for `1.5-beta1`).
/// A version that is a prerelease only by its source's flag, or one with
/// no such prefix, is its own release.
fn without_prerelease(scheme: Ecosystem, text: &str, parsed: &Parsed) -> String {
    if parsed.0.pre.is_empty() {
        return text.to_owned();
    }
    // A Docker tag keeps its variant: `1.0.0-rc.1-alpine` is `1.0.0-alpine`.
    if scheme == Ecosystem::Docker {
        return patchula_versioning::docker_release(text);
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for i in (1..chars.len()).rev() {
        let (at, c) = chars[i];
        let previous = chars[i - 1].1;
        let cut = matches!(c, '-' | '.' | '_' | '+')
            || (c.is_ascii_digit() != previous.is_ascii_digit()
                && c.is_ascii_alphanumeric()
                && previous.is_ascii_alphanumeric());
        if !cut {
            continue;
        }
        let prefix = text[..at].trim_end_matches(['-', '.', '_', '+']);
        if !prefix.is_empty() && scheme.parse(prefix).is_ok_and(|p| p.0.pre.is_empty()) {
            return prefix.to_owned();
        }
    }
    text.to_owned()
}
fn permitted_matches(permitted: Option<&Filter>, scheme: Ecosystem, text: &str) -> Result<bool> {
    match permitted {
        Some(filter) => filter.matches(scheme, text),
        None => Ok(true),
    }
}
fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}
/// Whether two candidates are on one track: a pin with a pin, otherwise the
/// same npm-style class against `baseline`. A next pre-1.0 compatibility
/// boundary and a numeric-major alternative are both kept, even though Cargo
/// calls both major.
/// What checking one release's eligibility found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
    Eligible,
    /// Held back, its date unread, or outside the release channel.
    Ineligible,
    /// Pending: its date must be read first (`Evaluation::dates_wanted`).
    Pending,
}
/// A release past every filter that reads no date, as `evaluate_catalog`
/// classified it.
struct Admitted<'v, 'e> {
    parsed: Parsed,
    version: &'v Version,
    normalized: String,
    kind: Update,
    effective: &'e Effective<'e>,
}
fn same_track(baseline: &Parsed, a: (&Parsed, Update), b: (&Parsed, Update)) -> bool {
    match (a.1 == Update::Pin, b.1 == Update::Pin) {
        (true, true) => true,
        (false, false) => {
            Ecosystem::Npm.classify(baseline, a.0) == Ecosystem::Npm.classify(baseline, b.0)
        }
        _ => false,
    }
}
fn release_age(version: &Version, now: DateTime<Utc>) -> Option<ReleaseAge> {
    version.published_at.map(|published_at| ReleaseAge {
        published_at: published_at.to_string(),
        evaluated_at: timestamp(now),
    })
}

// SemVer precedence deliberately ignores build metadata. Break equal-precedence
// ties by the complete source record so pagination/concurrency/cache order can
// never select a different concrete artifact at a fixed evaluation time.
fn candidate_order(
    scheme: Ecosystem,
    a: &Parsed,
    av: &Version,
    b: &Parsed,
    bv: &Version,
) -> Ordering {
    scheme.order(a, b).then_with(|| {
        (&av.version, &av.published_at, &av.digest).cmp(&(
            &bv.version,
            &bv.published_at,
            &bv.digest,
        ))
    })
}

/// The version text of `dep`'s ref, its version comment when it has one.
/// A commit pin's comment may name a monorepo tag (`deploy/v1.2.3`), whose
/// version follows the last `/` and which the pin's catalog confirms; a ref
/// spelled so may be a branch, so only a pin's text is split.
fn ref_version(dep: &Dependency) -> &str {
    let current = dep.resolved.as_deref().unwrap_or(&dep.current);
    match current.rsplit_once('/') {
        Some((_, version)) if dep.digest.is_some() => version,
        _ => current,
    }
}
/// A commit pin with no version comment: which release it is can only be
/// read from the tags pointing at its commit.
pub fn unnamed_pin(dep: &Dependency) -> bool {
    dep.proposing().pin.commit && dep.digest.is_some() && dep.resolved.is_none()
}
/// The tag an unnamed commit pin stands for, of the version tags pointing
/// at its commit. A tag another one there spells more precisely names the
/// same release (`v4` and `v4.2` beside `v4.2.1`), so the most specific
/// stands. Tags that name it in different forms (`v4.2.1` and
/// `2024.06.01`) are settled by the form most of the repository's tags
/// have, its release scheme; when no form clearly leads, there is no
/// answer, rather than a guess that may never update. A commit no version
/// tag points at, such as a branch commit, has none.
fn pinned_tag(dep: &Dependency, catalog: &Catalog) -> Result<String> {
    let commit = dep.digest.as_deref().unwrap_or_default();
    if catalog.versions.iter().all(|v| v.digest.is_none()) {
        return Err(format!(
            "the SHA pin has no version comment, and the tag catalog of {} records no commits to find its tag by",
            dep.package
        ));
    }
    let tags: Vec<(&String, (bool, usize), Parsed)> = catalog
        .versions
        .iter()
        .filter(|v| {
            v.digest
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(commit))
        })
        .filter_map(|v| {
            Some((
                &v.version,
                tag_form(&v.version)?,
                Ecosystem::Loose.parse(&v.version).ok()?,
            ))
        })
        .collect();
    let names: Vec<_> = tags
        .iter()
        .filter(|(a, form, _)| {
            !tags
                .iter()
                .any(|(b, other, _)| a != b && form.0 == other.0 && numeric_prefix(a, b))
        })
        .collect();
    let forms: std::collections::BTreeSet<(bool, usize)> =
        names.iter().map(|(_, form, _)| *form).collect();
    let form = if forms.len() > 1 {
        let mut ranked: Vec<(usize, (bool, usize))> = forms
            .iter()
            .map(|form| {
                let count = catalog
                    .versions
                    .iter()
                    .filter(|v| tag_form(&v.version) == Some(*form))
                    .count();
                (count, *form)
            })
            .collect();
        ranked.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        if ranked[0].0 == ranked[1].0 {
            let named: Vec<&str> = names.iter().map(|(name, _, _)| name.as_str()).collect();
            return Err(format!(
                "the SHA pin has no version comment, and the tags of {} at commit {commit} name it in different forms ({}), none of them clearly the one its releases are tagged in. Add a `# vX.Y.Z` comment naming the release to track",
                dep.package,
                named.join(", ")
            ));
        }
        Some(ranked[0].1)
    } else {
        forms.first().copied()
    };
    names
        .iter()
        .filter(|(_, other, _)| Some(*other) == form)
        .max_by(|(av, _, a), (bv, _, b)| Ecosystem::Loose.order(a, b).then_with(|| av.cmp(bv)))
        .map(|(version, _, _)| (*version).clone())
        .ok_or_else(|| {
            format!(
                "the SHA pin has no version comment, and no version tag of {} points at commit {commit}: it is a branch or untagged commit, so no release can replace it. Pin a tagged commit, or add a `# vX.Y.Z` comment naming the release to track",
                dep.package
            )
        })
}
/// A numeric version tag's form: whether it starts with `v`, and how many
/// numbers it has.
fn tag_form(version: &str) -> Option<(bool, usize)> {
    Some((version.starts_with('v'), numeric_fields(version)?))
}
fn numeric_fields(value: &str) -> Option<usize> {
    let fields: Vec<_> = value.trim_start_matches('v').split('.').collect();
    fields
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then_some(fields.len())
}

fn numeric_prefix(prefix: &str, version: &str) -> bool {
    let prefix = prefix.trim_start_matches('v');
    let version = version.trim_start_matches('v');
    version == prefix
        || version
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// `target` at the precision of `current`, a short numeric tag such as `v4`
/// or `3.13`. Only a target that is all release numbers is shortened: one
/// with a prerelease or variant (`3.14-rc.1`, `v5.0.0-beta.2`) is written
/// whole, since cutting its numbers would name another tag than the one
/// whose digest is pinned.
fn action_value(current: &str, target: &str) -> String {
    if let Some(n @ 1..=2) = numeric_fields(current)
        && numeric_fields(target).is_some()
    {
        let prefix = if current.starts_with('v') { "v" } else { "" };
        format!(
            "{prefix}{}",
            target
                .trim_start_matches('v')
                .split('.')
                .take(n)
                .collect::<Vec<_>>()
                .join(".")
        )
    } else {
        target.into()
    }
}

/// Shorthands tests evaluate with: no dashboard overrides and no
/// advisories, which the engine always passes to `evaluate_with`.
#[cfg(any(test, feature = "testing"))]
impl Evaluator {
    pub fn propose(&self, dep: &Dependency, catalog: &Catalog) -> Result<Vec<Proposal>> {
        Ok(self.evaluate_at(dep, catalog, Utc::now())?.updates)
    }
    pub fn evaluate_at(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
        now: DateTime<Utc>,
    ) -> Result<Evaluation> {
        self.evaluate_with_age_overrides(dep, catalog, now, &Default::default())
    }
    pub fn evaluate_with_age_overrides(
        &self,
        dep: &Dependency,
        catalog: &Catalog,
        now: DateTime<Utc>,
        overrides: &std::collections::BTreeSet<(String, String)>,
    ) -> Result<Evaluation> {
        self.evaluate_with(dep, catalog, now, overrides, None)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use patchula_words::Manager;

    fn config(text: &str) -> Config {
        patchula_config::load_files(
            "/repo/patchula.pkl",
            std::collections::BTreeMap::from([(
                "/repo/patchula.pkl".into(),
                format!("amends \"PatchulaConfig.pkl\"\n{text}"),
            )]),
        )
        .unwrap()
    }

    /// `(version, yanked, deprecated)` releases, in catalog order.
    fn catalog(versions: &[(&str, bool, bool)]) -> Catalog {
        Catalog {
            versions: versions
                .iter()
                .map(|(version, yanked, deprecated)| Version {
                    version: (*version).into(),
                    published_at: None,
                    digest: None,
                    deprecated: *deprecated,
                    yanked: *yanked,
                    prerelease: false,
                    unchecked: false,
                    pending: false,
                })
                .collect(),
            dist_tags: Default::default(),
            ..Default::default()
        }
    }

    /// What `evaluate_with` carries for the report, checked against the
    /// standalone reads it replaces; returns whether it carried evidence.
    fn carries_the_standalone_reads(eval: &Evaluator, dep: &Dependency, catalog: &Catalog) -> bool {
        let now = DateTime::parse_from_rfc3339("2026-10-15T00:00:00Z")
            .unwrap()
            .into();
        let evaluation = eval
            .evaluate_with(dep, catalog, now, &Default::default(), None)
            .unwrap();
        assert_eq!(
            evaluation.resolved_current,
            Some(eval.resolved_current_version(dep, catalog).unwrap()),
            "{dep:?}"
        );
        let standalone = eval.lookup_evidence(dep, Some(catalog), now);
        match evaluation.lookup_evidence {
            Some(evidence) => {
                assert_eq!(Ok(evidence), standalone, "{dep:?}");
                true
            }
            None => {
                assert!(standalone.is_err(), "{dep:?}: {standalone:?}");
                false
            }
        }
    }

    /// Evaluation gathers the report's resolved current version and lookup
    /// evidence in its own pass, exactly as the standalone reads give them:
    /// rejected releases above the declared current version (through an
    /// `extract` pattern, deduplicated), and every class's disabled state.
    /// A digest-only rule that fails leaves the evidence to the report.
    #[test]
    fn evaluation_carries_the_report_reads_it_replaces() {
        let releases = catalog(&[
            ("0.9.0", true, false),
            ("1.0.0", false, false),
            ("1.1.0", false, true),
            ("1.2.0", true, true),
            ("1.2.0", true, false),
            ("1.3.0", false, false),
            ("2.0.0", true, false),
            ("2.1.0", false, false),
        ]);
        let npm = |current: &str, resolved: Option<&str>| Dependency {
            current: current.into(),
            resolved: resolved.map(Into::into),
            ..patchula_manager::testing::dependency(
                Manager::Npm,
                DependencyKind::Production,
                Source::Npm,
            )
        };
        let plain = Evaluator::new(&config(""), Default::default()).unwrap();
        let no_major = Evaluator::new(
            &config(
                "rules { new Rule { select = new Selector { updates = new Listing { \"major\" } }; apply = new Overrides { active = false } } }\n",
            ),
            Default::default(),
        )
        .unwrap();
        for eval in [&plain, &no_major] {
            for dep in [
                npm("1.0.0", Some("1.0.0")),
                npm("1.0.0", None),
                npm("^1.0.0", Some("1.1.0")),
                npm("^1.0.0", None),
            ] {
                assert!(carries_the_standalone_reads(eval, &dep, &releases));
            }
        }
        let rejected = |eval: &Evaluator, dep: &Dependency, catalog: &Catalog| {
            eval.evaluate_with(dep, catalog, Utc::now(), &Default::default(), None)
                .unwrap()
                .lookup_evidence
                .unwrap()
                .rejected
                .into_iter()
                .map(|r| (r.version, r.reason))
                .collect::<Vec<_>>()
        };
        let dep = npm("1.0.0", Some("1.0.0"));
        assert_eq!(
            rejected(&plain, &dep, &releases),
            [
                ("1.1.0".to_owned(), "deprecated".to_owned()),
                ("1.2.0".into(), "yanked".into()),
                ("2.0.0".into(), "yanked".into()),
            ]
        );
        // A range with no resolved version has no evidence baseline, though
        // evaluation proposes from the range's floor.
        assert!(rejected(&plain, &npm("^1.0.0", None), &releases).is_empty());
        let disabled = |eval: &Evaluator| {
            eval.evaluate_with(&dep, &releases, Utc::now(), &Default::default(), None)
                .unwrap()
                .lookup_evidence
                .unwrap()
                .disabled_updates
        };
        assert_eq!(
            disabled(&no_major),
            plain_with(&disabled(&plain), Update::Major)
        );

        // Tags read through an `extract` pattern; one it does not match is
        // never rejected.
        let tagged = catalog(&[
            ("v1.0.0", false, false),
            ("v1.1.0", true, false),
            ("release-1.2.0", true, false),
            ("v1.3.0", false, false),
        ]);
        let dep = Dependency {
            current: "v1.0.0".into(),
            resolved: Some("1.0.0".into()),
            extract: Some("^v(?<version>.+)$".into()),
            ..patchula_manager::testing::dependency(
                Manager::Regex,
                DependencyKind::Production,
                Source::GithubReleases,
            )
        };
        assert!(carries_the_standalone_reads(&plain, &dep, &tagged));
        assert_eq!(
            rejected(&plain, &dep, &tagged),
            [("1.1.0".to_owned(), "yanked".to_owned())]
        );

        // A digest-only rule the image's versions cannot evaluate fails no
        // proposal; the report reads the evidence and warns.
        let image = Dependency {
            current: "1.0".into(),
            resolved: None,
            scheme: patchula_words::Scheme::Docker,
            ..patchula_manager::testing::dependency(
                Manager::Dockerfile,
                DependencyKind::ContainerImage,
                Source::Docker,
            )
        };
        let images = catalog(&[
            ("1.0", false, false),
            ("1.1", true, false),
            ("1.2", false, false),
        ]);
        let broken_digest = Evaluator::new(
            &config(
                "rules { new Rule { select = new Selector { updates = new Listing { \"digest\" }; current = \"semver:^1\" }; apply = new Overrides { digest = false } } }\n",
            ),
            Default::default(),
        )
        .unwrap();
        assert!(carries_the_standalone_reads(&plain, &image, &images));
        assert!(!carries_the_standalone_reads(
            &broken_digest,
            &image,
            &images
        ));

        // Early-return exits leave `lookup_evidence` to the report and either
        // carry the resolved current version (post-resolution exits) or leave
        // it to the report (pre-resolution exits).
        let now: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-10-15T00:00:00Z")
            .unwrap()
            .into();
        let mut with_dist_tag = releases.clone();
        with_dist_tag
            .dist_tags
            .insert("latest".into(), "2.1.0".into());
        for (dep, cat, expects_resolved) in [
            (npm("latest", None), &with_dist_tag, true),
            (
                Dependency {
                    current: "alpine".into(),
                    ..image.clone()
                },
                &images,
                true,
            ),
            (
                Dependency {
                    current: "github:NixOS/nixpkgs".into(),
                    ..patchula_manager::testing::dependency(
                        Manager::Nix,
                        DependencyKind::FlakeInput,
                        Source::Nix,
                    )
                },
                &releases,
                false,
            ),
            (
                Dependency {
                    kind: DependencyKind::Transitive,
                    ..npm("1.0.0", Some("1.0.0"))
                },
                &releases,
                false,
            ),
        ] {
            let evaluation = plain
                .evaluate_with(&dep, cat, now, &Default::default(), None)
                .unwrap();
            assert!(evaluation.lookup_evidence.is_none(), "{dep:?}");
            let expected =
                expects_resolved.then(|| plain.resolved_current_version(&dep, cat).unwrap());
            assert_eq!(evaluation.resolved_current, expected, "{dep:?}");
        }
        let ignored = Evaluator::new(
            &config("ignore = new Listing { \"*\" }\n"),
            Default::default(),
        )
        .unwrap();
        let evaluation = ignored
            .evaluate_with(
                &npm("1.0.0", Some("1.0.0")),
                &releases,
                now,
                &Default::default(),
                None,
            )
            .unwrap();
        assert!(evaluation.resolved_current.is_none());
        assert!(evaluation.lookup_evidence.is_none());
    }

    /// `disabled` with `kind` added, in `Update::ALL` order.
    fn plain_with(disabled: &[Update], kind: Update) -> Vec<Update> {
        Update::ALL
            .iter()
            .copied()
            .filter(|update| *update == kind || disabled.contains(update))
            .collect()
    }

    /// A step action gets no new SHA pin when its workflow is one
    /// `actions.lock` lists: the owner's `gh actions-lock` would unpin it.
    /// An existing pin still moves with its update, and reusable workflows
    /// (`jobs.<id>.uses`), which the lock does not cover, keep pinning, as
    /// does a step action in a workflow the lock does not list.
    #[test]
    fn locked_workflows_suppress_only_new_step_action_pins() {
        let config = patchula_config::load_files(
            "/repo/patchula.pkl",
            std::collections::BTreeMap::from([(
                "/repo/patchula.pkl".into(),
                "amends \"PatchulaConfig.pkl\"\n".to_owned(),
            )]),
        )
        .unwrap();
        let dep =
            |file: &str, kind: DependencyKind, digest: Option<&str>| patchula_manager::Dependency {
                file: file.into(),
                form: patchula_manager::EditForm::Scalar(patchula_manager::Syntax::Yaml),
                name: "actions/checkout".into(),
                package: "actions/checkout".into(),
                current: "v7.0.0".into(),
                resolved: Some("v7.0.0".into()),
                digest: digest.map(|d| d.into()),
                ..patchula_manager::testing::dependency(
                    Manager::GithubActions,
                    kind,
                    Source::GithubTags,
                )
            };
        let locked = std::collections::BTreeSet::from([".github/workflows/ci.yml".to_owned()]);
        let eval = Evaluator::new(
            &config,
            Context {
                locked_workflows: locked,
                ..Default::default()
            },
        )
        .unwrap();
        // Suppressed: new pin on a step action in a listed workflow.
        let action = dep(".github/workflows/ci.yml", DependencyKind::Action, None);
        assert!(!eval.digest_policy_applies(&action));
        assert!(eval.digest_proposal(&action, "sha1-x").unwrap().is_none());
        // Kept: an existing pin still gets digest updates.
        let pinned = dep(
            ".github/workflows/ci.yml",
            DependencyKind::Action,
            Some("sha1-old"),
        );
        assert!(eval.digest_policy_applies(&pinned));
        // Kept: a reusable workflow in the same file still pins.
        let reusable = dep(
            ".github/workflows/ci.yml",
            DependencyKind::ReusableWorkflow,
            None,
        );
        assert!(eval.digest_policy_applies(&reusable));
        // Kept: a step action in an unlisted workflow still pins.
        let other = dep(".github/workflows/other.yml", DependencyKind::Action, None);
        assert!(eval.digest_policy_applies(&other));
    }

    /// An unnamed pin whose commit carries tags in two forms is named in the
    /// form most of the repository's tags have; when neither form leads, it
    /// is not named at all, so the evaluation warns instead of guessing.
    #[test]
    fn an_unnamed_pin_is_named_in_the_repository_release_scheme() {
        let pin = "a".repeat(40);
        let dep = patchula_manager::Dependency {
            form: patchula_manager::EditForm::Scalar(patchula_manager::Syntax::Yaml),
            name: "acme/tool".into(),
            package: "acme/tool".into(),
            current: pin.clone(),
            resolved: None,
            digest: Some(pin.clone()),
            ..patchula_manager::testing::dependency(
                Manager::GithubActions,
                DependencyKind::Action,
                Source::GithubTags,
            )
        };
        let tagged = |tags: &[(&str, &str)]| Catalog {
            versions: tags
                .iter()
                .map(|(version, sha)| Version {
                    digest: Some((*sha).into()),
                    ..Version::new((*version).into())
                })
                .collect(),
            dist_tags: Default::default(),
            ..Default::default()
        };
        let other = "b".repeat(40);
        let releases = tagged(&[
            ("v4.2.1", &pin),
            ("v4.2", &pin),
            ("2024.06.01", &pin),
            ("v4.1.0", &other),
            ("v4.0.0", &other),
        ]);
        assert_eq!(pinned_tag(&dep, &releases).unwrap(), "v4.2.1");
        let dated = tagged(&[
            ("v4.2.1", &pin),
            ("2024.06.01", &pin),
            ("2024.05.01", &other),
            ("2024.04.01", &other),
        ]);
        assert_eq!(pinned_tag(&dep, &dated).unwrap(), "2024.06.01");
        let even = tagged(&[("v4.2.1", &pin), ("2024.06.01", &pin)]);
        let error = pinned_tag(&dep, &even).unwrap_err();
        assert!(
            error.contains("v4.2.1") && error.contains("2024.06.01"),
            "{error}"
        );
    }

    /// A commit pin is named by the tag its commit carries, whatever the
    /// comment's spelling: proposals name their target tag as the catalog
    /// spells it, and write the comment as the pin's own is spelled. A
    /// monorepo action follows its directory's own tags.
    #[test]
    fn a_commit_pin_is_named_by_the_tag_at_its_commit() {
        let (pin, newer, other) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let eval = Evaluator::new(&config(""), Context::default()).unwrap();
        let pinned = |comment: Option<&str>, subpath: Option<&str>| patchula_manager::Dependency {
            form: patchula_manager::EditForm::Scalar(patchula_manager::Syntax::Yaml),
            name: "acme/tool".into(),
            package: "acme/tool".into(),
            current: comment.unwrap_or(&pin).into(),
            resolved: comment.map(Into::into),
            digest: Some(pin.clone()),
            subpath: subpath.map(Into::into),
            ..patchula_manager::testing::dependency(
                Manager::GithubActions,
                DependencyKind::Action,
                Source::GithubTags,
            )
        };
        let tagged = |tags: &[(&str, &str)]| Catalog {
            versions: tags
                .iter()
                .map(|(version, sha)| Version {
                    digest: Some((*sha).into()),
                    ..Version::new((*version).into())
                })
                .collect(),
            ..Default::default()
        };
        let evaluate = |dep: &Dependency, catalog: &Catalog| {
            eval.evaluate_at(dep, catalog, Utc::now()).unwrap()
        };
        let proposes = |evaluation: &Evaluation, version: &str, value: &str| {
            evaluation.updates.iter().any(|u| {
                u.new_version.as_deref() == Some(version) && u.new_value.as_deref() == Some(value)
            })
        };

        // `# 7.0.6` on the commit of `v7.0.6`.
        let releases = tagged(&[("v7.0.6", &pin), ("v7.0.7", &newer)]);
        let named = evaluate(&pinned(Some("7.0.6"), None), &releases);
        assert_eq!(named.current_tag.as_deref(), Some("v7.0.6"));
        assert!(proposes(&named, "v7.0.7", "7.0.7"), "{:?}", named.updates);
        assert!(named.warnings.is_empty(), "{:?}", named.warnings);

        // `# v2.40.0` on the commit an annotated `2.40.0` peels to.
        let releases = tagged(&[("2.40.0", &pin), ("2.41.0", &newer)]);
        let named = evaluate(&pinned(Some("v2.40.0"), None), &releases);
        assert_eq!(named.current_tag.as_deref(), Some("2.40.0"));
        assert!(proposes(&named, "2.41.0", "v2.41.0"), "{:?}", named.updates);

        // A monorepo action follows its directory's tags, and only them.
        let monorepo = tagged(&[
            ("deploy/v1.3.1", &pin),
            ("deploy/v1.3.2", &newer),
            ("notify/v9.0.0", &newer),
            ("v5.0.0", &other),
        ]);
        let short = evaluate(&pinned(Some("v1.3.1"), Some("actions/deploy")), &monorepo);
        assert_eq!(short.current_tag.as_deref(), Some("deploy/v1.3.1"));
        assert!(
            proposes(&short, "deploy/v1.3.2", "v1.3.2"),
            "{:?}",
            short.updates
        );
        assert_eq!(short.updates.len(), 1, "{:?}", short.updates);
        let full = evaluate(
            &pinned(Some("deploy/v1.3.1"), Some("actions/deploy")),
            &monorepo,
        );
        assert_eq!(full.current_tag.as_deref(), Some("deploy/v1.3.1"));
        assert!(
            proposes(&full, "deploy/v1.3.2", "deploy/v1.3.2"),
            "{:?}",
            full.updates
        );
        let unnamed = evaluate(&pinned(None, Some("actions/deploy")), &monorepo);
        assert!(
            proposes(&unnamed, "deploy/v1.3.2", "deploy/v1.3.2"),
            "{:?}",
            unnamed.updates
        );

        // A commit carrying another release than the comment names is that
        // release, with a warning.
        let stale = tagged(&[("v7.0.6", &other), ("v7.0.8", &pin), ("v7.0.9", &newer)]);
        let named = evaluate(&pinned(Some("v7.0.6"), None), &stale);
        assert_eq!(named.current_tag.as_deref(), Some("v7.0.8"));
        assert!(proposes(&named, "v7.0.9", "v7.0.9"), "{:?}", named.updates);
        assert_eq!(named.warnings.len(), 1);

        // A comment whose tag moved off the commit names that tag, which the
        // digest check moves the pin to; so does a floating tag that moved
        // on along its release line.
        let moved = tagged(&[("v7.0.6", &other)]);
        let named = evaluate(&pinned(Some("7.0.6"), None), &moved);
        assert_eq!(named.current_tag.as_deref(), Some("v7.0.6"));
        assert!(named.warnings.is_empty(), "{:?}", named.warnings);
        let floating = tagged(&[("v4", &newer), ("v4.2.0", &newer), ("v4.1.0", &pin)]);
        let named = evaluate(&pinned(Some("v4"), None), &floating);
        assert_eq!(named.current_tag.as_deref(), Some("v4"));
        assert!(named.warnings.is_empty(), "{:?}", named.warnings);

        // A comment naming no tag, on a commit no version tag points at, is
        // an evaluation error, which the engine reports as a warning.
        let Err(error) = eval.evaluate_at(&pinned(Some("v9.9.9"), None), &moved, Utc::now()) else {
            panic!("a comment naming no tag must not evaluate");
        };
        assert!(error.contains("v9.9.9"), "{error}");
    }

    fn monorepo_pin(comment: &str, commit: &str, source: Source) -> patchula_manager::Dependency {
        patchula_manager::Dependency {
            form: patchula_manager::EditForm::Scalar(patchula_manager::Syntax::Yaml),
            name: "acme/shared".into(),
            package: "acme/shared".into(),
            current: comment.into(),
            resolved: Some(comment.into()),
            digest: Some(commit.into()),
            subpath: Some("actions/deploy".into()),
            ..patchula_manager::testing::dependency(
                Manager::GithubActions,
                DependencyKind::Action,
                source,
            )
        }
    }

    fn tagged(tags: &[(&str, &str)]) -> Catalog {
        Catalog {
            versions: tags
                .iter()
                .map(|(version, sha)| Version {
                    digest: Some((*sha).into()),
                    ..Version::new((*version).into())
                })
                .collect(),
            ..Default::default()
        }
    }

    /// A forge action pinned with a monorepo tag comment needs its catalog,
    /// which alone gives its digests, as a plain comment's pin does.
    #[test]
    fn a_forge_pin_with_a_monorepo_comment_needs_its_catalog() {
        let eval = Evaluator::new(&config(""), Context::default()).unwrap();
        for comment in ["v1.3.1", "deploy/v1.3.1"] {
            let pin = monorepo_pin(comment, &"a".repeat(40), Source::ForgeTags);
            assert!(eval.needs_forge_catalog(&pin), "{comment}");
            assert!(eval.needs_lookup(&pin), "{comment}");
        }
        // An unpinned ref spelled so may be a branch.
        let mut branch = monorepo_pin("deploy/v1.3.1", "", Source::ForgeTags);
        branch.digest = None;
        assert!(!eval.needs_forge_catalog(&branch));
    }

    /// A monorepo pin's held release names the tag an update to it would,
    /// so the dashboard's tick on it matches and lifts the wait.
    #[test]
    fn a_ticked_held_monorepo_release_is_honoured() {
        let (pin, newer) = ("a".repeat(40), "b".repeat(40));
        let mut cfg = config("");
        cfg.defaults.wait_hours = 24;
        let eval = Evaluator::new(&cfg, Context::default()).unwrap();
        let now = Utc::now();
        let mut catalog = tagged(&[("deploy/v1.3.1", &pin), ("deploy/v1.3.2", &newer)]);
        catalog.versions[1].published_at = Published::from_datetime(now - Duration::hours(1));
        let dep = monorepo_pin("v1.3.1", &pin, Source::GithubTags);

        let held = eval
            .evaluate_with(&dep, &catalog, now, &Default::default(), None)
            .unwrap();
        assert!(held.updates.is_empty(), "{:?}", held.updates);
        assert_eq!(held.held_back.len(), 1);
        assert_eq!(held.held_back[0].version, "deploy/v1.3.2");

        let ticked = std::collections::BTreeSet::from([(
            held.held_back[0].version.clone(),
            held.held_back[0].update_type.as_str().to_owned(),
        )]);
        let released = eval
            .evaluate_with(&dep, &catalog, now, &ticked, None)
            .unwrap();
        let update = released.updates.first().expect("the tick lifts the wait");
        assert_eq!(update.new_version, Some(held.held_back[0].version.clone()));
        assert_eq!(update.new_value.as_deref(), Some("v1.3.2"));
    }

    /// A comment whose prefix names no tags follows the tag its commit
    /// carries, with a warning, and the update drops the stale prefix; with
    /// no version tag at the commit it is an error.
    #[test]
    fn a_comment_naming_an_untagged_family_follows_the_commit() {
        let (pin, newer) = ("a".repeat(40), "b".repeat(40));
        let eval = Evaluator::new(&config(""), Context::default()).unwrap();
        let mut dep = monorepo_pin("ghost/v1.3.1", &pin, Source::GithubTags);
        dep.subpath = None;
        let catalog = tagged(&[("v1.3.1", &pin), ("v1.3.2", &newer)]);
        let named = eval.evaluate_at(&dep, &catalog, Utc::now()).unwrap();
        assert_eq!(named.current_tag.as_deref(), Some("v1.3.1"));
        assert_eq!(named.warnings.len(), 1, "{:?}", named.warnings);
        assert!(named.warnings[0].contains("ghost/"), "{:?}", named.warnings);
        assert!(
            named
                .updates
                .iter()
                .any(|u| u.new_version.as_deref() == Some("v1.3.2")
                    && u.new_value.as_deref() == Some("v1.3.2")),
            "{:?}",
            named.updates
        );

        let untagged = tagged(&[("v1.3.2", &newer)]);
        assert!(eval.evaluate_at(&dep, &untagged, Utc::now()).is_err());
    }

    /// A pin whose tag moved writes the comment for the tag it is named by:
    /// a stale comment is corrected by the move, a fitting one kept as
    /// spelled.
    #[test]
    fn a_digest_move_writes_the_comment_for_the_named_tag() {
        let (pin, moved, other) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let eval = Evaluator::new(&config(""), Context::default()).unwrap();
        let pinned = |comment: &str| patchula_manager::Dependency {
            subpath: None,
            ..monorepo_pin(comment, &pin, Source::GithubTags)
        };
        let stale = tagged(&[("v7.0.6", &other), ("v7.0.8", &pin)]);
        let dep = pinned("v7.0.6");
        assert_eq!(
            eval.evaluate_at(&dep, &stale, Utc::now())
                .unwrap()
                .current_tag
                .as_deref(),
            Some("v7.0.8")
        );
        let proposal = eval
            .digest_proposal_with_catalog(&dep, &moved, Some(&stale))
            .unwrap()
            .unwrap();
        assert_eq!(proposal.new_value.as_deref(), Some("v7.0.8"));
        assert_eq!(proposal.new_digest.as_deref(), Some(moved.as_str()));

        let fitting = tagged(&[("v7.0.6", &pin)]);
        let proposal = eval
            .digest_proposal_with_catalog(&pinned("7.0.6"), &moved, Some(&fitting))
            .unwrap()
            .unwrap();
        assert_eq!(proposal.new_value.as_deref(), Some("7.0.6"));
    }
}
