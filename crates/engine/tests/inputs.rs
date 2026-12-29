//! What a complete repository's inputs list: an advisory input is public
//! only when no operator entry covers OSV, exactly when the listing behind
//! it is a public row, and each repository lists only the OSV queries its
//! own dependencies, lockfiles and image comparisons asked.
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
use std::sync::atomic::{AtomicUsize, Ordering};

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
        body: body.into(),
        stale: None,
    }
}

/// OSV answering every batch query with no advisories, counting batches.
fn quiet_osv(hosts: &Hosts) -> Arc<AtomicUsize> {
    let batches = Arc::new(AtomicUsize::new(0));
    let counted = batches.clone();
    hosts.script("api.osv.dev", move |request, body| {
        assert_eq!(request.url().path(), "/v1/querybatch");
        counted.fetch_add(1, Ordering::SeqCst);
        let queries = body["queries"].as_array().map_or(0, Vec::len);
        ok(serde_json::to_vec(&json!({ "results": vec![json!({}); queries] })).unwrap())
    });
    batches
}

fn transcripts() {
    patchula_testkit::transcripts::check(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv"),
    );
}

fn of(inputs: &[Input], kind: Kind) -> Vec<&Input> {
    inputs.iter().filter(|input| input.kind == kind).collect()
}

/// An operator entry covering OSV, withheld: it sends no credential and
/// leaves the request unchanged.
fn osv_entry() -> patchula_http::Credential {
    patchula_http::Credential::new("https://api.osv.dev", patchula_http::Auth::Withheld).unwrap()
}

/// An installation over `cache` with its own GitHub, token and operator
/// entries, reading `demo/app`'s one npm dependency. Returns its engine, its
/// sandbox (to keep its GitHub alive to the transcript check) and its count
/// of OSV batches.
fn installation(
    cache: &Cache,
    token: &str,
    entries: Vec<patchula_http::Credential>,
) -> (Engine, Arc<Sandbox>, Arc<AtomicUsize>) {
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
    let batches = quiet_osv(&hosts);
    let fake = Arc::new(Sandbox {
        hosts,
        _github: github,
    });
    let engine = Engine::with_http_options(
        token,
        cache.clone(),
        4,
        fake.clone(),
        patchula_http::Options {
            credentials: entries,
            ..Default::default()
        },
    )
    .unwrap()
    .with_versions_host(false)
    .with_advisories();
    (engine, fake, batches)
}

/// Runs `demo/app` and returns its inputs.
async fn settle(engine: &Engine) -> Vec<Input> {
    let (report, mut settled) = engine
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
    settled.remove("demo/app").unwrap()
}

/// An installation whose operator entry covers OSV keeps its advisory
/// inputs scoped; one without keeps them public. The npm catalog no entry
/// covers is public for both.
#[tokio::test]
async fn advisory_inputs_are_scoped_where_an_operator_entry_covers_osv() {
    let mut scopes = Vec::new();
    // Each installation's GitHub lives to the transcript check.
    let mut fakes = Vec::new();
    for entries in [Vec::new(), vec![osv_entry()]] {
        let cache = Cache::open(":memory:", Default::default()).await.unwrap();
        let (engine, fake, _) = installation(&cache, "offline-installation", entries);
        fakes.push(fake);
        let inputs = settle(&engine).await;
        let advisories = of(&inputs, Kind::Advisory);
        assert_eq!(advisories.len(), 1, "{inputs:?}");
        let catalogs = of(&inputs, Kind::Catalog);
        assert_eq!(catalogs.len(), 1, "{inputs:?}");
        assert!(catalogs[0].scope.is_none(), "{inputs:?}");
        scopes.push(advisories[0].scope.is_some());
    }
    assert_eq!(scopes, [false, true]);
    transcripts();
}

