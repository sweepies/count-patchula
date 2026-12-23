use patchula_datasource::{Catalog, Version};
use patchula_lookup::Evaluator;
use patchula_manager::{Dependency, EditForm, Syntax};
use patchula_words::{DependencyKind, Manager, Scheme, Source, Update, VersionPolicy};
fn config(name: &str) -> patchula_config::Config {
    patchula_config::load(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../examples/{name}.pkl")),
    )
    .unwrap()
}
fn dependency(name: &str) -> Dependency {
    Dependency {
        file: "package.json".into(),
        form: EditForm::Scalar(Syntax::Json),
        name: name.into(),
        package: name.into(),
        ..patchula_manager::testing::dependency(
            Manager::Npm,
            DependencyKind::Production,
            Source::Npm,
        )
    }
}
fn catalog(values: &[&str]) -> Catalog {
    Catalog {
        versions: values
            .iter()
            .map(|v| Version {
                version: (*v).into(),
                published_at: None,
                digest: Some("a".repeat(40).into()),
                deprecated: false,
                yanked: false,
                prerelease: false,
                unchecked: false,
                pending: false,
            })
            .collect(),
        dist_tags: Default::default(),
        ..Default::default()
    }
}

#[test]
fn peer_support_ranges_widen_while_installed_dependencies_shift() {
    let eval = Evaluator::new(&config("benchmark-public"), Default::default()).unwrap();
    for (kind, current, target, expected) in [
        (DependencyKind::Peer, "^5", "7.0.2", "^5 || ^7.0.0"),
        (
            DependencyKind::Peer,
            "^5 || ^7.0.0",
            "8.1.2",
            "^5 || ^7.0.0 || ^8.0.0",
        ),
        (DependencyKind::Peer, "2026.9.8", "2026.10.1", "2026.10.1"),
        (DependencyKind::Production, "^5", "7.0.2", "^7"),
        (DependencyKind::Development, "^5", "7.0.2", "^7"),
    ] {
        let mut dep = dependency("lib");
        dep.kind = kind;
        dep.current = current.into();
        dep.resolved = Some(
            if current.starts_with('^') {
                "5.0.0"
            } else {
                current
            }
            .into(),
        );
        let proposals = eval
            .propose(&dep, &catalog(&["5.0.0", "5.9.3", target]))
            .unwrap();
        let selected = proposals
            .iter()
            .find(|p| p.new_version.as_deref() == Some(target))
            .unwrap();
        assert_eq!(selected.new_value.as_deref(), Some(expected));
        if kind == DependencyKind::Peer {
            assert!(proposals.iter().all(|p| p.update_type != Update::Pin));
        }
    }
    let mut dep = dependency("lib");
    dep.kind = DependencyKind::Peer;
    dep.current = "^5".into();
    dep.resolved = Some("5.9.3".into());
    assert!(eval.propose(&dep, &catalog(&["5.9.3"])).unwrap().is_empty());
}

#[test]
fn satisfying_provider_constraints_and_cargo_floors_are_retained() {
    let cfg = config("preserve-ranges");
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("azure_core");
    dep.manager = Manager::Cargo;
    dep.source = Source::Crates;
    dep.current = "0.30".into();
    dep.resolved = Some("0.30.1".into());
    assert_eq!(
        eval.propose(&dep, &catalog(&["1.1.0"])).unwrap()[0]
            .new_value
            .as_deref(),
        Some("1.0")
    );
    dep.current = "1.0".into();
    dep.resolved = None;
    assert!(eval.propose(&dep, &catalog(&["1.1.0"])).unwrap().is_empty());

    let eval = Evaluator::new(&config("benchmark-public"), Default::default()).unwrap();
    dep.manager = Manager::Terraform;
    dep.kind = DependencyKind::Provider;
    dep.source = Source::Terraform;
    dep.scheme = Scheme::Hashicorp;
    dep.current = "~> 6.0".into();
    dep.resolved = Some("6.68.0".into());
    let proposals = eval.propose(&dep, &catalog(&["6.69.0", "7.1.0"])).unwrap();
    assert_eq!(
        proposals
            .iter()
            .find(|p| p.new_version.as_deref() == Some("6.69.0"))
            .unwrap()
            .new_value
            .as_deref(),
        Some("~> 6.0")
    );
    assert_eq!(
        proposals
            .iter()
            .find(|p| p.new_version.as_deref() == Some("7.1.0"))
            .unwrap()
            .new_value
            .as_deref(),
        Some("7.1.0")
    );
}

#[test]
fn node_lts_is_explicit_uses_catalog_evidence_and_respects_ordered_rules() {
    use patchula_words::ReleaseChannel;
    let mut cfg = config("benchmark-public");
    let mut dep = dependency("node");
    dep.manager = Manager::Mise;
    dep.kind = DependencyKind::Tool;
    dep.source = Source::Mise;
    dep.scheme = Scheme::Loose;
    dep.current = "22.0.0".into();
    dep.resolved = Some(dep.current.clone());
    let mut versions = catalog(&["22.1.0", "24.2.0", "26.1.0"]);
    versions.dist_tags.insert("lts".into(), "24.2.0".into());
    let stable = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .propose(&dep, &versions)
        .unwrap();
    assert!(
        stable
            .iter()
            .any(|p| p.new_version.as_deref() == Some("26.1.0"))
    );
    let rule = serde_json::from_value(serde_json::json!({"note":"Node LTS", "select":{"packages":["node"],"dependencies":[],"managers":["mise"],"files":[],"updates":[],"sources":[],"kinds":[],"current":null},"apply":{"channel":"lts"}})).unwrap();
    cfg.rules.push(rule);
    let lts = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .propose(&dep, &versions)
        .unwrap();
    assert_eq!(lts.len(), 1);
    assert_eq!(lts[0].new_version.as_deref(), Some("24.2.0"));
    assert_eq!(
        lts[0]
            .policy
            .as_ref()
            .unwrap()
            .channel
            .map(ReleaseChannel::as_str),
        Some("lts")
    );
    versions.dist_tags.clear();
    assert!(
        Evaluator::new(&cfg, Default::default())
            .unwrap()
            .propose(&dep, &versions)
            .unwrap_err()
            .contains("no LTS channel evidence")
    );
    cfg.rules.last_mut().unwrap().apply.channel = Some(ReleaseChannel::Stable);
    // A catalog without LTS evidence, as when the `lts` listing failed, still
    // serves the stable channel.
    let stable = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .propose(&dep, &versions)
        .unwrap();
    assert!(
        stable
            .iter()
            .any(|p| p.new_version.as_deref() == Some("26.1.0"))
    );
    cfg.defaults.channel = ReleaseChannel::Lts;
    cfg.rules.clear();
    dep = dependency("arbitrary-npm-package");
    // `lts` is not Node-only: any catalog carrying the tag answers to it.
    let mut tagged = catalog(&["1.4.0", "1.5.0", "2.0.0"]);
    tagged.dist_tags.insert("lts".into(), "1.5.0".into());
    let lts = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .propose(&dep, &tagged)
        .unwrap();
    assert!(
        lts.iter()
            .any(|p| p.new_version.as_deref() == Some("1.5.0"))
    );
    assert!(
        lts.iter()
            .all(|p| p.new_version.as_deref() != Some("2.0.0"))
    );
    // Without the tag the evaluation says so rather than guessing at stable.
    assert!(
        Evaluator::new(&cfg, Default::default())
            .unwrap()
            .propose(&dep, &catalog(&["2.0.0"]))
            .unwrap_err()
            .contains("no LTS channel evidence")
    );
}

/// A rule's `packages` selects a mise tool by its bare name when its options
/// travel with it in brackets, and an exclusion of the name wins.
#[test]
fn rules_select_a_mise_tool_with_or_without_its_options() {
    let rule = |packages: &[&str]| -> patchula_config::Rule {
        serde_json::from_value(serde_json::json!({"note":"off", "select":{"packages":packages,"dependencies":[],"managers":["mise"],"files":[],"updates":[],"sources":[],"kinds":[],"current":null},"apply":{"active":false}})).unwrap()
    };
    let mut dep = dependency("rust");
    dep.manager = Manager::Mise;
    dep.kind = DependencyKind::Tool;
    dep.source = Source::Mise;
    dep.scheme = Scheme::Loose;
    dep.package = r#"rust[profile="minimal"]"#.into();
    dep.current = "1.99.0".into();
    dep.resolved = Some(dep.current.clone());
    for (packages, off) in [
        (&["rust"][..], true),
        (&["rust*"][..], true),
        (&["node"][..], false),
        (&["*", "!rust"][..], false),
    ] {
        let mut cfg = config("benchmark-public");
        cfg.rules.push(rule(packages));
        let evaluator = Evaluator::new(&cfg, Default::default()).unwrap();
        assert_eq!(!evaluator.needs_lookup(&dep), off, "{packages:?}");
    }
}

#[test]
fn equal_precedence_candidates_and_age_boundaries_are_order_independent() {
    let mut cfg = config("benchmark-public");
    // Without the built-in rule that keeps npm ranges, each form is pinned.
    cfg.rules.clear();
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-15T05:51:26Z")
        .unwrap()
        .to_utc();
    let mut versions = catalog(&["1.0.1+a", "1.0.1+b", "1.0.2"]);
    versions.versions[0].published_at =
        patchula_datasource::Published::parse("2026-10-10T00:00:00Z");
    versions.versions[1].published_at =
        patchula_datasource::Published::parse("2026-10-10T00:00:00Z");
    versions.versions[2].published_at =
        patchula_datasource::Published::parse("2026-10-14T05:51:27Z");
    for current in ["1.0.0", "^1.0.0", "latest"] {
        let mut dep = dependency("lib");
        dep.current = current.into();
        if current == "latest" {
            dep.resolved = None;
            versions.dist_tags.insert("latest".into(), "1.0.2".into());
        }
        let expected = eval.evaluate_at(&dep, &versions, now).unwrap();
        assert_eq!(expected.updates[0].new_version.as_deref(), Some("1.0.1+b"));
        for _ in 0..versions.versions.len() {
            versions.versions.rotate_left(1);
            let result = eval.evaluate_at(&dep, &versions, now).unwrap();
            assert_eq!(result.updates, expected.updates);
            assert_eq!(result.held_back, expected.held_back);
        }
        assert_eq!(
            eval.evaluate_at(&dep, &versions, now + chrono::Duration::seconds(1))
                .unwrap()
                .updates[0]
                .new_version
                .as_deref(),
            Some("1.0.2")
        );
    }
}

#[test]
fn action_digest_targets_resolve_the_new_commit_without_expanding_ref_precision() {
    let eval = Evaluator::new(&config("benchmark-public"), Default::default()).unwrap();
    let mut dep = dependency("example/action");
    dep.manager = Manager::GithubActions;
    dep.kind = DependencyKind::Action;
    dep.source = Source::GithubTags;
    dep.scheme = Scheme::Loose;
    dep.current = "v2".into();
    dep.resolved = Some("v2".into());
    let mut versions = catalog(&["v2", "v2.1.0", "v2.2.0"]);
    versions.versions[1].digest = Some("b".repeat(40).into());
    for digest in [None, Some("b".repeat(40))] {
        dep.digest = digest;
        let p = eval
            .digest_proposal_with_catalog(&dep, &"a".repeat(40), Some(&versions))
            .unwrap()
            .unwrap();
        assert_eq!(p.new_value.as_deref(), Some("v2"));
        assert_eq!(p.new_version.as_deref(), Some("v2.2.0"));
        assert_eq!(
            p.update_type,
            if dep.digest.is_some() {
                Update::Digest
            } else {
                Update::Pin
            }
        );
    }
}

#[test]
fn mise_latest_pins_the_newest_listed_version() {
    let mut cfg = config("benchmark-public");
    cfg.rules.push(pin_mise());
    let dependencies = patchula_manager::Scanner::new(&cfg)
        .unwrap()
        .extract(&patchula_manager::Files::from([(
            "mise.toml".into(),
            "[tools]\njq = \"latest\"\nbitwarden-secrets-manager = \"latest\"\n".into(),
        )]))
        .unwrap()
        .dependencies;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    for dep in dependencies {
        // mise lists versions without their tag prefixes (`jq-1.8.2`, `bws-v2.1.0`).
        let (versions, target) = if dep.name == "jq" {
            (vec!["1.8.1", "1.8.2"], "1.8.2")
        } else {
            (vec!["2.0.0", "2.1.0"], "2.1.0")
        };
        let proposals = eval.propose(&dep, &catalog(&versions)).unwrap();
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].update_type, Update::Pin);
        assert_eq!(proposals[0].new_version.as_deref(), Some(target));
    }
}

/// With no lockfile to move, only a release past the request is proposed.
#[test]
fn an_unlocked_loose_mise_request_keeps_its_precision() {
    let mut cfg = config("benchmark-public");
    let proposed = |cfg: &patchula_config::Config, request: &str| -> Vec<_> {
        let dep = patchula_manager::Scanner::new(cfg)
            .unwrap()
            .extract(&patchula_manager::Files::from([(
                "mise.toml".into(),
                format!("[tools]\njq = \"{request}\"\n").into(),
            )]))
            .unwrap()
            .dependencies
            .remove(0);
        Evaluator::new(cfg, Default::default())
            .unwrap()
            .propose(&dep, &catalog(&["3.0.4", "3.0.7", "3.1.2"]))
            .unwrap()
            .into_iter()
            .map(|p| p.new_value.unwrap())
            .collect()
    };
    assert_eq!(proposed(&cfg, "3.0"), ["3.1"]);
    assert!(proposed(&cfg, "3").is_empty());
    assert!(proposed(&cfg, "latest").is_empty());
    cfg.rules.push(pin_mise());
    assert_eq!(proposed(&cfg, "latest"), ["3.1.2"]);
}

/// A rule that pins every mise tool.
fn pin_mise() -> patchula_config::Rule {
    serde_json::from_value(serde_json::json!({
        "note": "", "select": {"packages": [], "dependencies": [], "managers": ["mise"], "files": [], "updates": [], "sources": [], "kinds": [], "current": null}, "apply": {"versions": "exact"},
    }))
    .unwrap()
}

