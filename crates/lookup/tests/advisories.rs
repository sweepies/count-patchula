use patchula_config::Registry;
use patchula_datasource::{Advisory, AdvisoryQuery, Affected, Event, Range};
use patchula_lookup::{advisory_query, affects, fixes, report_advisories};
use patchula_manager::{Dependency, EditForm, Syntax};
use patchula_versioning::Ecosystem;
use patchula_words::{DependencyKind, Manager, Scheme, Severity, Source, Update};
use std::sync::Arc;

fn dependency(source: Source, package: &str, current: &str, resolved: Option<&str>) -> Dependency {
    let (manager, scheme) = match source {
        Source::Npm => (Manager::Npm, Scheme::Semver),
        Source::Crates => (Manager::Cargo, Scheme::Semver),
        Source::Go => (Manager::Go, Scheme::Go),
        Source::Pypi => (Manager::Pyproject, Scheme::Pep440),
        _ => (Manager::GithubActions, Scheme::Loose),
    };
    Dependency {
        form: EditForm::Scalar(Syntax::Json),
        name: package.into(),
        package: package.into(),
        current: current.into(),
        resolved: resolved.map(Into::into),
        scheme,
        ..patchula_manager::testing::dependency(
            manager,
            if manager == Manager::GithubActions {
                DependencyKind::Action
            } else {
                DependencyKind::Production
            },
            source,
        )
    }
}

fn advisory(
    ecosystem: &str,
    package: &str,
    ranges: Vec<Vec<Event>>,
    versions: &[&str],
) -> Advisory {
    Advisory {
        id: "GHSA-test".into(),
        modified: "2026-10-01T00:00:00Z".into(),
        aliases: vec!["CVE-2026-0001".into()],
        summary: Some("Prototype pollution".into()),
        severity: Some(Severity::High),
        affected: vec![Affected {
            ecosystem: ecosystem.into(),
            package: package.into(),
            ranges: ranges
                .into_iter()
                .map(|events| Range {
                    kind: "ECOSYSTEM".into(),
                    events,
                })
                .collect(),
            versions: versions.iter().map(|v| (*v).into()).collect(),
        }],
    }
}

fn query(ecosystem: &str, package: &str, version: &str) -> AdvisoryQuery {
    AdvisoryQuery {
        ecosystem: ecosystem.into(),
        package: package.into(),
        version: version.into(),
    }
}

