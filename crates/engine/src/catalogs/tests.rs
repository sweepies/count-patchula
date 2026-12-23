use super::*;
use crate::control_index::ControlIndex;
use patchula_http::{Exchange, Response};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize};

#[derive(Default)]
struct Registry {
    requests: AtomicUsize,
    phase: AtomicUsize,
    failed: AtomicBool,
}
impl Transport for Registry {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        Box::pin(async move {
            assert_eq!(request.url().host_str(), Some("registry.npmjs.org"));
            assert!(!request.headers().contains_key("authorization"));
            self.requests.fetch_add(1, Ordering::SeqCst);
            if self.failed.load(Ordering::SeqCst) {
                return Err(patchula_http::Error::Network);
            }
            let phase = self.phase.load(Ordering::SeqCst);
            let etag = format!("\"phase-{phase}\"");
            let conditional = request
                .headers()
                .get("if-none-match")
                .is_some_and(|value| value == etag.as_str());
            let newest = if phase == 0 { "2.0.0" } else { "3.0.0" };
            let body = json!({"dist-tags":{"latest":newest},"versions":{"1.0.0":{},newest:{}},"time":{"1.0.0":"2020-01-01T00:00:00Z",newest:"2026-10-14T13:00:00Z"}});
            Ok(Response {
                status: if conditional {
                    reqwest::StatusCode::NOT_MODIFIED
                } else {
                    reqwest::StatusCode::OK
                },
                headers: [
                    (reqwest::header::ETAG, etag.parse().unwrap()),
                    (
                        reqwest::header::CACHE_CONTROL,
                        "max-age=0, must-revalidate".parse().unwrap(),
                    ),
                ]
                .into_iter()
                .collect(),
                body: serde_json::to_vec(&body).unwrap().into(),
                stale: None,
            })
        })
    }
}
fn engine(cache: Cache, registry: Arc<Registry>, token: &str) -> Engine {
    Engine::with_transport(token, cache, 4, registry)
        .unwrap()
        .with_versions_host(false)
}
fn key(package: &str) -> LookupKey {
    (
        false,
        PackageId::public(Source::Npm, package),
        MiseAccess::Run,
    )
}
fn now() -> DateTime<Utc> {
    "2026-10-15T12:00:00Z".parse().unwrap()
}
async fn read(engine: &Engine, wait: u32, now: DateTime<Utc>, force: bool) -> (Catalogs, Evidence) {
    let key = key("fixture");
    engine
        .age_catalogs(
            BTreeSet::from([key.clone()]),
            &BTreeMap::from([(key.clone(), wait)]),
            &if force {
                BTreeSet::from([key])
            } else {
                BTreeSet::new()
            },
            &MiseVias::new(),
            &CatalogCandidates::new(),
            now,
            true,
        )
        .await
        .map(|aged| (aged.catalogs, aged.evidence))
        .unwrap()
}
async fn memory() -> Cache {
    Cache::open(":memory:", Default::default()).await.unwrap()
}

#[test]
fn cache_windows_are_clamped_zero_disables_and_expiry_is_strict() {
    assert_eq!(reuse_hours(0), None);
    assert_eq!(reuse_hours(1), Some(1));
    assert_eq!(reuse_hours(2), Some(1));
    assert_eq!(reuse_hours(24), Some(23));
    assert_eq!(reuse_hours(25), Some(24));
    assert_eq!(reuse_hours(u32::MAX), Some(24));
    assert!(eligible(1, 3_600_000, 1));
    assert!(!eligible(1, 3_600_001, 1));
    assert!(!eligible(1, 0, 24));
}

#[tokio::test]
async fn warm_catalogs_survive_reopen_and_expire_at_the_effective_wait_boundary() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cache.sqlite");
    let registry = Arc::new(Registry::default());
    for (hours, expected_reads, reused, version) in [
        (0, 1, false, "2.0.0"),
        (22, 1, true, "2.0.0"),
        (23, 2, false, "3.0.0"),
    ] {
        if hours != 0 {
            registry.phase.store(1, Ordering::SeqCst);
        }
        let cache = Cache::open(&path, Default::default()).await.unwrap();
        let engine = engine(cache, registry.clone(), "offline");
        let (catalogs, evidence) =
            read(&engine, 24, now() + chrono::Duration::hours(hours), false).await;
        assert_eq!(registry.requests.load(Ordering::SeqCst), expected_reads);
        assert_eq!(evidence[&key("fixture")].reused, reused);
        assert!(
            catalogs[&key("fixture")]
                .as_ref()
                .unwrap()
                .versions
                .iter()
                .any(|v| v.version == version)
        );
    }
}

