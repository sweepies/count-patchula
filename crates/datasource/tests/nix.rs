//! Flake inputs through stand-ins for GitHub, NixOS's channel server and
//! `nix flake prefetch`: nothing here starts nix or reaches the network.
use patchula_cache::Cache;
use patchula_datasource::{Client, Error, Flakes};
use patchula_http::{Exchange, Transport};
use patchula_words::Source;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

struct NoNetwork;
impl Transport for NoNetwork {
    fn send(&self, _: reqwest::Request) -> Exchange<'_> {
        panic!("flake lookups must not reach the network directly")
    }
}

/// Answers every prefetch with one output and records the references.
struct Prefetch {
    output: &'static str,
    calls: Mutex<Vec<(String, Option<String>)>>,
}
impl Flakes for Prefetch {
    fn prefetch<'a>(
        &'a self,
        reference: &'a str,
        token: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>> {
        self.calls
            .lock()
            .unwrap()
            .push((reference.into(), token.map(str::to_owned)));
        Box::pin(async move { Ok(self.output.as_bytes().to_vec()) })
    }
}

async fn client(flakes: Option<Arc<Prefetch>>) -> Client {
    client_over(flakes, Arc::new(NoNetwork)).await
}
async fn client_over(flakes: Option<Arc<Prefetch>>, transport: Arc<dyn Transport>) -> Client {
    let cache = Cache::open(":memory:", patchula_cache::Options::default())
        .await
        .unwrap();
    let github = patchula_github::Client::with_transport(
        "token",
        cache.clone(),
        patchula_github::Options::default(),
        transport.clone(),
    )
    .unwrap();
    let client = Client::new(
        github,
        patchula_datasource::cached(cache.clone(), transport, 2).unwrap(),
        cache,
    );
    match flakes {
        Some(flakes) => client.with_nix(flakes),
        None => client,
    }
}

/// The catalog is the one revision nix resolved, dated by `lastModified` so
/// release-age rules apply, and reused for an hour.
#[tokio::test]
async fn a_flake_reference_resolves_to_its_locked_revision() {
    let flakes = Arc::new(Prefetch {
        output: r#"{"hash":"sha256-x","locked":{"lastModified":1792773339,"owner":"NixOS","repo":"nixpkgs","rev":"3ec636362e1816bc2f0888fa0fa2c69f1bc9e504","type":"github"},"original":{"owner":"NixOS","ref":"nixos-unstable","repo":"nixpkgs","type":"github"}}"#,
        calls: Mutex::new(Vec::new()),
    });
    let client = client(Some(flakes.clone())).await;
    let reference = "git+https://example.com/nixpkgs.git?ref=nixos-unstable";
    for _ in 0..2 {
        let catalog = client
            .lookup(&patchula_config::PackageId::public(Source::Nix, reference))
            .await
            .unwrap();
        let [version] = catalog.versions.as_slice() else {
            panic!("one version expected: {:?}", catalog.versions);
        };
        assert_eq!(version.version, "3ec636362e1816bc2f0888fa0fa2c69f1bc9e504");
        assert_eq!(version.digest.as_deref(), Some(version.version.as_str()));
        assert_eq!(
            version.published_at,
            patchula_datasource::Published::parse("2026-10-23T16:35:39Z")
        );
    }
    assert_eq!(flakes.calls.lock().unwrap().len(), 1);
}

/// An input without a revision, such as a tarball, is identified by its NAR
/// hash; without a tool store there is no lookup at all.
#[tokio::test]
async fn tarballs_use_their_nar_hash_and_lookups_need_the_store() {
    let flakes = Arc::new(Prefetch {
        output: r#"{"hash":"sha256-tarball","locked":{"type":"tarball","url":"https://example.com/a.tar.gz"}}"#,
        calls: Mutex::new(Vec::new()),
    });
    let catalog = client(Some(flakes))
        .await
        .lookup(&patchula_config::PackageId::public(
            Source::Nix,
            "tarball+https://example.com/a.tar.gz",
        ))
        .await
        .unwrap();
    assert_eq!(catalog.versions[0].version, "sha256-tarball");
    assert!(catalog.versions[0].published_at.is_none());
    assert!(matches!(
        client(None)
            .await
            .lookup(&patchula_config::PackageId::public(
                Source::Nix,
                "gitlab:NixOS/nixpkgs"
            ))
            .await,
        Err(Error::NoNix)
    ));
}

/// GitHub's commit endpoint and the channel server's redirect, by path.
struct Upstreams;
impl Transport for Upstreams {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        let (status, link, body) = match (request.url().host_str(), request.url().path()) {
            (Some("api.github.com"), "/repos/NixOS/nixpkgs/commits/nixos-unstable") => (
                200,
                None,
                r#"{"sha":"3ec636362e1816bc2f0888fa0fa2c69f1bc9e504","commit":{"author":{"date":"2020-01-01T00:00:00Z"},"committer":{"date":"2026-10-23T16:35:39Z"}}}"#,
            ),
            (Some("channels.nixos.org"), "/nixos-unstable/nixexprs.tar.xz") => (
                302,
                Some(
                    "<https://releases.nixos.org/a/nixexprs.tar.xz?rev=1e69be93f90631933f1b6cb823bc985c152d2575&lastModified=1792773339>; rel=\"immutable\"",
                ),
                "",
            ),
            (Some("channels.nixos.org"), _) => (302, None, ""),
            other => panic!("unexpected request {other:?}"),
        };
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(link) = link {
            headers.insert("link", link.parse().unwrap());
        }
        Box::pin(async move {
            Ok(patchula_http::Response {
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                headers,
                body: body.as_bytes().into(),
                stale: None,
            })
        })
    }
}

/// GitHub and the channel server name a revision and its date themselves, so
/// nix, which would unpack all of nixpkgs for them, runs only for a channel
/// that names none.
#[tokio::test]
async fn nix_runs_only_where_the_upstream_names_no_revision() {
    let flakes = Arc::new(Prefetch {
        output: r#"{"hash":"sha256-x","locked":{"type":"tarball","url":"https://example.com"}}"#,
        calls: Mutex::new(Vec::new()),
    });
    let client = client_over(Some(flakes.clone()), Arc::new(Upstreams)).await;
    let lookup = async |reference: &str| {
        let catalog = client
            .lookup(&patchula_config::PackageId::public(Source::Nix, reference))
            .await
            .unwrap();
        (
            catalog.versions[0].version.clone(),
            catalog.versions[0].published_at,
        )
    };
    let dated = patchula_datasource::Published::parse("2026-10-23T16:35:39Z");
    assert_eq!(
        lookup("github:NixOS/nixpkgs/nixos-unstable").await,
        ("3ec636362e1816bc2f0888fa0fa2c69f1bc9e504".into(), dated)
    );
    assert_eq!(
        lookup("tarball+https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz").await,
        ("1e69be93f90631933f1b6cb823bc985c152d2575".into(), dated)
    );
    assert!(flakes.calls.lock().unwrap().is_empty());
    let unnamed = "tarball+https://channels.nixos.org/nixos-24.05/nixexprs.tar.xz";
    assert_eq!(lookup(unnamed).await, ("sha256-x".into(), None));
    assert_eq!(flakes.calls.lock().unwrap()[0].0, unnamed);
}
