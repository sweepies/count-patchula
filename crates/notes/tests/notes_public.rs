//! Public source evidence. Normal execution is strictly offline replay.
#![forbid(unsafe_code)]
use patchula_cache::Cache;
use patchula_datasource::Client;
use patchula_http::Network;
use patchula_testkit::Redactor;
use patchula_words::Source;
use std::{path::Path, sync::Arc};

#[tokio::test]
async fn public_note_sources_and_release_range() {
    let recording = patchula_testkit::recording();
    let token = if recording {
        std::env::var(patchula_testkit::GH_TOKEN_VAR).expect("recording requires GH_TOKEN")
    } else {
        "offline-public-token".into()
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/notes/public-notes.json");
    let transport = patchula_testkit::from_env(
        &path,
        Redactor::default().with_literals([token.clone()]),
        || Ok(Arc::new(Network::new()?)),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let github = patchula_github::Client::with_transport(
        &token,
        cache.clone(),
        Default::default(),
        transport.clone(),
    )
    .unwrap();
    let http = patchula_datasource::cached(cache.clone(), transport, 4).unwrap();
    let client =
        patchula_notes::Client::new(Client::new(github, http, cache).with_versions_host(false));
    for (source, package, version, repo) in [
        (Source::Npm, "@babel/code-frame", "7.27.1", "babel/babel"),
        (Source::Crates, "heck", "0.5.0", "withoutboats/heck"),
        (Source::Go, "rsc.io/quote", "v1.5.2", "rsc/quote"),
        (Source::Pypi, "idna", "3.10", "kjd/idna"),
        (Source::Docker, "ghcr.io/jqlang/jq", "1.8.1", "jqlang/jq"),
        (Source::Docker, "redis", "7.4.11-alpine", "redis/redis"),
        (Source::Mise, "node", "22.23.3", "nodejs/node"),
    ] {
        let found = client
            .source_repository(
                &patchula_config::PackageId::public(source, package),
                version,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.github.as_deref(), Some(repo), "{package}");
        if source == Source::Npm {
            assert_eq!(
                found.directory.as_deref(),
                Some("packages/babel-code-frame")
            );
        }
        if package == "ghcr.io/jqlang/jq" {
            assert!(found.image_version.is_some());
        }
    }
    for _ in 0..2 {
        let notes = client
            .release_notes(
                &patchula_config::PackageId::public(Source::Go, "github.com/google/uuid"),
                "v1.5.0",
                "v1.6.0",
            )
            .await
            .unwrap();
        assert_eq!(
            notes
                .sections
                .iter()
                .map(|s| s.version.as_str())
                .collect::<Vec<_>>(),
            ["1.6.0"]
        );
        assert!(
            notes
                .compare
                .as_ref()
                .unwrap()
                .ends_with("/compare/v1.5.0...v1.6.0")
        );
        let text = notes.render(
            "github.com/google/uuid",
            patchula_notes::Naming::Only,
            12_000,
        );
        assert!(text.contains("1.6.0"));
    }
}