#[tokio::test]
async fn zero_wait_and_forced_reads_keep_freshness_and_public_views_serve_every_credential() {
    let cache = memory().await;
    let registry = Arc::new(Registry::default());
    for (wait, force, token, reused) in [
        (24, false, "a", false),
        (24, false, "a", true),
        (0, false, "a", false),
        (24, true, "a", false),
        // Another credential, as another installation: the public package
        // was read with no credential, so its view serves it too.
        (24, false, "b", true),
    ] {
        let before = registry.requests.load(Ordering::SeqCst);
        let engine = engine(cache.clone(), registry.clone(), token);
        let (_, evidence) = read(&engine, wait, now(), force).await;
        assert_eq!(
            registry.requests.load(Ordering::SeqCst) - before,
            usize::from(!reused)
        );
        assert_eq!(evidence[&key("fixture")].reused, reused);
    }
}

/// Every source a scope test reads, answered on any host: npm packuments,
/// PyPI's JSON API, registry tag lists and anonymous pull tokens. Records
/// each request's URL and whether it carried an Authorization header.
#[derive(Default)]
struct Upstream {
    requests: std::sync::Mutex<Vec<(String, bool)>>,
}
impl Upstream {
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}
impl Transport for Upstream {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        Box::pin(async move {
            let url = request.url().clone();
            self.requests.lock().unwrap().push((
                url.to_string(),
                request.headers().contains_key("authorization"),
            ));
            let path = url.path();
            let body = if path.ends_with("/token") {
                json!({"token":"anonymous-pull","expires_in":300})
            } else if path.ends_with("/tags/list") {
                json!({"name":"image","tags":["1.0.0","2.0.0"]})
            } else if path.starts_with("/pypi/") {
                json!({"info":{},"releases":{"1.0.0":[{"upload_time_iso_8601":"2020-01-01T00:00:00Z","yanked":false}],"2.0.0":[{"upload_time_iso_8601":"2026-10-14T13:00:00Z","yanked":false}]}})
            } else {
                json!({"dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}},"time":{"1.0.0":"2020-01-01T00:00:00Z","2.0.0":"2026-10-14T13:00:00Z"}})
            };
            Ok(Response {
                status: reqwest::StatusCode::OK,
                headers: [(
                    reqwest::header::CONTENT_TYPE,
                    "application/json".parse().unwrap(),
                )]
                .into_iter()
                .collect(),
                body: serde_json::to_vec(&body).unwrap().into(),
                stale: None,
            })
        })
    }
}
/// An installation: its own credential scope and operator entries over the
/// shared cache.
fn installation(
    cache: &Cache,
    upstream: &Arc<Upstream>,
    token: &str,
    entries: Vec<patchula_http::Credential>,
) -> Engine {
    Engine::with_http_options(
        token,
        cache.clone(),
        4,
        upstream.clone(),
        patchula_http::Options {
            credentials: entries,
            ..Default::default()
        },
    )
    .unwrap()
    .with_versions_host(false)
}
/// Whether `engine` reused a stored view for `key`, and the requests its
/// read made, with whether each carried credentials.
async fn read_key(
    engine: &Engine,
    upstream: &Upstream,
    key: &LookupKey,
) -> (bool, Vec<(String, bool)>) {
    let before = upstream.count();
    let crate::catalogs::Aged {
        catalogs, evidence, ..
    } = engine
        .age_catalogs(
            BTreeSet::from([key.clone()]),
            &BTreeMap::from([(key.clone(), 24)]),
            &BTreeSet::new(),
            &MiseVias::new(),
            &CatalogCandidates::new(),
            now(),
            true,
        )
        .await
        .unwrap();
    assert!(
        catalogs[key].is_ok(),
        "{key:?}: {:?}",
        catalogs[key].as_ref().err()
    );
    let requests = upstream.requests.lock().unwrap()[before..].to_vec();
    (evidence[key].reused, requests)
}
fn bearer(prefix: &str) -> patchula_http::Credential {
    patchula_http::Credential::new(
        prefix,
        patchula_http::Auth::Bearer {
            token: "fixture-token".into(),
        },
    )
    .unwrap()
}

/// Two installations reading the same public package: the second makes no
/// request and reads the first's view. An installation whose operator entry
/// covers the package's registry (credentials, or an open mirror) never
/// reads the public view, and its own view, read through the entry, never
/// becomes public: per source, including a registry a custom extractor
/// attached.
#[tokio::test]
async fn public_views_are_shared_and_operator_entries_keep_their_own() {
    let docker = PackageId::public(Source::Docker, "library/nginx");
    let ghcr = PackageId::public(Source::Docker, "ghcr.io/acme/app");
    let custom = PackageId::new(
        Source::Npm,
        Some("https://npm.custom.dev/".into()),
        "widget",
    );
    let mirror = || {
        patchula_http::Credential::new("https://npm.mirror.dev/", patchula_http::Auth::Anonymous)
            .unwrap()
            .mirroring("https://registry.npmjs.org/")
            .unwrap()
    };
    type Entry = Box<dyn Fn() -> patchula_http::Credential>;
    let cases: Vec<(&str, PackageId, Entry)> = vec![
        (
            "npm credentials",
            PackageId::public(Source::Npm, "left-pad"),
            Box::new(|| bearer("https://registry.npmjs.org/")),
        ),
        (
            "npm mirror",
            PackageId::public(Source::Npm, "right-pad"),
            Box::new(mirror),
        ),
        (
            "pypi",
            PackageId::public(Source::Pypi, "requests"),
            Box::new(|| bearer("https://pypi.org/")),
        ),
        (
            "docker hub",
            docker,
            Box::new(|| bearer("https://registry-1.docker.io/")),
        ),
        ("ghcr", ghcr, Box::new(|| bearer("https://ghcr.io/"))),
        (
            "custom registry",
            custom,
            Box::new(|| bearer("https://npm.custom.dev/")),
        ),
    ];
    for (name, package, entry) in cases {
        let cache = memory().await;
        let upstream = Arc::new(Upstream::default());
        let key = (false, package, MiseAccess::Run);
        // The entry's installation reads first, through its entry.
        let entered = installation(&cache, &upstream, "entered", vec![entry()]);
        let (reused, requests) = read_key(&entered, &upstream, &key).await;
        assert!(!reused && !requests.is_empty(), "{name}");
        // Its view is not public: an installation without the entry reads
        // the package itself, anonymously.
        let first = installation(&cache, &upstream, "first", Vec::new());
        let (reused, requests) = read_key(&first, &upstream, &key).await;
        assert!(
            !reused,
            "{name}: an entry's view served another installation"
        );
        assert!(!requests.is_empty(), "{name}");
        // Only a registry's anonymous pull token is sent.
        let anonymous = matches!(key.1.source, Source::Docker);
        assert!(
            requests
                .iter()
                .all(|(_, authorized)| anonymous || !*authorized),
            "{name}: {requests:?}"
        );
        // The second installation reads the first's public view.
        let second = installation(&cache, &upstream, "second", Vec::new());
        let (reused, requests) = read_key(&second, &upstream, &key).await;
        assert!(reused && requests.is_empty(), "{name}: {requests:?}");
        // Another installation with the entry never reads the public view.
        // (The HTTP cache may answer it: its responses are keyed by the
        // entry too.)
        let other = installation(&cache, &upstream, "entered-too", vec![entry()]);
        let (reused, _) = read_key(&other, &upstream, &key).await;
        assert!(!reused, "{name}: read the public view");
    }
}

/// A view's operator entries key it: rotating or removing an entry misses
/// every scoped view read before, as the HTTP cache misses the responses
/// keyed by the old entry.
#[tokio::test]
async fn registry_entries_key_the_views_they_may_have_read() {
    let cache = memory().await;
    let upstream = Arc::new(Upstream::default());
    let key = key("fixture");
    let entry = |token: &str| {
        patchula_http::Credential::new(
            "https://registry.npmjs.org/",
            patchula_http::Auth::Bearer {
                token: token.into(),
            },
        )
        .unwrap()
    };
    for (token, reused) in [
        (Some("fixture-a"), false),
        (Some("fixture-a"), true),
        (Some("fixture-b"), false),
        (None, false),
        (None, true),
    ] {
        let engine = installation(
            &cache,
            &upstream,
            "offline",
            token.map(entry).into_iter().collect(),
        );
        let (seen, _) = read_key(&engine, &upstream, &key).await;
        assert_eq!(seen, reused, "{token:?}");
    }
}

/// GitHub releases and tags, the Pkl packages read from them, mise
/// listings, flake inputs and any key with a mise access stay scoped even
/// when no request carried a credential. A lookup whose prediction said
/// public but that sent a credential anyway, or asked for a URL an
/// operator entry covers, is stored scoped.
#[tokio::test]
async fn only_an_uncredentialed_lookup_of_a_public_source_is_stored_public() {
    let upstream = Arc::new(Upstream::default());
    let engine = installation(
        &memory().await,
        &upstream,
        "offline",
        vec![bearer("https://npm.acme.dev/")],
    );
    let public = |sent: &patchula_http::Sent, key: &LookupKey| {
        let engine = &engine;
        let (sent, key) = (sent.clone(), key.clone());
        async move {
            matches!(
                engine.view_scope(&key, &sent).await,
                Some(CatalogScope::Public { .. })
            )
        }
    };
    let clean = patchula_http::Sent {
        credentials: false,
        urls: BTreeSet::from(["https://registry.npmjs.org/fixture".into()]),
    };
    assert!(public(&clean, &key("fixture")).await);
    for source in [
        Source::GithubReleases,
        Source::GithubTags,
        Source::Pkl,
        Source::Mise,
        Source::Nix,
    ] {
        let key = (
            false,
            PackageId::public(source, "acme/tool"),
            MiseAccess::Run,
        );
        assert!(!public(&clean, &key).await, "{source:?}");
    }
    for access in [
        MiseAccess::Public,
        MiseAccess::Repository("acme/app".into()),
    ] {
        let key = (false, PackageId::public(Source::Npm, "fixture"), access);
        assert!(!public(&clean, &key).await);
    }
    let credentialed = patchula_http::Sent {
        credentials: true,
        ..clean.clone()
    };
    assert!(!public(&credentialed, &key("fixture")).await);
    let covered = patchula_http::Sent {
        credentials: false,
        urls: BTreeSet::from(["https://npm.acme.dev/fixture".into()]),
    };
    assert!(!public(&covered, &key("fixture")).await);
}

fn config() -> Config {
    patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\n".into(),
        )]),
    )
    .unwrap()
}
fn dependencies(config: &Config) -> Vec<Dependency> {
    Scanner::new(config)
        .unwrap()
        .extract(&BTreeMap::from([(
            "package.json".into(),
            r#"{"dependencies":{"fixture":"1.0.0","other":"1.0.0"}}"#.into(),
        )]))
        .unwrap()
        .dependencies
}

