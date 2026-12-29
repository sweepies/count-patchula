//! OSV.dev advisories in a lookup, from offline responses written to the OSV API
//! documentation; the advisory records are trimmed copies of real ones.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use patchula_cache::Cache;
use patchula_engine::{Engine, Options};
use patchula_testkit::{Body, Cassette, Interaction, RecordedRequest, RecordedResponse, Replay};
use patchula_words::{DependencyKind, Update};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

fn exchange(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Body,
    status: u16,
    response: Value,
    etag: Option<&str>,
) -> Interaction {
    Interaction {
        request: RecordedRequest {
            method: method.into(),
            url: url.into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).into(), vec![(*v).into()]))
                .collect(),
            body,
        },
        response: RecordedResponse {
            status,
            headers: etag
                .map(|e| BTreeMap::from([("etag".into(), vec![e.into()])]))
                .unwrap_or_default(),
            body: Body::Json(response),
        },
    }
}
const GITHUB: &[(&str, &str)] = &[
    ("accept", "application/vnd.github+json"),
    ("x-github-api-version", "2022-11-28"),
];
fn github(path: &str, value: Value, status: u16, etag: &str, conditional: bool) -> Interaction {
    let mut headers = GITHUB.to_vec();
    if conditional {
        headers.push(("if-none-match", etag));
    }
    exchange(
        "GET",
        &format!("https://api.github.com/{path}"),
        &headers,
        Body::Text(String::new()),
        status,
        value,
        Some(etag),
    )
}
fn osv_batch() -> Interaction {
    exchange(
        "POST",
        "https://api.osv.dev/v1/querybatch",
        &[
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ],
        Body::Json(
            json!({"queries":[{"package":{"ecosystem":"npm","name":"lodash"},"version":"4.17.11"}]}),
        ),
        200,
        json!({"results":[{"vulns":[
            {"id":"GHSA-35jh-r3h4-6jhm","modified":"2026-10-17T02:55:38.085813Z"},
            {"id":"GHSA-jf85-cpcp-j695","modified":"2026-09-10T03:47:55.238868631Z"}
        ]}]}),
        None,
    )
}
fn osv_record(id: &str, record: Value) -> Interaction {
    exchange(
        "GET",
        &format!("https://api.osv.dev/v1/vulns/{id}"),
        &[("accept", "application/json")],
        Body::Text(String::new()),
        200,
        record,
        None,
    )
}
fn raw(url: &str, accept: &str, body: Body) -> Interaction {
    Interaction {
        request: RecordedRequest {
            method: "GET".into(),
            url: url.into(),
            headers: [("accept".to_owned(), vec![accept.to_owned()])].into(),
            body: Body::Text(String::new()),
        },
        response: RecordedResponse {
            status: 200,
            headers: Default::default(),
            body,
        },
    }
}

#[tokio::test]
async fn advisories_mark_fixing_updates_and_warm_runs_reuse_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.json");
    let config = "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"npm\" }\n";
    let manifest = "{\"dependencies\":{\"lodash\":\"4.17.11\"}}";
    let mut interactions = vec![exchange(
        "POST",
        "https://api.github.com/graphql",
        &[GITHUB[0], GITHUB[1], ("content-type", "application/json")],
        Body::Json(
            json!({"query":patchula_engine::REPOSITORY_HEAD_QUERY,"variables":{"owner":"demo","name":"app"}}),
        ),
        200,
        json!({"data":{"repository":{"isPrivate":false,"defaultBranchRef":{"name":"main","target":{"__typename":"Commit","oid":"head","tree":{"oid":"tree"}}}}}}),
        None,
    )];
    interactions.push(github(
        "repos/demo/app/git/trees/tree?recursive=1",
        json!({"truncated":false,"tree":[
            {"path":"patchula.pkl","type":"blob","mode":"100644","sha":"config"},
            {"path":"package.json","type":"blob","mode":"100644","sha":"manifest"}
        ]}),
        200,
        "tree",
        false,
    ));
    for (sha, text) in [("config", config), ("manifest", manifest)] {
        interactions.push(github(
            &format!("repos/demo/app/git/blobs/{sha}"),
            json!({"encoding":"base64","content":STANDARD.encode(text)}),
            200,
            sha,
            false,
        ));
    }
    let npm = &[("accept", "application/json")];
    interactions.push(exchange(
        "GET",
        "https://registry.npmjs.org/lodash",
        npm,
        Body::Text(String::new()),
        200,
        json!({"dist-tags":{"latest":"4.17.21"},"versions":{"4.17.11":{},"4.17.12":{},"4.17.21":{}}}),
        Some("npm"),
    ));
    interactions.push(osv_batch());
    interactions.push(osv_record(
        "GHSA-jf85-cpcp-j695",
        json!({
            "id":"GHSA-jf85-cpcp-j695","modified":"2026-09-10T03:47:55.238868631Z",
            "summary":"Prototype Pollution in lodash","aliases":["CVE-2019-10744","SNYK-JS-LODASH-450202"],
            "database_specific":{"severity":"CRITICAL","github_reviewed":true},
            "affected":[{"package":{"ecosystem":"npm","name":"lodash"},
                "ranges":[{"type":"SEMVER","events":[{"introduced":"0"},{"fixed":"4.17.12"}]}]}]
        }),
    ));
    interactions.push(osv_record(
        "GHSA-35jh-r3h4-6jhm",
        json!({
            "id":"GHSA-35jh-r3h4-6jhm","modified":"2026-10-17T02:55:38.085813Z",
            "summary":"Command Injection in lodash","aliases":["CVE-2021-23337"],
            "database_specific":{"severity":"HIGH"},
            "affected":[{"package":{"ecosystem":"npm","name":"lodash"},
                "ranges":[{"type":"SEMVER","events":[{"introduced":"0"},{"fixed":"4.17.21"}]}]}]
        }),
    ));
    // Warm: conditional repository reads; the advisory listing stays inside
    // its freshness window. The catalog would be reused under the release-age
    // wait, but a vulnerable package is read again.
    interactions.push(interactions[0].clone());
    interactions.push(exchange(
        "GET",
        "https://registry.npmjs.org/lodash",
        &[("accept", "application/json"), ("if-none-match", "npm")],
        Body::Text(String::new()),
        304,
        Value::Null,
        Some("npm"),
    ));
    let cassette = Cassette {
        schema_version: 1,
        provenance: "Simulated from the GitHub, npm and OSV.dev API documentation; advisory records trimmed from OSV.dev".into(),
        interactions,
    };
    patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let options = || Options {
        repositories: vec!["demo/app".into()],
        ..Options::default()
    };
    let now = chrono::Utc::now();
    let cold = engine.lookup_at(options(), now).await.unwrap();
    let warm = engine.lookup_at(options(), now).await.unwrap();
    assert_eq!(cold.repositories, warm.repositories);
    let repo = &cold.repositories[0];
    assert!(repo.warnings.is_empty(), "{:?}", repo.warnings);
    let dep = &repo.package_files[0].dependencies[0];
    let advisories = &dep.metadata.as_ref().unwrap().advisories;
    let summary: Vec<_> = advisories
        .iter()
        .map(|a| {
            (
                a.id.as_str(),
                a.severity.map(patchula_words::Severity::as_str),
                a.fixed_in.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("GHSA-35jh-r3h4-6jhm", Some("high"), Some("4.17.21")),
            ("GHSA-jf85-cpcp-j695", Some("critical"), Some("4.17.12")),
        ]
    );
    assert!(advisories[1].aliases.contains(&"CVE-2019-10744".to_owned()));
    let update = &dep.updates[0];
    assert_eq!(update.new_version.as_deref(), Some("4.17.21"));
    assert_eq!(update.fixes, ["GHSA-35jh-r3h4-6jhm", "GHSA-jf85-cpcp-j695"]);
    assert_eq!(
        update.policy.as_ref().unwrap().labels,
        ["dependencies", "security"]
    );
    replay.assert_finished().unwrap();
}

