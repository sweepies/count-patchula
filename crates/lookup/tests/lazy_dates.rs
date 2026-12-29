//! Lazily dated catalogs evaluate exactly as eagerly dated ones. A source
//! that dates one version per request (Go) lists every version pending;
//! evaluation names the versions it reads (`EvaluationError::NeedsDates`), the
//! caller dates those and evaluates again, as the engine's settle stage
//! does. Each test checks the settled evaluation against the one an eager
//! catalog gives, where every candidate version was dated up front, a
//! version the source cannot describe dropped and a failed request left
//! unchecked.
use chrono::{DateTime, Duration, Utc};
use patchula_datasource::{
    Advisory, Affected, Candidates, Catalog, Event, Published, Range, Version,
};
use patchula_lookup::{Evaluation, EvaluationResult, Evaluator, advisory_query};
use patchula_manager::{Dependency, EditForm, Syntax};
use patchula_versioning::Ecosystem;
use patchula_words::{DependencyKind, Manager, Scheme, Source, Update};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

/// What the source would answer for one version.
#[derive(Clone, Copy, Debug)]
enum Truth {
    /// Published this many hours before `now`.
    Hours(i64),
    /// Served, with no time.
    Undated,
    /// Listed but not served (`.info` 404): not a release.
    Missing,
    /// Its date request fails.
    Fails,
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn dependency(source: Source, current: &str, resolved: Option<&str>) -> Dependency {
    let (manager, scheme, package) = match source {
        Source::Go => (Manager::Go, Scheme::Go, "example.com/mod"),
        Source::Npm => (Manager::Npm, Scheme::Semver, "lib"),
        Source::Packagist => (Manager::Composer, Scheme::Composer, "acme/lib"),
        _ => unreachable!(),
    };
    Dependency {
        form: EditForm::Scalar(Syntax::Json),
        name: package.into(),
        package: package.into(),
        current: current.into(),
        resolved: resolved.map(Into::into),
        scheme,
        ..patchula_manager::testing::dependency(manager, DependencyKind::Production, source)
    }
}

/// The default configuration, evaluated once: the random catalogs ask for a
/// fresh copy every round, and evaluating Pkl costs more than the round.
fn config() -> patchula_config::Config {
    static CONFIG: LazyLock<patchula_config::Config> = LazyLock::new(|| {
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap()
    });
    CONFIG.clone()
}

/// `releases` as the source lists them, newest first, each pending.
fn listed(releases: &[(&str, Truth)], scheme: Ecosystem) -> Catalog {
    let mut catalog = Catalog {
        versions: releases
            .iter()
            .map(|(version, _)| Version {
                pending: true,
                ..Version::new((*version).into())
            })
            .collect(),
        ..Default::default()
    };
    catalog.sort(scheme);
    catalog
}

/// The answer the source gives for `version`, applied as dating applies
/// it; `false` drops the version.
fn apply(version: &mut Version, truth: Truth) -> bool {
    version.pending = false;
    match truth {
        Truth::Hours(hours) => {
            version.published_at = Published::parse(&(now() - Duration::hours(hours)).to_rfc3339());
        }
        Truth::Undated => {}
        Truth::Missing => return false,
        Truth::Fails => version.unchecked = true,
    }
    true
}

/// `releases` dated up front for `candidates`, as eager dating did: each
/// candidate dated, a Missing one dropped, a failed one unchecked, and
/// every other version unchecked.
fn eager(releases: &[(&str, Truth)], scheme: Ecosystem, candidates: &Candidates) -> Catalog {
    let truths: BTreeMap<&str, Truth> = releases.iter().copied().collect();
    let mut catalog = listed(releases, scheme);
    catalog.versions.retain_mut(|version| {
        if candidates.describes(&version.version) {
            apply(version, truths[version.version.as_str()])
        } else {
            version.pending = false;
            version.unchecked = true;
            true
        }
    });
    catalog
}

/// Settle a lazily dated catalog for every evaluation in `evaluate`, as the
/// engine's settle stage does: evaluate, date what any evaluation wants
/// (and every version already dated before, which the store answers),
/// repeat. Returns the settled catalog, how many date requests it made and
/// how many rounds it took.
fn settle(
    releases: &[(&str, Truth)],
    scheme: Ecosystem,
    candidates: &Candidates,
    evaluate: &dyn Fn(&Catalog) -> Vec<EvaluationResult>,
) -> (Catalog, usize, usize) {
    let truths: BTreeMap<&str, Truth> = releases.iter().copied().collect();
    let mut catalog = listed(releases, scheme);
    let mut known: BTreeMap<String, Truth> = BTreeMap::new();
    let mut requests = 0;
    for round in 0.. {
        let wanted: BTreeSet<String> = evaluate(&catalog)
            .into_iter()
            .filter_map(Evaluation::dates_wanted)
            .flatten()
            .collect();
        if wanted.is_empty() {
            return (catalog, requests, round);
        }
        assert!(round < 64, "settling never ends: {wanted:?}");
        for version in &wanted {
            let pending = catalog
                .versions
                .iter()
                .any(|v| v.pending && v.version == *version);
            assert!(pending, "{version} is wanted but not pending");
            if !known.contains_key(version) && candidates.describes(version) {
                requests += 1;
                // A failed request is not kept: the next settle asks again.
                if !matches!(truths[version.as_str()], Truth::Fails) {
                    known.insert(version.clone(), truths[version.as_str()]);
                }
            }
        }
        catalog.versions.retain_mut(|version| {
            if !version.pending {
                return true;
            }
            match known.get(&version.version) {
                Some(truth) => apply(version, *truth),
                // Outside the candidates: listed unchecked, never asked.
                None if !candidates.describes(&version.version) => {
                    version.pending = false;
                    version.unchecked = true;
                    true
                }
                None if wanted.contains(&version.version) => apply(version, Truth::Fails),
                None => true,
            }
        });
    }
    unreachable!()
}

/// Everything of an evaluation the report reads, as JSON.
fn reported(evaluation: &Evaluation) -> String {
    serde_json::json!({
        "updates": evaluation.updates,
        "heldBack": evaluation.held_back,
        "notProposed": evaluation
            .not_proposed
            .iter()
            .map(|n| (&n.version, &n.reason))
            .collect::<Vec<_>>(),
        "resolvedCurrent": evaluation.resolved_current,
        "evidence": evaluation.lookup_evidence,
        "currentTag": evaluation.current_tag,
        "warnings": evaluation.warnings,
    })
    .to_string()
}

type Advisories = Option<(patchula_datasource::AdvisoryQuery, Vec<Arc<Advisory>>)>;

fn evaluate(
    eval: &Evaluator,
    dep: &Dependency,
    catalog: &Catalog,
    overrides: &BTreeSet<(String, String)>,
    advisories: &Advisories,
) -> EvaluationResult {
    eval.evaluate_with(
        dep,
        catalog,
        now(),
        overrides,
        advisories
            .as_ref()
            .map(|(query, found)| (query, found.as_slice())),
    )
}

/// The evaluation of `dep` a lazily dated catalog settles to equals the
/// eager one, error or not. Returns the eager and lazy request counts.
fn check(
    eval: &Evaluator,
    dep: &Dependency,
    releases: &[(&str, Truth)],
    overrides: &BTreeSet<(String, String)>,
    advisories: &Advisories,
) -> (usize, usize) {
    check_shared(eval, &[dep], releases, overrides, advisories)
}

/// [`check`] for dependencies sharing one catalog, which is described for
/// all of them together and settled for all their evaluations at once.
fn check_shared(
    eval: &Evaluator,
    deps: &[&Dependency],
    releases: &[(&str, Truth)],
    overrides: &BTreeSet<(String, String)>,
    advisories: &Advisories,
) -> (usize, usize) {
    let scheme = Ecosystem::of(deps[0].scheme, deps[0].source);
    let mut candidates = eval.candidates(deps[0]);
    for dep in &deps[1..] {
        candidates.widen(&eval.candidates(dep));
    }
    let eager_catalog = eager(releases, scheme, &candidates);
    let (settled, requests, _) = settle(releases, scheme, &candidates, &|catalog| {
        deps.iter()
            .map(|dep| evaluate(eval, dep, catalog, overrides, advisories))
            .collect()
    });
    for dep in deps {
        let expected = evaluate(eval, dep, &eager_catalog, overrides, advisories);
        let actual = evaluate(eval, dep, &settled, overrides, advisories);
        let context = format!("{} {releases:?} {overrides:?}", dep.current);
        match (&expected, &actual) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(reported(actual), reported(expected), "{context}");
            }
            (Err(expected), Err(actual)) => assert_eq!(actual, expected, "{context}"),
            _ => panic!(
                "{context}: eager {:?}, lazy {:?}",
                expected.as_ref().map(reported),
                actual.as_ref().map(reported)
            ),
        }
    }
    let eager_requests = releases
        .iter()
        .filter(|(version, _)| candidates.describes(version))
        .count();
    (eager_requests, requests)
}