#[tokio::test]
async fn cached_held_back_versions_become_eligible_without_a_catalog_request() {
    let cache = memory().await;
    let registry = Arc::new(Registry::default());
    let config = config();
    let dep = dependencies(&config).remove(0);
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    let first = engine(cache.clone(), registry.clone(), "offline");
    let (catalogs, evidence) = read(&first, 24, now(), false).await;
    let catalog = catalogs[&key("fixture")].as_ref().unwrap();
    let held = eval.evaluate_at(&dep, catalog, now()).unwrap();
    assert_eq!(held.held_back[0].version, "2.0.0");
    assert_eq!(
        evidence[&key("fixture")].fetched_at,
        "2026-10-15T12:00:00.000Z"
    );
    let second = engine(cache, registry.clone(), "offline");
    let (catalogs, evidence) = read(&second, 24, now() + chrono::Duration::hours(2), false).await;
    let eligible = eval
        .evaluate_at(
            &dep,
            catalogs[&key("fixture")].as_ref().unwrap(),
            now() + chrono::Duration::hours(2),
        )
        .unwrap();
    assert!(eligible.held_back.is_empty());
    assert!(
        eligible
            .updates
            .iter()
            .any(|update| update.new_version.as_deref() == Some("2.0.0"))
    );
    assert!(evidence[&key("fixture")].reused);
    assert_eq!(
        evidence[&key("fixture")].fetched_at,
        "2026-10-15T12:00:00.000Z"
    );
    assert_eq!(registry.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn checkbox_controls_refresh_only_the_selected_dependency_and_failures_do_not_become_views() {
    let cache = memory().await;
    let registry = Arc::new(Registry::default());
    let engine = engine(cache, registry.clone(), "offline");
    let config = config();
    let dependencies = dependencies(&config);
    let first = patchula_update::identity::extracted_key(&dependencies[0]);
    let mapping = ControlIndex {
        branches: BTreeMap::from([(
            "patchula/fixture-2.x".into(),
            BTreeSet::from([first.clone()]),
        )]),
        targets: BTreeMap::from([("target".into(), BTreeSet::from([first.clone()]))]),
    };
    engine
        .cache
        .set_state(&engine.credential_scope("demo/app"), &mapping)
        .await
        .unwrap();
    for mode in [
        "retry",
        "pr",
        "changed-pr",
        "dashboard",
        "recreate",
        "repository",
        "unknown",
    ] {
        let mut controls = patchula_update::dashboard::Controls::default();
        match mode {
            "retry" => {
                controls
                    .retry
                    .insert(patchula_update::identity::extracted_retry_key(
                        &dependencies[0],
                    ));
            }
            "pr" | "changed-pr" => {
                controls.branches.insert("patchula/fixture-2.x".into());
            }
            "dashboard" => {
                controls.create.insert("target".into());
            }
            "recreate" => {
                controls.recreate.insert("target".into());
            }
            "repository" => controls.recheck = true,
            _ => {
                controls.branches.insert("unknown".into());
            }
        }
        let mut current = dependencies.clone();
        if mode == "changed-pr" {
            current[0].current = "1.1.0".into();
        }
        let work = Work {
            dependencies: current.into_iter().map(Dep::new).collect(),
            controls,
            ..Work::empty(
                crate::repo_report("demo/app", Status::Complete, None),
                Some(config.clone()),
            )
        };
        let retried = engine.retried(&work).await.unwrap();
        assert!(retried[0]);
        assert_eq!(
            retried.iter().filter(|retried| **retried).count(),
            if matches!(mode, "repository" | "unknown" | "changed-pr") {
                2
            } else {
                1
            }
        );
    }
    read(&engine, 24, now(), false).await;
    registry.failed.store(true, Ordering::SeqCst);
    let (failed, _) = read(&engine, 24, now(), true).await;
    assert!(failed[&key("fixture")].is_err());
    let (cached, evidence) = read(&engine, 24, now(), false).await;
    assert!(cached[&key("fixture")].is_ok());
    assert!(evidence[&key("fixture")].reused);
}

/// A plan that fails keeps the saved plan-derived controls — saving an
/// empty set would un-retry every box the next run reads them for — and
/// still saves this run's held-back targets.
#[tokio::test]
async fn a_failed_plan_keeps_the_saved_controls() {
    let cache = memory().await;
    let engine = engine(cache, Arc::new(Registry::default()), "offline");
    let config = config();
    let dependencies = dependencies(&config);
    let first = patchula_update::identity::extracted_key(&dependencies[0]);
    let saved = ControlIndex {
        branches: BTreeMap::from([(
            "patchula/fixture-2.x".into(),
            BTreeSet::from([first.clone()]),
        )]),
        targets: BTreeMap::new(),
    };
    engine
        .cache
        .set_state(&engine.credential_scope("demo/app"), &saved)
        .await
        .unwrap();
    // An update with no extraction commit: planning it fails.
    let mut report = crate::repo_report("demo/app", Status::Complete, None);
    report.package_files = serde_json::from_value(json!([{"path":"package.json","dependencies":[{
        "manager":"npm","name":"fixture","package":"fixture",
        "current":{"value":"1.0.0","version":"1.0.0","digest":null},
        "updates":[{"newValue":"2.0.0","newVersion":"2.0.0","newDigest":null,
            "updateType":"major","group":null}],
        "metadata":{"source":"npm","kinds":[],"locations":[],"stale":{},"heldBack":[{
            "version":"3.0.0","updateType":"major","publishedAt":"2026-10-15T00:00:00Z",
            "eligibleAt":"2026-10-16T00:00:00Z"}]}
    }]}]))
    .unwrap();
    let report_dep = report.package_files[0].dependencies[0].clone();
    let work = Work {
        dependencies: dependencies.into_iter().map(Dep::new).collect(),
        evaluator: Some(Evaluator::new(&config, Default::default()).unwrap()),
        ..Work::empty(report, Some(config))
    };
    assert!(
        patchula_update::plan(
            &work.report,
            &patchula_update::Planning::new(
                work.config.as_ref().unwrap(),
                &work
                    .dependencies
                    .iter()
                    .map(|dep| &dep.dependency)
                    .collect::<Vec<_>>(),
                &work.snapshot
            )
            .unwrap(),
            false,
            None,
            now(),
        )
        .is_err()
    );
    engine.save_lookup_controls(&work).await.unwrap();
    let kept = engine
        .cache
        .state::<ControlIndex>(&engine.credential_scope("demo/app"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.branches, saved.branches);
    let held = patchula_update::identity::held_target(
        &patchula_update::identity::dependency_key("package.json", &report_dep),
        "3.0.0",
        "major",
    );
    assert!(kept.targets.contains_key(&held), "{:?}", kept.targets);
}

#[test]
fn effective_rules_include_zero_age_exceptions() {
    let config = patchula_config::load_files("/repo/patchula.pkl",BTreeMap::from([("/repo/patchula.pkl".into(),"amends \"PatchulaConfig.pkl\"\ndefaults { waitHours = 72 }\nrules = new Listing { new Rule { select { packages = new Listing { \"fixture\" }; updates = new Listing { \"minor\" } }; apply { waitHours = 0 } } }\n".into())])).unwrap();
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    for dep in dependencies(&config) {
        assert_eq!(
            eval.catalog_wait_hours(&dep),
            Ok(if dep.name == "fixture" { 0 } else { 72 })
        );
    }
}

/// A rule the evaluator cannot apply to a dependency reuses no catalog for
/// it, and its evaluation reports the rule error as the lookup failure.
#[tokio::test]
async fn a_rule_error_reuses_no_catalog_and_the_evaluation_reports_it() {
    let engine = engine(memory().await, Arc::new(Registry::default()), "offline");
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\ndefaults { waitHours = 72 }\nrules = new Listing { new Rule { select { current = \"semver:>>1\" }; apply { waitHours = 72 } } }\n".into(),
        )]),
    )
    .unwrap();
    let dep = Scanner::new(&config)
        .unwrap()
        .extract(&BTreeMap::from([(
            "Cargo.toml".into(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1.39.0\"\n"
                .into(),
        )]))
        .unwrap()
        .dependencies
        .remove(0);
    let eval = Evaluator::new(&config, Default::default()).unwrap();
    assert!(eval.catalog_wait_hours(&dep).is_err());
    let work = Work {
        evaluator: Some(eval),
        ..Work::empty(
            crate::repo_report("demo/app", Status::Complete, None),
            Some(config.clone()),
        )
    };
    let needs = engine.needs(&work, &dep, false);
    assert!(needs.versions);
    assert_eq!(reuse_hours(needs.wait_hours), None);
    let catalog = Catalog {
        versions: Vec::new(),
        dist_tags: Default::default(),
        ..Default::default()
    };
    let Err(error) = work
        .evaluator
        .as_ref()
        .unwrap()
        .evaluate_at(&dep, &catalog, now())
    else {
        panic!("the rule error is the evaluation's error");
    };
    assert!(error.contains(">>1"), "{error}");
}

/// Installation credentials whose repository ids a test can move.
#[derive(Default)]
struct Installation(std::sync::Mutex<BTreeMap<String, u64>>);
impl patchula_github::Credentials for Installation {
    fn scope(&self) -> &str {
        "installation"
    }
    fn token(&self) -> patchula_github::Token<'_> {
        Box::pin(async { Ok("installation-token".to_owned()) })
    }
    fn mints_scoped_tokens(&self) -> bool {
        true
    }
    fn scoped_token(
        &self,
        repository: &str,
        _: patchula_github::Permissions,
    ) -> Option<patchula_github::Token<'_>> {
        let token = format!("scoped-{repository}");
        Some(Box::pin(async move { Ok(token) }))
    }
    fn repository_id(&self, repository: &str) -> Option<patchula_github::RepositoryId<'_>> {
        let mut ids = self.0.lock().unwrap();
        let next = 100 + ids.len() as u64;
        let id = *ids.entry(repository.into()).or_insert(next);
        Some(Box::pin(async move { Ok(id) }))
    }
}