/// A loose request a mise.lock resolves stays as written: a release it
/// allows moves the lock alone, and one past it is written at the same
/// precision. A rule can still ask for an exact version.
#[test]
fn a_loose_mise_request_moves_its_lock() {
    let mut cfg = config("benchmark-public");
    let proposed = |cfg: &patchula_config::Config, tool: &str, request: &str, versions: &[&str]| {
        let dep = patchula_manager::Scanner::new(cfg)
            .unwrap()
            .extract(&patchula_manager::Files::from([
                (
                    "mise.toml".into(),
                    format!("[tools]\n{tool} = \"{request}\"\n").into(),
                ),
                (
                    "mise.lock".into(),
                    format!(
                        "[[tools.{tool}]]\nversion = \"3.0.4\"\nspecifiers = [\"{request}\"]\n"
                    )
                    .into(),
                ),
            ]))
            .unwrap()
            .dependencies
            .remove(0);
        let mut catalog = catalog(versions);
        catalog.dist_tags.insert("lts".into(), "4.2.0".into());
        let mut proposals: Vec<_> = Evaluator::new(cfg, Default::default())
            .unwrap()
            .propose(&dep, &catalog)
            .unwrap()
            .into_iter()
            .map(|p| (p.new_version.unwrap(), p.new_value))
            .collect();
        proposals.sort();
        proposals
    };
    let row = |version: &str, value: Option<&str>| (version.to_owned(), value.map(str::to_owned));
    let versions = ["3.0.4", "3.0.7", "3.1.2", "4.2.0", "5.0.0"];
    assert_eq!(
        proposed(&cfg, "jq", "3.0", &versions),
        [
            row("3.0.7", None),
            row("3.1.2", Some("3.1")),
            row("5.0.0", Some("5.0")),
        ]
    );
    assert_eq!(
        proposed(&cfg, "jq", "latest", &versions),
        [row("5.0.0", None)]
    );
    // `lts` never leaves the LTS line.
    assert_eq!(
        proposed(&cfg, "node", "lts", &versions),
        [row("4.2.0", None)]
    );
    assert_eq!(proposed(&cfg, "jq", "3.0", &["3.0.4"]), []);

    cfg.rules.push(pin_mise());
    assert_eq!(
        proposed(&cfg, "jq", "3.0", &["3.0.4", "3.0.7"]),
        [row("3.0.7", Some("3.0.7"))]
    );
    assert_eq!(
        proposed(&cfg, "jq", "latest", &["3.0.4", "3.0.7"]),
        [row("3.0.7", Some("3.0.7"))]
    );
}

#[test]
fn docker_policy_keeps_variants_and_python_epochs_use_pep440_order() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("image");
    dep.manager = Manager::Compose;
    dep.kind = DependencyKind::ContainerImage;
    dep.source = Source::Docker;
    dep.scheme = Scheme::Docker;
    dep.current = "1.2-alpine".into();
    dep.resolved = Some(dep.current.clone());
    let proposals = eval
        .propose(
            &dep,
            &catalog(&["1.3-alpine", "1.9-bookworm", "2.0-bookworm", "2.1-alpine"]),
        )
        .unwrap();
    assert_eq!(proposals.len(), 2);
    assert!(
        proposals
            .iter()
            .all(|p| p.new_version.as_deref().unwrap().ends_with("-alpine"))
    );
    dep.manager = Manager::Pyproject;
    dep.kind = DependencyKind::Production;
    dep.source = Source::Pypi;
    dep.scheme = Scheme::Pep440;
    dep.current = "==1.0".into();
    dep.resolved = None;
    let proposals = eval
        .propose(&dep, &catalog(&["1.0rc1", "1.0.post1", "1!0.1"]))
        .unwrap();
    assert!(
        proposals
            .iter()
            .any(|p| p.new_value.as_deref() == Some("==1!0.1") && p.update_type == Update::Major)
    );
    assert!(
        proposals
            .iter()
            .all(|p| !p.new_version.as_deref().unwrap().contains("rc"))
    );
}
#[test]
fn grouping_ops_workflow_opt_out_and_opaque_refs() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    for name in [
        "alchemy",
        "@alchemy.run/core",
        "effect",
        "@effect/platform",
        "@sveltejs/kit",
    ] {
        let p = eval
            .propose(&dependency(name), &catalog(&["1.0.1", "1.2.0", "2.0.0"]))
            .unwrap();
        assert_eq!(p.len(), 3);
        assert!(
            p.iter()
                .all(|p| p.group.as_deref() == Some("alchemy, effect and sveltekit"))
        );
    }
    let mut dep = dependency("acme/shared-workflows");
    dep.manager = Manager::GithubActions;
    dep.kind = DependencyKind::ReusableWorkflow;
    dep.source = Source::GithubTags;
    dep.scheme = Scheme::Loose;
    dep.current = "main".into();
    dep.resolved = Some("main".into());
    assert!(
        eval.propose(&dep, &catalog(&["v2.0.0"]))
            .unwrap()
            .is_empty()
    );
    assert!(
        eval.digest_proposal(&dep, &"a".repeat(40))
            .unwrap()
            .is_none()
    );
    dep.name = "actions/checkout".into();
    dep.package.clone_from(&dep.name);
    dep.kind = DependencyKind::Action;
    assert!(
        eval.digest_proposal(&dep, &"a".repeat(40))
            .unwrap()
            .is_some()
    );
}
#[test]
fn exact_preserve_nightly_and_deprecated_yanked_filters() {
    let mut dep = dependency("serde");
    dep.current = "^1.0.0".into();
    let eval = Evaluator::new(&config("preserve-ranges"), Default::default()).unwrap();
    let p = eval.propose(&dep, &catalog(&["1.2.0", "2.0.0"])).unwrap();
    // The release the range allows moves the lock, the other the range.
    assert_eq!(
        p.iter()
            .map(|p| (p.update_type, p.new_value.as_deref()))
            .collect::<Vec<_>>(),
        [(Update::Lockfile, None), (Update::Major, Some("^2.0.0"))]
    );
    let mut exact = config("renovate-migration");
    exact.rules.clear();
    let eval = Evaluator::new(&exact, Default::default()).unwrap();
    let p = eval.propose(&dep, &catalog(&["1.0.0"])).unwrap();
    assert_eq!(p[0].update_type, Update::Pin);
    assert_eq!(p[0].new_value.as_deref(), Some("1.0.0"));
    let mut versions = catalog(&["1.1.0", "2.0.0", "3.0.0-beta.1"]);
    versions.versions[0].deprecated = true;
    versions.versions[1].yanked = true;
    assert!(
        eval.propose(&dependency("plain"), &versions)
            .unwrap()
            .is_empty()
    );
    let eval = Evaluator::new(&config("nightly-pins"), Default::default()).unwrap();
    dep.name = "pingdotgg/t3code".into();
    dep.package.clone_from(&dep.name);
    dep.manager = Manager::Regex;
    dep.source = Source::GithubReleases;
    dep.current = "0.1.0-nightly.1".into();
    dep.resolved = None;
    let p = eval
        .propose(
            &dep,
            &catalog(&["0.1.0-nightly.2", "0.1.0", "0.2.0-nightly.1"]),
        )
        .unwrap();
    assert_eq!(p.len(), 2);
    assert!(
        p.iter()
            .all(|p| p.new_version.as_ref().unwrap().contains("nightly.") && p.group.is_none())
    );
}

#[test]
fn lookup_evidence_records_rejected_versions_and_per_class_policy() {
    let eval = Evaluator::new(&config("kubernetes-infra"), Default::default()).unwrap();
    let mut dep = dependency("plain");
    let mut versions = catalog(&["0.9.0", "1.1.0", "1.2.0", "1.3.0"]);
    versions.versions[0].deprecated = true;
    versions.versions[1].deprecated = true;
    versions.versions[2].yanked = true;
    let evidence = eval
        .lookup_evidence(
            &dep,
            Some(&versions),
            chrono::DateTime::parse_from_rfc3339("2026-10-15T00:00:00Z")
                .unwrap()
                .into(),
        )
        .unwrap();
    assert_eq!(evidence.rejected.len(), 2);
    assert_eq!(evidence.rejected[0].version, "1.1.0");
    assert_eq!(evidence.rejected[0].reason, "deprecated");
    dep.manager = Manager::Kubernetes;
    dep.source = Source::Docker;
    dep.package = "postgres".into();
    dep.file = "apps/notifuse/deployment-database.yaml".into();
    assert_eq!(eval.disabled_updates(&dep).unwrap(), [Update::Major]);
}
#[test]
fn rules_replace_lists_in_order_and_windows_are_reported() {
    let mut config = config("renovate-migration");
    let mut rule = config.rules[0].clone();
    rule.select=serde_json::from_value(serde_json::json!({"packages":["plain"],"dependencies":[],"managers":[],"files":[],"updates":["minor"],"sources":[],"kinds":[],"current":null})).unwrap();
    rule.apply.group = Some("early".into());
    rule.apply.wait_hours = Some(12);
    rule.apply.permitted = Some("semver:<2.0.0".parse().unwrap());
    rule.apply.windows = Some(vec![patchula_config::Window {
        cron: vec!["0 9 * * 1".into()],
        zone: "UTC".into(),
    }]);
    rule.apply.labels = Some(vec!["first".into()]);
    config.rules = vec![rule.clone()];
    rule.apply.group = Some(String::new());
    rule.apply.labels = Some(vec![]);
    config.rules.push(rule);
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    let p = eval
        .propose(&dependency("plain"), &catalog(&["1.2.0"]))
        .unwrap();
    assert_eq!(p.len(), 1);
    let policy = p[0].policy.as_ref().unwrap();
    assert!(p[0].group.is_none() && policy.labels.is_empty());
    assert_eq!(policy.wait_hours, 12);
    assert_eq!(policy.windows.len(), 1);
    config.ignore = patchula_config::Patterns::compile(&["plain".into()]).unwrap();
    assert!(
        Evaluator::new(&config, Default::default())
            .unwrap()
            .propose(&dependency("plain"), &catalog(&["1.2.0"]))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn negated_ignore_exceptions_match_manifest_or_registry_alias() {
    let mut config = config("renovate-migration");
    config.ignore = patchula_config::Patterns::compile(&["!alias".into()]).unwrap();
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    let mut dep = dependency("alias");
    dep.package = "real".into();
    assert!(!eval.ignored(&dep));
    assert!(eval.ignored(&dependency("other")));
}

#[test]
fn floating_dist_tags_and_latest_tools_can_be_pinned() {
    let mut cfg = config("renovate-migration");
    cfg.rules.push(pin_mise());
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("plain");
    dep.current = "latest".into();
    dep.resolved = None;
    let mut versions = catalog(&["1.0.0", "2.0.0"]);
    versions.dist_tags.insert("latest".into(), "2.0.0".into());
    let p = eval.propose(&dep, &versions).unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].update_type, Update::Pin);
    assert_eq!(p[0].new_value.as_deref(), Some("2.0.0"));
    dep.manager = Manager::Mise;
    dep.source = Source::GithubReleases;
    dep.scheme = Scheme::Loose;
    dep.kind = DependencyKind::Tool;
    let p = eval
        .propose(&dep, &catalog(&["v2.0.0", "v3.0.0-beta.1"]))
        .unwrap();
    assert_eq!(p[0].new_value.as_deref(), Some("2.0.0"));
}

#[test]
fn extracted_reusable_workflow_matches_runner_digest_opt_out() {
    let config = config("renovate-migration");
    let files = patchula_manager::Files::from([(
        ".github/workflows/test.yml".into(),
        "jobs:\n  build:\n    uses: acme/shared-workflows/.github/workflows/build.yml@main\n"
            .into(),
    )]);
    let extracted = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap();
    let dep = &extracted.dependencies[0];
    assert_eq!(dep.name, "acme/shared-workflows");
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    assert!(!eval.needs_lookup(dep));
    assert!(eval.propose(dep, &catalog(&["v1.0.0"])).unwrap().is_empty());
    assert!(
        eval.digest_proposal(dep, &"a".repeat(40))
            .unwrap()
            .is_none()
    );
}

fn instant(value: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&chrono::Utc)
}
#[test]
fn held_back_versions_share_the_normalized_proposal_identity() {
    let cfg = config("renovate-migration");
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("plain");
    dep.extract = Some(r"^release-(?<version>.*)$".into());
    let mut versions = catalog(&["release-1.0.1", "release-1.0.2"]);
    versions.versions[0].published_at =
        patchula_datasource::Published::parse("2026-10-01T00:00:00Z");
    versions.versions[1].published_at =
        patchula_datasource::Published::parse("2026-10-15T00:00:00Z");
    let result = eval
        .evaluate_at(&dep, &versions, instant("2026-10-15T12:00:00Z"))
        .unwrap();
    assert_eq!(result.updates[0].new_version.as_deref(), Some("1.0.1"));
    assert_eq!(result.held_back[0].version, "1.0.2");
}

#[test]
fn held_back_summarizes_newest_but_keeps_earliest_eligibility() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let mut versions = catalog(&["1.0.2", "1.0.4", "1.0.3"]);
    for (v, date) in versions.versions.iter_mut().zip([
        "2026-10-14T13:00:00Z",
        "2026-10-15T11:00:00Z",
        "2026-10-14T18:00:00Z",
    ]) {
        v.published_at = patchula_datasource::Published::parse(date);
    }
    let result = eval
        .evaluate_at(
            &dependency("plain"),
            &versions,
            chrono::DateTime::parse_from_rfc3339("2026-10-15T12:00:00Z")
                .unwrap()
                .to_utc(),
        )
        .unwrap();
    let held = &result.held_back[0];
    assert_eq!(held.version, "1.0.4");
    assert_eq!(held.versions, ["1.0.2", "1.0.3", "1.0.4"]);
    assert_eq!(held.eligible_at, "2026-10-15T13:00:00Z");
    assert_eq!(
        held.target_eligible_at.as_deref(),
        Some("2026-10-16T11:00:00Z")
    );
}

