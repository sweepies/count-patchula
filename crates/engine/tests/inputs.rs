//! What a complete repository's inputs list: an advisory input is public
//! only when no operator entry covers OSV, and each repository lists only
//! the OSV queries its own image comparisons asked.
use patchula_cache::{
    Cache,
    watch::{Input, Kind},
};
use patchula_engine::{Engine, Options};
use patchula_http::{Exchange, Response, Transport};
use patchula_testkit::github::{FakeGitHub, Hosts};
use serde_json::{Value, json};
use sha2::Digest as _;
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

fn ok(body: Vec<u8>) -> Response {
    Response {
        status: reqwest::StatusCode::OK,
        headers: Default::default(),
        body,
        stale: None,
    }
}

/// OSV answering every batch query with no advisories.
fn quiet_osv(hosts: &Hosts) {
    hosts.script("api.osv.dev", |request, body| {
        assert_eq!(request.url().path(), "/v1/querybatch");
        let queries = body["queries"].as_array().map_or(0, Vec::len);
        ok(serde_json::to_vec(&json!({ "results": vec![json!({}); queries] })).unwrap())
    });
}

fn transcripts() {
    patchula_testkit::transcripts::check(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv"),
    );
}

fn of(inputs: &[Input], kind: Kind) -> Vec<&Input> {
    inputs.iter().filter(|input| input.kind == kind).collect()
}

/// An installation whose operator entry covers OSV (here one withheld from
/// it, which sends no credential and leaves the request unchanged) keeps its
/// advisory inputs scoped; one without keeps them public. The npm catalog no
/// entry covers is public for both.
#[tokio::test]
async fn advisory_inputs_are_scoped_where_an_operator_entry_covers_osv() {
    let mut scopes = Vec::new();
    // Each installation's GitHub lives to the transcript check.
    let mut fakes = Vec::new();
    for entries in [
        Vec::new(),
        vec![
            patchula_http::Credential::new("https://api.osv.dev", patchula_http::Auth::Withheld)
                .unwrap(),
        ],
    ] {
        let github = Arc::new(FakeGitHub::new("demo/app"));
        let config = "amends \"PatchulaConfig.pkl\"\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"npm\" }\n";
        github.seed_files(
            "main",
            "head",
            &BTreeMap::from([
                ("patchula.pkl".to_owned(), config.to_owned()),
                (
                    "package.json".to_owned(),
                    "{\"dependencies\":{\"left-pad\":\"1.0.0\"}}\n".to_owned(),
                ),
            ]),
            vec![],
        );
        let hosts = Arc::new(Hosts::new(github.clone()));
        hosts.script("registry.npmjs.org", |request, _| {
            assert_eq!(request.url().path(), "/left-pad");
            ok(serde_json::to_vec(&json!({
                "name": "left-pad",
                "dist-tags": {"latest": "1.0.0"},
                "versions": {"1.0.0": {}},
                "time": {"1.0.0": "2026-01-01T00:00:00Z"},
            }))
            .unwrap())
        });
        quiet_osv(&hosts);
        let fake = Arc::new(Sandbox {
            hosts,
            _github: github,
        });
        fakes.push(fake.clone());
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let engine = Engine::with_http_options(
            "offline-installation",
            cache,
            4,
            fake,
            patchula_http::Options {
                credentials: entries,
                ..Default::default()
            },
        )
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
        let (report, settled) = engine
            .lookup_settled_at(
                Options {
                    repositories: vec!["demo/app".into()],
                    ..Default::default()
                },
                chrono::Utc::now(),
            )
            .await
            .unwrap();
        let row = &report.repositories[0];
        assert_eq!(row.status, patchula_report::Status::Complete, "{row:?}");
        let inputs = &settled["demo/app"];
        let advisories = of(inputs, Kind::Advisory);
        assert_eq!(advisories.len(), 1, "{inputs:?}");
        let catalogs = of(inputs, Kind::Catalog);
        assert_eq!(catalogs.len(), 1, "{inputs:?}");
        assert!(catalogs[0].scope.is_none(), "{inputs:?}");
        scopes.push(advisories[0].scope.is_some());
    }
    assert_eq!(scopes, [false, true]);
    transcripts();
}