#[tokio::test]
async fn a_vulnerable_lockfile_only_crate_is_reported_with_its_fix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.json");
    let config = "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"cargo\" }\n";
    let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
    let lock = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"time\"\nversion = \"0.3.20\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.9\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    let mut interactions = vec![exchange(
        "POST",
        "https://api.github.com/graphql",
        &[GITHUB[0], GITHUB[1], ("content-type", "application/json")],
        Body::Json(
            json!({"query":patchula_engine::REPOSITORY_HEAD_QUERY,"variables":{"owner":"demo","name":"app"}}),
        ),
        200,
        json!({"data":{"repository":{"isPrivate":false,"defaultBranchRef":{"name":"main","target":{"__typename":"Commit","oid":"head","tree":{"oid":"tree"}}}}}}),
        None,
    )];
    interactions.push(github(
        "repos/demo/app/git/trees/tree?recursive=1",
        json!({"truncated":false,"tree":[
            {"path":"patchula.pkl","type":"blob","mode":"100644","sha":"config"},
            {"path":"Cargo.toml","type":"blob","mode":"100644","sha":"manifest"},
            {"path":"Cargo.lock","type":"blob","mode":"100644","sha":"lock"}
        ]}),
        200,
        "tree",
        false,
    ));
    for (sha, text) in [("config", config), ("manifest", manifest), ("lock", lock)] {
        interactions.push(github(
            &format!("repos/demo/app/git/blobs/{sha}"),
            json!({"encoding":"base64","content":STANDARD.encode(text)}),
            200,
            sha,
            false,
        ));
    }
    interactions.push(exchange(
        "POST",
        "https://api.osv.dev/v1/querybatch",
        &[("accept", "application/json"), ("content-type", "application/json")],
        Body::Json(json!({"queries":[
            {"package":{"ecosystem":"crates.io","name":"itoa"},"version":"1.0.9"},
            {"package":{"ecosystem":"crates.io","name":"time"},"version":"0.3.20"}
        ]})),
        200,
        json!({"results":[{},{"vulns":[{"id":"RUSTSEC-2020-0071","modified":"2026-01-01T00:00:00Z"}]}]}),
        None,
    ));
    interactions.push(osv_record(
        "RUSTSEC-2020-0071",
        json!({
            "id":"RUSTSEC-2020-0071","modified":"2026-01-01T00:00:00Z",
            "summary":"Potential segfault in the time crate","aliases":["CVE-2020-26235","GHSA-wcg3-cvx6-7396"],
            "affected":[{"package":{"ecosystem":"crates.io","name":"time"},
                "ranges":[{"type":"SEMVER","events":[{"introduced":"0.2.23"},{"fixed":"0.3.23"}]}]}]
        }),
    ));
    // The advisory's fetch earns the catalog a read, with a Major among
    // the releases: it dates the fix's target, never routine evaluation.
    interactions.push(raw(
        "https://index.crates.io/ti/me/time",
        "text/plain",
        Body::Text(
            "{\"vers\":\"0.3.20\",\"yanked\":false,\"pubtime\":\"2025-01-01T00:00:00Z\"}\n{\"vers\":\"0.3.23\",\"yanked\":false,\"pubtime\":\"2026-01-01T00:00:00Z\"}\n{\"vers\":\"0.4.0\",\"yanked\":false,\"pubtime\":\"2026-01-01T00:00:00Z\"}\n".into(),
        ),
    ));
    let cassette = Cassette {
        schema_version: 1,
        provenance: "Simulated from the GitHub, crates.io and OSV.dev API documentation; the advisory record is trimmed from OSV.dev".into(),
        interactions,
    };
    patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_advisories();
    let report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Options::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert!(repo.warnings.is_empty(), "{:?}", repo.warnings);
    assert_eq!(repo.package_files.len(), 1);
    let file = &repo.package_files[0];
    assert_eq!(file.path, "Cargo.lock");
    // Only the vulnerable lockfile package is reported.
    assert_eq!(file.dependencies.len(), 1);
    let time = &file.dependencies[0];
    assert_eq!(time.name, "time");
    assert_eq!(
        time.metadata.as_ref().unwrap().kinds,
        [DependencyKind::Transitive]
    );
    // The catalog's 0.4.0 never becomes a routine Major: `time` reports its
    // fix alone, with no held-back or not-proposed rows either.
    assert_eq!(time.updates.len(), 1, "{:?}", time.updates);
    assert!(time.metadata.as_ref().unwrap().held_back.is_empty());
    let fix = &time.updates[0];
    assert_eq!(fix.new_version.as_deref(), Some("0.3.23"));
    assert_eq!(fix.new_value, None);
    assert_eq!(fix.update_type, Update::Patch);
    assert_eq!(fix.fixes, ["RUSTSEC-2020-0071"]);
    assert!(
        fix.policy
            .as_ref()
            .unwrap()
            .labels
            .contains(&"security".to_owned())
    );
    replay.assert_finished().unwrap();
}