#[test]
fn manual_age_override_selects_only_its_version_and_class_and_preserves_disabled_policy() {
    let mut cfg = config("renovate-migration");
    let dep = dependency("plain");
    let mut versions = catalog(&["1.0.2", "1.0.3", "2.0.0"]);
    for version in &mut versions.versions {
        version.published_at = patchula_datasource::Published::parse("2026-10-15T11:00:00Z");
    }
    let now = instant("2026-10-15T12:00:00Z");
    let overrides = std::collections::BTreeSet::from([("1.0.2".into(), "patch".into())]);
    let result = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .evaluate_with_age_overrides(&dep, &versions, now, &overrides)
        .unwrap();
    assert!(
        result
            .updates
            .iter()
            .any(|u| u.new_version.as_deref() == Some("1.0.2"))
    );
    assert!(
        result
            .updates
            .iter()
            .all(|u| u.new_version.as_deref() != Some("1.0.3")
                && u.new_version.as_deref() != Some("2.0.0"))
    );
    assert!(!result.held_back.is_empty());
    cfg.defaults.active = false;
    assert!(
        Evaluator::new(&cfg, Default::default())
            .unwrap()
            .evaluate_with_age_overrides(&dep, &versions, now, &overrides)
            .unwrap()
            .updates
            .is_empty()
    );
}
#[test]
fn release_age_falls_back_and_reports_eligibility_without_hiding_current() {
    let config = config("renovate-migration");
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    let now = instant("2026-10-15T12:00:00Z");
    let mut versions = catalog(&["1.0.0", "1.0.1", "1.0.2", "2.0.0", "3.0.0"]);
    for (v, date) in versions.versions.iter_mut().zip([
        "2026-10-15T11:00:00Z",      // current remains a valid baseline
        "2026-10-14T12:00:00Z",      // eligible at exactly 24h
        "2026-10-14T12:00:01Z",      // held by one second
        "2026-10-15T13:00:00+01:00", // equivalent to now
        "2026-10-01T12:00:00Z",
    ]) {
        v.published_at = patchula_datasource::Published::parse(date);
    }
    let result = eval
        .evaluate_at(&dependency("plain"), &versions, now)
        .unwrap();
    assert_eq!(result.updates.len(), 2);
    assert!(
        result
            .updates
            .iter()
            .any(|p| p.new_version.as_deref() == Some("1.0.1"))
    );
    assert!(
        result
            .updates
            .iter()
            .any(|p| p.new_version.as_deref() == Some("3.0.0"))
    );
    assert_eq!(result.held_back.len(), 1); // 2.0.0 is superseded by eligible 3.0.0
    assert_eq!(result.held_back[0].version, "1.0.2");
    assert_eq!(result.held_back[0].eligible_at, "2026-10-15T12:00:01Z");
    let patch = result
        .updates
        .iter()
        .find(|p| p.update_type == Update::Patch)
        .unwrap();
    assert_eq!(
        patch.release_age.as_ref().unwrap().evaluated_at,
        "2026-10-15T12:00:00Z"
    );
    let mut cfg = config;
    cfg.defaults.wait_hours = 0;
    let result = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .evaluate_at(&dependency("plain"), &versions, now)
        .unwrap();
    assert!(result.held_back.is_empty());
    assert!(
        result
            .updates
            .iter()
            .any(|p| p.new_version.as_deref() == Some("1.0.2"))
    );
}

#[test]
fn missing_dates_all_held_and_rule_overrides_are_explicit() {
    let mut cfg = config("renovate-migration");
    let now = instant("2026-10-15T12:00:00Z");
    let mut versions = catalog(&["1.0.1", "1.0.2"]);
    for version in &mut versions.versions {
        version.published_at = patchula_datasource::Published::parse("2026-10-15T00:00:00Z");
    }
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let result = eval
        .evaluate_at(&dependency("plain"), &versions, now)
        .unwrap();
    assert!(result.updates.is_empty());
    assert_eq!(result.held_back.len(), 1);
    assert_eq!(result.held_back[0].versions.len(), 2);
    versions.versions[0].published_at = None;
    assert_eq!(
        eval.evaluate_at(&dependency("plain"), &versions, now)
            .unwrap()
            .updates[0]
            .new_version
            .as_deref(),
        Some("1.0.1")
    );
    let mut rule = cfg.rules[0].clone();
    rule.select.packages = patchula_config::Patterns::compile(&["plain".into()]).unwrap();
    rule.apply.wait_hours = Some(12);
    cfg.rules = vec![rule];
    assert_eq!(
        Evaluator::new(&cfg, Default::default())
            .unwrap()
            .evaluate_at(&dependency("plain"), &versions, now)
            .unwrap()
            .updates[0]
            .new_version
            .as_deref(),
        Some("1.0.2")
    );
}

#[test]
fn floating_targets_fall_back_and_existing_lock_pins_survive_age_gate() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let now = instant("2026-10-15T12:00:00Z");
    let mut dep = dependency("plain");
    dep.current = "latest".into();
    dep.resolved = None;
    let mut versions = catalog(&["1.0.0", "1.0.1"]);
    versions.versions[1].published_at =
        patchula_datasource::Published::parse("2026-10-15T11:00:00Z");
    versions.dist_tags.insert("latest".into(), "1.0.1".into());
    let result = eval.evaluate_at(&dep, &versions, now).unwrap();
    assert_eq!(result.updates[0].new_value.as_deref(), Some("1.0.0"));
    assert_eq!(result.held_back.len(), 1);
    dep.current = "^1.0.0".into();
    dep.resolved = Some("1.0.1".into());
    let result = eval.evaluate_at(&dep, &versions, now).unwrap();
    assert_eq!(result.updates[0].update_type, Update::Pin);
    assert_eq!(result.updates[0].new_value.as_deref(), Some("1.0.1"));
    assert!(result.held_back.is_empty());
}

#[test]
fn runner_latest_is_floating_and_versioned_images_never_get_digests() {
    let config = config("renovate-migration");
    let deps = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::Files::from([(
            ".github/workflows/ci.yml".into(),
            "jobs:\n  a:\n    runs-on: ubuntu-latest\n  b:\n    runs-on: ubuntu-22.04\n".into(),
        )]))
        .unwrap()
        .dependencies;
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    assert!(!eval.needs_lookup(&deps[0]));
    let p = eval
        .propose(&deps[1], &catalog(&["24.04", "26.04"]))
        .unwrap();
    assert_eq!(p[0].new_value.as_deref(), Some("26.04"));
    assert!(!eval.needs_digest(&deps[1], &p[0]));
}

/// An OCI Helm chart is an image, so its digest pin answers to
/// `imageDigests`, not `actionDigests`.
#[test]
fn oci_charts_follow_the_image_digest_setting() {
    let mut cfg = config("defaults");
    let mut chart = dependency("app");
    chart.manager = Manager::Helm;
    chart.file = "Chart.yaml".into();
    chart.kind = DependencyKind::Chart;
    chart.source = Source::Oci;
    chart.package = "ghcr.io/acme/charts/app".into();
    let mut action = dependency("actions/checkout");
    action.manager = Manager::GithubActions;
    action.kind = DependencyKind::Action;
    action.source = Source::GithubTags;
    action.scheme = Scheme::Loose;
    let catalog = catalog(&["1.0.0", "1.1.0"]);
    let updates = |eval: &Evaluator, dep: &Dependency| {
        let proposals = eval.propose(dep, &catalog).unwrap();
        assert!(!proposals.is_empty());
        proposals
    };

    cfg.defaults.action_digests = false;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    assert!(
        updates(&eval, &chart)
            .iter()
            .all(|p| eval.needs_digest(&chart, p))
    );
    assert!(
        eval.digest_proposal(&chart, &"a".repeat(64))
            .unwrap()
            .is_some()
    );
    assert!(
        updates(&eval, &action)
            .iter()
            .all(|p| !eval.needs_digest(&action, p))
    );

    cfg.defaults.image_digests = false;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    assert!(
        updates(&eval, &chart)
            .iter()
            .all(|p| !eval.needs_digest(&chart, p))
    );
    assert!(
        eval.digest_proposal(&chart, &"a".repeat(64))
            .unwrap()
            .is_none()
    );
}

#[test]
fn mise_current_versions_resolve_from_the_listing_without_proposal_filters() {
    let cfg = config("renovate-migration");
    let deps = patchula_manager::Scanner::new(&cfg)
        .unwrap()
        .extract(&patchula_manager::Files::from([(
            "mise.toml".into(),
            "[tools]\nage = \"1.2.3\"\nfnox = \"2.3.4\"\nbun = \"3.4.5\"\n".into(),
        )]))
        .unwrap()
        .dependencies;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    for (name, listed, expected) in [
        ("age", "1.2.3", "1.2.3"),
        ("fnox", "2.3.4", "2.3.4"),
        ("bun", "3.4.5", "3.4.5"),
    ] {
        let dep = deps.iter().find(|d| d.name == name).unwrap();
        let mut catalog = catalog(&[listed]);
        catalog.versions[0].published_at =
            patchula_datasource::Published::parse("2099-01-01T00:00:00Z");
        catalog.versions[0].yanked = true;
        assert_eq!(
            eval.resolved_tool_version(dep, &catalog)
                .unwrap()
                .as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn floating_action_aliases_resolve_by_commit_and_keep_comment_precision() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let mut dep = dependency("example/action");
    dep.manager = Manager::GithubActions;
    dep.source = Source::GithubTags;
    dep.kind = DependencyKind::Action;
    dep.scheme = Scheme::Loose;
    dep.current = "v2".into();
    dep.resolved = Some("v2".into());
    dep.digest = Some("a".repeat(40));
    let mut versions = catalog(&["v2", "v2.0.1", "v2.4.2", "v2.4.3", "v3", "v3.2.1"]);
    versions.versions[1].digest = Some("b".repeat(40).into());
    versions.versions[3].digest = Some("c".repeat(40).into());
    versions.versions[4].digest = Some("d".repeat(40).into());
    versions.versions[5].digest = Some("d".repeat(40).into());
    assert_eq!(
        eval.resolved_current_version(&dep, &versions)
            .unwrap()
            .as_deref(),
        Some("v2.4.2")
    );
    let proposals = eval.propose(&dep, &versions).unwrap();
    assert!(
        !proposals
            .iter()
            .any(|p| p.new_version.as_deref() == Some("v2.0.1"))
    );
    let major = proposals
        .iter()
        .find(|p| p.update_type == Update::Major)
        .unwrap();
    assert_eq!(major.new_value.as_deref(), Some("v3"));
    assert_eq!(major.new_version.as_deref(), Some("v3.2.1"));
    dep.digest = Some("e".repeat(40));
    assert!(
        eval.resolved_current_version(&dep, &versions)
            .unwrap()
            .is_none()
    );
}

#[test]
fn docker_alias_precision_prevents_patch_and_date_tag_proposals() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let mut dep = dependency("image");
    dep.manager = Manager::Kubernetes;
    dep.kind = DependencyKind::ContainerImage;
    dep.source = Source::Docker;
    dep.scheme = Scheme::Docker;
    dep.current = "3.20".into();
    dep.resolved = Some("3.20".into());
    let p = eval
        .propose(&dep, &catalog(&["3.20.9", "3.21", "3.21.1", "20260101"]))
        .unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].new_value.as_deref(), Some("3.21"));
    assert_eq!(p[0].update_type, Update::Minor);
}

#[test]
fn cargo_noop_ranges_are_not_updates_and_both_breaking_tracks_survive() {
    let eval = Evaluator::new(&config("preserve-ranges"), Default::default()).unwrap();
    let mut dep = dependency("example");
    dep.manager = Manager::Cargo;
    dep.source = Source::Crates;
    dep.current = "0.2".into();
    dep.resolved = None;
    let p = eval
        .propose(&dep, &catalog(&["0.2.4", "0.3.1", "1.2.3"]))
        .unwrap();
    assert_eq!(p.len(), 2);
    assert!(p.iter().all(|p| p.update_type == Update::Major));
    assert!(p.iter().any(|p| p.new_value.as_deref() == Some("0.3")));
    assert!(p.iter().any(|p| p.new_value.as_deref() == Some("1.0")));
}

#[test]
fn satisfying_npm_range_upgrade_is_one_pin_even_with_an_older_lock() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let mut dep = dependency("plain");
    dep.current = "^1.0.0".into();
    dep.resolved = Some("1.0.0".into());
    let p = eval
        .propose(&dep, &catalog(&["1.0.1", "1.2.0", "2.0.0"]))
        .unwrap();
    let pins: Vec<_> = p.iter().filter(|p| p.update_type == Update::Pin).collect();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].new_value.as_deref(), Some("1.2.0"));
    assert!(
        p.iter()
            .all(|p| matches!(p.update_type.as_str(), "pin" | "major"))
    );
}

#[test]
fn numeric_mise_selectors_resolve_the_release_line_without_fake_zero_patches() {
    let mut dep = dependency("node");
    dep.manager = Manager::Mise;
    dep.kind = DependencyKind::Tool;
    dep.source = Source::Mise;
    dep.scheme = Scheme::Loose;
    dep.current = "24".into();
    dep.resolved = None;
    let versions = catalog(&["24.0.1", "24.6.2", "26.1.0"]);
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    assert_eq!(
        eval.resolved_current_version(&dep, &versions)
            .unwrap()
            .as_deref(),
        Some("24.6.2")
    );
    let p = Evaluator::new(&config("renovate-migration"), Default::default())
        .unwrap()
        .propose(&dep, &versions)
        .unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].new_version.as_deref(), Some("26.1.0"));
}