fn transitive_fix(
    eval: &patchula_lookup::Evaluator,
    dep: &Dependency,
    q: &AdvisoryQuery,
    found: &[Arc<Advisory>],
    catalog: Option<&patchula_datasource::Catalog>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<patchula_report::Update> {
    eval.transitive_fix(dep, (q, found), catalog, now)
        .unwrap()
        .updates
        .into_iter()
        .next()
}

#[test]
fn only_exactly_known_versions_are_queried_in_osv_naming() {
    let npm = dependency(Source::Npm, "lodash", "^4.17.0", Some("4.17.11"));
    assert_eq!(
        advisory_query(&npm),
        Some(query("npm", "lodash", "4.17.11"))
    );
    let exact = dependency(Source::Npm, "lodash", "4.17.11", None);
    assert_eq!(
        advisory_query(&exact),
        Some(query("npm", "lodash", "4.17.11"))
    );
    // A range's floor is not what is installed.
    assert_eq!(
        advisory_query(&dependency(Source::Npm, "lodash", "^4.17.0", None)),
        None
    );
    assert_eq!(
        advisory_query(&dependency(Source::Crates, "smallvec", "1.6", None)),
        None
    );
    assert_eq!(
        advisory_query(&dependency(
            Source::Crates,
            "smallvec",
            "1.6",
            Some("1.6.0")
        )),
        Some(query("crates.io", "smallvec", "1.6.0"))
    );
    assert_eq!(
        advisory_query(&dependency(
            Source::Go,
            "golang.org/x/net",
            "v0.1.0",
            Some("v0.1.0")
        )),
        Some(query("Go", "golang.org/x/net", "0.1.0"))
    );
    // A floating action tag names a release line, not a release.
    let floating = dependency(
        Source::GithubTags,
        "tj-actions/changed-files",
        "v45",
        Some("v45"),
    );
    assert_eq!(advisory_query(&floating), None);
    let pinned = dependency(
        Source::GithubTags,
        "tj-actions/changed-files",
        "abc",
        Some("v45.0.7"),
    );
    assert_eq!(
        advisory_query(&pinned),
        Some(query(
            "GitHub Actions",
            "tj-actions/changed-files",
            "45.0.7"
        ))
    );
    let mut toolchain = dependency(Source::Mise, "go", "1.22.3", Some("1.22.3"));
    toolchain.manager = Manager::Go;
    toolchain.kind = DependencyKind::Toolchain;
    toolchain.scheme = Scheme::Loose;
    assert_eq!(
        advisory_query(&toolchain),
        Some(query("Go", "stdlib", "1.22.3"))
    );
    // A `go` directive is a language minimum, not an installed version.
    toolchain.kind = DependencyKind::GoDirective;
    assert_eq!(advisory_query(&toolchain), None);
    let mut private = dependency(Source::Npm, "lodash", "4.17.11", None);
    private.package = "https://npm.acme.dev|lodash".into();
    assert_eq!(advisory_query(&private), None);
}

fn mise_tool(package: &str, version: &str) -> Dependency {
    Dependency {
        manager: Manager::Mise,
        kind: DependencyKind::Tool,
        ..dependency(Source::Mise, package, version, Some(version))
    }
}

#[test]
fn mise_tools_are_queried_as_the_packages_they_install() {
    assert_eq!(
        advisory_query(&mise_tool("npm:prettier", "3.0.0")),
        Some(query("npm", "prettier", "3.0.0"))
    );
    assert_eq!(
        advisory_query(&mise_tool(
            "go:github.com/rhysd/actionlint/cmd/actionlint",
            "v1.7.0"
        )),
        Some(query("Go", "github.com/rhysd/actionlint", "1.7.0"))
    );
    // `3.0` can be any 3.0 release until a lockfile says which.
    let mut line = mise_tool("npm:prettier", "3.0");
    line.resolved = None;
    assert_eq!(advisory_query(&line), None);
    line.resolved = Some("3.0.1".into());
    assert_eq!(
        advisory_query(&line),
        Some(query("npm", "prettier", "3.0.1"))
    );
    // A tool the project's settings could fetch from elsewhere may be
    // private, so its name never leaves for OSV.
    let mut redirected = mise_tool("npm:prettier", "3.0.0");
    redirected.registry = Some(Registry::Named("[npm settings]".into()));
    assert_eq!(advisory_query(&redirected), None);
}

#[test]
fn a_mise_tools_advisories_are_read_in_its_registrys_version_order() {
    let tool = mise_tool("pipx:tool", "1.0.0");
    let q = advisory_query(&tool).unwrap();
    // Neither version parses in mise's loose order.
    let found = vec![Arc::new(advisory(
        "PyPI",
        "tool",
        vec![vec![
            Event::Introduced("1.0rc1".into()),
            Event::Fixed("1.0.0.post1".into()),
        ]],
        &[],
    ))];
    assert_eq!(fixes(&tool, &q, &found, "1.0.1"), ["GHSA-test"]);
    assert_eq!(
        report_advisories(&tool, &q, &found)[0].fixed_in.as_deref(),
        Some("1.0.0.post1")
    );
}

#[test]
fn ranges_follow_osv_event_order_across_introduced_fixed_and_last_affected() {
    let q = query("npm", "lib", "1.0.0");
    let two_lines = advisory(
        "npm",
        "lib",
        vec![
            vec![Event::Introduced("0".into()), Event::Fixed("1.0.5".into())],
            vec![
                Event::Introduced("2.0.0".into()),
                Event::Fixed("2.0.3".into()),
            ],
        ],
        &[],
    );
    for (version, expected) in [
        ("1.0.0", true),
        ("1.0.5", false),
        ("1.9.0", false),
        ("2.0.0", true),
        ("2.0.2", true),
        ("2.0.3", false),
    ] {
        assert_eq!(
            affects(&two_lines, &q, Ecosystem::Npm, version),
            Some(expected),
            "{version}"
        );
    }
    let last = advisory(
        "npm",
        "lib",
        vec![vec![
            Event::Introduced("1.0.0".into()),
            Event::LastAffected("1.2.0".into()),
        ]],
        &[],
    );
    assert_eq!(affects(&last, &q, Ecosystem::Npm, "1.2.0"), Some(true));
    assert_eq!(affects(&last, &q, Ecosystem::Npm, "1.2.1"), Some(false));
    assert_eq!(affects(&last, &q, Ecosystem::Npm, "0.9.0"), Some(false));
    let listed = advisory("npm", "lib", Vec::new(), &["3.1.0"]);
    assert_eq!(affects(&listed, &q, Ecosystem::Npm, "3.1.0"), Some(true));
    assert_eq!(affects(&listed, &q, Ecosystem::Npm, "3.1.1"), Some(false));
    // Another package's ranges say nothing about this one.
    assert_eq!(
        affects(
            &listed,
            &query("npm", "other", "1.0.0"),
            Ecosystem::Npm,
            "3.1.1"
        ),
        None
    );
    let unreadable = advisory(
        "npm",
        "lib",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("not-a-version".into()),
        ]],
        &[],
    );
    assert_eq!(affects(&unreadable, &q, Ecosystem::Npm, "9.0.0"), None);
}

#[test]
fn updates_fix_only_what_their_target_leaves_behind() {
    let dep = dependency(Source::Npm, "lodash", "4.17.11", None);
    let q = advisory_query(&dep).unwrap();
    let fixed_early = Arc::new(advisory(
        "npm",
        "lodash",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("4.17.12".into()),
        ]],
        &[],
    ));
    let mut fixed_late = advisory(
        "npm",
        "lodash",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("4.17.21".into()),
        ]],
        &[],
    );
    fixed_late.id = "GHSA-late".into();
    let mut unreadable = advisory(
        "npm",
        "lodash",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("soon".into()),
        ]],
        &[],
    );
    unreadable.id = "GHSA-unknown".into();
    let found = vec![fixed_early, Arc::new(fixed_late), Arc::new(unreadable)];
    assert_eq!(fixes(&dep, &q, &found, "4.17.12"), ["GHSA-test"]);
    assert_eq!(
        fixes(&dep, &q, &found, "4.17.21"),
        ["GHSA-test", "GHSA-late"]
    );
    let reported = report_advisories(&dep, &q, &found);
    assert_eq!(reported.len(), 3);
    let early = reported.iter().find(|a| a.id == "GHSA-test").unwrap();
    assert_eq!(early.fixed_in.as_deref(), Some("4.17.12"));
    assert_eq!(early.url, "https://osv.dev/vulnerability/GHSA-test");
    assert_eq!(early.aliases, ["CVE-2026-0001"]);
    assert!(
        reported
            .iter()
            .any(|a| a.id == "GHSA-unknown" && a.fixed_in.is_none())
    );
}