/// One simulated image digest for one architecture: its index, its BuildKit
/// attestation and SBOM.
fn simulated_image(
    repository: &str,
    architecture: &str,
    sources: &[(&str, &str)],
    annotations: serde_json::Value,
) -> (String, Vec<patchula_testkit::Interaction>) {
    use patchula_testkit::{Body, Interaction, RecordedRequest, RecordedResponse};
    let sha = |text: &str| {
        use sha2::Digest as _;
        let hex: String = sha2::Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{hex}")
    };
    let packages: Vec<_> = sources
        .iter()
        .map(|(name, version)| {
            let purl = if name.starts_with("pkg:") {
                format!("{name}@{version}")
            } else {
                format!("pkg:deb/debian/{name}@{version}?os_name=debian&os_version=12")
            };
            serde_json::json!({"name": name, "externalRefs": [{"referenceType": "purl",
                "referenceLocator": purl}]})
        })
        .collect();
    let spdx = serde_json::json!({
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
    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "annotations": annotations,
        "manifests": [
            {"digest": child, "platform": {"os": "linux", "architecture": architecture}},
            {"digest": sha(&attestation), "platform": {"os": "unknown", "architecture": "unknown"},
             "annotations": {"vnd.docker.reference.type": "attestation-manifest", "vnd.docker.reference.digest": child}}
        ]
    })
    .to_string();
    let digest = sha(&index);
    const MANIFEST: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
    let get = |path: String, accept: &str, body: &str| Interaction {
        request: RecordedRequest {
            method: "GET".into(),
            url: format!("https://registry.example/v2/{repository}/{path}"),
            headers: BTreeMap::from([("accept".into(), vec![accept.into()])]),
            body: Body::Text(String::new()),
        },
        response: RecordedResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: Body::Text(body.into()),
        },
    };
    let interactions = vec![
        get(format!("manifests/{digest}"), MANIFEST, &index),
        get(
            format!("manifests/{}", sha(&attestation)),
            MANIFEST,
            &attestation,
        ),
        get(format!("blobs/{}", sha(&spdx)), "*/*", &spdx),
    ];
    (digest, interactions)
}

/// Only OSV can mark an image rebuild as a security update. A rebuild whose
/// image metadata claims a security fix, with no OSV match, gets no label and
/// no fixes; its twin with an OSV match gets both, under `security.apply`.
/// The twin is built for arm64 alone, so under the default platforms it is
/// compared on the first platform its index lists.
#[tokio::test]
async fn only_an_osv_match_marks_an_image_rebuild_as_a_security_fix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.json");
    let claim = serde_json::json!({
        "org.opencontainers.image.description": "Critical security fix",
        "org.opencontainers.image.title": "security release"
    });
    let none = serde_json::json!({});
    let (fixed_old, mut images) = simulated_image(
        "spec/fixed",
        "arm64",
        &[("openssl", "1"), ("pkg:golang/example.com/Lib", "v1.0.0")],
        none.clone(),
    );
    let (fixed_new, more) = simulated_image(
        "spec/fixed",
        "arm64",
        &[("openssl", "2"), ("pkg:golang/example.com/Lib", "v2.0.0")],
        none.clone(),
    );
    images.extend(more);
    let (claims_old, more) = simulated_image("spec/claims", "amd64", &[("zlib", "1")], none);
    images.extend(more);
    let (claims_new, more) = simulated_image("spec/claims", "amd64", &[("zlib", "2")], claim);
    images.extend(more);
    let dockerfile = format!(
        "FROM registry.example/spec/fixed:1.0@{fixed_old}\nFROM registry.example/spec/claims:1.0@{claims_old}\n"
    );
    let config = "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"dockerfile\" }\n";
    let mut interactions = vec![exchange(
        "POST",
        "https://api.github.com/graphql",
        &[GITHUB[0], GITHUB[1], ("content-type", "application/json")],
        Body::Json(
            json!({"query":patchula_engine::REPOSITORY_HEAD_QUERY,"variables":{"owner":"demo","name":"app"}}),
        ),
        200,
        json!({"data":{"repository":{"isPrivate":false,"defaultBranchRef":{"name":"main","target":{"__typename":"Commit","oid":"head","tree":{"oid":"tree"}}}}}}),
        None,
    )];
    interactions.push(github(
        "repos/demo/app/git/trees/tree?recursive=1",
        json!({"truncated":false,"tree":[
            {"path":"patchula.pkl","type":"blob","mode":"100644","sha":"config"},
            {"path":"Dockerfile","type":"blob","mode":"100644","sha":"dockerfile"}
        ]}),
        200,
        "tree",
        false,
    ));
    for (sha, text) in [("config", config), ("dockerfile", dockerfile.as_str())] {
        interactions.push(github(
            &format!("repos/demo/app/git/blobs/{sha}"),
            json!({"encoding":"base64","content":STANDARD.encode(text)}),
            200,
            sha,
            false,
        ));
    }
    for (repository, new) in [("spec/fixed", &fixed_new), ("spec/claims", &claims_new)] {
        interactions.push(exchange(
            "GET",
            &format!("https://registry.example/v2/{repository}/tags/list?n=1000"),
            &[("accept", "application/json")],
            Body::Text(String::new()),
            200,
            json!({"tags":["1.0"]}),
            None,
        ));
        let mut head = exchange(
            "HEAD",
            &format!("https://registry.example/v2/{repository}/manifests/1.0"),
            &[(
                "accept",
                "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json",
            )],
            Body::Text(String::new()),
            200,
            Value::Null,
            None,
        );
        head.response.body = Body::Text(String::new());
        head.response
            .headers
            .insert("docker-content-digest".into(), vec![new.to_string()]);
        interactions.push(head);
    }
    interactions.extend(images);
    let query = |name: &str, version: &str| json!({"package":{"ecosystem":"Debian:12","name":name},"version":version});
    interactions.push(exchange(
        "POST",
        "https://api.osv.dev/v1/querybatch",
        &[("accept", "application/json"), ("content-type", "application/json")],
        Body::Json(json!({"queries":[
            query("openssl", "1"), query("openssl", "2"), query("zlib", "1"), query("zlib", "2"),
            {"package":{"ecosystem":"Go","name":"example.com/Lib"},"version":"1.0.0"},
            {"package":{"ecosystem":"Go","name":"example.com/Lib"},"version":"2.0.0"}
        ]})),
        200,
        json!({"results":[{"vulns":[{"id":"DSA-5999-1","modified":"2026-10-01T00:00:00Z"}]},{},{},{},
            {"vulns":[{"id":"GO-2026-0001","modified":"2026-10-01T00:00:00Z"}]},{}]}),
        None,
    ));
    interactions.push(osv_record(
        "GO-2026-0001",
        json!({"id":"GO-2026-0001","modified":"2026-10-01T00:00:00Z",
            "database_specific":{"severity":"HIGH"},
            "affected":[{"package":{"ecosystem":"Go","name":"example.com/Lib"},
            "ranges":[{"type":"SEMVER","events":[{"introduced":"0"},{"fixed":"2.0.0"}]}]}]}),
    ));
    interactions.push(osv_record(
        "DSA-5999-1",
        json!({
            "id":"DSA-5999-1","modified":"2026-10-01T00:00:00Z","summary":"openssl security update",
            "aliases":["CVE-2026-0001"],
            "affected":[{"package":{"ecosystem":"Debian:12","name":"openssl"},
                "ranges":[{"type":"ECOSYSTEM","events":[{"introduced":"0"},{"fixed":"2"}]}]}]
        }),
    ));
    let cassette = Cassette {
        schema_version: 1,
        provenance: "Simulated from the GitHub, OCI distribution and OSV.dev API documentation"
            .into(),
        interactions,
    };
    patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Options::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert!(repo.warnings.is_empty(), "{:?}", repo.warnings);
    assert!(
        repo.lookup_failures.is_empty(),
        "{:?}",
        repo.lookup_failures
    );
    let deps = &repo.package_files[0].dependencies;
    let dep = |package: &str| deps.iter().find(|d| d.package == package).unwrap();
    let fixed = dep("registry.example/spec/fixed");
    let update = &fixed.updates[0];
    assert_eq!(update.new_digest.as_deref(), Some(fixed_new.as_str()));
    assert_eq!(update.fixes, ["DSA-5999-1", "GO-2026-0001"]);
    let policy = update.policy.as_ref().unwrap();
    assert!(policy.labels.contains(&"security".to_owned()));
    assert_eq!(policy.wait_hours, 0);
    let check = update.image.as_ref().unwrap();
    assert_eq!(check.state, patchula_report::ImageState::Checked);
    assert_eq!(check.platforms, ["linux/arm64"]);
    assert_eq!(check.fixed[0].package, "openssl");
    assert_eq!(check.fixed[0].new.as_deref(), Some("2"));
    let advisories = &fixed.metadata.as_ref().unwrap().advisories;
    assert_eq!(advisories.len(), 2);
    assert!(advisories.iter().any(|a| a.aliases == ["CVE-2026-0001"]));
    assert_eq!(check.fixed[1].package, "Go:example.com/Lib");
    assert_eq!(check.fixed[1].new.as_deref(), Some("2.0.0"));
    let claims = dep("registry.example/spec/claims");
    let update = &claims.updates[0];
    assert_eq!(update.new_digest.as_deref(), Some(claims_new.as_str()));
    assert!(update.fixes.is_empty());
    assert!(
        !update
            .policy
            .as_ref()
            .unwrap()
            .labels
            .contains(&"security".to_owned())
    );
    let check = update.image.as_ref().unwrap();
    assert_eq!(check.state, patchula_report::ImageState::Checked);
    assert_eq!(check.platforms, ["linux/amd64"]);
    assert!(claims.metadata.as_ref().unwrap().advisories.is_empty());
    replay.assert_finished().unwrap();
}