#[test]
fn runtime_support_intervals_are_observed_without_spurious_exact_pins() {
    let cfg = config("renovate-migration");
    let files = patchula_manager::Files::from([(
        "package.json".into(),
        r#"{"engines":{"node":">=22 <27"}}"#.into(),
    )]);
    let deps = patchula_manager::Scanner::new(&cfg)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    let dep = &deps[0];
    assert_eq!(dep.kind, DependencyKind::Toolchain);
    assert_eq!(dep.location.pointer, "/engines/node");
    let versions = catalog(&["22.1.0", "24.2.0", "26.3.0", "27.0.0"]);
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    assert_eq!(
        eval.resolved_current_version(dep, &versions)
            .unwrap()
            .as_deref(),
        Some("26.3.0")
    );
    assert!(
        Evaluator::new(&cfg, Default::default())
            .unwrap()
            .propose(dep, &versions)
            .unwrap()
            .is_empty()
    );
}
#[test]
fn pyproject_pins_move_poetry_ranges_keep_form_and_satisfied_ranges_wait() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("ruff");
    dep.manager = Manager::Pyproject;
    dep.kind = DependencyKind::Production;
    dep.source = Source::Pypi;
    dep.scheme = Scheme::Pep440;
    dep.current = "==0.6.0".into();
    dep.resolved = Some("0.6.0".into());
    let releases = catalog(&["0.6.0", "0.6.9", "0.7.1"]);
    let values: Vec<_> = eval
        .propose(&dep, &releases)
        .unwrap()
        .into_iter()
        .filter_map(|p| p.new_value)
        .collect();
    assert_eq!(values, ["==0.6.9", "==0.7.1"]);
    // A release inside an open range needs no manifest edit: with a lock it
    // moves the lock, without one there is nothing to change.
    dep.current = ">=0.6".into();
    let mut preserve = cfg.clone();
    preserve.defaults.versions = patchula_words::VersionPolicy::Preserve;
    let eval = Evaluator::new(&preserve, Default::default()).unwrap();
    let open = eval.propose(&dep, &releases).unwrap();
    assert_eq!(
        open.iter()
            .map(|p| (&p.new_value, p.new_version.as_deref()))
            .collect::<Vec<_>>(),
        [(&None, Some("0.7.1"))]
    );
    dep.resolved = None;
    assert!(eval.propose(&dep, &releases).unwrap().is_empty());
    dep.resolved = Some("0.6.0".into());
    dep.scheme = Scheme::Poetry;
    dep.current = "^0.6.0".into();
    let values: Vec<_> = eval
        .propose(&dep, &releases)
        .unwrap()
        .into_iter()
        .filter_map(|p| p.new_value)
        .collect();
    assert_eq!(values, ["^0.7.1"]);
}
#[test]
fn maven_variants_are_kept_and_ordered_by_maven_rules() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("com.google.guava:guava");
    dep.manager = Manager::Maven;
    dep.kind = DependencyKind::Production;
    dep.source = Source::Maven;
    dep.scheme = Scheme::Maven;
    dep.current = "33.4.8-android".into();
    dep.resolved = Some(dep.current.clone());
    let releases = catalog(&[
        "33.4.8-android",
        "33.4.8-jre",
        "33.7.2-android",
        "33.7.2-jre",
        "34.0.0-jre",
        "33.8.0-rc1-android",
    ]);
    let values: Vec<_> = eval
        .propose(&dep, &releases)
        .unwrap()
        .into_iter()
        .filter_map(|p| p.new_value)
        .collect();
    assert_eq!(values, ["33.7.2-android"]);
}
/// Without a lockfile, Composer and RubyGems ranges classify their updates from
/// the range's lowest version instead of failing.
#[test]
fn unlocked_composer_and_gem_ranges_classify_from_their_floor() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("symfony/console");
    dep.manager = Manager::Composer;
    dep.kind = DependencyKind::Production;
    dep.source = Source::Packagist;
    dep.scheme = Scheme::Composer;
    dep.resolved = None;
    for current in ["^6.4 || ^7.0", ">=6.4 <7.0", "^6.4"] {
        dep.current = current.into();
        let proposals = eval
            .propose(&dep, &catalog(&["6.4.0", "7.2.0", "8.0.1"]))
            .unwrap();
        assert!(
            proposals.iter().any(|p| p.update_type == Update::Major),
            "{current}: {proposals:?}"
        );
    }
    let mut gem = dependency("wdm");
    gem.manager = Manager::Bundler;
    gem.kind = DependencyKind::Production;
    gem.source = Source::Rubygems;
    gem.scheme = Scheme::Rubygems;
    gem.resolved = None;
    gem.current = ">= 0.1.0".into();
    assert!(
        !eval
            .propose(&gem, &catalog(&["0.1.0", "0.2.0"]))
            .unwrap()
            .is_empty()
    );
}

/// Reference data, such as a CA root bundle, skips the release-age wait and
/// merges once checks pass through the schema's built-in rule, while the same
/// release of an ordinary package still waits.
#[test]
fn reference_data_is_fast_tracked_by_the_built_in_rule() {
    let eval = Evaluator::new(&config("defaults"), Default::default()).unwrap();
    let mut versions = catalog(&["2026.10.20"]);
    versions.versions[0].published_at =
        patchula_datasource::Published::parse("2026-10-22T11:00:00Z");
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-22T12:00:00Z")
        .unwrap()
        .to_utc();
    let mut certifi = dependency("certifi");
    certifi.manager = Manager::Pyproject;
    certifi.file = "pyproject.toml".into();
    certifi.source = Source::Pypi;
    certifi.scheme = Scheme::Pep440;
    certifi.current = "2025.1.31".into();
    certifi.resolved = Some("2025.1.31".into());
    assert_eq!(
        certifi.kinds(),
        [DependencyKind::Production, DependencyKind::ReferenceData]
    );
    let result = eval.evaluate_at(&certifi, &versions, now).unwrap();
    assert!(result.held_back.is_empty());
    assert_eq!(result.updates.len(), 1);
    let update = &result.updates[0];
    assert_eq!(update.new_version.as_deref(), Some("2026.10.20"));
    let policy = update.policy.as_ref().unwrap();
    assert!(policy.merge);
    assert_eq!(policy.wait_hours, 0);
    assert!(policy.windows.is_empty());
    assert!(
        update.group.as_deref().is_none_or(str::is_empty),
        "{update:?}"
    );

    let mut requests = certifi.clone();
    requests.name = "requests".into();
    requests.package = "requests".into();
    assert_eq!(requests.kinds(), [DependencyKind::Production]);
    let result = eval.evaluate_at(&requests, &versions, now).unwrap();
    assert!(result.updates.is_empty());
    assert_eq!(result.held_back.len(), 1);
}

/// Versions as `mise ls-remote --json --prerelease` lists prettier: the
/// prereleases are in the catalog and the policy decides who is offered one.
fn prettier_tool(current: &str) -> Dependency {
    let mut dep = dependency("npm:prettier");
    dep.manager = Manager::Mise;
    dep.source = Source::Mise;
    dep.scheme = Scheme::Loose;
    dep.kind = DependencyKind::Tool;
    dep.current = current.into();
    dep.resolved = Some(current.into());
    dep
}
const PRETTIER: &[&str] = &[
    "2.8.8",
    "3.0.0-alpha.0",
    "3.0.0-alpha.1",
    "3.0.0-alpha.10",
    "3.0.0-alpha.11",
    "3.0.0-beta.1",
    "3.0.0",
];

#[test]
fn a_mise_release_can_wait_or_be_proposed_from_the_same_listing() {
    let dep = prettier_tool("3.0.0");
    let mut versions = catalog(&["3.0.1"]);
    versions.versions[0].published_at =
        patchula_datasource::Published::parse("2026-10-15T11:00:00Z");
    let now = instant("2026-10-15T12:00:00Z");
    let evaluate = |cfg: &patchula_config::Config| {
        Evaluator::new(cfg, Default::default())
            .unwrap()
            .evaluate_at(&dep, &versions, now)
            .unwrap()
    };
    let held = evaluate(&config("defaults"));
    assert!(held.updates.is_empty());
    assert_eq!(held.held_back[0].eligible_at, "2026-10-16T11:00:00Z");

    let path = "/repo/patchula.pkl";
    let rule = r#"amends "PatchulaConfig.pkl"
        rules {
          new Rule {
            select { packages { "npm:prettier" } }
            apply { waitHours = 0 }
          }
        }"#;
    let cfg = patchula_config::load_files(path, [(path.into(), rule.into())].into()).unwrap();
    let immediate = evaluate(&cfg);
    assert!(immediate.held_back.is_empty());
    assert_eq!(immediate.updates[0].new_version.as_deref(), Some("3.0.1"));
}

#[test]
fn a_stable_mise_pin_is_not_offered_a_prerelease_from_the_listing() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let proposals = eval
        .propose(
            &prettier_tool("2.8.8"),
            &catalog(&PRETTIER[..PRETTIER.len() - 1]),
        )
        .unwrap();
    assert!(proposals.is_empty(), "{proposals:?}");
    let proposals = eval
        .propose(&prettier_tool("2.8.8"), &catalog(PRETTIER))
        .unwrap();
    assert!(!proposals.is_empty());
    assert!(
        proposals
            .iter()
            .all(|p| p.new_version.as_deref() == Some("3.0.0")),
        "{proposals:?}"
    );
}

#[test]
fn a_prerelease_mise_pin_is_offered_a_newer_prerelease() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let proposals = eval
        .propose(
            &prettier_tool("3.0.0-alpha.1"),
            &catalog(&PRETTIER[..PRETTIER.len() - 1]),
        )
        .unwrap();
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    assert_eq!(proposals[0].new_version.as_deref(), Some("3.0.0-beta.1"));
}

#[test]
fn gitlab_refs_update_to_the_exact_tag_name() {
    let cfg = config("benchmark-public");
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("grp/proj");
    dep.manager = Manager::GitlabciInclude;
    dep.package = "gitlab.com/grp/proj".into();
    dep.kind = DependencyKind::ReusableWorkflow;
    dep.source = Source::ForgeTags;
    dep.scheme = Scheme::Loose;
    dep.current = "1.0".into();
    dep.resolved = Some("1.0".into());
    let proposals = eval
        .propose(&dep, &catalog(&["1.0", "1.1", "v2.0"]))
        .unwrap();
    let mut values: Vec<_> = proposals
        .iter()
        .map(|p| (p.update_type.as_str(), p.new_value.as_deref()))
        .collect();
    values.sort();
    assert_eq!(values, [("major", Some("v2.0")), ("minor", Some("1.1"))]);
}
#[test]
fn pre_commit_revs_update_to_the_exact_tag_name() {
    let cfg = config("benchmark-public");
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("org/hooks");
    dep.manager = Manager::PreCommit;
    dep.file = ".pre-commit-config.yaml".into();
    dep.kind = DependencyKind::Tool;
    dep.source = Source::GithubTags;
    dep.scheme = Scheme::Loose;
    dep.current = "v1.0".into();
    dep.resolved = Some("v1.0".into());
    let proposals = eval
        .propose(&dep, &catalog(&["v1.0", "v1.1", "2.0"]))
        .unwrap();
    let mut values: Vec<_> = proposals
        .iter()
        .map(|p| (p.update_type.as_str(), p.new_value.as_deref()))
        .collect();
    values.sort();
    assert_eq!(values, [("major", Some("2.0")), ("minor", Some("v1.1"))]);
}

/// A flake input's only update is the new revision its reference resolves to,
/// held back until that commit is as old as the release-age wait.
#[test]
fn flake_inputs_get_digest_updates_after_the_release_age_wait() {
    let mut cfg = config("benchmark-public");
    cfg.defaults.wait_hours = 24;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("nixpkgs");
    dep.manager = Manager::Nix;
    dep.kind = DependencyKind::FlakeInput;
    dep.source = Source::Nix;
    dep.scheme = Scheme::Loose;
    dep.package = "https://github.com/NixOS/nixpkgs".into();
    dep.current = "github:NixOS/nixpkgs/nixos-unstable".into();
    dep.resolved = None;
    dep.digest = Some("1".repeat(40));
    assert!(eval.needs_lookup(&dep));
    let resolved = |digest: String| Catalog {
        versions: vec![Version {
            version: digest.clone(),
            published_at: patchula_datasource::Published::parse("2026-10-20T00:00:00Z"),
            digest: Some(digest.into()),
            deprecated: false,
            yanked: false,
            prerelease: false,
            unchecked: false,
            pending: false,
        }],
        dist_tags: Default::default(),
        ..Default::default()
    };
    let moved = resolved("2".repeat(40));
    let early = eval
        .evaluate_at(&dep, &moved, "2026-10-20T12:00:00Z".parse().unwrap())
        .unwrap();
    assert!(early.updates.is_empty());
    assert_eq!(early.held_back[0].update_type, Update::Digest);
    assert_eq!(early.held_back[0].eligible_at, "2026-10-21T00:00:00Z");
    let later = eval
        .evaluate_at(&dep, &moved, "2026-10-22T00:00:00Z".parse().unwrap())
        .unwrap();
    let [update] = later.updates.as_slice() else {
        panic!("one update expected: {:?}", later.updates);
    };
    assert_eq!(update.update_type, Update::Digest);
    assert_eq!(update.new_digest.as_deref(), Some("2".repeat(40).as_str()));
    assert_eq!(update.new_value, None);
    assert!(update.release_age.is_some());
    let unchanged = eval
        .evaluate_at(
            &dep,
            &resolved("1".repeat(40)),
            "2026-10-22T00:00:00Z".parse().unwrap(),
        )
        .unwrap();
    assert!(unchanged.updates.is_empty() && unchanged.held_back.is_empty());
}

#[test]
fn apm_short_tags_are_fixed_tags_not_floating_aliases() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let mut dep = dependency("example/package");
    dep.manager = Manager::Apm;
    dep.file = "apm.yml".into();
    dep.source = Source::GithubTags;
    dep.scheme = Scheme::Loose;
    dep.current = "v1.0".into();
    dep.resolved = Some("v1.0".into());
    let versions = catalog(&["v1.0", "v1.0.1", "v1.1"]);
    assert!(
        eval.resolved_current_version(&dep, &versions)
            .unwrap()
            .is_none()
    );
    let proposals = eval.propose(&dep, &versions).unwrap();
    let patch = proposals
        .iter()
        .find(|p| p.update_type == Update::Patch)
        .unwrap();
    assert_eq!(patch.new_value.as_deref(), Some("v1.0.1"));
    let minor = proposals
        .iter()
        .find(|p| p.update_type == Update::Minor)
        .unwrap();
    assert_eq!(minor.new_value.as_deref(), Some("v1.1"));
}

/// A Pkl package URI names one exact version: under `widen`, which would
/// write a range for a plain declaration, every update still writes the
/// release's version alone.
#[test]
fn pkl_package_updates_write_an_exact_version_under_widen() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    cfg.defaults.versions = VersionPolicy::Widen;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("pkg.pkl-lang.org/pkl-pantry/pkl.toml");
    dep.manager = Manager::Pkl;
    dep.file = "config.pkl".into();
    dep.form = EditForm::Scalar(Syntax::InnerToken);
    dep.source = Source::Pkl;
    dep.current = "2.9.0".into();
    dep.resolved = Some("2.9.0".into());
    let updates = eval
        .evaluate_at(
            &dep,
            &catalog(&["2.9.0", "2.9.1", "2.13.0", "3.0.0"]),
            "2026-10-22T00:00:00Z".parse().unwrap(),
        )
        .unwrap()
        .updates;
    assert!(!updates.is_empty());
    for update in &updates {
        assert_eq!(update.new_value, update.new_version, "{update:?}");
    }
}

fn image(digest: &str) -> Dependency {
    Dependency {
        manager: Manager::Dockerfile,
        kind: DependencyKind::ContainerImage,
        file: "Dockerfile".into(),
        name: "ghcr.io/acme/app".into(),
        package: "ghcr.io/acme/app".into(),
        current: "1.0".into(),
        resolved: None,
        digest: Some(digest.into()),
        source: Source::Docker,
        scheme: Scheme::Loose,
        form: EditForm::Image {
            syntax: Syntax::Bare,
            digest: patchula_manager::DigestField::Reference,
            comment: false,
        },
        ..dependency("unused")
    }
}

