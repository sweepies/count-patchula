//! Which dependencies read a catalog: one that needs no lookup reads none,
//! even when another repository's dependency in its batch loaded the catalog
//! it would name, and a vulnerable one reads its own when its fix may be
//! proposed.
use patchula_cache::Cache;
use patchula_engine::{Engine, Options};
use patchula_http::{Exchange, Response, Transport};
use patchula_testkit::github::{FakeGitHub, Hosts};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

struct Sandbox {
    hosts: Arc<Hosts>,
    _github: Arc<FakeGitHub>,
}

impl Transport for Sandbox {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        self.hosts.send(request)
    }
}

fn files(config: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("patchula.pkl".to_owned(), config.to_owned()),
        (
            "package.json".to_owned(),
            "{\"dependencies\":{\"left-pad\":\"1.0.0\"}}\n".to_owned(),
        ),
    ])
}

/// `demo/app` looks `left-pad` up; `demo/lib` names it with every update
/// off, so it is report-only. npm lists a deprecated release above both.
fn sandbox() -> Arc<Sandbox> {
    let github = Arc::new(FakeGitHub::new("demo/app"));
    let config = "amends \"PatchulaConfig.pkl\"\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"npm\" }\n";
    github.seed_files("main", "head", &files(config), vec![]);
    github.add_repository("demo/lib", true);
    let off = "amends \"PatchulaConfig.pkl\"\ndefaults {\n  waitHours = 0\n  active = false\n}\nmanagers = new Listing { \"npm\" }\n";
    github.seed_files_on("demo/lib", "main", "head", &files(off), vec![]);
    let hosts = Arc::new(Hosts::new(github.clone()));
    hosts.script("registry.npmjs.org", |request, _| {
        let found = request.url().path() == "/left-pad";
        let body = json!({
            "name": "left-pad",
            "dist-tags": {"latest": "1.2.0"},
            "versions": {
                "1.0.0": {},
                "1.1.0": {"deprecated": "broken"},
                "1.2.0": {},
            },
            "time": {
                "1.0.0": "2026-01-01T00:00:00Z",
                "1.1.0": "2026-02-01T00:00:00Z",
                "1.2.0": "2026-03-01T00:00:00Z",
            },
        });
        Response {
            status: if found {
                reqwest::StatusCode::OK
            } else {
                reqwest::StatusCode::NOT_FOUND
            },
            headers: Default::default(),
            body: if found {
                serde_json::to_vec(&body).unwrap().into()
            } else {
                Default::default()
            },
            stale: None,
        }
    });
    Arc::new(Sandbox {
        hosts,
        _github: github,
    })
}

fn rejected(report: &patchula_report::Report, repo: &str) -> Option<Vec<String>> {
    let row = report
        .repositories
        .iter()
        .find(|r| r.repository == repo)
        .unwrap_or_else(|| panic!("no row for {repo}: {report:?}"));
    assert_eq!(row.status, patchula_report::Status::Complete, "{row:?}");
    let dep = &row.package_files[0].dependencies[0];
    dep.metadata
        .as_ref()
        .and_then(|m| m.lookup.as_ref())
        .map(|lookup| lookup.rejected.iter().map(|r| r.version.clone()).collect())
}