/// One image rebuild that leaves eight advisories behind and brings in seven.
/// Only the records in `read` are served, and those in `withdrawn` are
/// withdrawn; every one must be read, and nothing else.
async fn rebuild_with_many_advisories(
    withdrawn: &[&str],
    read: &[&str],
) -> patchula_report::Dependency {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.json");
    let none = serde_json::json!({});
    let (old, mut images) =
        simulated_image("spec/many", "amd64", &[("openssl", "1")], none.clone());
    let (new, more) = simulated_image("spec/many", "amd64", &[("openssl", "2")], none);
    images.extend(more);
    let dockerfile = format!("FROM registry.example/spec/many:1.0@{old}\n");
    let config = "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"dockerfile\" }\ndefaults { group = \"base-images\" }\nsecurity { imagePlatforms = new Listing { \"linux/amd64\" } }\n";
    let mut interactions = vec![exchange(
        "POST",
        "https://api.github.com/graphql",
        &[GITHUB[0], GITHUB[1], ("content-type", "application/json")],
        Body::Json(
            json!({"query":patchula_engine::REPOSITORY_HEAD_QUERY,"variables":{"owner":"demo","name":"app"}}),
        ),
        200,
        json!({"data":{"repository":{"isPrivate":false,"defaultBranchRef":{"name":"main","target":{"__typename":"Commit","oid":"head","tree":{"oid":"tree"}}}}}}),
        None,
    )];
    interactions.push(github(
        "repos/demo/app/git/trees/tree?recursive=1",
        json!({"truncated":false,"tree":[
            {"path":"patchula.pkl","type":"blob","mode":"100644","sha":"config"},
            {"path":"Dockerfile","type":"blob","mode":"100644","sha":"dockerfile"}
        ]}),
        200,
        "tree",
        false,
    ));
    for (sha, text) in [("config", config), ("dockerfile", dockerfile.as_str())] {
        interactions.push(github(
            &format!("repos/demo/app/git/blobs/{sha}"),
            json!({"encoding":"base64","content":STANDARD.encode(text)}),
            200,
            sha,
            false,
        ));
    }
    interactions.push(exchange(
        "GET",
        "https://registry.example/v2/spec/many/tags/list?n=1000",
        &[("accept", "application/json")],
        Body::Text(String::new()),
        200,
        json!({"tags":["1.0"]}),
        None,
    ));
    let mut head = exchange(
        "HEAD",
        "https://registry.example/v2/spec/many/manifests/1.0",
        &[(
            "accept",
            "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json",
        )],
        Body::Text(String::new()),
        200,
        Value::Null,
        None,
    );
    head.response.body = Body::Text(String::new());
    head.response
        .headers
        .insert("docker-content-digest".into(), vec![new.to_string()]);
    interactions.push(head);
    interactions.extend(images);
    let fixed: Vec<String> = std::iter::once("DSA-6000-1".to_owned())
        .chain((1..=7).map(|n| format!("DEBIAN-CVE-2025-{n}")))
        .collect();
    let introduced: Vec<String> = (1..=7).map(|n| format!("DEBIAN-CVE-2026-{n}")).collect();
    let listed = |ids: &[String]| -> Vec<Value> {
        ids.iter()
            .map(|id| json!({"id":id,"modified":"2026-10-01T00:00:00Z"}))
            .collect()
    };
    let query = |version: &str| json!({"package":{"ecosystem":"Debian:12","name":"openssl"},"version":version});
    interactions.push(exchange(
        "POST",
        "https://api.osv.dev/v1/querybatch",
        &[
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ],
        Body::Json(json!({"queries":[query("1"), query("2")]})),
        200,
        json!({"results":[{"vulns":listed(&fixed)},{"vulns":listed(&introduced)}]}),
        None,
    ));
    for id in read {
        let mut record = json!({"id":id,"modified":"2026-10-01T00:00:00Z","summary":format!("{id} summary"),
            "affected":[{"package":{"ecosystem":"Debian:12","name":"openssl"}}]});
        let severity = match *id {
            "DSA-6000-1" => Some("CRITICAL"),
            "DEBIAN-CVE-2025-3" => Some("MODERATE"),
            "DEBIAN-CVE-2025-2" => Some("LOW"),
            _ => None,
        };
        if let Some(severity) = severity {
            record["database_specific"] = json!({"severity":severity});
        }
        if withdrawn.contains(id) {
            record["withdrawn"] = json!("2026-10-02T00:00:00Z");
        }
        interactions.push(osv_record(id, record));
    }
    let cassette = Cassette {
        schema_version: 1,
        provenance: "Simulated from the GitHub, OCI distribution and OSV.dev API documentation"
            .into(),
        interactions,
    };
    patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Options::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    replay.assert_finished().unwrap();
    report.repositories[0].package_files[0].dependencies[0].clone()
}