#[test]
fn an_image_rebuild_is_secured_only_as_security_apply_allows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("patchula.pkl");
    let secured = |overrides: &str, tag: Option<&str>| {
        std::fs::write(
            &path,
            format!("amends \"PatchulaConfig.pkl\"\nsecurity {{ apply {{ {overrides} }} }}\n"),
        )
        .unwrap();
        let eval =
            Evaluator::new(&patchula_config::load(&path).unwrap(), Default::default()).unwrap();
        let dep = image(&format!("sha256:{}", "a".repeat(64)));
        let mut update = eval
            .digest_proposal(&dep, &format!("sha256:{}", "b".repeat(64)))
            .unwrap()
            .unwrap();
        if let Some(tag) = tag {
            update.update_type = Update::Minor;
            update.new_version = Some(tag.into());
        }
        let applied = eval.secure(&dep, &mut update).unwrap();
        // A refused rebuild keeps the policy it had.
        assert_eq!(
            update.policy.as_ref().unwrap().wait_hours == 0,
            applied && overrides.contains("waitHours")
        );
        // A fixed rebuild ships as a fix, like a package fix.
        assert_eq!(
            update.policy.as_ref().unwrap().commit_prefix,
            if applied {
                "fix(deps):"
            } else {
                "chore(deps):"
            }
        );
        applied
    };
    assert!(secured("waitHours = 0", None));
    assert!(!secured("waitHours = 0; active = false", None));
    assert!(!secured("waitHours = 0; digest = false", None));
    // `permitted` filters the tag a rebuild moves to, not a same-tag rebuild.
    assert!(secured(
        "waitHours = 0; permitted = \"regex:^1\\\\.\"",
        None
    ));
    assert!(secured(
        "waitHours = 0; permitted = \"regex:^1\\\\.\"",
        Some("1.5.0")
    ));
    assert!(!secured(
        "waitHours = 0; permitted = \"regex:^1\\\\.\"",
        Some("3.0.0")
    ));
    // A `semver:` filter needs range support; loose image tags reject it as a
    // policy error rather than silently never matching.
    std::fs::write(
        &path,
        "amends \"PatchulaConfig.pkl\"\nsecurity { apply { permitted = \"semver:<2\" } }\n",
    )
    .unwrap();
    let eval = Evaluator::new(&patchula_config::load(&path).unwrap(), Default::default()).unwrap();
    let dep = image(&format!("sha256:{}", "a".repeat(64)));
    let mut update = eval
        .digest_proposal(&dep, &format!("sha256:{}", "b".repeat(64)))
        .unwrap()
        .unwrap();
    update.update_type = Update::Minor;
    update.new_version = Some("1.5.0".into());
    assert!(eval.secure(&dep, &mut update).is_err());
}

/// Cargo, pyproject, Bundler and Composer keep one version per package in a
/// lockfile, so under `preserve` a release the declaration already allows moves
/// that lock and leaves the manifest as it is.
#[test]
fn in_range_releases_are_lock_only_updates_when_a_lockfile_holds_the_version() {
    let mut cfg = config("preserve-ranges");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    for (manager, source, scheme, current, locked, newer) in [
        (
            Manager::Cargo,
            Source::Crates,
            Scheme::Semver,
            "1",
            "1.39.0",
            "1.40.0",
        ),
        (
            Manager::Pyproject,
            Source::Pypi,
            Scheme::Pep440,
            ">=2.28",
            "2.28.0",
            "2.32.3",
        ),
        (
            Manager::Pyproject,
            Source::Pypi,
            Scheme::Poetry,
            "^2.28",
            "2.28.0",
            "2.32.3",
        ),
        (
            Manager::Bundler,
            Source::Rubygems,
            Scheme::Rubygems,
            "~> 7.1",
            "7.1.2",
            "7.2.0",
        ),
        (
            Manager::Composer,
            Source::Packagist,
            Scheme::Composer,
            "^3.0",
            "3.0.0",
            "3.2.0",
        ),
    ] {
        let mut dep = dependency("example");
        dep.manager = manager;
        dep.source = source;
        dep.scheme = scheme;
        dep.current = current.into();
        dep.resolved = Some(locked.into());
        let releases = catalog(&[locked, newer]);
        let proposals = eval.propose(&dep, &releases).unwrap();
        assert_eq!(proposals.len(), 1, "{manager:?}: {proposals:?}");
        assert_eq!(proposals[0].new_value, None, "{manager:?}");
        assert_eq!(proposals[0].new_version.as_deref(), Some(newer));
        assert_eq!(proposals[0].update_type, Update::Lockfile, "{manager:?}");
        // The locked version is the baseline, not the range's floor: a lock
        // already at the newest release has nothing to move to.
        dep.resolved = Some(newer.into());
        assert!(eval.propose(&dep, &releases).unwrap().is_empty());
        // Without a committed lockfile there is nothing to change.
        dep.resolved = None;
        assert!(eval.propose(&dep, &releases).unwrap().is_empty());
    }
}

#[test]
fn lock_only_updates_keep_the_wait_the_permitted_filter_and_exact_policy() {
    let mut cfg = config("preserve-ranges");
    cfg.defaults.wait_hours = 24;
    // Without a PR of its own, the daily refresh waits for the release.
    let refreshed = cfg.clone();
    cfg.defaults.group = Some(String::new());
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("tokio");
    dep.manager = Manager::Cargo;
    dep.source = Source::Crates;
    dep.current = "1".into();
    dep.resolved = Some("1.39.0".into());
    let mut releases = catalog(&["1.39.0", "1.40.0", "1.41.0"]);
    for (release, date) in releases.versions.iter_mut().zip([
        "2026-09-01T00:00:00Z",
        "2026-10-01T00:00:00Z",
        "2026-10-15T00:00:00Z",
    ]) {
        release.published_at = patchula_datasource::Published::parse(date);
    }
    // 1.41.0 is still inside the wait, so the lock moves to 1.40.0.
    let result = eval
        .evaluate_at(&dep, &releases, instant("2026-10-15T12:00:00Z"))
        .unwrap();
    assert_eq!(result.updates.len(), 1);
    assert_eq!(result.updates[0].new_value, None);
    assert_eq!(result.updates[0].new_version.as_deref(), Some("1.40.0"));
    assert_eq!(result.held_back[0].version, "1.41.0");
    let result = Evaluator::new(&refreshed, Default::default())
        .unwrap()
        .evaluate_at(&dep, &releases, instant("2026-10-15T12:00:00Z"))
        .unwrap();
    assert_eq!(result.updates[0].new_version.as_deref(), Some("1.40.0"));
    assert!(result.held_back.is_empty(), "{:?}", result.held_back);
    // Nor is one whose date could not be read.
    let mut undated = releases.clone();
    undated.versions[2].published_at = None;
    undated.versions[2].unchecked = true;
    for (config, unread) in [(&refreshed, 0), (&cfg, 1)] {
        let result = Evaluator::new(config, Default::default())
            .unwrap()
            .evaluate_at(&dep, &undated, instant("2026-10-15T12:00:00Z"))
            .unwrap();
        assert_eq!(result.not_proposed.len(), unread);
    }
    // `permitted` filters a lock-only release like any other: 1.41.0 and 1.42.0
    // are neither proposed nor held back, and 1.40.0 stays.
    let mut filtered = cfg.clone();
    filtered.defaults.permitted = Some("semver:<1.41.0".parse().unwrap());
    let mut later = releases.clone();
    later.versions.push(patchula_datasource::Version {
        version: "1.42.0".into(),
        published_at: patchula_datasource::Published::parse("2026-10-15T11:00:00Z"),
        digest: None,
        deprecated: false,
        yanked: false,
        prerelease: false,
        unchecked: false,
        pending: false,
    });
    let result = Evaluator::new(&filtered, Default::default())
        .unwrap()
        .evaluate_at(&dep, &later, instant("2026-10-15T12:00:00Z"))
        .unwrap();
    assert_eq!(
        result
            .updates
            .iter()
            .map(|u| (u.new_value.as_deref(), u.new_version.as_deref()))
            .collect::<Vec<_>>(),
        [(None, Some("1.40.0"))]
    );
    assert!(result.held_back.is_empty(), "{:?}", result.held_back);
    // Exact policy still pins the declaration.
    cfg.defaults.versions = patchula_words::VersionPolicy::Exact;
    cfg.rules.retain(|rule| rule.apply.versions.is_none());
    let exact = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .evaluate_at(&dep, &releases, instant("2026-10-15T12:00:00Z"))
        .unwrap();
    assert_eq!(exact.updates[0].new_value.as_deref(), Some("=1.40.0"));
}

/// Out of range, `preserve` shifts the declaration as before.
#[test]
fn out_of_range_releases_still_shift_the_declaration_under_preserve() {
    let mut cfg = config("preserve-ranges");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("tokio");
    dep.manager = Manager::Cargo;
    dep.source = Source::Crates;
    dep.current = "1".into();
    dep.resolved = Some("1.39.0".into());
    let proposals = eval
        .propose(&dep, &catalog(&["1.39.0", "1.40.0", "2.1.0"]))
        .unwrap();
    let by_version = |v: &str| {
        proposals
            .iter()
            .find(|p| p.new_version.as_deref() == Some(v))
            .unwrap()
            .new_value
            .clone()
    };
    assert_eq!(by_version("1.40.0"), None);
    assert_eq!(by_version("2.1.0").as_deref(), Some("2"));
}

/// Rules name in-range releases as `lockfile` updates, not by the size of
/// their step, and turning those off leaves the other updates alone.
#[test]
fn rules_take_in_range_releases_as_lockfile_updates() {
    let mut dep = dependency("tokio");
    dep.manager = Manager::Cargo;
    dep.source = Source::Crates;
    dep.current = "1".into();
    dep.resolved = Some("1.39.0".into());
    let releases = catalog(&["1.39.0", "1.40.0", "2.1.0"]);
    let proposed = |updates: &str| {
        let path = "/repo/patchula.pkl";
        let config = patchula_config::load_files(
            path,
            std::collections::BTreeMap::from([(
                path.into(),
                format!("amends \"PatchulaConfig.pkl\"\ndefaults {{ waitHours = 0 }}\nrules {{ new Rule {{ select {{ updates {{ \"{updates}\" }} }}; apply {{ active = false }} }} }}\n"),
            )]),
        )
        .unwrap();
        Evaluator::new(&config, Default::default())
            .unwrap()
            .propose(&dep, &releases)
            .unwrap()
            .into_iter()
            .map(|p| p.update_type)
            .collect::<Vec<_>>()
    };
    assert_eq!(proposed("minor"), [Update::Lockfile, Update::Major]);
    assert_eq!(proposed("lockfile"), [Update::Major]);
}

/// The schema's second built-in rule makes ecosystems whose lockfiles record
/// the installed versions preserve their ranges.
#[test]
fn managers_with_a_lockfile_preserve_by_default() {
    let eval = Evaluator::new(&config("defaults"), Default::default()).unwrap();
    for (manager, source, scheme, current, locked, newer, versions) in [
        (
            Manager::Cargo,
            Source::Crates,
            Scheme::Semver,
            "1",
            "1.39.0",
            "1.40.0",
            "preserve",
        ),
        (
            Manager::Pyproject,
            Source::Pypi,
            Scheme::Pep440,
            ">=2",
            "2.0.0",
            "2.1.0",
            "preserve",
        ),
        (
            Manager::Bundler,
            Source::Rubygems,
            Scheme::Rubygems,
            "~> 7.1",
            "7.1.0",
            "7.2.0",
            "preserve",
        ),
        (
            Manager::Composer,
            Source::Packagist,
            Scheme::Composer,
            "^3.0",
            "3.0.0",
            "3.1.0",
            "preserve",
        ),
        (
            Manager::Npm,
            Source::Npm,
            Scheme::Semver,
            "^2.0.0",
            "2.0.0",
            "2.1.0",
            "preserve",
        ),
    ] {
        let mut dep = dependency("example");
        dep.manager = manager;
        dep.source = source;
        dep.scheme = scheme;
        dep.current = current.into();
        dep.resolved = Some(locked.into());
        let mut releases = catalog(&[locked, newer]);
        releases.versions[1].published_at =
            patchula_datasource::Published::parse("2020-01-01T00:00:00Z");
        let proposals = eval.propose(&dep, &releases).unwrap();
        assert_eq!(proposals.len(), 1, "{manager:?}");
        assert_eq!(
            proposals[0]
                .policy
                .as_ref()
                .unwrap()
                .versions
                .map(VersionPolicy::as_str),
            Some(versions),
            "{manager:?}"
        );
    }
}

/// The lookup worked; the declaration is what cannot be rewritten. That is a
/// release to report, not an error that drops the dependency's other updates.
#[test]
fn constraints_that_cannot_be_rewritten_are_reported_not_failed() {
    let mut cfg = config("preserve-ranges");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    for (manager, source, scheme, current, locked) in [
        (
            Manager::Bundler,
            Source::Rubygems,
            Scheme::Rubygems,
            ">= 1.2, < 2",
            "1.5.0",
        ),
        (
            Manager::Composer,
            Source::Packagist,
            Scheme::Composer,
            "^1 | ^2",
            "2.5.0",
        ),
    ] {
        let mut dep = dependency("example");
        dep.manager = manager;
        dep.source = source;
        dep.scheme = scheme;
        dep.current = current.into();
        dep.resolved = Some(locked.into());
        let now = instant("2026-02-01T00:00:00Z");
        let result = eval
            .evaluate_at(&dep, &catalog(&[locked, "1.6.0", "3.0.0"]), now)
            .unwrap_or_else(|e| panic!("{manager:?}: {e}"));
        assert_eq!(
            result
                .not_proposed
                .iter()
                .map(|n| n.version.as_str())
                .collect::<Vec<_>>(),
            ["3.0.0"],
            "{manager:?}"
        );
        assert!(result.not_proposed[0].reason.contains(current));
        // The in-range release is still an update.
        assert!(
            result
                .updates
                .iter()
                .all(|u| u.new_version.as_deref() != Some("3.0.0")),
            "{manager:?}"
        );
    }
}