/// Advisories against `dep`'s current version, each introduced at
/// `introduced` and fixed at one of `fixed`, in its own ecosystem.
fn advisory(dep: &Dependency, introduced: &str, fixed: &[&str]) -> Advisories {
    let query = advisory_query(&Dependency {
        resolved: Some(dep.resolved.clone().unwrap_or_else(|| dep.current.clone())),
        ..dep.clone()
    })
    .unwrap();
    let found = fixed
        .iter()
        .enumerate()
        .map(|(n, fixed)| {
            Arc::new(Advisory {
                id: format!("GO-2026-{n}"),
                url: "https://osv.dev/vulnerability/GHSA-test".into(),
                modified: "2026-01-01T00:00:00Z".into(),
                aliases: Vec::new(),
                summary: None,
                severity: None,
                affected: vec![Affected {
                    ecosystem: query.ecosystem.clone(),
                    package: query.package.clone(),
                    ranges: vec![Range {
                        kind: "SEMVER".into(),
                        events: vec![
                            Event::Introduced(introduced.into()),
                            Event::Fixed((*fixed).into()),
                        ],
                    }],
                    versions: Vec::new(),
                }],
            })
        })
        .collect();
    Some((query, found))
}

/// Held-back releases above the proposal are dated newest first, each
/// reported with its date as eager dating reports it, and the dating stops
/// at the first release past the wait: the older ones are never asked.
#[test]
fn held_back_releases_are_dated_newest_first_and_stop_at_the_proposal() {
    let eval = Evaluator::new(&config(), Default::default()).unwrap();
    let dep = dependency(Source::Go, "v1.0.0", None);
    let releases = [
        ("v1.6.0", Truth::Hours(2)),
        ("v1.5.0", Truth::Hours(5)),
        ("v1.4.0", Truth::Hours(400)),
        ("v1.3.0", Truth::Hours(900)),
        ("v1.2.0", Truth::Hours(1000)),
        ("v1.1.0", Truth::Hours(2000)),
        ("v1.0.0", Truth::Hours(3000)),
    ];
    let (eager, lazy) = check(&eval, &dep, &releases, &BTreeSet::new(), &None);
    assert_eq!((eager, lazy), (6, 3));
    let (settled, _, _) = settle(
        &releases,
        Ecosystem::Go,
        &eval.candidates(&dep),
        &|catalog| vec![evaluate(&eval, &dep, catalog, &BTreeSet::new(), &None)],
    );
    let evaluation = evaluate(&eval, &dep, &settled, &BTreeSet::new(), &None).unwrap();
    assert_eq!(evaluation.updates[0].new_version.as_deref(), Some("v1.4.0"));
    assert_eq!(evaluation.held_back[0].version, "v1.6.0");
    // A release on the patch line is its own track, dated on its own.
    let releases = [
        ("v1.6.0", Truth::Hours(400)),
        ("v1.0.2", Truth::Hours(3)),
        ("v1.0.1", Truth::Hours(500)),
        ("v1.0.0", Truth::Hours(3000)),
    ];
    assert_eq!(
        check(&eval, &dep, &releases, &BTreeSet::new(), &None),
        (3, 3)
    );
}