/// Installations over one cache: an advisory input is public exactly when
/// the listing behind it is a public row. An entry's installation reads
/// OSV and keeps its listing scoped, so the next installation asks OSV
/// again; that one's public listing serves a third with no batch, but never
/// another installation whose entry covers OSV.
#[tokio::test]
async fn advisory_inputs_match_the_scope_of_the_listing_rows() {
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut fakes = Vec::new();
    let mut run = async |token: &str, entries: Vec<patchula_http::Credential>| {
        let (engine, fake, batches) = installation(&cache, token, entries);
        fakes.push(fake);
        let inputs = settle(&engine).await;
        let advisories = of(&inputs, Kind::Advisory);
        assert_eq!(advisories.len(), 1, "{inputs:?}");
        (
            advisories[0].scope.is_none(),
            batches.load(Ordering::SeqCst),
        )
    };
    // (public input, OSV batches)
    assert_eq!(run("entered", vec![osv_entry()]).await, (false, 1));
    assert_eq!(run("first", Vec::new()).await, (true, 1));
    assert_eq!(run("second", Vec::new()).await, (true, 0));
    assert_eq!(run("entered-too", vec![osv_entry()]).await, (false, 1));
    assert_eq!(run("entered", vec![osv_entry()]).await, (false, 0));
    transcripts();
}

