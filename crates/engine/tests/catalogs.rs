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