/// When the newest release of a track needs a rewrite the Count will not guess,
/// the older release of the same track that the declaration allows is still
/// proposed, and only the newest is reported.
#[test]
fn an_unrewritable_newest_release_does_not_hide_an_older_one_the_range_allows() {
    let mut cfg = config("preserve-ranges");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("example");
    dep.manager = Manager::Composer;
    dep.source = Source::Packagist;
    dep.scheme = Scheme::Composer;
    dep.current = ">=1.4.0 <1.4.5".into();
    dep.resolved = Some("1.4.0".into());
    let result = eval
        .evaluate_at(
            &dep,
            &catalog(&["1.4.0", "1.4.3", "1.4.4", "1.4.5"]),
            instant("2026-02-01T00:00:00Z"),
        )
        .unwrap();
    assert_eq!(
        result
            .updates
            .iter()
            .map(|u| (u.new_value.as_deref(), u.new_version.as_deref()))
            .collect::<Vec<_>>(),
        [(None, Some("1.4.4"))]
    );
    assert_eq!(
        result
            .not_proposed
            .iter()
            .map(|n| n.version.as_str())
            .collect::<Vec<_>>(),
        ["1.4.5"]
    );
}

/// A Maven or NuGet interval has no resolved version, so it starts at its first
/// bound: `widen` extends its upper bound, `preserve` reports the release it
/// cannot reach, and a release the interval already allows is not an update.
#[test]
fn bracketed_intervals_start_at_their_first_bound_and_widen() {
    let mut cfg = config("preserve-ranges");
    cfg.defaults.wait_hours = 0;
    let now = instant("2026-02-01T00:00:00Z");
    for (manager, source, scheme, current, versions, widened) in [
        (
            Manager::Maven,
            Source::Maven,
            Scheme::Maven,
            "[1.0,2.0)",
            ["1.0", "1.5", "3.1"],
            "[1.0,3.1]",
        ),
        (
            Manager::Maven,
            Source::Maven,
            Scheme::Maven,
            "(,2.0)",
            ["1.0", "1.5", "3.1"],
            "(,3.1]",
        ),
        (
            Manager::Nuget,
            Source::Nuget,
            Scheme::Nuget,
            "[1.0.0,2.0.0)",
            ["1.0.0", "1.5.0", "3.1.0"],
            "[1.0.0,3.1.0]",
        ),
    ] {
        let mut dep = dependency("example");
        dep.manager = manager;
        dep.source = source;
        dep.scheme = scheme;
        dep.current = current.into();
        dep.resolved = None;
        let releases = catalog(&versions);
        cfg.defaults.versions = patchula_words::VersionPolicy::Widen;
        let widen = Evaluator::new(&cfg, Default::default())
            .unwrap()
            .evaluate_at(&dep, &releases, now)
            .unwrap_or_else(|e| panic!("{current}: {e}"));
        assert_eq!(
            widen
                .updates
                .iter()
                .map(|u| (u.new_value.as_deref(), u.new_version.as_deref()))
                .collect::<Vec<_>>(),
            [(Some(widened), Some(versions[2]))],
            "{current}"
        );
        cfg.defaults.versions = patchula_words::VersionPolicy::Preserve;
        let preserve = Evaluator::new(&cfg, Default::default())
            .unwrap()
            .evaluate_at(&dep, &releases, now)
            .unwrap();
        assert!(
            preserve.updates.is_empty(),
            "{current}: {:?}",
            preserve.updates
        );
        assert_eq!(
            preserve
                .not_proposed
                .iter()
                .map(|n| n.version.as_str())
                .collect::<Vec<_>>(),
            [versions[2]],
            "{current}"
        );
    }
}

#[test]
fn floating_latest_skips_yanked_unnormalizable_and_unparsable_releases() {
    let mut cfg = config("benchmark-public");
    cfg.rules.clear();
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("lib");
    dep.kind = DependencyKind::Tool;
    dep.current = "latest".into();
    dep.resolved = None;
    dep.extract = Some("^v(?P<version>.+)$".into());
    let mut cat = catalog(&["v9.9.9", "other", "vnotsemver", "v2.0.0"]);
    cat.versions[0].yanked = true;
    let result = eval.evaluate_at(&dep, &cat, instant("2026-10-12T00:00:00Z"));
    let evaluation = result.unwrap();
    assert_eq!(evaluation.updates.len(), 1);
    assert_eq!(evaluation.updates[0].update_type, Update::Pin);
    assert_eq!(evaluation.updates[0].new_version.as_deref(), Some("2.0.0"));
}

#[test]
fn a_permitted_filter_skips_tag_candidates_it_rejects() {
    let eval = Evaluator::new(&config("nightly-pins"), Default::default()).unwrap();
    let mut dep = dependency("pingdotgg/t3code");
    dep.current = "nightly".into();
    dep.resolved = Some("nightly".into());
    let mut cat = catalog(&["3.0.0-alpha.1", "2.9.0-nightly.3"]);
    cat.dist_tags
        .insert("nightly".into(), "3.0.0-nightly.7".into());
    let evaluation = eval
        .evaluate_at(&dep, &cat, instant("2026-10-12T00:00:00Z"))
        .unwrap();
    assert_eq!(evaluation.updates.len(), 1);
    assert_eq!(evaluation.updates[0].update_type, Update::Pin);
    assert_eq!(
        evaluation.updates[0].new_version.as_deref(),
        Some("2.9.0-nightly.3")
    );
}

#[test]
fn mise_tool_versions_resolve_through_the_extract_pattern() {
    let eval = Evaluator::new(&config("benchmark-public"), Default::default()).unwrap();
    let mut dep = dependency("lib");
    dep.manager = Manager::Mise;
    dep.resolved = Some("1.0.0".into());
    dep.extract = Some("^v(?P<version>.+)$".into());
    let cat = catalog(&["v1.0.0", "v1.2.0", "junk"]);
    assert_eq!(
        eval.resolved_tool_version(&dep, &cat).unwrap().as_deref(),
        Some("1.0.0")
    );
    dep.resolved = Some("bogus".into());
    assert!(eval.resolved_tool_version(&dep, &cat).unwrap().is_none());
}

#[test]
fn a_tagged_action_with_a_short_tag_resolves_through_its_commit_digest() {
    let eval = Evaluator::new(&config("benchmark-public"), Default::default()).unwrap();
    let mut dep = dependency("actions/checkout");
    dep.manager = Manager::GithubActions;
    dep.source = Source::GithubTags;
    dep.current = "v1".into();
    dep.resolved = None;
    dep.digest = None;
    let version = |v: &str, digest: &str| Version {
        version: v.into(),
        published_at: None,
        digest: Some(digest.into()),
        deprecated: false,
        yanked: false,
        prerelease: false,
        unchecked: false,
        pending: false,
    };
    let cat = Catalog {
        versions: vec![
            version("v1", "d1"),
            version("v1.2.3", "d1"),
            version("v1.9.9", "other"),
        ],
        dist_tags: Default::default(),
        ..Default::default()
    };
    assert_eq!(
        eval.resolved_current_version(&dep, &cat)
            .unwrap()
            .as_deref(),
        Some("v1.2.3")
    );
}

/// A crates.io dependency of the Cargo manager carrying the committed
/// publish-age cooldown extraction marked it with.
fn cooled(hours: u32) -> Dependency {
    let mut dep = dependency("crate-a");
    dep.manager = Manager::Cargo;
    dep.file = "Cargo.toml".into();
    dep.source = Source::Crates;
    dep.cooldown = Some(patchula_manager::Cooldown {
        hours,
        value: "14 days".into(),
        file: ".cargo/config.toml".into(),
    });
    dep
}
fn dated(catalog: &mut Catalog, dates: &[&str]) {
    for (version, date) in catalog.versions.iter_mut().zip(dates) {
        version.published_at = patchula_datasource::Published::parse(date);
    }
}

#[test]
fn a_committed_cargo_cooldown_is_a_floor_the_rules_wait_cannot_lower() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let now = instant("2026-10-15T12:00:00Z");
    let dep = cooled(336);
    let mut versions = catalog(&["1.0.0", "1.0.1", "1.1.0", "2.0.0"]);
    dated(
        &mut versions,
        &[
            "2026-09-01T12:00:00Z", // current
            "2026-09-30T12:00:00Z", // 15 days old: past the cooldown
            "2026-10-13T12:00:00Z", // 48h old: past the 24h rules' wait, inside 14 days
            "2026-10-10T12:00:00Z", // 5 days old: inside the cooldown
        ],
    );
    let result = eval.evaluate_at(&dep, &versions, now).unwrap();
    // Only the oldest is proposed, and its recorded policy names the
    // effective wait — the number the merge-time age check reads.
    assert_eq!(result.updates.len(), 1);
    let update = &result.updates[0];
    assert_eq!(update.new_version.as_deref(), Some("1.0.1"));
    assert_eq!(update.policy.as_ref().unwrap().wait_hours, 336);
    assert_eq!(update.cooldown, None);
    // The younger releases are held by the floor, each naming its source.
    assert_eq!(result.held_back.len(), 2);
    for held in &result.held_back {
        assert_eq!(
            held.cooldown,
            Some(patchula_report::Cooldown {
                hours: 336,
                file: ".cargo/config.toml".into(),
            }),
            "{held:?}"
        );
    }
    let minor = result
        .held_back
        .iter()
        .find(|h| h.update_type == Update::Minor)
        .unwrap();
    assert_eq!(minor.version, "1.1.0");
    assert_eq!(minor.eligible_at, "2026-10-27T12:00:00Z");
    let major = result
        .held_back
        .iter()
        .find(|h| h.update_type == Update::Major)
        .unwrap();
    assert_eq!(major.version, "2.0.0");
    assert_eq!(major.eligible_at, "2026-10-24T12:00:00Z");
    // A shared catalog stays fresh for the longest wait on it.
    assert_eq!(eval.catalog_wait_hours(&dep), Ok(336));
    // With no committed cooldown the same catalog answers as before.
    let plain = dependency("crate-a");
    assert_eq!(eval.catalog_wait_hours(&plain), Ok(24));
    let result = eval.evaluate_at(&plain, &versions, now).unwrap();
    assert_eq!(result.updates.len(), 3, "{:?}", result.updates);
}

#[test]
fn a_wait_of_zero_does_not_disable_a_committed_cargo_cooldown() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let now = instant("2026-10-15T12:00:00Z");
    let dep = cooled(336);
    let mut versions = catalog(&["1.0.0", "1.0.1"]);
    dated(
        &mut versions,
        &["2026-09-01T12:00:00Z", "2026-10-13T12:00:00Z"],
    );
    let result = eval.evaluate_at(&dep, &versions, now).unwrap();
    assert!(result.updates.is_empty());
    assert_eq!(
        result.held_back[0].cooldown,
        Some(patchula_report::Cooldown {
            hours: 336,
            file: ".cargo/config.toml".into(),
        })
    );
    assert_eq!(result.held_back[0].eligible_at, "2026-10-27T12:00:00Z");
}

#[test]
fn a_cooldown_shorter_than_the_wait_leaves_the_rules_hold_to_them() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let now = instant("2026-10-15T12:00:00Z");
    // A two-hour cooldown under the 24-hour wait holds nothing the rules
    // would not: the hold is the rules', not the cooldown's.
    let dep = cooled(2);
    let mut versions = catalog(&["1.0.0", "1.0.1"]);
    dated(
        &mut versions,
        &["2026-09-01T12:00:00Z", "2026-10-15T02:00:00Z"],
    );
    let result = eval.evaluate_at(&dep, &versions, now).unwrap();
    assert!(result.updates.is_empty());
    assert_eq!(result.held_back[0].cooldown, None);
    assert_eq!(result.held_back[0].eligible_at, "2026-10-16T02:00:00Z");
}

#[test]
fn the_dashboard_override_narrows_the_wait_to_the_cooldown_never_below() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let now = instant("2026-10-15T12:00:00Z");
    let dep = cooled(336);
    let mut versions = catalog(&["1.0.0", "1.1.0", "1.1.1"]);
    dated(
        &mut versions,
        &[
            "2026-09-01T12:00:00Z",
            "2026-10-13T12:00:00Z", // past the 24h wait, inside the cooldown
            "2026-10-10T12:00:00Z", // inside both
        ],
    );
    let overrides = std::collections::BTreeSet::from([("1.1.0".into(), "minor".into())]);
    let result = eval
        .evaluate_with_age_overrides(&dep, &versions, now, &overrides)
        .unwrap();
    // The ticked minor is still held — by the cooldown, which says so.
    assert!(result.updates.is_empty());
    let held = result
        .held_back
        .iter()
        .find(|h| h.update_type == Update::Minor)
        .unwrap();
    assert_eq!(
        held.cooldown,
        Some(patchula_report::Cooldown {
            hours: 336,
            file: ".cargo/config.toml".into(),
        })
    );
    // Past the floor, the same tick creates it: the rules' wait is all a
    // dashboard override waives.
    let mut versions = catalog(&["1.0.0", "1.1.0"]);
    dated(
        &mut versions,
        &["2026-09-01T12:00:00Z", "2026-10-01T12:00:00Z"],
    );
    let result = eval
        .evaluate_with_age_overrides(&dep, &versions, now, &overrides)
        .unwrap();
    assert_eq!(
        result.updates[0].new_version.as_deref(),
        Some("1.1.0"),
        "{:?}",
        result.held_back
    );
}

#[test]
fn an_undated_release_is_never_held_by_a_cargo_cooldown() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let dep = cooled(336);
    let versions = catalog(&["1.0.0", "1.0.1"]);
    let result = eval
        .evaluate_at(&dep, &versions, instant("2026-10-15T12:00:00Z"))
        .unwrap();
    assert_eq!(result.updates[0].new_version.as_deref(), Some("1.0.1"));
}

/// A rule whose `current` filter cannot be evaluated against `dep`: an
/// invalid Cargo requirement, checked because a git rev is not a version.
fn broken_current_rule() -> (Evaluator, Dependency) {
    let path = "/repo/patchula.pkl";
    let config = patchula_config::load_files(
        path,
        std::collections::BTreeMap::from([(
            path.into(),
            "amends \"PatchulaConfig.pkl\"\nrules = new Listing { new Rule { select { current = \"semver:>>1\" }; apply { waitHours = 72 } } }\n".into(),
        )]),
    )
    .unwrap();
    let mut dep = dependency("crate-a");
    dep.manager = Manager::Cargo;
    dep.file = "Cargo.toml".into();
    dep.source = Source::Crates;
    dep.current = "0123456789abcdef0123456789abcdef01234567".into();
    (Evaluator::new(&config, Default::default()).unwrap(), dep)
}

#[test]
fn a_rule_error_is_the_wait_error_never_a_wait_of_zero() {
    let (eval, dep) = broken_current_rule();
    assert!(eval.catalog_wait_hours(&dep).is_err());
    assert!(eval.lockfile_wait_hours([&dep]).is_err());
    assert!(eval.routine_wait_hours(&dep, Update::Minor).is_err());
    assert!(eval.security_wait_hours(&dep, Update::Minor).is_err());
    // With no dependency there is none to give.
    assert_eq!(eval.lockfile_wait_hours([]), Ok(None));
}