/// One package's views under `Run`, `Public` and a repository's own access
/// are separate entries: none is reused for another, each is reused for
/// itself, and a repository's view is not reused for a new repository
/// under its old name.
#[tokio::test]
async fn views_are_kept_per_access_and_a_repository_view_by_its_id() {
    let credentials = Arc::new(Installation::default());
    let engine = Engine::from_settings(
        &patchula_config::settings::Settings::default(),
        Vec::new(),
        Auth::Credentials(credentials.clone()),
        4,
        patchula_words::Recheck::NextRun,
        memory().await,
        Arc::new(Registry::default()),
    )
    .await
    .unwrap();
    let at = |access: MiseAccess| (false, PackageId::public(Source::Npm, "fixture"), access);
    let keys = [
        at(MiseAccess::Run),
        at(MiseAccess::Public),
        at(MiseAccess::Repository("acme/app".into())),
        at(MiseAccess::Repository("acme/api".into())),
    ];
    let read = |key: LookupKey| {
        let engine = &engine;
        async move {
            let crate::catalogs::Aged {
                catalogs, evidence, ..
            } = engine
                .age_catalogs(
                    BTreeSet::from([key.clone()]),
                    &BTreeMap::from([(key.clone(), 24)]),
                    &BTreeSet::new(),
                    &MiseVias::new(),
                    &CatalogCandidates::new(),
                    now(),
                    true,
                )
                .await
                .unwrap();
            assert!(catalogs[&key].is_ok());
            evidence[&key].reused
        }
    };
    for key in &keys {
        assert!(!read(key.clone()).await, "{key:?} reused another's view");
    }
    for key in &keys {
        assert!(read(key.clone()).await, "{key:?} not reused");
    }
    credentials.0.lock().unwrap().insert("acme/app".into(), 2);
    assert!(!read(keys[2].clone()).await);
    assert!(read(keys[3].clone()).await);
}