/// A dashboard tick of a held release evaluates again with the override;
/// the second evaluation reads only dates the first settled.
#[test]
fn a_ticked_held_release_settles_like_an_eager_one() {
    let eval = Evaluator::new(&config(), Default::default()).unwrap();
    let dep = dependency(Source::Go, "v1.0.0", None);
    let releases = [
        ("v1.2.0", Truth::Hours(2)),
        ("v1.1.0", Truth::Hours(400)),
        ("v1.0.0", Truth::Hours(3000)),
    ];
    let ticked = BTreeSet::from([("v1.2.0".to_owned(), Update::Minor.to_string())]);
    check(&eval, &dep, &releases, &ticked, &None);
}

/// The lowest fix reads the dates of old releases that fix an advisory,
/// which arrive after the catalog: they are dated when the evaluation asks.
#[test]
fn the_lowest_security_fix_is_dated_when_evaluation_asks() {
    let mut config = config();
    config.defaults.permitted = Some(r"regex:^v1\.0\.".parse().unwrap());
    config.security.lowest_fix = true;
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    let dep = dependency(Source::Go, "v1.0.0", None);
    let releases = [
        ("v1.3.0", Truth::Hours(400)),
        ("v1.2.0", Truth::Hours(500)),
        ("v1.1.1", Truth::Hours(5)),
        ("v1.1.0", Truth::Missing),
        ("v1.0.1", Truth::Hours(700)),
        ("v1.0.0", Truth::Hours(3000)),
    ];
    let advisories = advisory(&dep, "0", &["1.1.0"]);
    check(&eval, &dep, &releases, &BTreeSet::new(), &advisories);
    let (settled, _, _) = settle(
        &releases,
        Ecosystem::Go,
        &eval.candidates(&dep),
        &|catalog| {
            vec![evaluate(
                &eval,
                &dep,
                catalog,
                &BTreeSet::new(),
                &advisories,
            )]
        },
    );
    let evaluation = evaluate(&eval, &dep, &settled, &BTreeSet::new(), &advisories).unwrap();
    // 1.1.0 is no release, so 1.1.1 is the lowest fix (`security.apply`
    // waits for none).
    assert!(
        evaluation
            .updates
            .iter()
            .any(|u| u.new_version.as_deref() == Some("v1.1.1") && !u.fixes.is_empty()),
        "{:?}",
        evaluation.updates
    );
}