/// A report-only dependency shows no rejected releases, whether or not a
/// dependency of another repository in its batch loaded the catalog.
#[tokio::test]
async fn a_report_only_dependency_never_borrows_a_batch_mates_catalog() {
    let fake = sandbox();
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let report = engine
        .lookup(Options {
            repositories: vec!["demo/app".into(), "demo/lib".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        rejected(&report, "demo/app"),
        Some(vec!["1.1.0".to_owned()]),
        "the dependency that looks left-pad up reports the deprecated release"
    );
    let alone = engine
        .lookup(Options {
            repositories: vec!["demo/lib".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rejected(&report, "demo/lib"), Some(vec![]));
    assert_eq!(rejected(&alone, "demo/lib"), Some(vec![]));
    patchula_testkit::transcripts::check(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv"),
    );
}

/// A direct dependency whose rules turn every update off still has its fix
/// read and proposed when `security.apply` turns updates on for it.
#[tokio::test]
async fn a_security_fix_is_proposed_when_only_security_apply_activates_it() {
    let github = Arc::new(FakeGitHub::new("demo/app"));
    let config = "amends \"PatchulaConfig.pkl\"\ndefaults {\n  waitHours = 0\n  active = false\n}\nsecurity { apply { active = true } }\nmanagers = new Listing { \"npm\" }\n";
    github.seed_files(
        "main",
        "head",
        &BTreeMap::from([
            ("patchula.pkl".to_owned(), config.to_owned()),
            (
                "package.json".to_owned(),
                "{\"dependencies\":{\"lodash\":\"4.17.11\"}}\n".to_owned(),
            ),
        ]),
        vec![],
    );
    let hosts = Arc::new(Hosts::new(github.clone()));
    let ok = |body: serde_json::Value| Response {
        status: reqwest::StatusCode::OK,
        headers: Default::default(),
        body: serde_json::to_vec(&body).unwrap().into(),
        stale: None,
    };
    hosts.script("registry.npmjs.org", move |request, _| {
        assert_eq!(request.url().path(), "/lodash");
        ok(json!({
            "name": "lodash",
            "dist-tags": {"latest": "4.17.12"},
            "versions": {"4.17.11": {}, "4.17.12": {}},
            "time": {
                "4.17.11": "2026-01-01T00:00:00Z",
                "4.17.12": "2026-02-01T00:00:00Z",
            },
        }))
    });
    hosts.script("api.osv.dev", move |request, _| {
        if request.url().path() == "/v1/querybatch" {
            ok(json!({"results":[{"vulns":[
                {"id":"GHSA-jf85-cpcp-j695","modified":"2026-09-10T03:47:55Z"}
            ]}]}))
        } else {
            ok(json!({
                "id":"GHSA-jf85-cpcp-j695","modified":"2026-09-10T03:47:55Z",
                "summary":"Prototype Pollution in lodash",
                "database_specific":{"severity":"CRITICAL"},
                "affected":[{"package":{"ecosystem":"npm","name":"lodash"},
                    "ranges":[{"type":"SEMVER","events":[{"introduced":"0"},{"fixed":"4.17.12"}]}]}]
            }))
        }
    });
    let fake = Arc::new(Sandbox {
        hosts,
        _github: github,
    });
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake)
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let report = engine
        .lookup(Options {
            repositories: vec!["demo/app".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    let row = &report.repositories[0];
    assert_eq!(row.status, patchula_report::Status::Complete, "{row:?}");
    let dep = &row.package_files[0].dependencies[0];
    let fixes: Vec<_> = dep
        .updates
        .iter()
        .map(|u| (u.new_version.as_deref(), u.fixes.clone()))
        .collect();
    assert_eq!(
        fixes,
        vec![(Some("4.17.12"), vec!["GHSA-jf85-cpcp-j695".to_owned()])],
        "{dep:?}"
    );
    patchula_testkit::transcripts::check(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv"),
    );
}

/// Two repositories on `example.com/mod` at v1.0.0 and v1.2.0, the proxy
/// listing every release up to v1.9.0, and the `.info` requests it answered.
fn go_sandbox(
    now: chrono::DateTime<chrono::Utc>,
) -> (Arc<Sandbox>, Arc<std::sync::Mutex<Vec<String>>>) {
    let github = Arc::new(FakeGitHub::new("demo/app"));
    let config = "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"go\" }\n";
    let go_mod = |version: &str| {
        BTreeMap::from([
            ("patchula.pkl".to_owned(), config.to_owned()),
            (
                "go.mod".to_owned(),
                format!("module example.com/app\n\ngo 1.23\n\nrequire example.com/mod {version}\n"),
            ),
        ])
    };
    github.seed_files("main", "head", &go_mod("v1.0.0"), vec![]);
    github.add_repository("demo/lib", true);
    github.seed_files_on("demo/lib", "main", "head", &go_mod("v1.2.0"), vec![]);
    let hosts = Arc::new(Hosts::new(github.clone()));
    // Hours before `now` each release was published: the newest minor and
    // each line's newest patch are inside the 24-hour wait.
    let releases: BTreeMap<&str, i64> = BTreeMap::from([
        ("v1.0.0", 9000),
        ("v1.0.1", 1),
        ("v1.1.0", 8000),
        ("v1.2.0", 7000),
        ("v1.2.1", 3),
        ("v1.3.0", 6000),
        ("v1.4.0", 5000),
        ("v1.5.0", 4000),
        ("v1.6.0", 3000),
        ("v1.7.0", 2000),
        ("v1.8.0", 240),
        ("v1.9.0", 2),
    ]);
    let infos = Arc::new(std::sync::Mutex::new(Vec::new()));
    let asked = infos.clone();
    hosts.script("proxy.golang.org", move |request, _| {
        let path = request.url().path();
        let body = if path == "/example.com/mod/@v/list" {
            releases.keys().copied().collect::<Vec<_>>().join("\n")
        } else if path.ends_with(".mod") {
            "module example.com/mod\n".to_owned()
        } else {
            let version = path
                .strip_prefix("/example.com/mod/@v/")
                .and_then(|p| p.strip_suffix(".info"))
                .unwrap_or_else(|| panic!("unexpected request {path}"));
            asked.lock().unwrap().push(version.to_owned());
            let time = now - chrono::Duration::hours(releases[version]);
            json!({"Version": version, "Time": time.to_rfc3339()}).to_string()
        };
        Response {
            status: reqwest::StatusCode::OK,
            headers: Default::default(),
            body: body.into_bytes().into(),
            stale: None,
        }
    });
    (
        Arc::new(Sandbox {
            hosts,
            _github: github,
        }),
        infos,
    )
}

/// What a Go dependency's report row proposes and holds back, by version
/// and class.
fn go_outcome(report: &patchula_report::Report, repo: &str) -> (Vec<String>, Vec<String>) {
    let row = report
        .repositories
        .iter()
        .find(|r| r.repository == repo)
        .unwrap_or_else(|| panic!("no row for {repo}: {report:?}"));
    assert_eq!(row.status, patchula_report::Status::Complete, "{row:?}");
    let dep = row
        .package_files
        .iter()
        .flat_map(|f| &f.dependencies)
        .find(|d| d.package == "example.com/mod")
        .unwrap_or_else(|| panic!("no example.com/mod in {row:?}"));
    let updates = dep
        .updates
        .iter()
        .map(|u| {
            format!(
                "{} {}",
                u.update_type,
                u.new_version.as_deref().unwrap_or("-")
            )
        })
        .collect();
    let held = dep
        .metadata
        .iter()
        .flat_map(|m| &m.held_back)
        .map(|h| format!("{} {}", h.update_type, h.version))
        .collect();
    (updates, held)
}

/// A Go catalog is dated only as far as policy reads it: each class newest
/// first down to the first release past the wait, for both dependencies on
/// the shared catalog, rather than every release above the older one. The
/// proposals and held-back releases are those of dating every release, and
/// a warm lookup answers every date from the store.
#[tokio::test]
async fn a_go_catalog_is_dated_only_as_far_as_policy_reads_it() {
    let now = chrono::Utc::now();
    let (fake, infos) = go_sandbox(now);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake)
        .unwrap()
        .with_versions_host(false);
    let options = || Options {
        repositories: vec!["demo/app".into(), "demo/lib".into()],
        ..Default::default()
    };
    let cold = engine.lookup(options()).await.unwrap();
    let expected_app = (
        vec!["minor v1.8.0".to_owned()],
        vec!["minor v1.9.0".to_owned(), "patch v1.0.1".to_owned()],
    );
    let expected_lib = (
        vec!["minor v1.8.0".to_owned()],
        vec!["minor v1.9.0".to_owned(), "patch v1.2.1".to_owned()],
    );
    assert_eq!(go_outcome(&cold, "demo/app"), expected_app);
    assert_eq!(go_outcome(&cold, "demo/lib"), expected_lib);
    let mut asked = std::mem::take(&mut *infos.lock().unwrap());
    asked.sort();
    // Eleven releases sit above v1.0.0. The minor track asked for v1.9.0,
    // then for v1.8.0 with one more after it, since one release was held.
    assert_eq!(asked, ["v1.0.1", "v1.2.1", "v1.7.0", "v1.8.0", "v1.9.0"]);
    let warm = engine.lookup(options()).await.unwrap();
    assert_eq!(go_outcome(&warm, "demo/app"), expected_app);
    assert_eq!(go_outcome(&warm, "demo/lib"), expected_lib);
    assert_eq!(*infos.lock().unwrap(), Vec::<String>::new());
    patchula_testkit::transcripts::check(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv"),
    );
}