/// The second fetch pass computes its vias from the work as it stands, so
/// a lockfile package promoted after the first pass is looked up for the
/// repository that asked for it.
#[test]
fn vias_follow_promoted_dependencies() {
    let mise = |package: &str, access: MiseAccess| {
        let dependency = Dependency {
            package: package.into(),
            ..patchula_manager::testing::dependency(
                patchula_words::Manager::Mise,
                DependencyKind::Tool,
                Source::Mise,
            )
        };
        let key = (false, dependency.id(), access);
        Dep {
            dependency,
            needs: Needs {
                catalog_key: Some(key),
                ..Needs::default()
            },
            evaluation: Evaluation::default(),
            via: Vec::new(),
            sboms_fixed: false,
        }
    };
    let mut work = vec![
        Work {
            private: Some(true),
            ..Work::empty(repo_report("acme/app", Status::Complete, None), None)
        },
        Work {
            private: Some(false),
            ..Work::empty(repo_report("acme/site", Status::Complete, None), None)
        },
    ];
    work[1].dependencies.push(mise("jq", MiseAccess::Public));
    work[1].dependencies.push(mise("node", MiseAccess::Run));
    let first = crate::lookup::mise_vias(&work);
    assert_eq!(first.len(), 1);
    // Promoted after the first pass: acme/app now asks for jq too, and for
    // a tool of its own.
    work[0].dependencies.push(mise("jq", MiseAccess::Public));
    work[0].dependencies.push(mise(
        "go:example.com/tool",
        MiseAccess::Repository("acme/app".into()),
    ));
    let second = crate::lookup::mise_vias(&work);
    let names: Vec<_> = second.values().map(|via| via.name.as_str()).collect();
    assert_eq!(names, ["acme/app", "acme/app"]);
    assert_eq!(second.len(), 2);
}