/// When a track's best release cannot be written into the declaration, the
/// older eligible releases of the track are tried; each is dated only when
/// it is reached.
#[test]
fn a_fallback_release_is_dated_when_the_best_cannot_be_written() {
    let mut config = patchula_config::load(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/preserve-ranges.pkl"),
    )
    .unwrap();
    config.defaults.wait_hours = 24;
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    let dep = dependency(Source::Packagist, "^1 | ^2", Some("2.5.0"));
    for releases in [
        [
            ("3.1.0", Truth::Hours(400)),
            ("3.0.0", Truth::Hours(500)),
            ("2.6.0", Truth::Hours(600)),
            ("2.5.0", Truth::Hours(3000)),
        ],
        [
            ("3.1.0", Truth::Hours(4)),
            ("3.0.0", Truth::Missing),
            ("2.6.0", Truth::Hours(600)),
            ("2.5.0", Truth::Hours(3000)),
        ],
    ] {
        check(&eval, &dep, &releases, &BTreeSet::new(), &None);
    }
}

/// Dependencies at different versions share one catalog. Each one's
/// evaluation settles to its eager one though the catalog was dated for
/// all of them together, a version the source cannot describe at one's
/// current version included.
#[test]
fn dependencies_sharing_a_catalog_settle_together() {
    let eval = Evaluator::new(&config(), Default::default()).unwrap();
    let low = dependency(Source::Go, "v1.0.0", None);
    let high = dependency(Source::Go, "v1.2.0", None);
    let releases = [
        ("v1.3.0", Truth::Hours(3)),
        ("v1.2.1", Truth::Hours(300)),
        ("v1.2.0", Truth::Missing),
        ("v1.1.0", Truth::Hours(600)),
        ("v1.0.1", Truth::Hours(5)),
        ("v1.0.0", Truth::Hours(3000)),
    ];
    let mut candidates = eval.candidates(&low);
    candidates.widen(&eval.candidates(&high));
    let eager_catalog = eager(&releases, Ecosystem::Go, &candidates);
    let (settled, _, _) = settle(&releases, Ecosystem::Go, &candidates, &|catalog| {
        [&low, &high]
            .into_iter()
            .map(|dep| evaluate(&eval, dep, catalog, &BTreeSet::new(), &None))
            .collect()
    });
    for dep in [&low, &high] {
        let expected = evaluate(&eval, dep, &eager_catalog, &BTreeSet::new(), &None).unwrap();
        let actual = evaluate(&eval, dep, &settled, &BTreeSet::new(), &None).unwrap();
        assert_eq!(reported(&actual), reported(&expected), "{}", dep.current);
    }
}