const INTRODUCED_READ: [&str; 5] = [
    "DEBIAN-CVE-2026-7",
    "DEBIAN-CVE-2026-6",
    "DEBIAN-CVE-2026-5",
    "DEBIAN-CVE-2026-4",
    "DEBIAN-CVE-2026-3",
];

/// Every fix must have an active record. Only introduced details are sampled.
#[tokio::test]
async fn an_image_rebuild_verifies_every_fix_and_samples_introductions() {
    let read: Vec<&str> = [
        "DSA-6000-1",
        "DEBIAN-CVE-2025-7",
        "DEBIAN-CVE-2025-6",
        "DEBIAN-CVE-2025-5",
        "DEBIAN-CVE-2025-4",
        "DEBIAN-CVE-2025-3",
        "DEBIAN-CVE-2025-2",
        "DEBIAN-CVE-2025-1",
    ]
    .into_iter()
    .chain(INTRODUCED_READ)
    .collect();
    let dep = rebuild_with_many_advisories(&["DEBIAN-CVE-2025-4"], &read).await;
    let update = &dep.updates[0];
    assert_eq!(update.fixes.len(), 7, "{:?}", update.fixes);
    assert!(update.group.is_none());
    assert!(
        update
            .policy
            .as_ref()
            .unwrap()
            .labels
            .iter()
            .any(|l| l == "security")
    );
    assert!(!update.fixes.contains(&"DEBIAN-CVE-2025-4".to_owned()));
    let check = update.image.as_ref().unwrap();
    assert_eq!(check.fixed.len(), 7);
    let shown: Vec<_> = dep
        .metadata
        .as_ref()
        .unwrap()
        .advisories
        .iter()
        .map(|a| a.id.as_str())
        .collect();
    assert_eq!(shown.len(), 7, "{shown:?}");
    assert!(shown.iter().all(|id| read.contains(id)), "{shown:?}");
    assert_eq!(
        check.introduced[..2],
        ["DEBIAN-CVE-2026-7", "DEBIAN-CVE-2026-6"]
    );
    assert_eq!(check.introduced.len(), 7);
    assert_eq!(check.introduced_details.len(), 5);
}

/// Withdrawing the critical record leaves moderate, low and unrated
/// fixes visible while keeping the rebuild in its ordinary group.
#[tokio::test]
async fn routine_fixes_survive_without_priority_after_a_critical_withdrawal() {
    let first = [
        "DSA-6000-1",
        "DEBIAN-CVE-2025-7",
        "DEBIAN-CVE-2025-6",
        "DEBIAN-CVE-2025-5",
        "DEBIAN-CVE-2025-4",
    ];
    let read: Vec<&str> = first
        .into_iter()
        .chain([
            "DEBIAN-CVE-2025-3",
            "DEBIAN-CVE-2025-2",
            "DEBIAN-CVE-2025-1",
        ])
        .chain(INTRODUCED_READ)
        .collect();
    let dep = rebuild_with_many_advisories(&first, &read).await;
    let update = &dep.updates[0];
    assert!(update.fixes.is_empty());
    assert_eq!(update.group.as_deref(), Some("base-images"));
    assert!(
        !update
            .policy
            .as_ref()
            .unwrap()
            .labels
            .iter()
            .any(|l| l == "security")
    );
    let advisories = &dep.metadata.as_ref().unwrap().advisories;
    assert_eq!(advisories.len(), 3);
    assert_eq!(update.image.as_ref().unwrap().fixed.len(), 3);
    assert!(advisories.iter().all(|a| update.fixes_advisory(a)));
    assert_eq!(
        advisories
            .iter()
            .map(|a| (a.id.as_str(), a.severity))
            .collect::<Vec<_>>(),
        [
            ("DEBIAN-CVE-2025-1", None),
            ("DEBIAN-CVE-2025-2", Some(patchula_words::Severity::Low)),
            (
                "DEBIAN-CVE-2025-3",
                Some(patchula_words::Severity::Moderate)
            )
        ]
    );
}

/// A rebuild whose every fix turns out withdrawn is no security fix.
#[tokio::test]
async fn a_rebuild_whose_fixes_are_all_withdrawn_is_no_security_fix() {
    let fixes = [
        "DSA-6000-1",
        "DEBIAN-CVE-2025-7",
        "DEBIAN-CVE-2025-6",
        "DEBIAN-CVE-2025-5",
        "DEBIAN-CVE-2025-4",
        "DEBIAN-CVE-2025-3",
        "DEBIAN-CVE-2025-2",
        "DEBIAN-CVE-2025-1",
    ];
    let read: Vec<&str> = fixes.into_iter().chain(INTRODUCED_READ).collect();
    let dep = rebuild_with_many_advisories(&fixes, &read).await;
    let update = &dep.updates[0];
    assert!(update.fixes.is_empty(), "{:?}", update.fixes);
    assert!(
        !update
            .policy
            .as_ref()
            .unwrap()
            .labels
            .contains(&"security".to_owned())
    );
    assert!(update.image.as_ref().unwrap().fixed.is_empty());
    assert!(dep.metadata.as_ref().unwrap().advisories.is_empty());
}