/// A public key's token is minted for a repository whose own entry asked
/// for exactly that tool and options: options are part of the package, so
/// one repository's options never send another repository's token to the
/// host they name.
#[test]
fn a_public_listing_with_options_is_fetched_for_a_repository_that_wrote_them() {
    let mise = |package: &str| {
        let dependency = Dependency {
            package: package.into(),
            ..patchula_manager::testing::dependency(
                patchula_words::Manager::Mise,
                DependencyKind::Tool,
                Source::Mise,
            )
        };
        let key = (false, dependency.id(), MiseAccess::Public);
        Dep {
            dependency,
            needs: Needs {
                catalog_key: Some(key),
                ..Needs::default()
            },
            evaluation: Evaluation::default(),
            via: Vec::new(),
            sboms_fixed: false,
        }
    };
    const PLAIN: &str = "github:acme/tool";
    const ELSEWHERE: &str = r#"github:acme/tool[api_url="https://ghe.example/api/v3"]"#;
    let repo = |name: &str| Work {
        private: Some(false),
        ..Work::empty(repo_report(name, Status::Complete, None), None)
    };
    let mut work = vec![repo("acme/first"), repo("evil/second")];
    work[0].dependencies.push(mise(PLAIN));
    work[1].dependencies.push(mise(ELSEWHERE));
    work[1].dependencies.push(mise(PLAIN));
    let vias = crate::lookup::mise_vias(&work);
    let via = |package: &str| {
        let key = (
            false,
            patchula_config::PackageId::public(Source::Mise, package),
            MiseAccess::Public,
        );
        vias[&key].name.clone()
    };
    assert_eq!(vias.len(), 2);
    assert_eq!(via(PLAIN), "acme/first");
    // Only evil/second wrote these options, so only its token can go there.
    assert_eq!(via(ELSEWHERE), "evil/second");
}