/// An image index for `architecture` whose SBOM lists `sources` as Debian
/// packages: its digest and the registry paths that serve it.
fn image(repository: &str, sources: &[(&str, &str)]) -> (String, BTreeMap<String, String>) {
    let sha = |text: &str| {
        let hex: String = sha2::Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{hex}")
    };
    let packages: Vec<_> = sources
        .iter()
        .map(|(name, version)| {
            json!({"name": name, "externalRefs": [{"referenceType": "purl",
                "referenceLocator": format!("pkg:deb/debian/{name}@{version}?os_name=debian&os_version=12")}]})
        })
        .collect();
    let spdx = json!({
        "_type": "https://in-toto.io/Statement/v0.1",
        "predicateType": "https://spdx.dev/Document",
        "subject": [],
        "predicate": {"spdxVersion": "SPDX-2.3",
            "creationInfo": {"creators": ["Organization: Docker, Inc", "Tool: docker-scout-1.18.1"]},
            "packages": packages}
    })
    .to_string();
    let child = sha(&format!("{repository}{spdx}"));
    let attestation = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","layers":[{{"mediaType":"application/vnd.in-toto+json","digest":"{}","size":{},"annotations":{{"in-toto.io/predicate-type":"https://spdx.dev/Document"}}}}]}}"#,
        sha(&spdx),
        spdx.len()
    );
    let index = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {"digest": child, "platform": {"os": "linux", "architecture": "amd64"}},
            {"digest": sha(&attestation), "platform": {"os": "unknown", "architecture": "unknown"},
             "annotations": {"vnd.docker.reference.type": "attestation-manifest", "vnd.docker.reference.digest": child}}
        ]
    })
    .to_string();
    let digest = sha(&index);
    let paths = BTreeMap::from([
        (format!("/v2/{repository}/manifests/{digest}"), index),
        (
            format!("/v2/{repository}/manifests/{}", sha(&attestation)),
            attestation,
        ),
        (format!("/v2/{repository}/blobs/{}", sha(&spdx)), spdx),
    ]);
    (digest, paths)
}

/// Two repositories pin the same image: `demo/a` at an old digest its tag
/// has moved on from, `demo/b` at the tag's current digest. Only `demo/a`
/// compares a replacement, so only it lists the OSV queries of both sides'
/// SBOMs; `demo/b` lists none, though it reads the same image.
#[tokio::test]
async fn each_repository_lists_only_the_image_queries_its_comparisons_asked() {
    let (old, mut paths) = image("spec/base", &[("openssl", "1")]);
    let (new, more) = image("spec/base", &[("openssl", "2")]);
    paths.extend(more);
    let config = "amends \"PatchulaConfig.pkl\"\ndefaults { waitHours = 0 }\nmanagers = new Listing { \"dockerfile\" }\n";
    let files = |digest: &str| {
        BTreeMap::from([
            ("patchula.pkl".to_owned(), config.to_owned()),
            (
                "Dockerfile".to_owned(),
                format!("FROM registry.example/spec/base:1.0@{digest}\n"),
            ),
        ])
    };
    let github = Arc::new(FakeGitHub::new("demo/a"));
    github.seed_files("main", "head", &files(&old), vec![]);
    github.add_repository("demo/b", true);
    github.seed_files_on("demo/b", "main", "head", &files(&new), vec![]);
    let hosts = Arc::new(Hosts::new(github.clone()));
    let current = new.clone();
    hosts.script("registry.example", move |request, _| {
        let path = request.url().path();
        if path == "/v2/spec/base/tags/list" {
            return ok(serde_json::to_vec(&json!({"tags": ["1.0"]})).unwrap());
        }
        if path == "/v2/spec/base/manifests/1.0" {
            let mut response = ok(Vec::new());
            response
                .headers
                .insert("docker-content-digest", current.parse().unwrap());
            return response;
        }
        let body = paths
            .get(path)
            .unwrap_or_else(|| panic!("unexpected registry read {path}"));
        ok(body.clone().into_bytes())
    });
    quiet_osv(&hosts);
    let fake = Arc::new(Sandbox {
        hosts,
        _github: github,
    });
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake)
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let (report, settled) = engine
        .lookup_settled_at(
            Options {
                repositories: vec!["demo/a".into(), "demo/b".into()],
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    for row in &report.repositories {
        assert_eq!(row.status, patchula_report::Status::Complete, "{row:?}");
        assert!(row.lookup_failures.is_empty(), "{row:?}");
    }
    let queries = |repo: &str| -> Vec<Value> {
        of(&settled[repo], Kind::Advisory)
            .into_iter()
            .map(|input| serde_json::from_str(&input.key).unwrap())
            .collect()
    };
    assert_eq!(
        queries("demo/a"),
        [
            json!(["Debian:12", "openssl", "1"]),
            json!(["Debian:12", "openssl", "2"])
        ]
    );
    assert!(queries("demo/b").is_empty(), "{:?}", settled["demo/b"]);
    // Both read the image tag.
    for repo in ["demo/a", "demo/b"] {
        assert_eq!(of(&settled[repo], Kind::Image).len(), 1, "{repo}");
    }
    transcripts();
}