#[test]
fn go_versions_without_their_prefix_and_pypi_names_match() {
    let go = dependency(Source::Go, "golang.org/x/net", "v0.1.0", Some("v0.1.0"));
    let q = advisory_query(&go).unwrap();
    let found = vec![Arc::new(advisory(
        "Go",
        "golang.org/x/net",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("0.7.0".into()),
        ]],
        &[],
    ))];
    assert!(fixes(&go, &q, &found, "v0.6.0").is_empty());
    assert_eq!(fixes(&go, &q, &found, "v0.7.0"), ["GHSA-test"]);
    let py = dependency(Source::Pypi, "Django", "==4.2.0", Some("4.2.0"));
    let q = advisory_query(&py).unwrap();
    let found = vec![Arc::new(advisory(
        "PyPI",
        "django",
        vec![vec![
            Event::Introduced("4.2".into()),
            Event::Fixed("4.2.8".into()),
        ]],
        &[],
    ))];
    assert_eq!(fixes(&py, &q, &found, "4.2.8"), ["GHSA-test"]);
}

#[test]
fn a_fix_skips_the_release_age_wait_and_group_but_other_releases_still_wait() {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    config.defaults.group = Some("all".into());
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let dep = dependency(Source::Npm, "lodash", "4.17.11", None);
    let q = advisory_query(&dep).unwrap();
    let found = vec![Arc::new(advisory(
        "npm",
        "lodash",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("4.17.12".into()),
        ]],
        &[],
    ))];
    let now = chrono::Utc::now();
    let hour_ago = patchula_datasource::Published::from_datetime(now - chrono::Duration::hours(1));
    let catalog = patchula_datasource::Catalog {
        versions: ["4.17.11", "4.17.12", "5.0.0"]
            .iter()
            .map(|v| patchula_datasource::Version {
                version: (*v).into(),
                published_at: hour_ago,
                digest: None,
                deprecated: false,
                yanked: false,
                prerelease: false,
                unchecked: false,
                pending: false,
            })
            .collect(),
        dist_tags: Default::default(),
        ..Default::default()
    };
    let none = Default::default();
    let plain = eval
        .evaluate_with(&dep, &catalog, now, &none, None)
        .unwrap();
    assert!(plain.updates.is_empty());
    let secure = eval
        .evaluate_with(&dep, &catalog, now, &none, Some((&q, &found)))
        .unwrap();
    assert_eq!(secure.updates.len(), 2, "{:?}", secure.updates);
    for update in &secure.updates {
        assert_eq!(update.fixes, ["GHSA-test"]);
        assert_eq!(update.group, None);
        let policy = update.policy.as_ref().unwrap();
        assert_eq!(policy.wait_hours, 0);
        assert_eq!(policy.commit_prefix, "fix(deps):");
        assert!(policy.windows.is_empty());
    }
    assert!(secure.held_back.is_empty());
}

#[test]
fn the_lowest_release_fixing_the_most_is_proposed_past_permitted_filters() {
    let dep = dependency(Source::Npm, "lodash", "4.17.11", None);
    let q = advisory_query(&dep).unwrap();
    let mut late = advisory(
        "npm",
        "lodash",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("4.17.21".into()),
        ]],
        &[],
    );
    late.id = "GHSA-late".into();
    let found = vec![
        Arc::new(advisory(
            "npm",
            "lodash",
            vec![vec![
                Event::Introduced("0".into()),
                Event::Fixed("4.17.12".into()),
            ]],
            &[],
        )),
        Arc::new(late),
    ];
    let catalog = patchula_datasource::Catalog {
        versions: ["4.17.11", "4.17.12", "4.17.20", "4.17.21", "4.17.23"]
            .iter()
            .map(|v| patchula_datasource::Version {
                version: (*v).into(),
                published_at: None,
                digest: None,
                deprecated: false,
                yanked: false,
                prerelease: false,
                unchecked: false,
                pending: false,
            })
            .collect(),
        dist_tags: Default::default(),
        ..Default::default()
    };
    let targets = |permitted: Option<&str>, lowest_fix: bool| {
        let mut config =
            patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
        config.defaults.permitted = permitted.map(|text| text.parse().unwrap());
        config.security.lowest_fix = lowest_fix;
        let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
        eval.evaluate_with(
            &dep,
            &catalog,
            chrono::Utc::now(),
            &Default::default(),
            Some((&q, &found)),
        )
        .unwrap()
        .updates
        .into_iter()
        .map(|u| (u.new_version.unwrap(), u.fixes.len()))
        .collect::<Vec<_>>()
    };
    // The newest release already fixes everything: nothing extra.
    assert_eq!(targets(None, true), [("4.17.23".into(), 2)]);
    // Held below every fix: the lowest full fix is proposed anyway.
    assert_eq!(
        targets(Some("semver:<4.17.12"), true),
        [("4.17.21".into(), 2)]
    );
    // A partial fix is allowed, so the full fix joins it.
    assert_eq!(
        targets(Some("semver:<4.17.21"), true),
        [("4.17.20".into(), 1), ("4.17.21".into(), 2)]
    );
    assert_eq!(
        targets(Some("semver:<4.17.21"), false),
        [("4.17.20".into(), 1)]
    );
}