/// A view stored for narrower candidates is not reused by a lookup that
/// needs more of its catalog described, since the rest are listed
/// unchecked; a view stored for wider candidates serves it.
#[tokio::test]
async fn a_view_serves_only_lookups_its_candidates_cover() {
    use patchula_datasource::Candidates;
    let registry = Arc::new(Registry::default());
    let engine = engine(memory().await, registry.clone(), "offline");
    let key = key("fixture");
    let after =
        |floor: &str| Candidates::after(patchula_words::Scheme::Semver, Source::Npm, floor, false);
    for (candidates, reused) in [
        (after("1.5.0"), false),
        (after("1.5.0"), true),
        (after("1.0.0"), false),
        (after("1.5.0"), true),
        (Candidates::all(), false),
        (after("0.1.0"), true),
    ] {
        let before = registry.requests.load(Ordering::SeqCst);
        let crate::catalogs::Aged { evidence, .. } = engine
            .age_catalogs(
                BTreeSet::from([key.clone()]),
                &BTreeMap::from([(key.clone(), 24)]),
                &BTreeSet::new(),
                &MiseVias::new(),
                &CatalogCandidates::from([(key.clone(), candidates)]),
                now(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(evidence[&key].reused, reused);
        assert_eq!(
            registry.requests.load(Ordering::SeqCst) - before,
            usize::from(!reused)
        );
    }
}

/// A catalog read for a floor drops the releases below it, both in the run
/// and in the view it stores; a lookup with a lower floor is not covered by
/// that view, so it reads the catalog whole again.
#[tokio::test]
async fn a_view_keeps_only_releases_its_candidates_read() {
    use patchula_datasource::Candidates;
    let registry = Arc::new(Registry::default());
    let engine = engine(memory().await, registry.clone(), "offline");
    let key = key("fixture");
    let after =
        |floor: &str| Candidates::after(patchula_words::Scheme::Semver, Source::Npm, floor, false);
    let versions = |catalog: &Catalog| -> Vec<String> {
        catalog.versions.iter().map(|v| v.version.clone()).collect()
    };
    for (candidates, kept) in [
        (after("1.5.0"), vec!["2.0.0"]),
        (after("1.5.0"), vec!["2.0.0"]),
        (after("1.0.0"), vec!["2.0.0", "1.0.0"]),
    ] {
        let crate::catalogs::Aged { catalogs, .. } = engine
            .age_catalogs(
                BTreeSet::from([key.clone()]),
                &BTreeMap::from([(key.clone(), 24)]),
                &BTreeSet::new(),
                &MiseVias::new(),
                &CatalogCandidates::from([(key.clone(), candidates)]),
                now(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(versions(catalogs[&key].as_ref().unwrap()), kept);
        let view = engine.stored_view(&key).await.unwrap().unwrap();
        assert_eq!(versions(&view.catalog), kept);
    }
    assert_eq!(registry.requests.load(Ordering::SeqCst), 2);
}

/// Forge tag catalogs run in their own fan-out; registry keys don't.
#[test]
fn forge_tag_catalogs_are_chained() {
    let key = |source, name: &str| (false, PackageId::public(source, name), MiseAccess::Run);
    assert!(chained(&key(Source::GithubTags, "actions/checkout")));
    assert!(chained(&key(Source::GithubReleases, "cli/cli")));
    assert!(chained(&key(Source::ForgeTags, "codeberg.org/o/r")));
    assert!(!chained(&key(Source::Npm, "a")));
    assert!(!chained(&key(Source::Crates, "serde")));
}

/// A saved view round-trips through the cache as postcard: every field of
/// every release, the dist-tags and each kind of candidates come back as
/// written. A row written under another version, or bytes that are not one
/// postcard `Saved` (a JSON row, another shape), are a miss.
#[tokio::test]
async fn a_saved_view_round_trips_as_postcard_and_fails_closed() {
    use patchula_datasource::{Candidates, Version};
    use patchula_words::Scheme;
    let catalog = Catalog {
        versions: vec![
            Version {
                version: "3.0.0-rc.1".into(),
                published_at: patchula_datasource::Published::parse("2026-10-14T13:00:00Z"),
                digest: Some(("sha256:".to_owned() + &"a".repeat(64)).into()),
                deprecated: false,
                yanked: false,
                prerelease: true,
                unchecked: false,
                pending: false,
            },
            Version {
                version: "2.0.0".into(),
                published_at: patchula_datasource::Published::parse("2026-01-01T00:00:00.123Z"),
                digest: None,
                deprecated: true,
                yanked: true,
                prerelease: false,
                unchecked: false,
                pending: false,
            },
            Version::unchecked("1.0.0".into()),
            Version::new("latest".into()),
            Version::new("é-ünïcode".into()),
        ],
        dist_tags: BTreeMap::from([
            ("latest".into(), "2.0.0".into()),
            ("next".into(), "3.0.0-rc.1".into()),
        ]),
        ..Default::default()
    };
    let saved = |candidates: Candidates| Saved {
        fetched_at: -1_700_000_000_123,
        catalog: std::borrow::Cow::Owned(catalog.clone()),
        credentialed: true,
        candidates,
        urls: BTreeSet::from([
            "https://registry.npmjs.org/fixture".into(),
            "https://registry.npmjs.org/-/v1/fixture?page=2".into(),
        ]),
    };
    let json = |saved: &Saved<'_>| serde_json::to_value(saved).unwrap();
    let cache = memory().await;
    let scope = public_scope(&key("fixture"));
    for candidates in [
        Candidates::all(),
        Candidates::versions(),
        Candidates::after(Scheme::Semver, Source::Npm, "1.0.0", true),
        Candidates::after(Scheme::Pep440, Source::Pypi, "1.0", false),
        Candidates::after(Scheme::Docker, Source::Docker, "1.25-alpine", false),
    ] {
        let written = saved(candidates);
        cache.set_state(&scope, &written).await.unwrap();
        let read = cache
            .state::<Saved<'static>>(&scope)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(read.catalog, std::borrow::Cow::Owned(_)));
        assert_eq!(json(&read), json(&written));
    }

    /// The real view's shape under another version: a different key.
    #[derive(Serialize, Deserialize)]
    struct Stale(Saved<'static>);
    impl State for Stale {
        const NAMESPACE: &'static str = Saved::NAMESPACE;
        const VERSION: u32 = Saved::VERSION - 1;
        const CODE_VERSIONED: bool = true;
        const COMPRESSED: bool = true;
        const BINARY: bool = true;
        type Scope = CatalogScope;
    }
    /// The real view's key with JSON bytes.
    #[derive(Serialize, Deserialize)]
    struct Json(Saved<'static>);
    impl State for Json {
        const NAMESPACE: &'static str = Saved::NAMESPACE;
        const VERSION: u32 = Saved::VERSION;
        const CODE_VERSIONED: bool = true;
        const COMPRESSED: bool = true;
        type Scope = CatalogScope;
    }
    /// The real view's key with another shape's postcard bytes.
    #[derive(Serialize, Deserialize)]
    struct Shape {
        fetched_at: i64,
        credentialed: bool,
    }
    impl State for Shape {
        const NAMESPACE: &'static str = Saved::NAMESPACE;
        const VERSION: u32 = Saved::VERSION;
        const CODE_VERSIONED: bool = true;
        const COMPRESSED: bool = true;
        const BINARY: bool = true;
        type Scope = CatalogScope;
    }
    let miss = |cache: Cache| async move {
        cache
            .state::<Saved<'static>>(&public_scope(&key("fixture")))
            .await
            .unwrap()
            .is_none()
    };
    let cache = memory().await;
    cache
        .set_state(&scope, &Stale(saved(Candidates::all())))
        .await
        .unwrap();
    assert!(cache.state::<Stale>(&scope).await.unwrap().is_some());
    assert!(miss(cache).await);
    let cache = memory().await;
    cache
        .set_state(&scope, &Json(saved(Candidates::all())))
        .await
        .unwrap();
    assert!(miss(cache).await);
    let cache = memory().await;
    cache
        .set_state(
            &scope,
            &Shape {
                fetched_at: 1,
                credentialed: false,
            },
        )
        .await
        .unwrap();
    assert!(miss(cache).await);
}