/// The versions `permitted` lets through for `dep` on `releases`, sorted,
/// with no release-age wait.
fn permitted_targets(dep: &Dependency, filter: &str, releases: &[&str]) -> Vec<String> {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    cfg.defaults.permitted = Some(filter.parse().unwrap());
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut targets: Vec<_> = eval
        .propose(dep, &catalog(releases))
        .unwrap()
        .into_iter()
        .filter_map(|p| p.new_version)
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

#[test]
fn an_explicit_filter_decides_which_prereleases_are_allowed() {
    let mut npm = dependency("lib");
    npm.current = "2.1.0".into();
    npm.resolved = Some("2.1.0".into());
    let releases = &["2.1.0", "2.2.0-rc.1", "3.0.0"];
    for filter in [
        r"regex:^2\.",
        r"regex:^2\..*",
        r"!regex:^3\.",
        "!semver:>=3",
        r"regex:-rc\.",
    ] {
        assert_eq!(
            permitted_targets(&npm, filter, releases),
            ["2.2.0-rc.1"],
            "{filter}"
        );
    }
    // npm's own range semantics still apply.
    assert!(permitted_targets(&npm, "semver:^2", releases).is_empty());
    assert_eq!(
        permitted_targets(&npm, "semver:>=2.2.0-rc.1", releases),
        ["2.2.0-rc.1", "3.0.0"]
    );

    let mut maven = dependency("org.example:lib");
    maven.manager = Manager::Maven;
    maven.source = Source::Maven;
    maven.scheme = Scheme::Maven;
    maven.current = "1.4".into();
    maven.resolved = Some("1.4".into());
    let releases = &["1.4", "1.5-beta1", "2.0"];
    assert_eq!(
        permitted_targets(&maven, "semver:[1,2)", releases),
        ["1.5-beta1"]
    );
    assert_eq!(
        permitted_targets(&maven, "semver:[1.5-beta1,2)", releases),
        ["1.5-beta1"]
    );
    assert_eq!(
        permitted_targets(&maven, "regex:-beta", releases),
        ["1.5-beta1"]
    );

    let mut pypi = dependency("lib");
    pypi.manager = Manager::Pyproject;
    pypi.source = Source::Pypi;
    pypi.scheme = Scheme::Pep440;
    pypi.current = "==2.1.0".into();
    pypi.resolved = Some("2.1.0".into());
    let releases = &["2.1.0", "2.2.0rc1", "3.0.0"];
    assert_eq!(
        permitted_targets(&pypi, "semver:<3", releases),
        ["2.2.0rc1"]
    );
    assert_eq!(
        permitted_targets(&pypi, "semver:>=2.2.0rc1,<3", releases),
        ["2.2.0rc1"]
    );
}

/// A release its source marks as a prerelease (mise passing on GitHub's
/// flag) is one, even when its version looks stable.
#[test]
fn a_release_the_source_marks_as_a_prerelease_is_held_like_one() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let mut releases = catalog(&["1.0.0", "2.0.0"]);
    releases.versions[1].prerelease = true;
    let proposals = eval.propose(&prettier_tool("1.0.0"), &releases).unwrap();
    assert!(proposals.is_empty(), "{proposals:?}");
    let mut cfg = config("renovate-migration");
    cfg.defaults.permitted = Some("regex:.*".parse().unwrap());
    cfg.rules.push(pin_mise());
    let filtered = Evaluator::new(&cfg, Default::default()).unwrap();
    for current in ["1.0.0", "latest"] {
        let proposals = filtered
            .propose(&prettier_tool(current), &releases)
            .unwrap();
        assert_eq!(proposals[0].new_version.as_deref(), Some("2.0.0"));
    }
    // From a flagged current release, a newer flagged one is offered.
    let mut releases = catalog(&["1.0.0", "2.0.0", "2.1.0"]);
    releases.versions[1].prerelease = true;
    releases.versions[2].prerelease = true;
    let proposals = eval.propose(&prettier_tool("2.0.0"), &releases).unwrap();
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    assert_eq!(proposals[0].new_version.as_deref(), Some("2.1.0"));
}

/// A release whose date the source could not be asked for waits instead of
/// counting as undated, and is reported; with no wait it is proposed.
#[test]
fn an_unchecked_release_waits_instead_of_skipping_the_release_age_wait() {
    let mut dep = dependency("lib");
    dep.current = "1.0.0".into();
    dep.resolved = Some("1.0.0".into());
    let mut releases = catalog(&["1.0.0", "1.0.1", "1.0.2"]);
    releases.versions[1].published_at =
        patchula_datasource::Published::parse("2026-01-01T00:00:00Z");
    releases.versions[2].unchecked = true;
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let evaluation = eval
        .evaluate_at(&dep, &releases, instant("2026-10-12T00:00:00Z"))
        .unwrap();
    let targets: Vec<_> = evaluation
        .updates
        .iter()
        .filter_map(|p| p.new_version.as_deref())
        .collect();
    assert_eq!(targets, ["1.0.1"]);
    assert_eq!(evaluation.not_proposed.len(), 1);
    assert_eq!(evaluation.not_proposed[0].version, "1.0.2");
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let evaluation = Evaluator::new(&cfg, Default::default())
        .unwrap()
        .evaluate_at(&dep, &releases, instant("2026-10-12T00:00:00Z"))
        .unwrap();
    assert!(
        evaluation
            .updates
            .iter()
            .any(|p| p.new_version.as_deref() == Some("1.0.2"))
    );
    assert!(evaluation.not_proposed.is_empty());
}

/// A catalog whose source dated only `Evaluator::candidates` — every other
/// version listed unchecked and undated — evaluates exactly as one with
/// every version dated: the same proposals, holds and unread releases,
/// under a release-age wait, for a patch on the current line, a new major,
/// prereleases asked for or not, a range's floor and a lockfile-resolved
/// current.
#[test]
fn candidate_scoped_dating_evaluates_like_a_fully_dated_catalog() {
    use patchula_datasource::Candidates;
    let now: chrono::DateTime<chrono::Utc> = "2026-11-24T00:00:00Z".parse().unwrap();
    let dated = |version: &str, published: &str| Version {
        version: version.into(),
        published_at: patchula_datasource::Published::parse(published),
        digest: None,
        deprecated: false,
        yanked: false,
        prerelease: false,
        unchecked: false,
        pending: false,
    };
    let go = |current: &str| {
        let mut dep = dependency("example.com/mod");
        dep.manager = Manager::Go;
        dep.source = Source::Go;
        dep.scheme = Scheme::Go;
        dep.current = current.into();
        dep.resolved = Some(current.into());
        dep
    };
    let go_releases = [
        ("v1.0.0", "2020-01-01T00:00:00Z"),
        ("v1.2.3", "2021-01-01T00:00:00Z"),
        // A patch on the current line, old enough.
        ("v1.2.4", "2026-01-01T00:00:00Z"),
        // A minor still inside the wait.
        ("v1.3.0", "2026-11-23T12:00:00Z"),
        ("v2.0.0-rc.1", "2026-06-01T00:00:00Z"),
        ("v2.0.0", "2026-07-01T00:00:00Z"),
    ];
    let mut maven = dependency("org.example:lib");
    maven.manager = Manager::Maven;
    maven.source = Source::Maven;
    maven.scheme = Scheme::Maven;
    maven.current = "[1.2,2.0)".into();
    maven.resolved = None;
    let maven_releases = [
        ("1.0", "2020-01-01T00:00:00Z"),
        ("1.2", "2021-01-01T00:00:00Z"),
        ("1.2.1", "2026-01-01T00:00:00Z"),
        ("1.5-beta1", "2026-02-01T00:00:00Z"),
        ("2.0", "2026-11-23T00:00:00Z"),
    ];
    let mut locked = go("v1.0.0");
    locked.resolved = Some("v1.2.3".into());
    type Releases<'a> = &'a [(&'a str, &'a str)];
    let cases: Vec<(Dependency, Releases, Option<&str>)> = vec![
        (go("v1.2.3"), &go_releases, None),
        (go("v1.2.3"), &go_releases, Some("regex:-rc")),
        (go("v2.0.0-rc.1"), &go_releases, None),
        (locked, &go_releases, None),
        (maven, &maven_releases, None),
    ];
    let mut decided = 0;
    for (dep, releases, permitted) in cases {
        let mut cfg = config("renovate-migration");
        cfg.defaults.wait_hours = 24;
        cfg.defaults.permitted = permitted.map(|filter| filter.parse().unwrap());
        let eval = Evaluator::new(&cfg, Default::default()).unwrap();
        let candidates = eval.candidates(&dep);
        assert!(!candidates.is_all(), "{} {}", dep.name, dep.current);
        let full = Catalog {
            versions: releases.iter().rev().map(|(v, at)| dated(v, at)).collect(),
            dist_tags: Default::default(),
            ..Default::default()
        };
        let mut scoped = full.clone();
        for version in &mut scoped.versions {
            if !candidates.describes(&version.version) {
                version.published_at = None;
                version.unchecked = true;
            }
        }
        let expected = eval
            .evaluate_with(&dep, &full, now, &Default::default(), None)
            .unwrap();
        let actual = eval
            .evaluate_with(&dep, &scoped, now, &Default::default(), None)
            .unwrap();
        let shown = |evaluation: &patchula_lookup::Evaluation| {
            format!(
                "{:?} {:?} {:?}",
                evaluation
                    .updates
                    .iter()
                    .map(|u| (
                        u.new_version.clone(),
                        u.release_age.clone().map(|a| a.published_at)
                    ))
                    .collect::<Vec<_>>(),
                evaluation.held_back,
                evaluation.not_proposed
            )
        };
        assert_eq!(
            shown(&actual),
            shown(&expected),
            "{} {}",
            dep.name,
            dep.current
        );
        decided += expected.updates.len() + expected.held_back.len();
    }
    assert!(decided > 0, "the cases propose or hold something");
    // A patch release on the baseline's line is a candidate; the baseline,
    // older releases and unrequested prereleases are not.
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let candidates = eval.candidates(&go("v1.2.3"));
    assert!(candidates.describes("v1.2.4") && candidates.describes("v2.0.0"));
    assert!(!candidates.describes("v1.2.3") && !candidates.describes("v1.0.0"));
    assert!(!candidates.describes("v2.0.0-rc.1"));
    // A current value that is no version describes every version, but no
    // name a version scheme cannot read.
    assert_eq!(eval.candidates(&go("latest")), Candidates::versions());
}

#[test]
fn flux_oci_repository_digest_proposals_follow_existing_digest_and_policy() {
    let old = format!("sha256:{}", "a".repeat(64));
    let new = format!("sha256:{}", "b".repeat(64));
    let mut cfg = config("defaults");
    let deps = patchula_manager::Scanner::new(&cfg)
        .unwrap()
        .extract(&patchula_manager::Files::from([
            (
                "apps/pinned.yaml".into(),
                format!(
                    "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: pinned\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.6.2\"\n    digest: \"{old}\"\n"
                )
                .into(),
            ),
            (
                "apps/unpinned.yaml".into(),
                "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: unpinned\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.6.2\"\n".into(),
            ),
        ]))
        .unwrap()
        .dependencies;
    let pinned = deps.iter().find(|d| d.name == "pinned").unwrap();
    let unpinned = deps.iter().find(|d| d.name == "unpinned").unwrap();
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let versions = catalog(&["6.6.2", "6.7.1"]);

    // Matching digest proposes no digest update; a rebuilt tag proposes Digest.
    assert!(eval.digest_proposal(pinned, &old).unwrap().is_none());
    let refresh = eval.digest_proposal(pinned, &new).unwrap().unwrap();
    assert_eq!(refresh.update_type, Update::Digest);
    assert_eq!(refresh.new_digest.as_deref(), Some(new.as_str()));

    // Tag-only OCIRepository proposes Pin when `imageDigests` is enabled.
    let pin = eval.digest_proposal(unpinned, &old).unwrap().unwrap();
    assert_eq!(pin.update_type, Update::Pin);
    assert_eq!(pin.new_digest.as_deref(), Some(old.as_str()));
    let bumps = eval.propose(unpinned, &versions).unwrap();
    assert_eq!(bumps.len(), 1, "{bumps:?}");
    assert_eq!(bumps[0].new_value.as_deref(), Some("6.7.1"));
    assert!(eval.needs_digest(unpinned, &bumps[0]));

    // Turning `imageDigests` off suppresses pinning and digest resolution.
    cfg.defaults.image_digests = false;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    assert!(eval.digest_proposal(unpinned, &old).unwrap().is_none());
    let bumps = eval.propose(unpinned, &versions).unwrap();
    assert_eq!(bumps.len(), 1, "{bumps:?}");
    assert_eq!(bumps[0].new_value.as_deref(), Some("6.7.1"));
    assert!(!eval.needs_digest(unpinned, &bumps[0]));
}

fn image_tag(current: &str) -> Dependency {
    let mut dep = dependency("ghcr.io/example/app");
    dep.manager = Manager::Compose;
    dep.file = "compose.yaml".into();
    dep.kind = DependencyKind::ContainerImage;
    dep.source = Source::Docker;
    dep.scheme = Scheme::Docker;
    dep.current = current.into();
    dep.resolved = Some(current.into());
    dep
}
/// Each proposal as `class version`, sorted.
fn image_targets(eval: &Evaluator, dep: &Dependency, tags: &Catalog) -> Vec<String> {
    let mut targets: Vec<_> = eval
        .propose(dep, tags)
        .unwrap()
        .into_iter()
        .map(|p| format!("{:?} {}", p.update_type, p.new_version.unwrap()))
        .collect();
    targets.sort();
    targets
}