/// OSV.dev failing leaves the image check unreadable with the API error as
/// its detail: a warning state, not a repository failure.
#[tokio::test]
async fn an_osv_failure_marks_the_image_check_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.json");
    let none = serde_json::json!({});
    let (old, mut images) = simulated_image("spec/app", "amd64", &[("zlib", "1")], none.clone());
    let (new, more) = simulated_image("spec/app", "amd64", &[("zlib", "2")], none);
    images.extend(more);
    let dockerfile = format!("FROM registry.example/spec/app:1.0@{old}\n");
    let config = "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"dockerfile\" }\n";
    let mut interactions = vec![exchange(
        "POST",
        "https://api.github.com/graphql",
        &[GITHUB[0], GITHUB[1], ("content-type", "application/json")],
        Body::Json(
            json!({"query":patchula_engine::REPOSITORY_HEAD_QUERY,"variables":{"owner":"demo","name":"app"}}),
        ),
        200,
        json!({"data":{"repository":{"isPrivate":false,"defaultBranchRef":{"name":"main","target":{"__typename":"Commit","oid":"head","tree":{"oid":"tree"}}}}}}),
        None,
    )];
    interactions.push(github(
        "repos/demo/app/git/trees/tree?recursive=1",
        json!({"truncated":false,"tree":[
            {"path":"patchula.pkl","type":"blob","mode":"100644","sha":"config"},
            {"path":"Dockerfile","type":"blob","mode":"100644","sha":"dockerfile"}
        ]}),
        200,
        "tree",
        false,
    ));
    for (sha, text) in [("config", config), ("dockerfile", dockerfile.as_str())] {
        interactions.push(github(
            &format!("repos/demo/app/git/blobs/{sha}"),
            json!({"encoding":"base64","content":STANDARD.encode(text)}),
            200,
            sha,
            false,
        ));
    }
    interactions.push(exchange(
        "GET",
        "https://registry.example/v2/spec/app/tags/list?n=1000",
        &[("accept", "application/json")],
        Body::Text(String::new()),
        200,
        json!({"tags":["1.0","1.1"]}),
        None,
    ));
    let mut head = exchange(
        "HEAD",
        "https://registry.example/v2/spec/app/manifests/1.0",
        &[(
            "accept",
            "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json",
        )],
        Body::Text(String::new()),
        200,
        Value::Null,
        None,
    );
    head.response.body = Body::Text(String::new());
    head.response
        .headers
        .insert("docker-content-digest".into(), vec![old.to_string()]);
    interactions.push(head);
    let mut head = exchange(
        "HEAD",
        "https://registry.example/v2/spec/app/manifests/1.1",
        &[(
            "accept",
            "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json",
        )],
        Body::Text(String::new()),
        200,
        Value::Null,
        None,
    );
    head.response.body = Body::Text(String::new());
    head.response
        .headers
        .insert("docker-content-digest".into(), vec![new.to_string()]);
    interactions.push(head);
    interactions.extend(images);
    let query = |name: &str, version: &str| json!({"package":{"ecosystem":"Debian:12","name":name},"version":version});
    interactions.push(exchange(
        "POST",
        "https://api.osv.dev/v1/querybatch",
        &[
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ],
        Body::Json(json!({"queries":[query("zlib", "1"), query("zlib", "2")]})),
        503,
        json!({"error":"backend error"}),
        None,
    ));
    let cassette = Cassette {
        schema_version: 1,
        provenance: "Simulated from the GitHub, OCI distribution and OSV.dev API documentation"
            .into(),
        interactions,
    };
    patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Options::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let dep = &repo.package_files[0].dependencies[0];
    let update = dep
        .updates
        .iter()
        .find(|u| u.image.is_some())
        .unwrap_or_else(|| panic!("no image update: {dep:?}"));
    let check = update.image.as_ref().unwrap();
    assert_eq!(
        check.state,
        patchula_report::ImageState::Unreadable,
        "{check:?}"
    );
    assert!(
        check.detail.as_deref().unwrap().contains("OSV.dev failed"),
        "{check:?}"
    );
    replay.assert_finished().unwrap();
}

/// A manifest read that fails for the current tag is a lookup failure naming
/// the tag; the repository stays complete.
#[tokio::test]
async fn a_failed_manifest_read_is_a_lookup_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.json");
    let none = serde_json::json!({});
    let (old, images) = simulated_image("spec/app", "amd64", &[("zlib", "1")], none);
    let dockerfile = format!("FROM registry.example/spec/app:1.0@{old}\n");
    let config = "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"dockerfile\" }\n";
    let mut interactions = vec![exchange(
        "POST",
        "https://api.github.com/graphql",
        &[GITHUB[0], GITHUB[1], ("content-type", "application/json")],
        Body::Json(
            json!({"query":patchula_engine::REPOSITORY_HEAD_QUERY,"variables":{"owner":"demo","name":"app"}}),
        ),
        200,
        json!({"data":{"repository":{"isPrivate":false,"defaultBranchRef":{"name":"main","target":{"__typename":"Commit","oid":"head","tree":{"oid":"tree"}}}}}}),
        None,
    )];
    interactions.push(github(
        "repos/demo/app/git/trees/tree?recursive=1",
        json!({"truncated":false,"tree":[
            {"path":"patchula.pkl","type":"blob","mode":"100644","sha":"config"},
            {"path":"Dockerfile","type":"blob","mode":"100644","sha":"dockerfile"}
        ]}),
        200,
        "tree",
        false,
    ));
    for (sha, text) in [("config", config), ("dockerfile", dockerfile.as_str())] {
        interactions.push(github(
            &format!("repos/demo/app/git/blobs/{sha}"),
            json!({"encoding":"base64","content":STANDARD.encode(text)}),
            200,
            sha,
            false,
        ));
    }
    interactions.push(exchange(
        "GET",
        "https://registry.example/v2/spec/app/tags/list?n=1000",
        &[("accept", "application/json")],
        Body::Text(String::new()),
        200,
        json!({"tags":["1.0","1.1"]}),
        None,
    ));
    for (tag, status, digest) in [("1.0", 500, old.as_str()), ("1.1", 500, "")] {
        let mut head = exchange(
            "HEAD",
            &format!("https://registry.example/v2/spec/app/manifests/{tag}"),
            &[(
                "accept",
                "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json",
            )],
            Body::Text(String::new()),
            status,
            Value::Null,
            None,
        );
        head.response.body = Body::Text(String::new());
        if status == 200 {
            head.response
                .headers
                .insert("docker-content-digest".into(), vec![digest.to_string()]);
        }
        interactions.push(head);
    }
    interactions.extend(images);
    let cassette = Cassette {
        schema_version: 1,
        provenance: "Simulated from the GitHub, OCI distribution and OSV.dev API documentation"
            .into(),
        interactions,
    };
    patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Options::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    let messages: Vec<_> = repo
        .lookup_failures
        .iter()
        .map(|f| f.message.clone())
        .collect();
    assert!(
        messages.iter().any(|m| m.starts_with("digest of 1.0:")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.starts_with("digest of 1.1:")),
        "{messages:?}"
    );
}

/// Everything [`source_repository`] serves for one pinned `1.0.0` image with
/// a `1.1.0` tag, whose config names `github.com/spec/source`.
fn labelled_image(extra: Vec<Interaction>) -> Vec<Interaction> {
    image_with_rules(extra, "security { images = false }")
}
fn image_with_rules(extra: Vec<Interaction>, rules: &str) -> Vec<Interaction> {
    let (old, new) = (digest('a'), digest('b'));
    let mut interactions = tagged_image(rules, &old, &new);
    interactions.extend(source_label(&old));
    interactions.extend(extra);
    interactions
}

const MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
fn source_label(child: &str) -> [Interaction; 2] {
    let blob = digest('c');
    [
        raw(
            &format!("https://registry.example/v2/spec/app/manifests/{child}"),
            MANIFESTS,
            Body::Json(json!({"config":{"digest":blob}})),
        ),
        raw(
            &format!("https://registry.example/v2/spec/app/blobs/{blob}"),
            "application/json",
            Body::Json(json!({"config":{"Labels":{
                "org.opencontainers.image.source":"https://github.com/spec/source"
            }}})),
        ),
    ]
}

fn tagged_image(rules: &str, old: &str, new: &str) -> Vec<Interaction> {
    let dockerfile = format!("FROM registry.example/spec/app:1.0.0@{old}\n");
    let config = format!(
        "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing {{ \"dockerfile\" }}\n{rules}\n"
    );
    let config = config.as_str();
    let mut interactions = vec![
        exchange(
            "POST",
            "https://api.github.com/graphql",
            &[GITHUB[0], GITHUB[1], ("content-type", "application/json")],
            Body::Json(
                json!({"query":patchula_engine::REPOSITORY_HEAD_QUERY,"variables":{"owner":"demo","name":"app"}}),
            ),
            200,
            json!({"data":{"repository":{"isPrivate":false,"defaultBranchRef":{"name":"main","target":{"__typename":"Commit","oid":"head","tree":{"oid":"tree"}}}}}}),
            None,
        ),
        github(
            "repos/demo/app/git/trees/tree?recursive=1",
            json!({"truncated":false,"tree":[
                {"path":"patchula.pkl","type":"blob","mode":"100644","sha":"config"},
                {"path":"Dockerfile","type":"blob","mode":"100644","sha":"dockerfile"}
            ]}),
            200,
            "tree",
            false,
        ),
    ];
    for (sha, text) in [("config", config), ("dockerfile", dockerfile.as_str())] {
        interactions.push(github(
            &format!("repos/demo/app/git/blobs/{sha}"),
            json!({"encoding":"base64","content":STANDARD.encode(text)}),
            200,
            sha,
            false,
        ));
    }
    interactions.push(exchange(
        "GET",
        "https://registry.example/v2/spec/app/tags/list?n=1000",
        &[("accept", "application/json")],
        Body::Text(String::new()),
        200,
        json!({"tags":["1.0.0","1.1.0"]}),
        None,
    ));
    for (tag, digest) in [("1.0.0", old), ("1.1.0", new)] {
        let mut head = exchange(
            "HEAD",
            &format!("https://registry.example/v2/spec/app/manifests/{tag}"),
            &[("accept", MANIFESTS)],
            Body::Text(String::new()),
            200,
            Value::Null,
            None,
        );
        head.response.body = Body::Text(String::new());
        head.response
            .headers
            .insert("docker-content-digest".into(), vec![digest.to_owned()]);
        interactions.push(head);
    }
    interactions
}
fn digest(hex: char) -> String {
    format!("sha256:{}", hex.to_string().repeat(64))
}
fn published(status: u16, advisories: Value) -> Interaction {
    exchange(
        "GET",
        "https://api.github.com/repos/spec/source/security-advisories?per_page=100&state=published",
        GITHUB,
        Body::Text(String::new()),
        status,
        advisories,
        None,
    )
}
fn repository_advisory(id: &str, affected: &str, patched: &str) -> Value {
    json!({"ghsa_id":id,"cve_id":null,"updated_at":"2026-10-01T00:00:00Z",
        "summary":"A flaw in the app","severity":"medium",
        "vulnerabilities":[{"package":{"ecosystem":"other","name":"app"},
            "vulnerable_version_range":affected,"patched_versions":patched}]})
}
/// Looks `demo/app` up over `interactions`, returning its report and the
/// engine that read it.
async fn source_repository(
    dir: &tempfile::TempDir,
    interactions: Vec<Interaction>,
) -> (patchula_report::Repository, Engine, Arc<Replay>) {
    let path = dir.path().join("spec.json");
    let cassette = Cassette {
        schema_version: 1,
        provenance: "Simulated from the GitHub and OCI distribution API documentation".into(),
        interactions,
    };
    patchula_testkit::save(&path, &cassette, &Default::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_versions_host(false)
        .with_advisories();
    let mut report = engine
        .lookup_at(
            Options {
                repositories: vec!["demo/app".into()],
                ..Options::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    (report.repositories.remove(0), engine, replay)
}

/// An advisory only the image's source repository publishes marks the tag
/// that fixes it. One whose fix the image never shipped, and one whose
/// versions can't be read, mark nothing. The poller reads the same listing.
#[tokio::test]
async fn a_source_repositorys_own_advisory_marks_the_image_update_that_fixes_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut advisories = vec![
        repository_advisory("GHSA-aaaa-aaaa-aaaa", "<= 1.0.0", "1.1.0"),
        repository_advisory("GHSA-bbbb-bbbb-bbbb", "< 7.2.0", "7.2.0"),
        repository_advisory("GHSA-cccc-cccc-cccc", "all versions", "1.1.0"),
    ];
    let first = published(200, json!(advisories));
    let unchanged = published(200, json!(advisories));
    advisories.push(repository_advisory(
        "GHSA-dddd-dddd-dddd",
        "< 1.1.0",
        "1.1.0",
    ));
    let changed = published(200, json!(advisories));
    let (repo, engine, replay) =
        source_repository(&dir, labelled_image(vec![first, unchanged, changed])).await;
    assert!(repo.warnings.is_empty(), "{:?}", repo.warnings);
    let dep = &repo.package_files[0].dependencies[0];
    let update = dep
        .updates
        .iter()
        .find(|u| u.new_version.as_deref() == Some("1.1.0"))
        .unwrap_or_else(|| panic!("no update: {dep:?}"));
    assert_eq!(update.fixes, ["GHSA-aaaa-aaaa-aaaa"]);
    let policy = update.policy.as_ref().unwrap();
    assert!(policy.labels.contains(&"security".to_owned()));
    assert_eq!(policy.wait_hours, 0);
    let known = &dep.metadata.as_ref().unwrap().advisories;
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].fixed_in.as_deref(), Some("1.1.0"));
    assert_eq!(known[0].severity, Some(patchula_words::Severity::Moderate));
    assert_eq!(
        known[0].url,
        "https://github.com/spec/source/security/advisories/GHSA-aaaa-aaaa-aaaa"
    );

    let keys = [r#"["GitHub repository","spec/source",""]"#.to_owned()];
    let mut seen = Vec::new();
    for _ in 0..2 {
        match engine
            .poll_advisories(&keys, false)
            .await
            .unwrap()
            .remove(0)
        {
            patchula_cache::watch::Poll::Observed { content } => seen.push(content),
            _ => panic!("the listing was not read"),
        }
    }
    let listing = |ids: &[&str]| {
        let rows: Vec<(String, String)> = ids
            .iter()
            .map(|id| ((*id).to_owned(), "2026-10-01T00:00:00Z".to_owned()))
            .collect();
        patchula_manager::hash_json(&Some(rows)).unwrap()
    };
    let ids = [
        "GHSA-aaaa-aaaa-aaaa",
        "GHSA-bbbb-bbbb-bbbb",
        "GHSA-cccc-cccc-cccc",
        "GHSA-dddd-dddd-dddd",
    ];
    assert_eq!(seen, [listing(&ids[..3]), listing(&ids)]);
    replay.assert_finished().unwrap();
}

/// A repository this run can't see publishes nothing; any other failure is
/// a warning on the image, and the update is proposed all the same.
#[tokio::test]
async fn unreadable_repository_advisories_are_a_warning_unless_not_found() {
    for (status, warnings) in [(404, 0), (403, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let (repo, _, replay) = source_repository(
            &dir,
            labelled_image(vec![published(status, json!({"message":"no"}))]),
        )
        .await;
        assert_eq!(repo.status, patchula_report::Status::Complete);
        assert_eq!(repo.warnings.len(), warnings, "{:?}", repo.warnings);
        let updates = &repo.package_files[0].dependencies[0].updates;
        let update = updates
            .iter()
            .find(|u| u.new_version.as_deref() == Some("1.1.0"));
        assert!(update.unwrap().fixes.is_empty());
        replay.assert_finished().unwrap();
    }
}

#[tokio::test]
async fn a_security_only_image_still_reads_the_catalog_and_ignores_sibling_products() {
    let dir = tempfile::tempdir().unwrap();
    let mut sibling = repository_advisory("GHSA-bbbb-bbbb-bbbb", "< 1.1.0", "1.1.0");
    sibling["vulnerabilities"][0]["package"]["name"] = json!("worker");
    let mut later = repository_advisory("GHSA-cccc-cccc-cccc", "< 1.1.0", "1.1.0");
    let mut next = repository_advisory("GHSA-dddd-dddd-dddd", ">= 1.1.0, < 1.1.1", "1.1.1");
    later["vulnerabilities"]
        .as_array_mut()
        .unwrap()
        .push(next["vulnerabilities"][0].take());
    let advisory = repository_advisory("GHSA-aaaa-aaaa-aaaa", "< 1.1.0", "1.1.0");
    let mut ambiguous = repository_advisory("GHSA-eeee-eeee-eeee", "< 1.1.0", "1.1.0");
    let mut unclear = repository_advisory("GHSA-ffff-ffff-ffff", "all versions", "");
    ambiguous["vulnerabilities"]
        .as_array_mut()
        .unwrap()
        .push(unclear["vulnerabilities"][0].take());
    let extra = vec![published(200, json!([advisory, sibling, later, ambiguous]))];
    let mut interactions = image_with_rules(
        extra,
        "defaults { active = false }\nsecurity { images = false\n apply { active = true } }",
    );
    // Digest-only updates are off. Only the proposed tag needs a HEAD.
    interactions.retain(|i| i.request.method != "HEAD" || !i.request.url.ends_with("/1.0.0"));
    let (repo, _, replay) = source_repository(&dir, interactions).await;
    assert!(repo.warnings.is_empty(), "{repo:?}");
    let dep = &repo.package_files[0].dependencies[0];
    assert_eq!(dep.updates.len(), 1, "{dep:?}");
    assert_eq!(dep.updates[0].new_digest, Some(digest('b')));
    assert_eq!(dep.updates[0].fixes, ["GHSA-aaaa-aaaa-aaaa"]);
    assert_eq!(dep.metadata.as_ref().unwrap().advisories.len(), 2);
    replay.assert_finished().unwrap();
}

#[tokio::test]
async fn a_missing_pin_cannot_borrow_the_current_tags_source() {
    let dir = tempfile::tempdir().unwrap();
    let mut interactions = tagged_image("security { images = false }", &digest('a'), &digest('b'));
    let head = interactions
        .iter_mut()
        .find(|i| i.request.url.ends_with("/1.0.0"))
        .unwrap();
    head.response
        .headers
        .insert("docker-content-digest".into(), vec![digest('d')]);
    let mut gone = raw(
        &format!(
            "https://registry.example/v2/spec/app/manifests/{}",
            digest('a')
        ),
        MANIFESTS,
        Body::Text(String::new()),
    );
    gone.response.status = 404;
    interactions.push(gone);
    let (repo, _, replay) = source_repository(&dir, interactions).await;
    assert_eq!(repo.warnings.len(), 1, "{repo:?}");
    let dep = &repo.package_files[0].dependencies[0];
    assert!(!dep.updates.is_empty());
    assert!(dep.updates.iter().all(|u| u.fixes.is_empty()));
    replay.assert_finished().unwrap();
}

#[tokio::test]
async fn an_arm_only_pins_sbom_identifies_the_affected_module_before_proposals() {
    let dir = tempfile::tempdir().unwrap();
    let module = "github.com/spec/source/backend";
    let purl = format!("pkg:golang/{module}");
    let image = |version| simulated_image("spec/app", "arm64", &[(&purl, version)], json!({}));
    let (old, before) = image("v1.0.0");
    let (new, after) = image("v1.1.0");
    let mut interactions = tagged_image("", &old, &new);
    let Body::Text(index) = &before[0].response.body else {
        unreachable!()
    };
    let index: Value = serde_json::from_str(index).unwrap();
    let child = index["manifests"][0]["digest"].as_str().unwrap();
    interactions.extend(source_label(child));
    interactions.extend(before);
    interactions.extend(after);
    let mut advisory = repository_advisory("GHSA-aaaa-aaaa-aaaa", "< 1.1.0", "1.1.0");
    advisory["vulnerabilities"][0]["package"] = json!({"ecosystem":"go","name":module});
    interactions.push(published(200, json!([advisory])));
    interactions.push(exchange(
        "POST",
        "https://api.osv.dev/v1/querybatch",
        &[
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ],
        Body::Json(json!({"queries":[
            {"package":{"ecosystem":"Go","name":module},"version":"1.0.0"},
            {"package":{"ecosystem":"Go","name":module},"version":"1.1.0"}
        ]})),
        200,
        json!({"results":[{},{}]}),
        None,
    ));
    let (repo, _, replay) = source_repository(&dir, interactions).await;
    assert!(repo.warnings.is_empty(), "{repo:?}");
    let dep = &repo.package_files[0].dependencies[0];
    let update = &dep.updates[0];
    assert_eq!(update.fixes, ["GHSA-aaaa-aaaa-aaaa"], "{dep:?}");
    assert_eq!(update.image.as_ref().unwrap().platforms, ["linux/arm64"]);
    replay.assert_finished().unwrap();
}