#[test]
fn lockfile_only_packages_get_the_lowest_compatible_fix() {
    let eval = patchula_lookup::Evaluator::new(
        &patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut dep = dependency(Source::Crates, "time", "0.3.20", Some("0.3.20"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "Cargo.lock".into();
    let q = advisory_query(&dep).unwrap();
    let ranges = |fixed: &[&str]| {
        fixed
            .iter()
            .map(|f| vec![Event::Introduced("0".into()), Event::Fixed((*f).into())])
            .collect()
    };
    let mut breaking = advisory("crates.io", "time", ranges(&["0.4.0"]), &[]);
    breaking.id = "RUSTSEC-breaking".into();
    let found = vec![
        Arc::new(advisory("crates.io", "time", ranges(&["0.3.23"]), &[])),
        Arc::new(breaking),
    ];
    let now = chrono::Utc::now();
    let fix = transitive_fix(&eval, &dep, &q, &found, None, now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("0.3.23"));
    assert_eq!(fix.new_value, None);
    assert_eq!(fix.fixes, ["GHSA-test"]);
    let policy = fix.policy.as_ref().unwrap();
    assert_eq!(policy.wait_hours, 0);
    assert_eq!(policy.commit_prefix, "fix(deps):");
    // Only a breaking release fixes it: the lock cannot get there alone.
    assert!(transitive_fix(&eval, &dep, &q, &found[1..], None, now).is_none());
    // npm moves a `package-lock.json` entry to an exact version; aube
    // keeps an `aube-lock.yaml` one its dependents exclude, so it gets none.
    let mut npm = dependency(Source::Npm, "bar", "2.0.0", Some("2.0.0"));
    npm.kind = DependencyKind::Transitive;
    npm.file = "package-lock.json".into();
    let q = advisory_query(&npm).unwrap();
    let found = vec![Arc::new(advisory("npm", "bar", ranges(&["2.0.1"]), &[]))];
    let fix = transitive_fix(&eval, &npm, &q, &found, None, now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("2.0.1"));
    assert_eq!(fix.new_value, None);
    npm.file = "aube-lock.yaml".into();
    assert!(transitive_fix(&eval, &npm, &q, &found, None, now).is_none());
}

#[test]
fn a_lockfile_only_fix_skips_a_withdrawn_release() {
    let eval = patchula_lookup::Evaluator::new(
        &patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut dep = dependency(Source::Npm, "lodash", "4.17.20", Some("4.17.20"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "package-lock.json".into();
    let q = advisory_query(&dep).unwrap();
    let fixed_at = |id: &str, fixed: &str| {
        let mut a = advisory(
            "npm",
            "lodash",
            vec![vec![
                Event::Introduced("0".into()),
                Event::Fixed(fixed.into()),
            ]],
            &[],
        );
        a.id = id.into();
        Arc::new(a)
    };
    let found = vec![
        fixed_at("GHSA-old", "4.17.21"),
        fixed_at("GHSA-new", "4.18.0"),
    ];
    let release = |version: &str, deprecated: bool, yanked: bool| patchula_datasource::Version {
        version: version.into(),
        published_at: None,
        digest: None,
        deprecated,
        yanked,
        prerelease: false,
        unchecked: false,
        pending: false,
    };
    let catalog = |versions| patchula_datasource::Catalog {
        versions,
        ..Default::default()
    };
    let now = chrono::Utc::now();
    let target = |catalog: Option<&patchula_datasource::Catalog>| {
        let fix = transitive_fix(&eval, &dep, &q, &found, catalog, now).unwrap();
        (fix.new_version.unwrap(), fix.fixes)
    };
    let both = vec!["GHSA-new".to_owned(), "GHSA-old".to_owned()];
    let sorted = |(v, mut fixes): (String, Vec<String>)| {
        fixes.sort();
        (v, fixes)
    };
    // npm marks 4.18.0 deprecated: the next release fixing both wins, not
    // a prerelease between them.
    let withdrawn = catalog(vec![
        release("4.17.20", false, false),
        release("4.17.21", false, false),
        release("4.18.0", true, false),
        release("4.18.1-rc.1", false, false),
        release("4.18.1", false, false),
        release("4.18.2", false, false),
    ]);
    assert_eq!(
        sorted(target(Some(&withdrawn))),
        ("4.18.1".into(), both.clone())
    );
    // A yanked fix gives way the same way.
    let yanked = catalog(vec![
        release("4.17.21", false, false),
        release("4.18.0", false, true),
        release("4.18.1", false, false),
    ]);
    assert_eq!(
        sorted(target(Some(&yanked))),
        ("4.18.1".into(), both.clone())
    );
    // With no clean release fixing both, the most it can fix still moves.
    let stranded = catalog(vec![
        release("4.17.21", false, false),
        release("4.18.0", true, false),
    ]);
    assert_eq!(
        sorted(target(Some(&stranded))),
        ("4.17.21".into(), vec!["GHSA-old".to_owned()])
    );
    // A clean fixed-in release is still the lowest fix.
    let clean = catalog(vec![
        release("4.17.21", false, false),
        release("4.18.0", false, false),
        release("4.18.1", false, false),
    ]);
    assert_eq!(
        sorted(target(Some(&clean))),
        ("4.18.0".into(), both.clone())
    );
    assert_eq!(sorted(target(None)), ("4.18.0".into(), both));
}

#[test]
fn a_package_from_its_own_registry_gets_no_public_advisories() {
    let public = dependency(Source::Npm, "@acme/core", "1.0.0", Some("1.0.0"));
    assert!(advisory_query(&public).is_some());
    let mut private = public.clone();
    private.registry = Some("https://npm.acme.dev".into());
    assert!(advisory_query(&private).is_none());
}

#[test]
fn a_transitive_fix_needs_a_parseable_current_version() {
    let eval = patchula_lookup::Evaluator::new(
        &patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut dep = dependency(Source::Crates, "bogus", "bogus", Some("bogus"));
    dep.kind = DependencyKind::Transitive;
    let q = query("crates.io", "bogus", "bogus");
    assert!(transitive_fix(&eval, &dep, &q, &[], None, chrono::Utc::now()).is_none());
}

#[test]
fn a_transitive_fix_is_suppressed_when_the_matched_rule_deactivates_updates() {
    let eval = patchula_lookup::Evaluator::new(
        &patchula_config::load(std::path::Path::new("../../examples/go-module.pkl")).unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut dep = dependency(Source::Crates, "1password/cli", "1.0.0", Some("1.0.0"));
    dep.kind = DependencyKind::Transitive;
    let q = advisory_query(&dep).unwrap();
    let ranges = |fixed: &[&str]| {
        fixed
            .iter()
            .map(|f| vec![Event::Introduced("0".into()), Event::Fixed((*f).into())])
            .collect()
    };
    let found = vec![Arc::new(advisory(
        "crates.io",
        "1password/cli",
        ranges(&["1.0.1"]),
        &[],
    ))];
    assert!(transitive_fix(&eval, &dep, &q, &found, None, chrono::Utc::now()).is_none());
}

#[test]
fn a_fix_bypasses_a_committed_cargo_cooldown_and_the_proposal_says_so() {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    // A PR of its own, so what holds an in-range release is reported.
    config.defaults.group = Some(String::new());
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let mut dep = dependency(Source::Crates, "time", "0.3.20", Some("0.3.20"));
    dep.cooldown = Some(patchula_manager::Cooldown {
        hours: 336,
        value: "14 days".into(),
        file: ".cargo/config.toml".into(),
    });
    let q = advisory_query(&dep).unwrap();
    let found = vec![Arc::new(advisory(
        "crates.io",
        "time",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("0.3.23".into()),
        ]],
        &[],
    ))];
    let now = chrono::Utc::now();
    let version = |v: &str, ago: i64| patchula_datasource::Version {
        version: v.into(),
        published_at: patchula_datasource::Published::from_datetime(
            now - chrono::Duration::hours(ago),
        ),
        digest: None,
        deprecated: false,
        yanked: false,
        prerelease: false,
        unchecked: false,
        pending: false,
    };
    let catalog = patchula_datasource::Catalog {
        versions: vec![
            version("0.3.20", 4000),
            version("0.3.23", 100), // inside the 14-day cooldown
            version("0.4.0", 400),  // inside the cooldown, fixes nothing
            version("0.5.0", 500),  // past the cooldown, fixes nothing
        ],
        dist_tags: Default::default(),
        ..Default::default()
    };
    let none = Default::default();
    // Without the advisory the floor holds everything the rules would not.
    let plain = eval
        .evaluate_with(&dep, &catalog, now, &none, None)
        .unwrap();
    assert_eq!(plain.updates.len(), 1);
    assert_eq!(plain.updates[0].new_version.as_deref(), Some("0.5.0"));
    assert_eq!(plain.updates[0].cooldown, None);
    assert_eq!(
        plain
            .held_back
            .iter()
            .map(|h| (h.version.as_str(), h.cooldown.is_some()))
            .collect::<Vec<_>>(),
        [("0.3.23", true)], // 0.4.0 is superseded by the eligible 0.5.0
        "{:?}",
        plain.held_back
    );
    // With it the fix is proposed anyway and marked, so the lockfile job
    // can let Cargo resolve a release inside the committed window.
    let secure = eval
        .evaluate_with(&dep, &catalog, now, &none, Some((&q, &found)))
        .unwrap();
    assert_eq!(secure.updates.len(), 2, "{:?}", secure.updates);
    let fix = secure
        .updates
        .iter()
        .find(|u| u.new_version.as_deref() == Some("0.3.23"))
        .unwrap();
    assert_eq!(fix.fixes, ["GHSA-test"]);
    // In range or not, a fix is never left to the daily refresh.
    assert_eq!(fix.update_type, patchula_words::Update::Patch);
    assert_eq!(
        fix.cooldown.as_deref().cloned(),
        Some(patchula_report::Cooldown {
            hours: 336,
            file: ".cargo/config.toml".into(),
        })
    );
    let routine = secure
        .updates
        .iter()
        .find(|u| u.new_version.as_deref() == Some("0.5.0"))
        .unwrap();
    assert_eq!(routine.cooldown, None);
    // A fix that lands past the cooldown needs no marker.
    let catalog = patchula_datasource::Catalog {
        versions: vec![version("0.3.20", 4000), version("0.3.23", 400)],
        dist_tags: Default::default(),
        ..Default::default()
    };
    let secure = eval
        .evaluate_with(&dep, &catalog, now, &none, Some((&q, &found)))
        .unwrap();
    assert_eq!(secure.updates.len(), 1);
    assert_eq!(secure.updates[0].cooldown, None);
    // A committed value too huge to add to a date saturates instead of
    // overflowing: it holds every release — and still marks the fix —
    // and never errors.
    dep.cooldown = Some(patchula_manager::Cooldown {
        hours: u32::MAX,
        value: "999999999 weeks".into(),
        file: ".cargo/config.toml".into(),
    });
    let secure = eval
        .evaluate_with(&dep, &catalog, now, &none, Some((&q, &found)))
        .unwrap();
    let fix = secure
        .updates
        .iter()
        .find(|u| u.new_version.as_deref() == Some("0.3.23"))
        .unwrap();
    assert_eq!(
        fix.cooldown.as_deref().cloned(),
        Some(patchula_report::Cooldown {
            hours: u32::MAX,
            file: ".cargo/config.toml".into(),
        })
    );
}

#[test]
fn a_transitive_fix_inside_the_cooldown_is_marked_the_same_way() {
    let eval = patchula_lookup::Evaluator::new(
        &patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut dep = dependency(Source::Crates, "time", "0.3.20", Some("0.3.20"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "Cargo.lock".into();
    dep.cooldown = Some(patchula_manager::Cooldown {
        hours: 336,
        value: "14 days".into(),
        file: ".cargo/config.toml".into(),
    });
    let q = advisory_query(&dep).unwrap();
    let found = vec![Arc::new(advisory(
        "crates.io",
        "time",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("0.3.23".into()),
        ]],
        &[],
    ))];
    let now = chrono::Utc::now();
    let catalog = |ago: Option<i64>| patchula_datasource::Catalog {
        versions: vec![
            patchula_datasource::Version {
                version: "0.3.20".into(),
                published_at: patchula_datasource::Published::from_datetime(
                    now - chrono::Duration::hours(4000),
                ),
                digest: None,
                deprecated: false,
                yanked: false,
                prerelease: false,
                unchecked: false,
                pending: false,
            },
            patchula_datasource::Version {
                version: "0.3.23".into(),
                published_at: ago.and_then(|h| {
                    patchula_datasource::Published::from_datetime(now - chrono::Duration::hours(h))
                }),
                digest: None,
                deprecated: false,
                yanked: false,
                prerelease: false,
                unchecked: false,
                pending: false,
            },
        ],
        dist_tags: Default::default(),
        ..Default::default()
    };
    let fix = transitive_fix(&eval, &dep, &q, &found, Some(&catalog(Some(100))), now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("0.3.23"));
    assert_eq!(
        fix.cooldown.as_deref().cloned(),
        Some(patchula_report::Cooldown {
            hours: 336,
            file: ".cargo/config.toml".into(),
        })
    );
    // A fix past the window asks for no waiver: `allow` would let the whole
    // resolve ignore the cooldown, so only a dated-inside target earns it.
    let fix = transitive_fix(&eval, &dep, &q, &found, Some(&catalog(Some(400))), now).unwrap();
    assert_eq!(fix.cooldown, None);
    // And a target the catalog cannot date is denied like any release.
    let fix = transitive_fix(&eval, &dep, &q, &found, Some(&catalog(None)), now).unwrap();
    assert_eq!(fix.cooldown, None);
    let fix = transitive_fix(&eval, &dep, &q, &found, None, now).unwrap();
    assert_eq!(fix.cooldown, None);
    // An absurd committed value saturates the same way on this path too:
    // everything is inside the window, so the fix is marked, never unmarked.
    dep.cooldown = Some(patchula_manager::Cooldown {
        hours: u32::MAX,
        value: "999999999 weeks".into(),
        file: ".cargo/config.toml".into(),
    });
    let fix = transitive_fix(&eval, &dep, &q, &found, Some(&catalog(Some(400))), now).unwrap();
    assert_eq!(
        fix.cooldown.as_deref().cloned(),
        Some(patchula_report::Cooldown {
            hours: u32::MAX,
            file: ".cargo/config.toml".into(),
        })
    );
}

#[test]
fn a_transitive_crates_catalog_only_dates_its_fix() {
    let eval = patchula_lookup::Evaluator::new(
        &patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut dep = dependency(Source::Crates, "time", "0.3.20", Some("0.3.20"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "Cargo.lock".into();
    let q = advisory_query(&dep).unwrap();
    let found = vec![Arc::new(advisory(
        "crates.io",
        "time",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("0.3.23".into()),
        ]],
        &[],
    ))];
    let now = chrono::Utc::now();
    let version = |v: &str, ago: i64| patchula_datasource::Version {
        version: v.into(),
        published_at: patchula_datasource::Published::from_datetime(
            now - chrono::Duration::hours(ago),
        ),
        digest: None,
        deprecated: false,
        yanked: false,
        prerelease: false,
        unchecked: false,
        pending: false,
    };
    let catalog = patchula_datasource::Catalog {
        versions: vec![
            version("0.3.20", 4000),
            version("0.3.23", 400),
            version("0.4.0", 500),
        ],
        dist_tags: Default::default(),
        ..Default::default()
    };
    // The catalog exists to date the advisory's fix; routine evaluation
    // never sees it, so there are no Patch, Minor or Major proposals and
    // no held-back or not-proposed noise.
    let none = Default::default();
    let routine = eval
        .evaluate_with(&dep, &catalog, now, &none, Some((&q, &found)))
        .unwrap();
    assert_eq!(routine.updates, []);
    assert_eq!(routine.held_back, []);
    assert_eq!(routine.not_proposed, []);
    let fix = transitive_fix(&eval, &dep, &q, &found, Some(&catalog), now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("0.3.23"));
    assert_eq!(fix.fixes, ["GHSA-test"]);
}

#[test]
fn a_transitive_fix_waits_out_security_applys_wait() {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    config.security.apply.wait_hours = Some(48);
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let mut dep = dependency(Source::Crates, "time", "0.3.20", Some("0.3.20"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "Cargo.lock".into();
    let q = advisory_query(&dep).unwrap();
    let found = vec![Arc::new(advisory(
        "crates.io",
        "time",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("0.3.23".into()),
        ]],
        &[],
    ))];
    let now = chrono::Utc::now();
    let version = |v: &str, ago: i64| patchula_datasource::Version {
        version: v.into(),
        published_at: patchula_datasource::Published::from_datetime(
            now - chrono::Duration::hours(ago),
        ),
        digest: None,
        deprecated: false,
        yanked: false,
        prerelease: false,
        unchecked: false,
        pending: false,
    };
    let catalog = |ago: i64| patchula_datasource::Catalog {
        versions: vec![version("0.3.20", 4000), version("0.3.23", ago)],
        dist_tags: Default::default(),
        ..Default::default()
    };
    // A fix inside `security.apply`'s wait is held, not proposed: Cargo
    // would only refuse it.
    let held = eval
        .transitive_fix(&dep, (&q, &found), Some(&catalog(24)), now)
        .unwrap();
    assert_eq!(held.updates, []);
    assert_eq!(held.held_back.len(), 1, "{:?}", held.held_back);
    assert_eq!(held.held_back[0].version, "0.3.23");
    assert_eq!(held.held_back[0].update_type, Update::Patch);
    assert!(held.held_back[0].cooldown.is_none());
    // Once the wait has passed the same fix is proposed.
    let fix = transitive_fix(&eval, &dep, &q, &found, Some(&catalog(96)), now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("0.3.23"));
    assert_eq!(fix.fixes, ["GHSA-test"]);
}

/// Two advisories on a locked lodash 4.17.20: one fixed by a patch release,
/// both by a minor one.
fn partly_fixed_by_a_patch() -> (Dependency, Vec<Arc<Advisory>>) {
    let mut dep = dependency(Source::Npm, "lodash", "4.17.20", Some("4.17.20"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "package-lock.json".into();
    let found = [("GHSA-old", "4.17.21"), ("GHSA-new", "4.18.0")]
        .map(|(id, fixed)| {
            let events = vec![Event::Introduced("0".into()), Event::Fixed(fixed.into())];
            let mut advisory = advisory("npm", "lodash", vec![events], &[]);
            advisory.id = id.into();
            Arc::new(advisory)
        })
        .into();
    (dep, found)
}

#[test]
fn a_transitive_fix_falls_back_to_an_update_type_the_rules_allow() {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    let (dep, found) = partly_fixed_by_a_patch();
    let q = advisory_query(&dep).unwrap();
    let now = chrono::Utc::now();
    let rule = serde_json::json!({
        "note": "no minor updates",
        "select": {
            "packages": [], "dependencies": [], "managers": [], "files": [],
            "updates": ["minor"], "sources": [], "kinds": [], "current": null,
        },
        "apply": { "active": false },
    });
    config.rules.push(serde_json::from_value(rule).unwrap());
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let fix = transitive_fix(&eval, &dep, &q, &found, None, now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("4.17.21"));
    assert_eq!(fix.fixes, ["GHSA-old"]);
    // `security.apply` can turn the fuller fix back on.
    config.security.apply.active = Some(true);
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let fix = transitive_fix(&eval, &dep, &q, &found, None, now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("4.18.0"));
}

#[test]
fn a_transitive_fix_falls_back_to_a_release_past_the_wait() {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    config.security.apply.wait_hours = Some(48);
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let (dep, found) = partly_fixed_by_a_patch();
    let q = advisory_query(&dep).unwrap();
    let now = chrono::Utc::now();
    let evaluate = |patch: i64, minor: i64| {
        let version = |v: &str, ago: i64| patchula_datasource::Version {
            version: v.into(),
            published_at: patchula_datasource::Published::from_datetime(
                now - chrono::Duration::hours(ago),
            ),
            digest: None,
            deprecated: false,
            yanked: false,
            prerelease: false,
            unchecked: false,
            pending: false,
        };
        let catalog = patchula_datasource::Catalog {
            versions: vec![version("4.17.21", patch), version("4.18.0", minor)],
            ..Default::default()
        };
        eval.transitive_fix(&dep, (&q, &found), Some(&catalog), now)
            .unwrap()
    };
    // The fuller fix is still waiting: the partial one goes ahead.
    let partial = evaluate(400, 24);
    assert_eq!(partial.updates[0].new_version.as_deref(), Some("4.17.21"));
    assert_eq!(partial.updates[0].fixes, ["GHSA-old"]);
    assert_eq!(partial.held_back.len(), 0);
    let full = evaluate(400, 96);
    assert_eq!(full.updates[0].new_version.as_deref(), Some("4.18.0"));
    // With neither ready, the fuller fix is the one reported as held.
    let held = evaluate(30, 24);
    assert_eq!(held.updates, []);
    assert_eq!(held.held_back.len(), 1);
    assert_eq!(held.held_back[0].version, "4.18.0");
}

/// A fix whose date is unknown waits instead of counting as undated: its
/// date could not be read, or the catalog does not list it yet.
#[test]
fn a_transitive_fix_with_an_unread_date_does_not_skip_the_wait() {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    let (dep, mut found) = partly_fixed_by_a_patch();
    // A second advisory with the same fixed version adds no second notice.
    let mut twin = (*found[0]).clone();
    twin.id = "GHSA-twin".into();
    found.push(Arc::new(twin));
    let q = advisory_query(&dep).unwrap();
    let now = chrono::Utc::now();
    let dated = |v: &str, ago: i64| patchula_datasource::Version {
        published_at: patchula_datasource::Published::from_datetime(
            now - chrono::Duration::hours(ago),
        ),
        ..patchula_datasource::Version::new(v.into())
    };
    let unread = patchula_datasource::Version::new("4.17.21".into()).dated(Some("not a date"));
    let catalog = |versions| patchula_datasource::Catalog {
        versions,
        ..Default::default()
    };
    let unreadable = catalog(vec![unread, dated("4.18.0", 24)]);
    let unlisted = catalog(vec![dated("4.17.20", 4000), dated("4.18.0", 24)]);
    config.security.apply.wait_hours = Some(48);
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    for catalog in [&unreadable, &unlisted] {
        let evaluation = eval
            .transitive_fix(&dep, (&q, &found), Some(catalog), now)
            .unwrap();
        assert_eq!(evaluation.updates, []);
        assert_eq!(evaluation.held_back[0].version, "4.18.0");
        assert_eq!(evaluation.not_proposed.len(), 1);
        assert_eq!(evaluation.not_proposed[0].version, "4.17.21");
    }
    // No catalog dates anything.
    let evaluation = eval.transitive_fix(&dep, (&q, &found), None, now).unwrap();
    assert_eq!(evaluation.updates, []);
    // With no wait to skip, an unknown date holds nothing.
    config.security.apply.wait_hours = Some(0);
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let only = std::slice::from_ref(&found[0]);
    for catalog in [Some(&unreadable), Some(&unlisted), None] {
        assert!(
            eval.transitive_fix(&dep, (&q, only), catalog, now)
                .unwrap()
                .updates
                .len()
                == 1
        );
    }
}

#[test]
fn a_transitive_fix_inside_a_committed_cooldown_still_waits_for_security_apply() {
    let mut config =
        patchula_config::load(std::path::Path::new("../../PatchulaConfig.pkl")).unwrap();
    config.security.apply.wait_hours = Some(168);
    let eval = patchula_lookup::Evaluator::new(&config, Default::default()).unwrap();
    let mut dep = dependency(Source::Crates, "time", "0.3.20", Some("0.3.20"));
    dep.kind = DependencyKind::Transitive;
    dep.file = "Cargo.lock".into();
    dep.cooldown = Some(patchula_manager::Cooldown {
        hours: 48,
        value: "2 days".into(),
        file: ".cargo/config.toml".into(),
    });
    let q = advisory_query(&dep).unwrap();
    let found = vec![Arc::new(advisory(
        "crates.io",
        "time",
        vec![vec![
            Event::Introduced("0".into()),
            Event::Fixed("0.3.23".into()),
        ]],
        &[],
    ))];
    let now = chrono::Utc::now();
    let version = |v: &str, ago: i64| patchula_datasource::Version {
        version: v.into(),
        published_at: patchula_datasource::Published::from_datetime(
            now - chrono::Duration::hours(ago),
        ),
        digest: None,
        deprecated: false,
        yanked: false,
        prerelease: false,
        unchecked: false,
        pending: false,
    };
    let catalog = |ago: i64| patchula_datasource::Catalog {
        versions: vec![version("0.3.20", 4000), version("0.3.23", ago)],
        dist_tags: Default::default(),
        ..Default::default()
    };
    // `security.apply`'s wait is longer than the committed cooldown: past
    // the cooldown but inside the wait, the fix is still held rather than
    // proposed so Cargo refuses it.
    let held = eval
        .transitive_fix(&dep, (&q, &found), Some(&catalog(72)), now)
        .unwrap();
    assert_eq!(held.updates, []);
    assert_eq!(held.held_back.len(), 1, "{:?}", held.held_back);
    assert_eq!(held.held_back[0].version, "0.3.23");
    // Past both, the fix is proposed; outside the cooldown it asks for no
    // `allow` waiver.
    let fix = transitive_fix(&eval, &dep, &q, &found, Some(&catalog(200)), now).unwrap();
    assert_eq!(fix.new_version.as_deref(), Some("0.3.23"));
    assert_eq!(fix.cooldown, None);
    // Inside the cooldown the wait still decides first, so a fresh fix is
    // held rather than marked `allow` and proposed.
    let held = eval
        .transitive_fix(&dep, (&q, &found), Some(&catalog(24)), now)
        .unwrap();
    assert_eq!(held.updates, []);
    assert_eq!(held.held_back[0].version, "0.3.23");
}