/// A Docker tag's `-rc.N` is a prerelease: from one, the Count moves along
/// its own release line to the next prerelease and then the release; from a
/// stable tag, prerelease tags are skipped by default.
#[test]
fn docker_prerelease_tags_move_to_the_next_prerelease_then_the_release() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let rc = image_tag("0.12.0-rc.1");
    let early = catalog(&["0.11.1", "0.12.0-rc.1", "0.12.0-rc.2"]);
    assert_eq!(image_targets(&eval, &rc, &early), ["Patch 0.12.0-rc.2"]);
    // The release on the same line wins its class over every prerelease;
    // the next minor's prerelease is its own class.
    let released = catalog(&[
        "0.11.1",
        "0.12.0-rc.1",
        "0.12.0-rc.2",
        "0.12.0-rc.10",
        "0.12.0",
        "0.13.0-rc.1",
    ]);
    assert_eq!(
        image_targets(&eval, &rc, &released),
        ["Minor 0.13.0-rc.1", "Patch 0.12.0"]
    );
    // Without a filter, a stable tag stays on releases.
    let stable = image_tag("0.11.1");
    assert!(image_targets(&eval, &stable, &early).is_empty());
    assert_eq!(image_targets(&eval, &stable, &released), ["Minor 0.12.0"]);
    let filter = r"regex:^\d+\.\d+\.\d+(-rc\.\d+)?$";
    let candidates = &["0.11.1", "0.12.0-rc.1", "0.12.0-beta.2", "0.13.0-beta.1"];
    assert_eq!(
        permitted_targets(&stable, filter, candidates),
        ["0.12.0-rc.1"]
    );
    assert_eq!(
        permitted_targets(&stable, filter, &["0.12.0-rc.1", "0.12.0"]),
        ["0.12.0"]
    );
}

/// The release-age wait holds a new release back like any other; meanwhile
/// the newest prerelease old enough is proposed.
#[test]
fn a_docker_release_inside_the_wait_leaves_the_newest_old_prerelease() {
    let eval = Evaluator::new(&config("renovate-migration"), Default::default()).unwrap();
    let now = instant("2026-12-04T12:00:00Z");
    let mut tags = catalog(&["0.12.0-rc.1", "0.12.0-rc.2", "0.12.0"]);
    dated(
        &mut tags,
        &[
            "2026-11-20T12:00:00Z",
            "2026-11-30T12:00:00Z",
            "2026-12-04T06:00:00Z",
        ],
    );
    let result = eval
        .evaluate_at(&image_tag("0.12.0-rc.1"), &tags, now)
        .unwrap();
    let targets: Vec<_> = result
        .updates
        .iter()
        .filter_map(|u| u.new_version.as_deref())
        .collect();
    assert_eq!(targets, ["0.12.0-rc.2"]);
    assert!(result.held_back.iter().any(|h| h.version == "0.12.0"));
}

/// A variant stays the line a tag follows, with or without a prerelease
/// before it.
#[test]
fn docker_variants_are_kept_alongside_prerelease_tags() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let tags = catalog(&[
        "1.27-alpine",
        "1.28-rc.1-alpine",
        "1.28-rc.1",
        "1.28",
        "1.28-alpine",
        "1.29-bookworm",
        "1.30-rc.1-alpine",
    ]);
    assert_eq!(
        image_targets(&eval, &image_tag("1.27-alpine"), &tags),
        ["Minor 1.28-alpine"]
    );
    // From a prerelease with a variant, the release keeps the variant.
    let proposals = eval.propose(&image_tag("1.28-rc.1-alpine"), &tags).unwrap();
    let patch = proposals
        .iter()
        .find(|p| p.update_type == Update::Patch)
        .unwrap();
    assert_eq!(patch.new_version.as_deref(), Some("1.28-alpine"));
    assert_eq!(patch.new_value.as_deref(), Some("1.28-alpine"));
    assert!(
        proposals
            .iter()
            .all(|p| p.new_version.as_deref().unwrap().ends_with("-alpine")),
        "{proposals:?}"
    );
    // Without the variant, the bare release.
    assert_eq!(
        image_targets(&eval, &image_tag("1.28-rc.1"), &tags),
        ["Patch 1.28"]
    );
    for filter in ["regex:-alpine$", "regex:.*"] {
        assert_eq!(
            permitted_targets(
                &image_tag("1.27-alpine"),
                filter,
                &["1.27-alpine", "1.28-rc.1-alpine", "1.29-bookworm", "1.30"]
            ),
            ["1.28-rc.1-alpine"]
        );
    }
}

/// Workflow images are written at their declared precision, which counts
/// only release numbers: a prerelease or variant target is written whole,
/// so the tag matches the release whose digest is pinned.
#[test]
fn workflow_images_keep_prerelease_and_variant_tags_whole() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    cfg.defaults.permitted = Some("regex:-rc\\.".parse().unwrap());
    let workflow = "jobs:\n  a:\n    runs-on: ubuntu-latest\n    container:\n      image: ghcr.io/example/app:1.0\n    services:\n      db:\n        image: ghcr.io/example/db:3.13\n      cache:\n        image: ghcr.io/example/cache:1\n      web:\n        image: ghcr.io/example/web:1.0-alpine\n";
    let deps = patchula_manager::Scanner::new(&cfg)
        .unwrap()
        .extract(&patchula_manager::Files::from([(
            ".github/workflows/ci.yml".into(),
            workflow.into(),
        )]))
        .unwrap()
        .dependencies;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    for (current, tags, expected) in [
        ("1.0", &["1.0", "1.1-rc.1"][..], "1.1-rc.1"),
        ("3.13", &["3.13", "3.14-rc.1"][..], "3.14-rc.1"),
        ("1", &["1", "2-rc.1"][..], "2-rc.1"),
        (
            "1.0-alpine",
            &["1.0-alpine", "1.1-rc.1-alpine"][..],
            "1.1-rc.1-alpine",
        ),
    ] {
        let dep = deps
            .iter()
            .find(|d| d.current == current)
            .unwrap_or_else(|| panic!("{current}: {deps:?}"));
        assert_eq!(dep.manager, Manager::GithubActions);
        assert_eq!(dep.source, Source::Docker);
        let proposals = eval.propose(dep, &catalog(tags)).unwrap();
        assert_eq!(proposals.len(), 1, "{current}: {proposals:?}");
        assert_eq!(
            proposals[0].new_value.as_deref(),
            Some(expected),
            "{current}"
        );
        assert_eq!(
            proposals[0].new_version.as_deref(),
            Some(expected),
            "{current}"
        );
    }
}

/// A short action tag is shortened only to a release: a prerelease target
/// keeps its own name, since no `v5-rc.1` alias points at it.
#[test]
fn a_short_action_tag_moving_to_a_prerelease_writes_the_prerelease_tag() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    cfg.defaults.permitted = Some("regex:-rc\\.".parse().unwrap());
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let mut dep = dependency("example/action");
    dep.manager = Manager::GithubActions;
    dep.file = ".github/workflows/ci.yml".into();
    dep.kind = DependencyKind::Action;
    dep.source = Source::GithubTags;
    dep.scheme = Scheme::Loose;
    dep.current = "v4".into();
    dep.resolved = Some("v4".into());
    let proposals = eval
        .propose(&dep, &catalog(&["v4", "v4.1.0", "v5.0.0-rc.1"]))
        .unwrap();
    assert!(
        proposals
            .iter()
            .any(|p| p.new_value.as_deref() == Some("v5.0.0-rc.1")),
        "{proposals:?}"
    );
    assert!(
        proposals
            .iter()
            .all(|p| p.new_value.as_deref() != Some("v5")),
        "{proposals:?}"
    );
}

/// A hyphenated prerelease counter moves like a dotted one.
#[test]
fn a_hyphenated_docker_counter_moves_to_the_next_then_the_release() {
    let mut cfg = config("renovate-migration");
    cfg.defaults.wait_hours = 0;
    let eval = Evaluator::new(&cfg, Default::default()).unwrap();
    let beta = image_tag("1.0-beta-1");
    assert_eq!(
        image_targets(&eval, &beta, &catalog(&["1.0-beta-1", "1.0-beta-2"])),
        ["Patch 1.0-beta-2"]
    );
    assert_eq!(
        image_targets(
            &eval,
            &beta,
            &catalog(&["1.0-beta-1", "1.0-beta-2", "1.0", "1.0-alpine"])
        ),
        ["Patch 1.0"]
    );
}

/// A catalog its source sorted newest first is read only down to the
/// baseline, and the evaluation is the one reading every release gives:
/// the same proposals, holds, refusals and rejected releases.
#[test]
fn sorted_catalogs_stop_at_the_baseline_and_evaluate_as_a_full_read() {
    use patchula_versioning::Ecosystem;
    let now: chrono::DateTime<chrono::Utc> = "2026-11-01T00:00:00Z".parse().unwrap();
    let release = |text: &str, days: i64, yanked: bool, deprecated: bool| Version {
        published_at: patchula_datasource::Published::from_datetime(
            now - chrono::Duration::days(days),
        ),
        yanked,
        deprecated,
        ..Version::new(text.into())
    };
    let npm = [
        ("0.1.0", 900, true, false),
        ("0.9.0", 800, false, false),
        ("1.0.0", 700, false, false),
        ("1.1.0", 650, false, true),
        ("1.2.0", 600, false, false),
        ("1.2.3", 500, false, false),
        ("1.3.0-rc.1", 400, false, false),
        ("1.3.0", 390, false, false),
        ("1.4.0", 300, true, false),
        ("1.5.0", 200, false, true),
        ("2.0.0-beta.1", 100, false, false),
        ("2.0.0", 90, false, false),
        ("2.1.0", 1, false, false),
        ("3.0.0", 2, false, false),
        ("latest-build", 5, false, false),
    ];
    let maven = [
        ("1.0", 900, false, false),
        ("1.1", 800, false, false),
        ("1.1-jre", 800, false, false),
        ("2.0-rc1", 500, false, false),
        ("2.0", 400, false, false),
        ("2.1-android", 300, false, false),
        ("2.1", 300, false, false),
        ("2.2", 1, false, false),
        ("3.0-SNAPSHOT", 10, false, false),
        ("junk", 10, false, false),
    ];
    let pep440 = [
        ("0.9", 900, true, false),
        ("1.0", 800, false, false),
        ("1.0.post1", 700, false, false),
        ("1.1rc1", 600, false, false),
        ("1.1", 500, false, false),
        ("1.2", 400, true, false),
        ("2.0", 1, false, false),
    ];
    type Case<'a> = (
        Manager,
        Source,
        Scheme,
        Ecosystem,
        &'a [(&'a str, i64, bool, bool)],
        &'a [(&'a str, Option<&'a str>)],
    );
    let cases: [Case<'_>; 3] = [
        (
            Manager::Npm,
            Source::Npm,
            Scheme::Semver,
            Ecosystem::Npm,
            &npm,
            &[
                ("1.2.3", None),
                ("1.2.3", Some("1.2.3")),
                ("1.0.0", Some("1.2.3")),
                ("^1.2.0", Some("1.2.3")),
                ("^1.2.0", None),
                ("1.4.0", None),
                ("1.3.0-rc.1", None),
                ("0.0.1", None),
                ("3.0.0", None),
            ],
        ),
        (
            Manager::Maven,
            Source::Maven,
            Scheme::Maven,
            Ecosystem::Maven,
            &maven,
            &[
                ("1.1", None),
                ("1.1-jre", None),
                ("2.0-rc1", None),
                ("[1.0,2.0)", None),
                ("2.2", None),
            ],
        ),
        (
            Manager::Pyproject,
            Source::Pypi,
            Scheme::Pep440,
            Ecosystem::Pep440,
            &pep440,
            &[("==1.0", Some("1.0")), ("1.1rc1", None), (">=1.0", None)],
        ),
    ];
    for wait_hours in [0, 72] {
        let mut cfg = config("benchmark-public");
        cfg.defaults.wait_hours = wait_hours;
        let eval = Evaluator::new(&cfg, Default::default()).unwrap();
        for (manager, source, scheme, ecosystem, releases, currents) in cases {
            let mut sorted = Catalog {
                versions: releases
                    .iter()
                    .map(|(text, days, yanked, deprecated)| {
                        release(text, *days, *yanked, *deprecated)
                    })
                    .collect(),
                ..Default::default()
            };
            sorted.sort(ecosystem);
            assert_eq!(sorted.sorted.scheme(), Some(ecosystem));
            // The same releases in the same order, with nothing vouching
            // for it: every release is read.
            let unmarked = Catalog {
                versions: sorted.versions.clone(),
                ..Default::default()
            };
            for (current, resolved) in currents {
                let mut dep = dependency("lib");
                dep.manager = manager;
                dep.kind = DependencyKind::Production;
                dep.source = source;
                dep.scheme = scheme;
                dep.current = (*current).into();
                dep.resolved = resolved.map(Into::into);
                let read = |catalog: &Catalog| {
                    eval.evaluate_at(&dep, catalog, now).map(|evaluation| {
                        format!(
                            "{:?}",
                            (
                                evaluation.updates,
                                evaluation.held_back,
                                evaluation.not_proposed,
                                evaluation.resolved_current,
                                evaluation.lookup_evidence,
                            )
                        )
                    })
                };
                assert_eq!(
                    read(&sorted),
                    read(&unmarked),
                    "{ecosystem:?} {current} {resolved:?} wait {wait_hours}"
                );
            }
        }
    }
    // The pass does stop: a release no sorted catalog could hold after the
    // baseline goes unread, where a full read finds it.
    let eval = Evaluator::new(&config("benchmark-public"), Default::default()).unwrap();
    let mut dep = dependency("lib");
    dep.current = "1.2.3".into();
    dep.resolved = Some("1.2.3".into());
    let mut sorted = catalog(&["1.0.0", "1.2.3", "1.3.0"]);
    sorted.sort(Ecosystem::Npm);
    sorted.versions.push(Version::new("9.0.0".into()));
    let newest = |catalog: &Catalog| {
        eval.evaluate_at(&dep, catalog, now)
            .unwrap()
            .updates
            .iter()
            .any(|p| p.new_version.as_deref() == Some("9.0.0"))
    };
    assert!(!newest(&sorted));
    let unmarked = Catalog {
        versions: sorted.versions.clone(),
        ..Default::default()
    };
    assert!(newest(&unmarked));
}

/// The refresh of whole lockfiles reads no catalog, so its wait does not
/// decide how fresh one is kept.
#[test]
fn a_lockfile_wait_leaves_catalog_freshness_alone() {
    let path = "/repo/patchula.pkl";
    let config = patchula_config::load_files(
        path,
        std::collections::BTreeMap::from([(
            path.into(),
            "amends \"PatchulaConfig.pkl\"\nrules = new Listing { new Rule { select { updates { \"lockfile\" } }; apply { waitHours = 0 } } }\n".into(),
        )]),
    )
    .unwrap();
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    // It decides nothing for a dependency no lock records either.
    let mut dep = dependency("crate-a");
    dep.resolved = None;
    assert_eq!(eval.lockfile_wait_hours([&dep]), Ok(Some(0)));
    assert_eq!(eval.catalog_wait_hours(&dep), Ok(24));
}
