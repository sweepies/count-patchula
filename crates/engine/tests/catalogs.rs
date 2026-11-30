//! Which dependencies read a catalog in a shared batch: one that needs no
//! lookup reads none, even when another repository's dependency loaded the
//! catalog it would name.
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
                serde_json::to_vec(&body).unwrap()
            } else {
                Vec::new()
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