/// With no wait, a pending release is still asked about: it may be one the
/// source cannot describe, which eager dating dropped.
#[test]
fn without_a_wait_a_pending_release_is_still_asked_whether_it_exists() {
    let mut config = config();
    config.defaults.wait_hours = 0;
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    let dep = dependency(Source::Go, "v1.0.0", None);
    let releases = [
        ("v1.2.0", Truth::Missing),
        ("v1.1.0", Truth::Hours(1)),
        ("v1.0.0", Truth::Hours(3000)),
    ];
    check(&eval, &dep, &releases, &BTreeSet::new(), &None);
}

/// A failed date request holds its release, as eager dating does, and the
/// report says the registry did not answer.
#[test]
fn a_failed_date_holds_its_release() {
    let eval = Evaluator::new(&config(), Default::default()).unwrap();
    let dep = dependency(Source::Go, "v1.0.0", None);
    let releases = [
        ("v1.2.0", Truth::Fails),
        ("v1.1.0", Truth::Hours(400)),
        ("v1.0.0", Truth::Hours(3000)),
    ];
    check(&eval, &dep, &releases, &BTreeSet::new(), &None);
}

/// A lockfile-only package's fix target is dated before the fix is proposed.
#[test]
fn a_transitive_fix_target_is_dated_first() {
    let eval = Evaluator::new(&config(), Default::default()).unwrap();
    let mut dep = dependency(Source::Npm, "1.0.0", Some("1.0.0"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "package-lock.json".into();
    let query = advisory_query(&dep).unwrap();
    let found = vec![Arc::new(Advisory {
        id: "GHSA-test".into(),
        url: "https://osv.dev/vulnerability/GHSA-test".into(),
        modified: "2026-01-01T00:00:00Z".into(),
        aliases: Vec::new(),
        summary: None,
        severity: None,
        affected: vec![Affected {
            ecosystem: "npm".into(),
            package: "lib".into(),
            ranges: vec![Range {
                kind: "SEMVER".into(),
                events: vec![Event::Introduced("0".into()), Event::Fixed("1.0.5".into())],
            }],
            versions: Vec::new(),
        }],
    })];
    for truth in [
        Truth::Hours(2),
        Truth::Hours(400),
        Truth::Missing,
        Truth::Fails,
    ] {
        let releases = [
            ("1.1.0", Truth::Hours(400)),
            ("1.0.5", truth),
            ("1.0.0", Truth::Hours(900)),
        ];
        let fix =
            |catalog: &Catalog| eval.transitive_fix(&dep, (&query, &found), Some(catalog), now());
        let expected = fix(&eager(&releases, Ecosystem::Npm, &Candidates::all()));
        let (settled, _, _) = settle(&releases, Ecosystem::Npm, &Candidates::all(), &|catalog| {
            vec![fix(catalog)]
        });
        assert_eq!(
            reported(&fix(&settled).unwrap()),
            reported(&expected.unwrap()),
            "{truth:?}"
        );
    }
}

/// A small deterministic generator, so the differential test needs no crate.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Random catalogs, policies, advisories and dashboard ticks: every lazily
/// dated evaluation settles to the eager one, and asks for no more dates.
#[test]
fn lazy_dating_matches_eager_dating_on_random_catalogs() {
    let mut rng = Lcg(0x5eed);
    let mut totals = (0, 0);
    for _ in 0..150 {
        let npm = rng.chance(25);
        let mut versions = BTreeSet::new();
        for _ in 0..rng.below(14) + 1 {
            let mut version = format!("{}.{}.{}", rng.below(3), rng.below(4), rng.below(4));
            if rng.chance(10) {
                version.push_str("-rc.1");
            }
            versions.insert(if npm { version } else { format!("v{version}") });
        }
        let releases: Vec<(String, Truth)> = versions
            .into_iter()
            .map(|version| {
                let truth = match rng.below(20) {
                    0 => Truth::Missing,
                    1 => Truth::Fails,
                    2 => Truth::Undated,
                    _ => Truth::Hours([1, 10, 30, 60, 500, 5000][rng.below(6) as usize]),
                };
                (version, truth)
            })
            .collect();
        let releases: Vec<(&str, Truth)> = releases.iter().map(|(v, t)| (v.as_str(), *t)).collect();
        let base = format!("{}.{}.{}", rng.below(2), rng.below(3), rng.below(3));
        let mut dep = if npm {
            match rng.below(3) {
                0 => dependency(Source::Npm, &base, Some(&base)),
                _ => dependency(Source::Npm, &format!("^{base}"), Some(&base)),
            }
        } else {
            dependency(Source::Go, &format!("v{base}"), None)
        };
        if npm && rng.chance(30) {
            dep.kind = DependencyKind::Development;
        }
        let mut config = config();
        config.defaults.wait_hours = [0, 24, 48][rng.below(3) as usize];
        config.security.lowest_fix = rng.chance(70);
        config.security.apply.wait_hours = [None, Some(0), Some(12)][rng.below(3) as usize];
        if rng.chance(30) {
            config.defaults.permitted = Some(
                [
                    "semver:<1.2.0",
                    "!semver:>=1.1.0 <1.2.0",
                    r"regex:^v?1\.",
                    r"!regex:\.2\.",
                ][rng.below(4) as usize]
                    .parse()
                    .unwrap(),
            );
        }
        if npm && rng.chance(40) {
            config.defaults.versions = patchula_words::VersionPolicy::Exact;
        }
        let eval = Evaluator::new(&config, Default::default()).unwrap();
        let advisories = if rng.chance(40) {
            let fixed: Vec<String> = (0..rng.below(2) + 1)
                .map(|_| format!("{}.{}.{}", rng.below(3), rng.below(4), rng.below(4)))
                .collect();
            let fixed: Vec<&str> = fixed.iter().map(String::as_str).collect();
            advisory(&dep, "0", &fixed)
        } else {
            None
        };
        let mut overrides = BTreeSet::new();
        if rng.chance(20)
            && let Some((version, _)) = releases.get(rng.below(releases.len() as u64) as usize)
        {
            let kind = [Update::Major, Update::Minor, Update::Patch][rng.below(3) as usize];
            overrides.insert(((*version).to_owned(), kind.to_string()));
        }
        let other = rng.chance(30).then(|| {
            let base = format!("{}.{}.{}", rng.below(2), rng.below(3), rng.below(3));
            Dependency {
                current: if npm {
                    base.clone()
                } else {
                    format!("v{base}")
                },
                resolved: npm.then_some(base),
                ..dep.clone()
            }
        });
        let deps: Vec<&Dependency> = std::iter::once(&dep).chain(&other).collect();
        let (eager, lazy) = check_shared(&eval, &deps, &releases, &overrides, &advisories);
        totals.0 += eager;
        totals.1 += lazy;
    }
    // Lazy dating asks for fewer dates overall.
    assert!(totals.1 < totals.0, "{totals:?}");
}