/// Both manifests and lockfiles contribute to the same OSV batch. Only
/// the opted-out repository also locks itoa, which must stay out of it.
async fn mixed_advisories(outage: bool) -> (patchula_report::Report, patchula_engine::Settled) {
    let github = Arc::new(FakeGitHub::new("demo/both"));
    let mut repositories = Vec::new();
    for (repo, settings) in [
        ("demo/both", ""),
        ("demo/locked", ""),
        ("demo/off", "security { advisories = false }"),
        ("demo/ignored", r#"ignore { "lodash"; "time" }"#),
    ] {
        if repo != "demo/both" {
            github.add_repository(repo, true);
        }
        let mut lock = r#"version = 4

[[package]]
name = "time"
version = "0.3.20"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#
        .to_owned();
        if repo == "demo/off" {
            lock.push_str(
                r#"
[[package]]
name = "itoa"
version = "1.0.9"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#,
            );
        }
        let mut files = BTreeMap::from([
            (
                "patchula.pkl".into(),
                format!(
                    r#"amends "PatchulaConfig.pkl"
managers = new Listing {{ "npm"; "cargo" }}
defaults {{ waitHours = 0 }}
{settings}
"#
                ),
            ),
            (
                "Cargo.toml".into(),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n".into(),
            ),
            ("Cargo.lock".into(), lock),
        ]);
        if repo != "demo/locked" {
            files.insert(
                "package.json".into(),
                r#"{"dependencies":{"lodash":"4.17.11"}}"#.into(),
            );
        }
        github.seed_files_on(repo, "main", "head", &files, vec![]);
        repositories.push(repo.to_owned());
    }
    let hosts = Arc::new(Hosts::new(github));
    hosts.script("registry.npmjs.org", |request, _| {
        assert_eq!(request.url().path(), "/lodash");
        ok(
            json!({"dist-tags":{"latest":"4.17.21"},"versions":{"4.17.11":{},"4.17.21":{}}})
                .to_string()
                .into_bytes(),
        )
    });
    hosts.script("index.crates.io", |request, _| {
        assert_eq!(request.url().path(), "/ti/me/time");
        ok(
            br#"{"vers":"0.3.20","yanked":false,"pubtime":"2025-01-01T00:00:00Z"}
{"vers":"0.3.23","yanked":false,"pubtime":"2026-01-01T00:00:00Z"}
"#
            .to_vec(),
        )
    });
    hosts.script("api.osv.dev", move |request, body| {
        let modified = "2026-01-01T00:00:00Z";
        let record = |id: &str, ecosystem: &str, name: &str, fixed: &str| {
            json!({
                "id":id,"modified":modified,
                "affected":[{"package":{"ecosystem":ecosystem,"name":name},
                    "ranges":[{"type":"SEMVER","events":[{"introduced":"0"},{"fixed":fixed}]}]}]
            })
        };
        let response = match request.url().path() {
            "/v1/querybatch" => {
                assert_eq!(
                    body["queries"],
                    json!([
                        {"package":{"ecosystem":"crates.io","name":"time"},"version":"0.3.20"},
                        {"package":{"ecosystem":"npm","name":"lodash"},"version":"4.17.11"}
                    ])
                );
                if outage {
                    return Response {
                        status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                        ..ok(br#"{"error":"backend error"}"#.to_vec())
                    };
                }
                json!({"results":[
                    {"vulns":[{"id":"RUSTSEC-2020-0071","modified":modified}]},
                    {"vulns":[{"id":"GHSA-35jh-r3h4-6jhm","modified":modified}]}
                ]})
            }
            "/v1/vulns/RUSTSEC-2020-0071" => {
                record("RUSTSEC-2020-0071", "crates.io", "time", "0.3.23")
            }
            "/v1/vulns/GHSA-35jh-r3h4-6jhm" => {
                record("GHSA-35jh-r3h4-6jhm", "npm", "lodash", "4.17.21")
            }
            path => panic!("unexpected OSV read {path}"),
        };
        ok(response.to_string().into_bytes())
    });
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let engine = Engine::with_transport("offline", cache, 4, hosts)
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let (report, settled) = engine
        .lookup_settled_at(
            Options {
                repositories,
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    transcripts();
    for row in &report.repositories {
        assert_eq!(row.status, patchula_report::Status::Complete, "{row:?}");
        assert!(row.lookup_failures.is_empty(), "{row:?}");
    }
    let inputs = |repo: &str| {
        of(&settled[repo], Kind::Advisory)
            .into_iter()
            .map(|input| input.name.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(inputs("demo/both"), ["time", "lodash"]);
    assert_eq!(inputs("demo/locked"), ["time"]);
    assert!(inputs("demo/off").is_empty());
    assert!(inputs("demo/ignored").is_empty());
    (report, settled)
}

#[tokio::test]
async fn shared_advisories_only_affect_eligible_dependencies_and_lockfiles() {
    let (report, settled) = mixed_advisories(false).await;
    for row in &report.repositories {
        assert!(row.warnings.is_empty(), "{row:?}");
        let deps: BTreeMap<_, _> = row
            .package_files
            .iter()
            .flat_map(|file| &file.dependencies)
            .map(|dep| (dep.name.as_str(), dep))
            .collect();
        match row.repository.as_str() {
            "demo/both" | "demo/locked" => {
                assert_eq!(deps["time"].updates[0].fixes, ["RUSTSEC-2020-0071"]);
                if row.repository == "demo/both" {
                    assert_eq!(deps["lodash"].updates[0].fixes, ["GHSA-35jh-r3h4-6jhm"]);
                }
            }
            "demo/off" | "demo/ignored" => {
                assert!(!deps.contains_key("time"));
                assert!(
                    deps["lodash"]
                        .metadata
                        .as_ref()
                        .unwrap()
                        .advisories
                        .is_empty()
                );
                assert!(
                    of(&settled[&row.repository], Kind::Catalog)
                        .iter()
                        .all(|input| input.name != "time")
                );
                if row.repository == "demo/off" {
                    let update = &deps["lodash"].updates[0];
                    assert!(update.fixes.is_empty());
                    assert!(!update.policy.as_ref().unwrap().skip_pr_limits);
                }
            }
            other => panic!("unexpected repository {other}"),
        }
    }
}

#[tokio::test]
async fn failed_advisory_batch_warns_only_repositories_that_asked() {
    let (report, settled) = mixed_advisories(true).await;
    for row in &report.repositories {
        let inputs = of(&settled[&row.repository], Kind::Advisory);
        assert!(inputs.iter().all(|input| input.content.is_none()));
        if inputs.is_empty() {
            assert!(row.warnings.is_empty(), "{row:?}");
        } else {
            assert_eq!(row.warnings.len(), 1, "{row:?}");
            assert_eq!(row.warnings[0].scope, patchula_report::Scope::Repository);
            assert!(
                row.warnings[0].message.contains("OSV.dev failed"),
                "{row:?}"
            );
        }
    }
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
