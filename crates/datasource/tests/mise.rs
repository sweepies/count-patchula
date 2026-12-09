//! Independent, offline source payloads; no installed mise or network in tests.
use patchula_cache::Cache;
use patchula_datasource::Client;
use patchula_testkit::{Body, Cassette, Interaction, RecordedRequest, RecordedResponse, Replay};
use patchula_words::Source;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

#[tokio::test]
async fn pypi_uses_real_metadata_shapes_and_fresh_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mise.json");
    let interactions = [
        ("https://pypi.org/pypi/spec-cli/json", json!({"releases":{
            "1.0.0":[{"upload_time_iso_8601":"2026-10-01T09:00:00Z","yanked":false}],
            "1.1.0":[{"upload_time_iso_8601":"2026-10-14T11:00:00Z","yanked":true}, {"upload_time_iso_8601":"2026-10-14T10:00:00Z","yanked":true}],
            "1.2.0":[]
        }})),
    ].into_iter().map(|(url,value)| Interaction {
        request: RecordedRequest { method: "GET".into(), url: url.into(), headers: BTreeMap::from([("accept".into(), vec!["application/json".into()])]), body: Body::Text(String::new()) },
        response: RecordedResponse { status: 200, headers: BTreeMap::from([("etag".into(), vec!["metadata".into()]), ("cache-control".into(), vec!["public,max-age=300".into()])]), body: Body::Json(value) },
    }).collect();
    patchula_testkit::save(
        &path,
        &Cassette {
            schema_version: 1,
            provenance: "Independently simulated from PyPI JSON API documentation".into(),
            interactions,
        },
        &patchula_testkit::Redactor::default(),
    )
    .unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let github = patchula_github::Client::with_transport(
        "offline",
        cache.clone(),
        Default::default(),
        replay.clone(),
    )
    .unwrap();
    let http = patchula_datasource::cached(cache.clone(), replay.clone(), 4).unwrap();
    let client = Client::new(github, http.clone(), cache).with_versions_host(false);
    let pypi = client
        .lookup(&patchula_config::PackageId::public(
            Source::Pypi,
            "spec-cli",
        ))
        .await
        .unwrap();
    assert_eq!(pypi.versions.len(), 2);
    assert!(pypi.versions[0].yanked);
    assert_eq!(
        pypi.versions[0].published_at,
        patchula_datasource::Published::parse("2026-10-14T10:00:00Z")
    );
    assert_eq!(http.stats().requests, 1);
    replay.assert_finished().unwrap();
    assert!(
        client
            .lookup(&patchula_config::PackageId::public(
                Source::Pypi,
                "../unsafe"
            ))
            .await
            .is_err()
    );
    // A registry the Count cannot look the package up in fails it, saying
    // what the repository set, without a request.
    let refused = client
        .lookup(&patchula_config::PackageId {
            source: Source::Mise,
            registry: Some(patchula_config::Registry::Named(
                "settings in mise.toml may move where mise installs it from".into(),
            )),
            name: "rust".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "cannot look up rust where the repository says it comes from: \
         settings in mise.toml may move where mise installs it from"
    );
    let runners = client
        .lookup(&patchula_config::PackageId::public(
            Source::GithubRunners,
            "ubuntu-arm",
        ))
        .await
        .unwrap();
    assert!(runners.versions.iter().any(|v| v.version == "24.04"));
    assert!(
        runners
            .versions
            .iter()
            .all(|v| v.digest.is_none() && v.published_at.is_none())
    );
}

#[tokio::test]
async fn no_cache_revalidates_fresh_validators_and_304_retains_body() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conditional.json");
    let url = "https://registry.npmjs.org/spec-metadata";
    let interactions = [None, Some("version")]
        .into_iter()
        .map(|etag| {
            let mut headers = BTreeMap::from([("accept".into(), vec!["application/json".into()])]);
            if let Some(etag) = etag {
                headers.insert("if-none-match".into(), vec![etag.into()]);
            }
            Interaction {
                request: RecordedRequest {
                    method: "GET".into(),
                    url: url.into(),
                    headers,
                    body: Body::Text(String::new()),
                },
                response: RecordedResponse {
                    status: if etag.is_some() { 304 } else { 200 },
                    headers: BTreeMap::from([
                        ("etag".into(), vec!["version".into()]),
                        ("cache-control".into(), vec!["max-age=300,no-cache".into()]),
                    ]),
                    body: if etag.is_some() {
                        Body::Text(String::new())
                    } else {
                        Body::Json(json!({"value":"retained"}))
                    },
                },
            }
        })
        .collect();
    patchula_testkit::save(
        &path,
        &Cassette {
            schema_version: 1,
            provenance: "Independently simulated HTTP no-cache revalidation".into(),
            interactions,
        },
        &Default::default(),
    )
    .unwrap();
    let replay = Arc::new(Replay::open(&path, Default::default()).unwrap());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let http = patchula_datasource::cached(cache, replay.clone(), 4).unwrap();
    let first = http.get(url, "application/json").await.unwrap();
    let next = http.get(url, "application/json").await.unwrap();
    assert_eq!(first.body, next.body);
    assert_eq!(http.stats().not_modified, 1);
    replay.assert_finished().unwrap();
}
