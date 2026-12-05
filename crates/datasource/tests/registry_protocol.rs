//! Independently simulated protocol edge cases, never live HTTP.
use patchula_cache::Cache;
use patchula_datasource::{Client, StaleKey};
use patchula_http::{Cached, Exchange, Response, Transport};
use patchula_words::Source;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

struct Steps(Mutex<VecDeque<(String, Response)>>);
impl Transport for Steps {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        // Sources fan out reads (Go's `.info` dating, for one), so the
        // requests and each URL's own sequence are under test, not the
        // interleaving of different URLs.
        let mut steps = self.0.lock().unwrap();
        let at = steps
            .iter()
            .position(|(url, _)| url == request.url().as_str())
            .unwrap_or_else(|| panic!("unexpected network read: {}", request.url()));
        let (_, response) = steps.remove(at).unwrap();
        drop(steps);
        if response.status == 304 {
            assert_eq!(request.headers()["if-none-match"], "\"tags\"");
        }
        Box::pin(async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            Ok(response)
        })
    }
}
fn response(status: u16, body: &str, headers: &[(&str, &str)]) -> Response {
    Response {
        status: reqwest::StatusCode::from_u16(status).unwrap(),
        body: body.as_bytes().to_vec(),
        headers: headers
            .iter()
            .map(|(k, v)| {
                (
                    reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    v.parse().unwrap(),
                )
            })
            .collect(),
        stale: None,
    }
}
/// Docker Hub's anonymous token for `image`, which a cold read mints first.
fn hub_token(image: &str) -> (String, Response) {
    (
        format!(
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2F{image}%3Apull"
        ),
        response(
            200,
            r#"{"token":"anonymous-fixture","expires_in":300}"#,
            &[],
        ),
    )
}
async fn client(transport: Arc<Steps>, dir: &std::path::Path) -> Client {
    let cache = Cache::open(dir.join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let github = patchula_github::Client::with_transport(
        "offline",
        cache.clone(),
        Default::default(),
        transport.clone(),
    )
    .unwrap();
    Client::new(
        github,
        Cached::with_options(
            cache.clone(),
            transport,
            patchula_http::Options {
                registry_retries: 0,
                ..patchula_datasource::http_options()
            },
        )
        .unwrap(),
        cache,
    )
    .with_versions_host(false)
}
#[tokio::test]
async fn lexical_pagination_is_complete_and_conditional_links_survive_304() {
    let a = "https://registry.example/v2/spec/image/tags/list?n=1000";
    let b = "https://registry.example/v2/spec/image/tags/list?n=1000&last=1.0";
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            a.into(),
            response(
                200,
                r#"{"tags":["1.0"]}"#,
                &[
                    ("etag", "\"tags\""),
                    ("cache-control", "no-cache"),
                    (
                        "link",
                        "</v2/spec/image/tags/list?n=1000&last=1.0>; rel=\"next\"",
                    ),
                ],
            ),
        ),
        (
            b.into(),
            response(
                200,
                r#"{"tags":["2.0-alpine","2.0-bookworm"]}"#,
                &[("etag", "\"tags\""), ("cache-control", "no-cache")],
            ),
        ),
        (a.into(), response(304, "", &[])),
        (b.into(), response(304, "", &[])),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    for _ in 0..2 {
        assert_eq!(
            client
                .lookup(&patchula_config::PackageId::public(
                    Source::Docker,
                    "registry.example/spec/image"
                ))
                .await
                .unwrap()
                .versions
                .len(),
            3
        );
    }
    assert!(steps.0.lock().unwrap().is_empty());
}
#[tokio::test]
async fn rate_limit_and_foreign_pagination_are_explicit() {
    for (response, expected) in [
        (
            response(429, "{}", &[("retry-after", "42")]),
            "retry after 42",
        ),
        (
            response(
                200,
                r#"{"tags":["1.0"]}"#,
                &[(
                    "link",
                    "<https://other.invalid/v2/spec/image/tags/list>; rel=\"next\"",
                )],
            ),
            "invalid package",
        ),
        // A malformed Link header is an invalid payload, not a GitHub
        // pagination failure.
        (
            response(200, r#"{"tags":["1.0"]}"#, &[("link", "not a link header")]),
            "invalid package",
        ),
    ] {
        let steps = Arc::new(Steps(Mutex::new(VecDeque::from([(
            "https://registry.example/v2/spec/image/tags/list?n=1000".into(),
            response,
        )]))));
        let dir = tempfile::tempdir().unwrap();
        assert!(
            client(steps, dir.path())
                .await
                .lookup(&patchula_config::PackageId::public(
                    Source::Docker,
                    "registry.example/spec/image"
                ))
                .await
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
    }
}

#[tokio::test]
async fn rate_limited_catalogs_and_digests_reuse_cache_without_refreshing_it() {
    let tags = "https://registry-1.docker.io/v2/library/spec/tags/list?n=50000";
    let manifest = "https://registry-1.docker.io/v2/library/spec/manifests/1.0";
    let digest = format!("sha256:{}", "a".repeat(64));
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        hub_token("spec"),
        (
            tags.into(),
            response(
                200,
                r#"{"tags":["1.0"]}"#,
                &[("etag", "\"tags\""), ("cache-control", "no-cache")],
            ),
        ),
        (
            manifest.into(),
            response(
                200,
                "",
                &[("etag", "\"tags\""), ("docker-content-digest", &digest)],
            ),
        ),
        (manifest.into(), response(304, "", &[])),
        (
            tags.into(),
            response(429, "", &[("ratelimit-remaining", "0;w=21600")]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let sources = client(steps.clone(), dir.path()).await;
    sources
        .lookup(&patchula_config::PackageId::public(Source::Docker, "spec"))
        .await
        .unwrap();
    assert_eq!(
        sources.registry_digest("spec", "1.0").await.unwrap(),
        digest
    );
    // An unchanged HEAD validator resolves the pinned digest without downloading a manifest.
    assert_eq!(
        sources.registry_digest("spec", "1.0").await.unwrap(),
        digest
    );
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let key = patchula_cache::HttpKey::new(
        "GET",
        tags,
        std::collections::BTreeMap::from([("accept".into(), "application/json".into())]),
    )
    .unwrap()
    .representation(&patchula_datasource::OCI_TAGS.representation());
    let fetched = cache.http_get(&key).await.unwrap().unwrap().fetched_at;
    assert_eq!(
        sources
            .lookup(&patchula_config::PackageId::public(Source::Docker, "spec"))
            .await
            .unwrap()
            .versions
            .len(),
        1
    );
    // Shared quota blocks subsequent network reads, but not cached results.
    assert_eq!(
        sources.registry_digest("spec", "1.0").await.unwrap(),
        digest
    );
    let stale = sources.registry_stale("docker.io/library/spec").await;
    assert_eq!(stale[&StaleKey::CATALOG], fetched);
    assert!(stale.contains_key(&StaleKey::digest("1.0")));
    assert_eq!(
        cache.http_get(&key).await.unwrap().unwrap().fetched_at,
        fetched
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn zero_remaining_on_success_keeps_digest_heads_and_other_hosts_available() {
    let digest = format!("sha256:{}", "a".repeat(64));
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        hub_token("spec"),
        hub_token("uncached"),
        (
            "https://registry-1.docker.io/v2/library/spec/manifests/1.0".into(),
            response(
                200,
                "",
                &[
                    ("docker-content-digest", &digest),
                    ("ratelimit-remaining", "0;w=21600"),
                ],
            ),
        ),
        (
            "https://registry-1.docker.io/v2/library/uncached/manifests/1.0".into(),
            response(200, "", &[("docker-content-digest", &digest)]),
        ),
        (
            "https://registry.example/v2/spec/image/manifests/1.0".into(),
            response(200, "", &[("docker-content-digest", &digest)]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let sources = client(steps.clone(), dir.path()).await;
    sources.registry_digest("spec", "1.0").await.unwrap();
    assert_eq!(
        sources.registry_digest("uncached", "1.0").await.unwrap(),
        digest
    );
    sources
        .registry_digest("registry.example/spec/image", "1.0")
        .await
        .unwrap();
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rate_limited_heads_can_reuse_legacy_get_digests_but_no_store_is_authoritative() {
    let manifest = "https://registry-1.docker.io/v2/library/spec/manifests/1.0";
    let digest = format!("sha256:{}", "a".repeat(64));
    for no_store in [false, true] {
        let mut headers = vec![("docker-content-digest", digest.as_str())];
        if no_store {
            headers.push(("cache-control", "no-store"));
        }
        let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
            hub_token("spec"),
            (manifest.into(), response(405, "", &[])),
            (manifest.into(), response(200, "{}", &headers)),
            (
                manifest.into(),
                response(429, "", &[("ratelimit-remaining", "0;w=21600")]),
            ),
        ]))));
        let dir = tempfile::tempdir().unwrap();
        let sources = client(steps.clone(), dir.path()).await;
        sources.registry_digest("spec", "1.0").await.unwrap();
        assert_eq!(
            sources.registry_digest("spec", "1.0").await.is_ok(),
            !no_store
        );
        assert_eq!(sources.registry_stale("spec").await.is_empty(), no_store);
        assert!(steps.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn public_helm_index_redirects_use_the_same_https_policy() {
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            "https://charts.example.org/index.yaml".into(),
            response(
                302,
                "",
                &[("location", "https://mirror.example.org/index.yaml")],
            ),
        ),
        (
            "https://mirror.example.org/index.yaml".into(),
            response(
                200,
                "apiVersion: v1\nentries:\n  chart:\n    - version: 1.0.0\n      created: 2026-01-01T00:00:00Z\n",
                &[],
            ),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let catalog = client(steps.clone(), dir.path())
        .await
        .lookup(&patchula_config::PackageId::public(
            Source::Helm,
            "https://charts.example.org|chart",
        ))
        .await
        .unwrap();
    assert_eq!(catalog.versions[0].version, "1.0.0");
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_fresh_catalog_clears_stale_provenance_after_a_short_limit() {
    let tags = "https://registry.example/v2/spec/image/tags/list?n=1000";
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            tags.into(),
            response(
                200,
                r#"{"tags":["1.0"]}"#,
                &[("etag", "\"tags\""), ("cache-control", "no-cache")],
            ),
        ),
        (tags.into(), response(429, "", &[("retry-after", "0")])),
        (tags.into(), response(304, "", &[])),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let sources = client(steps.clone(), dir.path()).await;
    sources
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            "registry.example/spec/image",
        ))
        .await
        .unwrap();
    sources
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            "registry.example/spec/image",
        ))
        .await
        .unwrap();
    assert!(
        sources
            .registry_stale("registry.example/spec/image")
            .await
            .contains_key(&StaleKey::CATALOG)
    );
    sources
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            "registry.example/spec/image",
        ))
        .await
        .unwrap();
    assert!(
        sources
            .registry_stale("registry.example/spec/image")
            .await
            .is_empty()
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn concurrent_charts_share_one_compact_index_but_later_calls_revalidate() {
    let url = "https://charts.example.org/index.yaml";
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            url.into(),
            response(
                200,
                "apiVersion: v1\nentries:\n  first:\n    - version: 1.0.0\n  second:\n    - version: 2.0.0\n",
                &[("etag", "\"tags\""), ("cache-control", "no-cache")],
            ),
        ),
        (url.into(), response(304, "", &[])),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    let first =
        patchula_config::PackageId::public(Source::Helm, "https://charts.example.org|first");
    let second =
        patchula_config::PackageId::public(Source::Helm, "https://charts.example.org|second");
    let (a, b) = tokio::join!(client.lookup(&first), client.lookup(&second));
    assert_eq!(a.unwrap().versions[0].version, "1.0.0");
    assert_eq!(b.unwrap().versions[0].version, "2.0.0");
    assert_eq!(
        steps.0.lock().unwrap().len(),
        1,
        "overlapping callers share the original document"
    );
    assert!(
        client
            .lookup(&patchula_config::PackageId::public(
                Source::Helm,
                "https://charts.example.org|first"
            ))
            .await
            .is_ok()
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn validator_free_tags_are_compact_and_survive_a_new_client() {
    let url = "https://registry.example/v2/spec/image/tags/list?n=1000";
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([(
        url.into(),
        response(200, r#"{"tags":["2.0","1.0"],"unused":"discarded"}"#, &[]),
    )]))));
    let dir = tempfile::tempdir().unwrap();
    let first = client(steps.clone(), dir.path())
        .await
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            "registry.example/spec/image",
        ))
        .await
        .unwrap();
    let second = client(steps.clone(), dir.path())
        .await
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            "registry.example/spec/image",
        ))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        serde_json::to_value(second).unwrap()
    );
    assert!(steps.0.lock().unwrap().is_empty());
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let key = patchula_cache::HttpKey::new(
        "GET",
        url,
        std::collections::BTreeMap::from([("accept".into(), "application/json".into())]),
    )
    .unwrap()
    .representation(&patchula_datasource::OCI_TAGS.representation());
    let entry = cache.http_get(&key).await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&entry.body).unwrap(),
        serde_json::json!({"tags":["2.0","1.0"],"first":"2.0","prev":"2.0","last":"1.0"})
    );
}

/// A lookup that lists no unversioned names keeps only the tags a version
/// scheme could read, across pages that hold none of them; an `extract`
/// lookup (every name) reads the pages again under its own representation
/// and keeps every tag.
#[tokio::test]
async fn unversioned_tags_are_dropped_unless_the_lookup_lists_them() {
    let first = "https://registry.example/v2/spec/image/tags/list?n=1000";
    let second = "https://registry.example/v2/spec/image/tags/list?n=1000&last=1.0";
    let third = "https://registry.example/v2/spec/image/tags/list?n=1000&last=pr-1";
    let pages = || {
        [
            (
                first,
                r#"{"tags":["latest","commit-a","1.0"]}"#,
                Some("</v2/spec/image/tags/list?n=1000&last=1.0>; rel=\"next\""),
            ),
            (
                second,
                r#"{"tags":["commit-b","pr-1"]}"#,
                Some("</v2/spec/image/tags/list?n=1000&last=pr-1>; rel=\"next\""),
            ),
            (third, r#"{"tags":["v2.0","main"]}"#, None),
        ]
        .map(|(url, body, link)| {
            let headers: Vec<(&str, &str)> = link.map(|link| ("link", link)).into_iter().collect();
            (url.to_owned(), response(200, body, &headers))
        })
    };
    let steps = Arc::new(Steps(Mutex::new(
        pages().into_iter().chain(pages()).collect(),
    )));
    let dir = tempfile::tempdir().unwrap();
    let id = patchula_config::PackageId::public(Source::Docker, "registry.example/spec/image");
    let names = |catalog: patchula_datasource::Catalog| -> Vec<String> {
        let mut names: Vec<_> = catalog.versions.into_iter().map(|v| v.version).collect();
        names.sort();
        names
    };
    let versions = client(steps.clone(), dir.path())
        .await
        .with_candidates(patchula_datasource::Candidates::versions());
    assert_eq!(names(versions.lookup(&id).await.unwrap()), ["1.0", "v2.0"]);
    // Warm, the filtered pages answer from the cache.
    assert_eq!(names(versions.lookup(&id).await.unwrap()), ["1.0", "v2.0"]);
    assert_eq!(
        steps.0.lock().unwrap().len(),
        3,
        "only the filtered pages were read"
    );
    let every = client(steps.clone(), dir.path()).await;
    assert_eq!(
        names(every.lookup(&id).await.unwrap()),
        [
            "1.0", "commit-a", "commit-b", "latest", "main", "pr-1", "v2.0"
        ]
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn go_skips_latest_for_tagged_versions_and_preserves_pseudo_version_fallback() {
    for (list, latest, expected) in [
        ("v1.0.0\nv2.0.0-beta.1\n", None, "v1.0.0"),
        ("v2.0.0-beta.1\n", None, "v2.0.0-beta.1"),
        (
            "",
            Some("v0.0.0-20261001000000-abcdefabcdef"),
            "v0.0.0-20261001000000-abcdefabcdef",
        ),
    ] {
        let mut reads = VecDeque::from([(
            "https://proxy.golang.org/example.org/mod/@v/list".into(),
            response(200, list, &[]),
        )]);
        if let Some(latest) = latest {
            reads.push_back((
                "https://proxy.golang.org/example.org/mod/@latest".into(),
                response(
                    200,
                    &format!(r#"{{"Version":"{latest}","Time":"2026-10-01T00:00:00Z"}}"#),
                    &[],
                ),
            ));
        }
        // Every listed version is dated through `.info`; @latest's
        // pseudo-version already carries its time.
        let mut versions: Vec<_> = list.lines().collect();
        versions.sort_by(|a, b| b.cmp(a));
        for version in versions {
            reads.push_back((
                format!("https://proxy.golang.org/example.org/mod/@v/{version}.info"),
                response(200, r#"{"Time":"2026-10-01T00:00:00Z"}"#, &[]),
            ));
        }
        let steps = Arc::new(Steps(Mutex::new(reads)));
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let catalog = client(steps.clone(), dir.path())
                .await
                .lookup(&patchula_config::PackageId::public(
                    Source::Go,
                    "example.org/mod",
                ))
                .await
                .unwrap();
            assert_eq!(catalog.dist_tags["latest"], expected);
            assert!(catalog.versions.iter().all(|v| v.published_at.is_some()));
        }
        assert!(steps.0.lock().unwrap().is_empty());
    }
}

struct AuthSteps(Mutex<VecDeque<(String, Option<String>, Response)>>);
impl Transport for AuthSteps {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        let (url, bearer, response) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        assert_eq!(request.url().as_str(), url);
        assert_eq!(
            request
                .headers()
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_owned()),
            bearer
        );
        Box::pin(async { Ok(response) })
    }
}
async fn auth_client(steps: Arc<AuthSteps>, dir: &std::path::Path) -> Client {
    auth_client_with(steps, dir, Vec::new()).await
}

async fn auth_client_with(
    steps: Arc<AuthSteps>,
    dir: &std::path::Path,
    credentials: Vec<patchula_http::Credential>,
) -> Client {
    let cache = Cache::open(dir.join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    Client::new(
        patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            steps.clone(),
        )
        .unwrap(),
        Cached::with_options(
            cache.clone(),
            steps,
            patchula_http::Options {
                default_host_concurrency: 4,
                credentials,
                ..patchula_datasource::http_options()
            },
        )
        .unwrap(),
        cache,
    )
    .with_versions_host(false)
}

fn basic(prefix: &str, username: &str, password: &str) -> patchula_http::Credential {
    patchula_http::Credential::new(
        prefix,
        patchula_http::Auth::Basic {
            username: username.into(),
            password: password.into(),
        },
    )
    .unwrap()
}

#[tokio::test]
async fn registry_redirects_strip_auth_and_reject_downgrades_userinfo_loops_and_long_chains() {
    let manifest = "https://registry.k8s.io/v2/spec/image/manifests/1.0";
    let auth = "https://registry.k8s.io/token?scope=repository%3Aspec%2Fimage%3Apull";
    let digest = format!("sha256:{}", "a".repeat(64));
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            manifest.into(),
            None,
            response(
                401,
                "",
                &[(
                    "www-authenticate",
                    r#"Bearer realm="https://registry.k8s.io/token""#,
                )],
            ),
        ),
        (
            auth.into(),
            None,
            response(200, r#"{"token":"fixture-token","expires_in":300}"#, &[]),
        ),
        (
            manifest.into(),
            Some("Bearer fixture-token".into()),
            response(307, "", &[("location", "/mirror")]),
        ),
        (
            "https://registry.k8s.io/mirror".into(),
            Some("Bearer fixture-token".into()),
            response(
                307,
                "",
                &[("location", "https://mirror.example.org/manifest")],
            ),
        ),
        (
            "https://mirror.example.org/manifest".into(),
            None,
            response(200, "", &[("docker-content-digest", &digest)]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        auth_client(steps.clone(), dir.path())
            .await
            .registry_digest("registry.k8s.io/spec/image", "1.0")
            .await
            .unwrap(),
        digest
    );
    assert!(steps.0.lock().unwrap().is_empty());
    for target in [
        "http://mirror.example.org/manifest",
        "https://user:pass@mirror.example.org/manifest",
        manifest,
    ] {
        let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([(
            manifest.into(),
            None,
            response(307, "", &[("location", target)]),
        )]))));
        let dir = tempfile::tempdir().unwrap();
        assert!(
            auth_client(steps.clone(), dir.path())
                .await
                .registry_digest("registry.k8s.io/spec/image", "1.0")
                .await
                .is_err()
        );
        assert!(steps.0.lock().unwrap().is_empty());
    }
    let steps = Arc::new(AuthSteps(Mutex::new(
        (0..6)
            .map(|n| {
                (
                    if n == 0 {
                        manifest.into()
                    } else {
                        format!("https://registry.k8s.io/hop/{n}")
                    },
                    None,
                    response(307, "", &[("location", &format!("/hop/{}", n + 1))]),
                )
            })
            .collect(),
    )));
    let dir = tempfile::tempdir().unwrap();
    assert!(
        auth_client(steps.clone(), dir.path())
            .await
            .registry_digest("registry.k8s.io/spec/image", "1.0")
            .await
            .is_err()
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dockerhub_login_is_realm_scoped_and_authenticated_tokens_are_not_persisted() {
    let manifest = "https://registry-1.docker.io/v2/library/spec/manifests/latest";
    let token_url = "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Fspec%3Apull";
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            manifest.into(),
            Some("Basic dXNlcjpwYXNz".into()),
            response(
                401,
                "",
                &[(
                    "www-authenticate",
                    r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io""#,
                )],
            ),
        ),
        (
            token_url.into(),
            Some("Basic dXNlcjpwYXNz".into()),
            response(
                200,
                r#"{"token":"authenticated-fixture","expires_in":300}"#,
                &[],
            ),
        ),
        (
            manifest.into(),
            Some("Bearer authenticated-fixture".into()),
            response(
                200,
                "",
                &[(
                    "docker-content-digest",
                    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                )],
            ),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    auth_client_with(
        steps.clone(),
        dir.path(),
        vec![basic("https://registry-1.docker.io", "user", "pass")],
    )
    .await
    .registry_digest("spec", "latest")
    .await
    .unwrap();
    let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let key = patchula_cache::HttpKey::new(
        "GET",
        "https://registry-1.docker.io/v2/library/spec/",
        Default::default(),
    )
    .unwrap()
    .representation(&patchula_cache::representation(
        "anonymous-registry-pull-token",
        6,
    ));
    assert!(cache.http_get(&key).await.unwrap().is_none());
    assert!(steps.0.lock().unwrap().is_empty());
}
#[tokio::test]
async fn anonymous_pull_tokens_survive_reopen_and_rejected_tokens_are_replaced() {
    let manifest = "https://ghcr.io/v2/spec/image/manifests/latest";
    let auth = "https://ghcr.io/token?service=ghcr.io&scope=repository%3Aspec%2Fimage%3Apull";
    let challenge = || {
        response(
            401,
            "",
            &[(
                "www-authenticate",
                r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="ignored:push""#,
            )],
        )
    };
    let ok = || {
        response(
            200,
            "{}",
            &[(
                "docker-content-digest",
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )],
        )
    };
    // The first token is minted before the first read; the second after
    // the registry refuses the first.
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            auth.into(),
            None,
            response(200, r#"{"token":"anonymous-one","expires_in":300}"#, &[]),
        ),
        (manifest.into(), Some("Bearer anonymous-one".into()), ok()),
        (
            manifest.into(),
            Some("Bearer anonymous-one".into()),
            challenge(),
        ),
        (
            auth.into(),
            None,
            response(
                200,
                r#"{"access_token":"anonymous-two","expires_in":300}"#,
                &[],
            ),
        ),
        (manifest.into(), Some("Bearer anonymous-two".into()), ok()),
        (manifest.into(), Some("Bearer anonymous-two".into()), ok()),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..3 {
        auth_client(steps.clone(), dir.path())
            .await
            .registry_digest("ghcr.io/spec/image", "latest")
            .await
            .unwrap();
    }
    assert!(steps.0.lock().unwrap().is_empty());
}
#[tokio::test]
async fn expired_anonymous_tokens_are_not_reused_between_clients() {
    let manifest = "https://ghcr.io/v2/spec/image/manifests/latest";
    for headers in [vec![], vec![("cache-control", "no-store")]] {
        let mut reads = VecDeque::new();
        for _ in 0..2 {
            reads.extend([
                (
                    "https://ghcr.io/token?service=ghcr.io&scope=repository%3Aspec%2Fimage%3Apull"
                        .into(),
                    None,
                    response(
                        200,
                        if headers.is_empty() {
                            r#"{"token":"anonymous-expired","expires_in":1}"#
                        } else {
                            r#"{"token":"anonymous-expired","expires_in":300}"#
                        },
                        &headers,
                    ),
                ),
                (
                    manifest.into(),
                    Some("Bearer anonymous-expired".into()),
                    response(200, "{}", &[("docker-content-digest", "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")]),
                ),
            ]);
        }
        let steps = Arc::new(AuthSteps(Mutex::new(reads)));
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            auth_client(steps.clone(), dir.path())
                .await
                .registry_digest("ghcr.io/spec/image", "latest")
                .await
                .unwrap();
        }
        assert!(steps.0.lock().unwrap().is_empty());
    }
}

struct DigestSteps(Mutex<VecDeque<(reqwest::Method, Response)>>);
impl Transport for DigestSteps {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        let (method, response) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected manifest request");
        assert_eq!(request.method(), method);
        if method == reqwest::Method::HEAD {
            if response.status == 304 {
                assert_eq!(request.headers()["if-none-match"], "head");
            } else {
                assert!(!request.headers().contains_key("if-none-match"));
            }
        }
        Box::pin(async { Ok(response) })
    }
}
#[tokio::test]
async fn manifest_heads_have_separate_validators_and_fall_back_only_when_needed() {
    let digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    for first in [
        response(200, "", &[]),
        response(405, "", &[]),
        response(501, "", &[]),
    ] {
        let steps = Arc::new(DigestSteps(Mutex::new(VecDeque::from([
            (reqwest::Method::HEAD, first),
            (
                reqwest::Method::GET,
                response(
                    200,
                    "{}",
                    &[("docker-content-digest", digest), ("etag", "get")],
                ),
            ),
            (
                reqwest::Method::HEAD,
                response(
                    200,
                    "",
                    &[("docker-content-digest", digest), ("etag", "head")],
                ),
            ),
            (reqwest::Method::HEAD, response(304, "", &[])),
        ]))));
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
            .await
            .unwrap();
        let client = Client::new(
            patchula_github::Client::with_transport(
                "offline",
                cache.clone(),
                Default::default(),
                steps.clone(),
            )
            .unwrap(),
            patchula_datasource::cached(cache.clone(), steps.clone(), 4).unwrap(),
            cache,
        )
        .with_versions_host(false);
        for _ in 0..3 {
            assert_eq!(
                client
                    .registry_digest("registry.example/spec/image", "latest")
                    .await
                    .unwrap(),
                digest
            );
        }
        assert!(steps.0.lock().unwrap().is_empty());
    }
}

fn sha(text: &str) -> String {
    use sha2::Digest as _;
    let hex: String = sha2::Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

#[tokio::test]
async fn a_cosign_attestation_for_another_subject_is_ignored_for_the_sbom_tag() {
    let child = format!("sha256:{}", "c".repeat(64));
    let index = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{child}","size":1,"platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    let statement = serde_json::json!({
        "_type": "https://in-toto.io/Statement/v0.1",
        "predicateType": "https://spdx.dev/Document",
        "subject": [{"name": "other", "digest": {"sha256": "f".repeat(64)}}],
        "predicate": {"spdxVersion": "SPDX-2.3", "creationInfo": {"creators": ["Tool: syft-v1.0.0"]}, "packages": []}
    });
    use base64::Engine as _;
    let envelope = serde_json::json!({
        "payloadType": "application/vnd.in-toto+json",
        "payload": base64::engine::general_purpose::STANDARD.encode(statement.to_string()),
        "signatures": []
    })
    .to_string();
    let att = format!(
        r#"{{"schemaVersion":2,"layers":[{{"mediaType":"application/vnd.dsse.envelope.v1+json","digest":"{}","size":1,"annotations":{{"predicateType":"https://spdx.dev/Document"}}}}]}}"#,
        sha(&envelope)
    );
    let spdx = r#"{"spdxVersion":"SPDX-2.3","creationInfo":{"creators":["Tool: syft-v1.0.0"]},"packages":[{"name":"libssl3","externalRefs":[{"referenceType":"purl","referenceLocator":"pkg:deb/debian/libssl3@3.0.17-1~deb12u2?arch=amd64&distro=debian-12&upstream=openssl"}]}]}"#;
    let sbom = format!(
        r#"{{"schemaVersion":2,"layers":[{{"mediaType":"text/spdx+json","digest":"{}","size":1}}]}}"#,
        sha(spdx)
    );
    let base = "https://registry.example/v2/spec/image";
    let tag = |d: &str, suffix: &str| format!("{base}/manifests/{}{suffix}", d.replace(':', "-"));
    let blob = |d: String| format!("{base}/blobs/{d}");
    let manifest = |d: &str| format!("{base}/manifests/{d}");
    let referrers = |d: &str| format!("{base}/referrers/{d}");
    let empty_referrers = || response(200, r#"{"schemaVersion":2,"manifests":[]}"#, &[]);
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            format!("{base}/manifests/{digest}"),
            response(200, &index, &[]),
        ),
        (referrers(&child), empty_referrers()),
        (referrers(&digest), empty_referrers()),
        (
            tag(&child, ".att"),
            response(200, "", &[("docker-content-digest", &sha(&att))]),
        ),
        (manifest(&sha(&att)), response(200, &att, &[])),
        (blob(sha(&envelope)), response(200, &envelope, &[])),
        (tag(&digest, ".att"), response(404, "", &[])),
        (
            tag(&child, ".sbom"),
            response(200, "", &[("docker-content-digest", &sha(&sbom))]),
        ),
        (manifest(&sha(&sbom)), response(200, &sbom, &[])),
        (blob(sha(spdx)), response(200, spdx, &[])),
        // Asked about with the others, though the platform's SBOM wins.
        (tag(&digest, ".sbom"), response(404, "", &[])),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    let found = client
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap();
    let patchula_datasource::ImageSbom::Found(sbom) = found else {
        panic!("{found:?}");
    };
    assert_eq!(sbom.source, patchula_words::SbomSource::CosignSbom);
    assert_eq!(sbom.ecosystem.as_deref(), Some("Debian:12"));
    assert!(
        sbom.sources
            .contains(&("openssl".into(), "3.0.17-1~deb12u2".into()))
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

const SPDX_TYPE: &str = "https://spdx.dev/Document";
const BASE: &str = "https://registry.example/v2/spec/image";

fn spdx(upstream: &str) -> String {
    format!(
        r#"{{"spdxVersion":"SPDX-2.3","creationInfo":{{"creators":["Tool: syft-v1.0.0"]}},"packages":[{{"name":"libssl3","externalRefs":[{{"referenceType":"purl","referenceLocator":"pkg:deb/debian/libssl3@3.0.17-1?distro=debian-12&upstream={upstream}"}}]}}]}}"#
    )
}

#[tokio::test]
async fn an_sbom_whose_bytes_do_not_match_its_digest_is_rejected() {
    let child = format!("sha256:{}", "c".repeat(64));
    let claimed = spdx("openssl");
    let served = spdx("curl");
    let attestation = format!(
        r#"{{"schemaVersion":2,"layers":[{{"mediaType":"application/vnd.in-toto+json","digest":"{}","size":1,"annotations":{{"in-toto.io/predicate-type":"{SPDX_TYPE}"}}}}]}}"#,
        sha(&claimed)
    );
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}},{{"digest":"{}","platform":{{"os":"unknown","architecture":"unknown"}},"annotations":{{"vnd.docker.reference.type":"attestation-manifest","vnd.docker.reference.digest":"{child}"}}}}]}}"#,
        sha(&attestation)
    );
    let digest = sha(&index);
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            format!("{BASE}/manifests/{digest}"),
            response(200, &index, &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(&attestation)),
            response(200, &attestation, &[]),
        ),
        (
            format!("{BASE}/blobs/{}", sha(&claimed)),
            response(200, &served, &[]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    let error = client
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap_err();
    assert!(
        matches!(error, patchula_datasource::Error::Invalid),
        "{error}"
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_sbom_attestation_is_found_after_a_provenance_attestation() {
    let child = format!("sha256:{}", "c".repeat(64));
    let document = spdx("openssl");
    let provenance = r#"{"schemaVersion":2,"layers":[{"mediaType":"application/vnd.in-toto+json","digest":"sha256:0000000000000000000000000000000000000000000000000000000000000000","size":1,"annotations":{"in-toto.io/predicate-type":"https://slsa.dev/provenance/v0.2"}}]}"#;
    let attestation = format!(
        r#"{{"schemaVersion":2,"layers":[{{"mediaType":"application/vnd.in-toto+json","digest":"{}","size":1,"annotations":{{"in-toto.io/predicate-type":"{SPDX_TYPE}"}}}}]}}"#,
        sha(&document)
    );
    let attached = |manifest: &str| {
        format!(
            r#"{{"digest":"{}","platform":{{"os":"unknown","architecture":"unknown"}},"annotations":{{"vnd.docker.reference.type":"attestation-manifest","vnd.docker.reference.digest":"{child}"}}}}"#,
            sha(manifest)
        )
    };
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}},{},{}]}}"#,
        attached(provenance),
        attached(&attestation)
    );
    let digest = sha(&index);
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            format!("{BASE}/manifests/{digest}"),
            response(200, &index, &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(provenance)),
            response(200, provenance, &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(&attestation)),
            response(200, &attestation, &[]),
        ),
        (
            format!("{BASE}/blobs/{}", sha(&document)),
            response(200, &document, &[]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    let found = client
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap();
    let patchula_datasource::ImageSbom::Found(sbom) = found else {
        panic!("{found:?}");
    };
    assert_eq!(sbom.source, patchula_words::SbomSource::Attestation);
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_single_manifest_is_matched_to_the_platform_its_config_names() {
    let config = r#"{"architecture":"arm64","os":"linux","variant":"v8","config":{}}"#;
    let manifest = format!(
        r#"{{"schemaVersion":2,"config":{{"digest":"{}","size":1}},"layers":[]}}"#,
        sha(config)
    );
    let digest = sha(&manifest);
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            format!("{BASE}/manifests/{digest}"),
            response(200, &manifest, &[]),
        ),
        (
            format!("{BASE}/blobs/{}", sha(config)),
            response(200, config, &[]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    let found = client
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap();
    assert_eq!(
        found,
        patchula_datasource::ImageSbom::NoPlatform(Some("linux/arm64/v8".into()))
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_cosign_manifest_the_registry_never_names_a_digest_for_is_not_read() {
    let child = format!("sha256:{}", "c".repeat(64));
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    let tag = |d: &str, suffix: &str| format!("{BASE}/manifests/{}{suffix}", d.replace(':', "-"));
    let unnamed = |url: String| (url, response(200, "{}", &[]));
    let empty_referrers = || response(200, r#"{"schemaVersion":2,"manifests":[]}"#, &[]);
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            format!("{BASE}/manifests/{digest}"),
            response(200, &index, &[]),
        ),
        (format!("{BASE}/referrers/{child}"), empty_referrers()),
        (format!("{BASE}/referrers/{digest}"), empty_referrers()),
        unnamed(tag(&child, ".att")),
        unnamed(tag(&child, ".att")),
        (tag(&digest, ".att"), response(404, "", &[])),
        (tag(&child, ".sbom"), response(404, "", &[])),
        (tag(&digest, ".sbom"), response(404, "", &[])),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    let found = client
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap();
    assert_eq!(found, patchula_datasource::ImageSbom::Missing);
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_official_image_the_mirror_lacks_is_read_from_docker_hub() {
    let index = r#"{"manifests":[{"digest":"sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","platform":{"os":"linux","architecture":"s390x"}}]}"#;
    let digest = sha(index);
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        hub_token("debian"),
        (
            format!("https://mirror.gcr.io/v2/library/debian/manifests/{digest}"),
            response(404, "", &[]),
        ),
        (
            format!("https://registry-1.docker.io/v2/library/debian/manifests/{digest}"),
            response(200, index, &[]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = client(steps.clone(), dir.path()).await;
    let found = client
        .image_sbom("library/debian", &digest, "linux/amd64")
        .await
        .unwrap();
    assert_eq!(
        found,
        patchula_datasource::ImageSbom::NoPlatform(Some("linux/s390x".into()))
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn private_registry_credentials_go_only_to_their_registry_and_their_cache_entries() {
    let manifest = "https://acme.jfrog.io/v2/team/app/manifests/1.0";
    let digest = format!("sha256:{}", "b".repeat(64));
    let found = || {
        response(
            200,
            "",
            &[
                ("docker-content-digest", digest.as_str()),
                ("cache-control", "max-age=600"),
            ],
        )
    };
    let dir = tempfile::tempdir().unwrap();
    // A registry that takes basic credentials directly gets them on the first
    // request and answers without a token exchange.
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([(
        manifest.to_owned(),
        Some("Basic Y2k6aHVudGVyMg==".to_owned()),
        found(),
    )]))));
    let private = vec![basic("https://acme.jfrog.io", "ci", "hunter2")];
    let read = auth_client_with(steps.clone(), dir.path(), private.clone())
        .await
        .registry_digest("acme.jfrog.io/team/app", "1.0")
        .await
        .unwrap();
    assert_eq!(read, digest);
    assert!(steps.0.lock().unwrap().is_empty());
    // The same entry reads its own fresh cache entry again without a request.
    auth_client_with(steps.clone(), dir.path(), private)
        .await
        .registry_digest("acme.jfrog.io/team/app", "1.0")
        .await
        .unwrap();
    // Without the entry, the shared cache has nothing for this registry: the
    // read goes to the registry anonymously and is refused there.
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([(
        manifest.to_owned(),
        None,
        response(401, "", &[]),
    )]))));
    assert!(
        auth_client(steps.clone(), dir.path())
            .await
            .registry_digest("acme.jfrog.io/team/app", "1.0")
            .await
            .is_err()
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn basic_credentials_reach_a_token_service_on_the_registry_origin_only() {
    let manifest = "https://acme.jfrog.io/v2/team/app/manifests/1.0";
    let challenge = |realm: &str| {
        response(
            401,
            "",
            &[(
                "www-authenticate",
                &format!(r#"Bearer realm="{realm}",service="acme.jfrog.io""#),
            )],
        )
    };
    let digest = format!("sha256:{}", "c".repeat(64));
    let realm = "https://acme.jfrog.io/artifactory/api/docker/team/v2/token";
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            manifest.to_owned(),
            Some("Basic Y2k6aHVudGVyMg==".to_owned()),
            challenge(realm),
        ),
        (
            format!("{realm}?service=acme.jfrog.io&scope=repository%3Ateam%2Fapp%3Apull"),
            Some("Basic Y2k6aHVudGVyMg==".to_owned()),
            response(200, r#"{"token":"account-token","expires_in":300}"#, &[]),
        ),
        (
            manifest.to_owned(),
            Some("Bearer account-token".to_owned()),
            response(200, "", &[("docker-content-digest", digest.as_str())]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let private = vec![basic("https://acme.jfrog.io", "ci", "hunter2")];
    auth_client_with(steps.clone(), dir.path(), private.clone())
        .await
        .registry_digest("acme.jfrog.io/team/app", "1.0")
        .await
        .unwrap();
    assert!(steps.0.lock().unwrap().is_empty());
    // A token service on another origin is refused before any request to it.
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([(
        manifest.to_owned(),
        Some("Basic Y2k6aHVudGVyMg==".to_owned()),
        challenge("https://login.example.com/token"),
    )]))));
    let dir = tempfile::tempdir().unwrap();
    assert!(
        auth_client_with(steps.clone(), dir.path(), private)
            .await
            .registry_digest("acme.jfrog.io/team/app", "1.0")
            .await
            .is_err()
    );
    assert!(steps.0.lock().unwrap().is_empty());
}

/// A realm on the registry's host but another port, Docker Hub's auth host
/// at another path, or a GitLab token path off port 443 is not one of the
/// registry's token services: it is refused before any request to it.
#[tokio::test]
async fn a_realm_off_the_registry_origin_and_port_443_is_refused() {
    for (image, manifest, realm) in [
        (
            "registry.acme.dev/team/app",
            "https://registry.acme.dev/v2/team/app/manifests/1.0",
            "https://registry.acme.dev:8443/token",
        ),
        (
            "docker.io/library/app",
            "https://registry-1.docker.io/v2/library/app/manifests/1.0",
            "https://auth.docker.io/elsewhere",
        ),
        (
            "registry.gitlab.acme.dev/team/app",
            "https://registry.gitlab.acme.dev/v2/team/app/manifests/1.0",
            "https://gitlab.acme.dev:8443/jwt/auth",
        ),
    ] {
        // Docker Hub's token is minted before the first read, so the
        // challenge naming another realm answers that token.
        let (token, bearer) = if image.starts_with("docker.io/") {
            let (url, minted) = hub_token("app");
            (
                Some((url, None, minted)),
                Some("Bearer anonymous-fixture".to_owned()),
            )
        } else {
            (None, None)
        };
        let steps = Arc::new(AuthSteps(Mutex::new(
            token
                .into_iter()
                .chain([(
                    manifest.to_owned(),
                    bearer,
                    response(
                        401,
                        "",
                        &[(
                            "www-authenticate",
                            &format!(r#"Bearer realm="{realm}",service="registry""#),
                        )],
                    ),
                )])
                .collect(),
        )));
        let dir = tempfile::tempdir().unwrap();
        assert!(
            auth_client(steps.clone(), dir.path())
                .await
                .registry_digest(image, "1.0")
                .await
                .is_err(),
            "{realm}"
        );
        assert!(steps.0.lock().unwrap().is_empty(), "{realm}");
    }
}

#[tokio::test]
async fn a_token_service_entry_alone_never_mints_account_tokens() {
    let manifest = "https://registry.gitlab.acme.dev/v2/team/app/manifests/1.0";
    let realm = "https://gitlab.acme.dev/jwt/auth";
    let digest = format!("sha256:{}", "d".repeat(64));
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            manifest.to_owned(),
            None,
            response(
                401,
                "",
                &[(
                    "www-authenticate",
                    &format!(r#"Bearer realm="{realm}",service="container_registry""#),
                )],
            ),
        ),
        // The registry has no entry, so its token is anonymous even though
        // the token service has one.
        (
            format!("{realm}?service=container_registry&scope=repository%3Ateam%2Fapp%3Apull"),
            None,
            response(200, r#"{"token":"anonymous","expires_in":300}"#, &[]),
        ),
        (
            manifest.to_owned(),
            Some("Bearer anonymous".to_owned()),
            response(200, "", &[("docker-content-digest", digest.as_str())]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    auth_client_with(
        steps.clone(),
        dir.path(),
        vec![basic("https://gitlab.acme.dev/jwt/auth", "ci", "hunter2")],
    )
    .await
    .registry_digest("registry.gitlab.acme.dev/team/app", "1.0")
    .await
    .unwrap();
    assert!(steps.0.lock().unwrap().is_empty());
}

/// GitLab's documented layout with the registry on a port of the instance
/// (`registry_external_url 'https://gitlab.acme.dev:5050'`) takes tokens
/// from the instance's `/jwt/auth`. The registry's own entry does not reach
/// that token service: it needs an entry of its own for credentials.
#[tokio::test]
async fn a_gitlab_registry_on_a_port_of_its_instance_takes_tokens_from_it() {
    let manifest = "https://gitlab.acme.dev:5050/v2/team/app/manifests/1.0";
    let realm = "https://gitlab.acme.dev/jwt/auth";
    let digest = format!("sha256:{}", "f".repeat(64));
    for (credentials, first) in [
        (Vec::new(), None),
        (
            vec![basic("https://gitlab.acme.dev:5050", "reg", "reg-secret")],
            Some("Basic cmVnOnJlZy1zZWNyZXQ=".to_owned()),
        ),
    ] {
        let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
            (
                manifest.to_owned(),
                first,
                response(
                    401,
                    "",
                    &[(
                        "www-authenticate",
                        &format!(r#"Bearer realm="{realm}",service="container_registry""#),
                    )],
                ),
            ),
            // Tokens trust only: no credentials go to the token service.
            (
                format!("{realm}?service=container_registry&scope=repository%3Ateam%2Fapp%3Apull"),
                None,
                response(200, r#"{"token":"pull","expires_in":300}"#, &[]),
            ),
            (
                manifest.to_owned(),
                Some("Bearer pull".to_owned()),
                response(200, "", &[("docker-content-digest", digest.as_str())]),
            ),
        ]))));
        let dir = tempfile::tempdir().unwrap();
        auth_client_with(steps.clone(), dir.path(), credentials)
            .await
            .registry_digest("gitlab.acme.dev:5050/team/app", "1.0")
            .await
            .unwrap();
        assert!(steps.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_self_hosted_gitlab_registry_uses_its_token_service_entry() {
    let manifest = "https://registry.gitlab.acme.dev/v2/team/app/manifests/1.0";
    let realm = "https://gitlab.acme.dev/jwt/auth";
    let digest = format!("sha256:{}", "e".repeat(64));
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            manifest.to_owned(),
            Some("Basic cmVnOnJlZy1zZWNyZXQ=".to_owned()),
            response(
                401,
                "",
                &[(
                    "www-authenticate",
                    &format!(r#"Bearer realm="{realm}",service="container_registry""#),
                )],
            ),
        ),
        // The token service has its own entry, so its credentials are sent.
        (
            format!("{realm}?service=container_registry&scope=repository%3Ateam%2Fapp%3Apull"),
            Some("Basic Y2k6aHVudGVyMg==".to_owned()),
            response(200, r#"{"token":"account","expires_in":300}"#, &[]),
        ),
        (
            manifest.to_owned(),
            Some("Bearer account".to_owned()),
            response(200, "", &[("docker-content-digest", digest.as_str())]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    auth_client_with(
        steps.clone(),
        dir.path(),
        vec![
            basic("https://registry.gitlab.acme.dev", "reg", "reg-secret"),
            basic("https://gitlab.acme.dev/jwt/auth", "ci", "hunter2"),
        ],
    )
    .await
    .registry_digest("registry.gitlab.acme.dev/team/app", "1.0")
    .await
    .unwrap();
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_npm_package_is_read_from_its_own_registry_with_its_credentials() {
    let packument = r#"{"name":"@acme/ui","dist-tags":{"latest":"1.1.0"},
        "versions":{"1.0.0":{"name":"@acme/ui","version":"1.0.0"},"1.1.0":{"name":"@acme/ui","version":"1.1.0"}},
        "time":{"1.0.0":"2026-01-01T00:00:00.000Z","1.1.0":"2026-02-01T00:00:00.000Z"}}"#;
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([(
        "https://npm.acme.dev/repo/@acme%2fui".to_owned(),
        Some("Basic Y2k6aHVudGVyMg==".to_owned()),
        response(200, packument, &[]),
    )]))));
    let dir = tempfile::tempdir().unwrap();
    let client = auth_client_with(
        steps.clone(),
        dir.path(),
        vec![basic("https://npm.acme.dev", "ci", "hunter2")],
    )
    .await;
    // The lookup records that it sent the entry's credentials.
    let (catalog, credentialed) =
        patchula_http::tracked(client.lookup(&patchula_config::PackageId::new(
            Source::Npm,
            Some("https://npm.acme.dev/repo".into()),
            "@acme/ui",
        )))
        .await;
    let catalog = catalog.unwrap();
    assert!(catalog.versions.iter().any(|v| v.version == "1.1.0"));
    assert!(steps.0.lock().unwrap().is_empty());
    assert!(credentialed.credentials);
    // Crates takes no registry, and npm only an https one.
    for (source, registry) in [
        (Source::Crates, "https://npm.acme.dev/repo"),
        (Source::Npm, "http://npm.acme.dev/repo"),
    ] {
        assert!(
            client
                .lookup(&patchula_config::PackageId::new(
                    source,
                    Some(registry.into()),
                    "x"
                ))
                .await
                .is_err()
        );
    }
}

/// A mise npm tool the project's installer fetches from another registry is
/// read from that registry the way an npm package is: an operator entry's
/// credentials go only to the registry it covers, a registry the repository
/// chose gets an anonymous request that fails when the registry is private,
/// and a credentialed answer never serves an anonymous read. Its versions
/// are listed as mise lists an npm tool.
#[tokio::test]
async fn a_mise_npm_tool_is_read_from_the_registry_its_installer_uses() {
    let packument = r#"{"name":"@acme/cli","dist-tags":{"latest":"1.0.0"},
        "versions":{"1.0.0":{"version":"1.0.0"},"1.1.0-beta.1":{"version":"1.1.0-beta.1"},
            "1.2.0":{"version":"1.2.0","deprecated":"broken"}},
        "time":{"1.0.0":"2026-01-01T00:00:00.000Z","1.1.0-beta.1":"2026-02-01T00:00:00.000Z",
            "1.2.0":"2026-03-01T00:00:00.000Z"}}"#;
    let operator = "https://npm.acme.dev/repo";
    let chosen = "https://npm.elsewhere.dev";
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            format!("{operator}/@acme%2fcli"),
            Some("Basic Y2k6aHVudGVyMg==".to_owned()),
            response(200, packument, &[]),
        ),
        (
            format!("{chosen}/@acme%2fcli"),
            None,
            response(401, "", &[]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = auth_client_with(
        steps.clone(),
        dir.path(),
        vec![basic("https://npm.acme.dev", "ci", "hunter2")],
    )
    .await;
    let tool = |registry: &str| {
        patchula_config::PackageId::new(Source::Mise, Some(registry.into()), "npm:@acme/cli")
    };
    let (catalog, sent) = patchula_http::tracked(client.lookup(&tool(operator))).await;
    let catalog = catalog.unwrap();
    assert!(sent.credentials);
    let listed: Vec<_> = catalog
        .versions
        .iter()
        .map(|v| (v.version.as_str(), v.prerelease, v.published_at.is_some()))
        .collect();
    assert_eq!(
        listed,
        [("1.1.0-beta.1", true, true), ("1.0.0", false, true)]
    );
    assert!(catalog.dist_tags.is_empty());
    let (catalog, sent) = patchula_http::tracked(client.lookup(&tool(chosen))).await;
    assert!(catalog.is_err());
    assert!(!sent.credentials);
    assert!(steps.0.lock().unwrap().is_empty());
    // The same cache read without the operator's entry asks again,
    // anonymously, rather than reuse the credentialed answer.
    let anonymous = Arc::new(AuthSteps(Mutex::new(VecDeque::from([(
        format!("{operator}/@acme%2fcli"),
        None,
        response(401, "", &[]),
    )]))));
    let reader = auth_client_with(anonymous.clone(), dir.path(), Vec::new()).await;
    assert!(reader.lookup(&tool(operator)).await.is_err());
    assert!(anonymous.0.lock().unwrap().is_empty());
    // A tool mise installs with another backend takes no registry, and is
    // never sent to one.
    for name in [
        "cargo:ripgrep",
        "aqua:jqlang/jq",
        "biome",
        "npm:github:acme/cli",
    ] {
        let id = patchula_config::PackageId::new(Source::Mise, Some(operator.into()), name);
        assert!(
            matches!(
                client.lookup(&id).await,
                Err(patchula_datasource::Error::Registry(_))
            ),
            "{name}"
        );
    }
}

/// Steps matched by URL rather than order, each with the authorization it
/// must carry: for lookups that fan out (Go's `.info` dates), where each
/// URL's own requests and their credentials are under test, not the
/// interleaving of different URLs.
struct AuthByUrl(Mutex<VecDeque<(String, Option<String>, Response)>>);
impl Transport for AuthByUrl {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        let mut steps = self.0.lock().unwrap();
        let at = steps
            .iter()
            .position(|(url, _, _)| url == request.url().as_str())
            .unwrap_or_else(|| panic!("unexpected network read: {}", request.url()));
        let (url, authorization, response) = steps.remove(at).unwrap();
        assert_eq!(
            request
                .headers()
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_owned()),
            authorization,
            "{url}"
        );
        Box::pin(async { Ok(response) })
    }
}
async fn by_url_client(
    steps: Arc<AuthByUrl>,
    dir: &std::path::Path,
    credentials: Vec<patchula_http::Credential>,
) -> Client {
    let cache = Cache::open(dir.join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    Client::new(
        patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            steps.clone(),
        )
        .unwrap(),
        Cached::with_options(
            cache.clone(),
            steps,
            patchula_http::Options {
                default_host_concurrency: 4,
                registry_retries: 0,
                credentials,
                ..patchula_datasource::http_options()
            },
        )
        .unwrap(),
        cache,
    )
    .with_versions_host(false)
}
fn by_url(steps: Vec<(String, Option<&str>, Response)>) -> Arc<AuthByUrl> {
    Arc::new(AuthByUrl(Mutex::new(
        steps
            .into_iter()
            .map(|(url, auth, response)| (url, auth.map(str::to_owned), response))
            .collect(),
    )))
}
const ACME_BASIC: &str = "Basic Y2k6aHVudGVyMg==";

/// A PEP 691 page for `project` with one wheel per `(version, yanked)`.
fn simple_page(project: &str, versions: &[(&str, bool)]) -> String {
    let files: Vec<String> = versions
        .iter()
        .map(|(version, yanked)| {
            format!(
                r#"{{"filename":"{}-{version}-py3-none-any.whl","url":"x","hashes":{{}},"upload-time":"2026-01-01T00:00:00Z","yanked":{yanked}}}"#,
                project.replace('-', "_")
            )
        })
        .collect();
    format!(
        r#"{{"meta":{{"api-version":"1.1"}},"name":"{project}","files":[{}]}}"#,
        files.join(",")
    )
}

/// The operator's Python index in the `pipx:` tests, which their
/// credentials cover.
const PIPX_OPERATOR: &str = "https://pypi.acme.dev/simple";

/// `pipx:acme-cli` looked up with the recorded `registry`, answered by
/// `steps`, each of which must be asked: the catalog, and whether
/// credentials were sent.
async fn pipx_lookup(
    steps: Vec<(String, Option<&str>, Response)>,
    registry: String,
) -> (
    patchula_datasource::Result<patchula_datasource::Catalog>,
    bool,
) {
    let steps = by_url(steps);
    let dir = tempfile::tempdir().unwrap();
    let client = by_url_client(
        steps.clone(),
        dir.path(),
        vec![basic("https://pypi.acme.dev", "ci", "hunter2")],
    )
    .await;
    let id = patchula_config::PackageId::new(Source::Mise, Some(registry.into()), "pipx:acme-cli");
    let (catalog, sent) = patchula_http::tracked(client.lookup(&id)).await;
    assert!(steps.0.lock().unwrap().is_empty(), "an index was not asked");
    (catalog, sent.credentials)
}

/// A `pipx:` tool is read from the Python indexes its installer reads, with
/// the recorded strategy: `first-index` takes the first index that has the
/// tool, past any that answers 404, and the unsafe strategies take every
/// index's versions together. Operator credentials go only to the index
/// their entry covers, a repository-chosen index gets anonymous requests,
/// and the versions are listed as mise lists a `pipx:` tool: no fully
/// yanked releases, PEP 440 prereleases flagged.
#[tokio::test]
async fn a_mise_pypi_tool_is_read_from_the_indexes_its_installer_reads() {
    let operator = PIPX_OPERATOR;
    let chosen = "https://pypi.elsewhere.dev/simple";
    let listed = |catalog: patchula_datasource::Catalog| {
        catalog
            .versions
            .into_iter()
            .map(|v| (v.version, v.prerelease))
            .collect::<Vec<_>>()
    };
    let page = |versions: &[(&str, bool)]| response(200, &simple_page("acme-cli", versions), &[]);
    let operator_page = || {
        (
            format!("{operator}/acme-cli/"),
            Some(ACME_BASIC),
            page(&[("1.0.0", false), ("1.1.0b1", false), ("0.9.0", true)]),
        )
    };
    let lookup = pipx_lookup;
    // The first index has it: with `first-index` the later one is never
    // asked, whatever it holds.
    let (catalog, credentials_sent) = lookup(
        vec![operator_page()],
        format!("first-index: {operator}, {chosen}"),
    )
    .await;
    assert!(credentials_sent);
    assert_eq!(
        listed(catalog.unwrap()),
        // mise orders a tool's versions loosely, so a PEP 440 prerelease
        // sorts after every version that orders.
        [("1.0.0".to_owned(), false), ("1.1.0b1".to_owned(), true)]
    );
    // Only the second index has it: uv moves past the first's 404 and
    // installs from the second, so its versions are the tool's.
    let (catalog, _) = lookup(
        vec![
            (format!("{chosen}/acme-cli/"), None, response(404, "", &[])),
            operator_page(),
        ],
        format!("first-index: {chosen}, {operator}"),
    )
    .await;
    assert_eq!(
        listed(catalog.unwrap()),
        [("1.0.0".to_owned(), false), ("1.1.0b1".to_owned(), true)]
    );
    // A PyTorch index answers 403 for a package it lacks, which uv moves
    // past too.
    let (catalog, _) = lookup(
        vec![
            (
                "https://download.pytorch.org/whl/cpu/acme-cli/".to_owned(),
                None,
                response(403, "", &[]),
            ),
            operator_page(),
        ],
        format!("first-index: https://download.pytorch.org/whl/cpu, {operator}"),
    )
    .await;
    assert!(catalog.is_ok());
    // The unsafe strategies take every index's versions together.
    for strategy in ["unsafe-best-match", "unsafe-first-match"] {
        let (catalog, _) = lookup(
            vec![
                operator_page(),
                (
                    format!("{chosen}/acme-cli/"),
                    None,
                    page(&[("1.0.0", false), ("1.2.0", false)]),
                ),
            ],
            format!("{strategy}: {operator}, {chosen}"),
        )
        .await;
        assert_eq!(
            listed(catalog.unwrap()),
            [
                ("1.2.0".to_owned(), false),
                ("1.0.0".to_owned(), false),
                ("1.1.0b1".to_owned(), true)
            ],
            "{strategy}"
        );
    }
    // Under the unsafe strategies uv reads an authentication error from any
    // index as the index lacking the tool, and takes the others' versions.
    for (strategy, status) in [
        ("unsafe-best-match", 403),
        ("unsafe-best-match", 401),
        ("unsafe-first-match", 407),
        ("unsafe-first-match", 511),
    ] {
        let (catalog, credentials_sent) = lookup(
            vec![
                operator_page(),
                (
                    format!("{chosen}/acme-cli/"),
                    None,
                    response(status, "", &[]),
                ),
            ],
            format!("{strategy}: {operator}, {chosen}"),
        )
        .await;
        assert!(credentials_sent);
        assert_eq!(
            listed(catalog.unwrap()),
            [("1.0.0".to_owned(), false), ("1.1.0b1".to_owned(), true)],
            "{strategy} {status}"
        );
    }
    // Under `first-index` a 403 from any index but PyTorch's stops uv, and
    // the lookup with it.
    let (catalog, _) = lookup(
        vec![(format!("{chosen}/acme-cli/"), None, response(403, "", &[]))],
        format!("first-index: {chosen}, {operator}"),
    )
    .await;
    assert!(catalog.is_err());
    // No index has it.
    let (catalog, _) = lookup(
        vec![
            (format!("{chosen}/acme-cli/"), None, response(404, "", &[])),
            (
                format!("{operator}/acme-cli/"),
                Some(ACME_BASIC),
                response(404, "", &[]),
            ),
        ],
        format!("first-index: {chosen}, {operator}"),
    )
    .await;
    assert!(matches!(
        catalog,
        Err(patchula_datasource::Error::Registry(_))
    ));
    // A repository-chosen private index refuses an anonymous read, which
    // stops uv as it stops the lookup, without sending credentials.
    let (catalog, credentials_sent) = lookup(
        vec![(format!("{chosen}/acme-cli/"), None, response(401, "", &[]))],
        format!("first-index: {chosen}, {operator}"),
    )
    .await;
    assert!(catalog.is_err());
    assert!(!credentials_sent);
    // A value the Count cannot request fails without a request.
    for registry in [
        format!("first-index: {chosen}, https://$HOST/simple"),
        "https://user@pypi.acme.dev/simple".to_owned(),
    ] {
        let (catalog, _) = lookup(Vec::new(), registry).await;
        assert!(matches!(
            catalog,
            Err(patchula_datasource::Error::Registry(_))
        ));
    }
}

/// A cargo tool, and a crate a manifest takes from another registry, is
/// read from that registry's sparse index, laid out as crates.io's. An
/// operator entry's credentials go only to the index it covers; a
/// repository-chosen index is read anonymously, and a Git index is never
/// requested.
#[tokio::test]
async fn crates_are_read_from_another_registry_s_sparse_index() {
    let operator = "sparse+https://crates.acme.dev/index/";
    let chosen = "sparse+https://crates.elsewhere.dev/";
    let lines = concat!(
        r#"{"name":"ripgrep","vers":"13.0.0","yanked":false,"pubtime":"2025-01-01T00:00:00Z"}"#,
        "\n",
        r#"{"name":"ripgrep","vers":"14.0.0","yanked":true}"#,
        "\n",
        r#"{"name":"ripgrep","vers":"14.1.0-rc.1","yanked":false}"#,
        "\n",
    );
    let steps = by_url(vec![
        (
            "https://crates.acme.dev/index/ri/pg/ripgrep".into(),
            Some(ACME_BASIC),
            response(200, lines, &[]),
        ),
        (
            "https://crates.acme.dev/index/se/rd/serde".into(),
            Some(ACME_BASIC),
            response(
                200,
                r#"{"name":"serde","vers":"1.0.0","yanked":false}"#,
                &[],
            ),
        ),
        (
            "https://crates.elsewhere.dev/ri/pg/ripgrep".into(),
            None,
            response(401, "", &[]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = by_url_client(
        steps.clone(),
        dir.path(),
        vec![basic("https://crates.acme.dev", "ci", "hunter2")],
    )
    .await;
    let tool = |registry: &str| {
        patchula_config::PackageId::new(Source::Mise, Some(registry.into()), "cargo:ripgrep")
    };
    let (catalog, sent) = patchula_http::tracked(client.lookup(&tool(operator))).await;
    assert!(sent.credentials);
    let listed: Vec<_> = catalog
        .unwrap()
        .versions
        .into_iter()
        .map(|v| (v.version, v.prerelease, v.published_at.is_some()))
        .collect();
    assert_eq!(
        listed,
        [
            ("14.1.0-rc.1".to_owned(), true, false),
            ("13.0.0".to_owned(), false, true)
        ]
    );
    let manifest = patchula_config::PackageId::new(Source::Crates, Some(operator.into()), "serde");
    let catalog = client.lookup(&manifest).await.unwrap();
    assert_eq!(catalog.versions[0].version, "1.0.0");
    let (catalog, sent) = patchula_http::tracked(client.lookup(&tool(chosen))).await;
    assert!(catalog.is_err());
    assert!(!sent.credentials);
    assert!(steps.0.lock().unwrap().is_empty());
    for (source, name, registry) in [
        (
            Source::Mise,
            "cargo:ripgrep",
            "https://github.com/acme/index",
        ),
        (Source::Mise, "cargo:ripgrep", "sparse+https://$HOST/index/"),
        (Source::Crates, "serde", "https://github.com/acme/index"),
        (Source::Mise, "aqua:jqlang/jq", operator),
    ] {
        let id = patchula_config::PackageId::new(source, Some(registry.into()), name);
        assert!(
            matches!(
                client.lookup(&id).await,
                Err(patchula_datasource::Error::Registry(_))
            ),
            "{name} {registry}"
        );
    }
}

/// A go tool is read through the module proxies its `GOPROXY` lists, as
/// mise finds it: each module path the package may be in, deepest first,
/// asked of the proxies in turn (`|` moves past any failure, `,` past a 404
/// or 410), its versions listed without their `v` and dated through `.info`.
/// Operator credentials go only to the proxy their entry covers. A tool no
/// proxy serves fails, saying so when the list goes on to `direct`.
#[tokio::test]
async fn a_mise_go_tool_is_read_through_its_module_proxies() {
    let operator = "https://goproxy.acme.dev";
    let chosen = "https://proxy.elsewhere.dev";
    let module = "github.com/acme/tool";
    let path = |module: &str, endpoint: &str| format!("{module}/{endpoint}");
    let info = |time: &str| format!(r#"{{"Version":"x","Time":"{time}"}}"#);
    let steps = by_url(vec![
        (
            format!(
                "{operator}/{}",
                path(&format!("{module}/cmd/tool"), "@v/list")
            ),
            Some(ACME_BASIC),
            response(404, "", &[]),
        ),
        (
            format!(
                "{chosen}/{}",
                path(&format!("{module}/cmd/tool"), "@v/list")
            ),
            None,
            response(404, "", &[]),
        ),
        (
            format!("{operator}/{}", path(&format!("{module}/cmd"), "@v/list")),
            Some(ACME_BASIC),
            response(410, "", &[]),
        ),
        (
            format!("{chosen}/{}", path(&format!("{module}/cmd"), "@v/list")),
            None,
            response(404, "", &[]),
        ),
        (
            format!("{operator}/{}", path(module, "@v/list")),
            Some(ACME_BASIC),
            response(500, "", &[]),
        ),
        (
            format!("{chosen}/{}", path(module, "@v/list")),
            None,
            response(200, "v1.0.0\nv1.1.0-rc.1\nnot-a-version\n", &[]),
        ),
        (
            format!("{operator}/{}", path(module, "@v/v1.0.0.info")),
            Some(ACME_BASIC),
            response(200, &info("2026-01-01T00:00:00Z"), &[]),
        ),
        (
            format!("{operator}/{}", path(module, "@v/v1.1.0-rc.1.info")),
            Some(ACME_BASIC),
            response(404, "", &[]),
        ),
        (
            format!("{chosen}/{}", path(module, "@v/v1.1.0-rc.1.info")),
            None,
            response(200, &info("2026-02-01T00:00:00Z"), &[]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = by_url_client(
        steps.clone(),
        dir.path(),
        vec![basic("https://goproxy.acme.dev", "ci", "hunter2")],
    )
    .await;
    let tool = |registry: &str| {
        patchula_config::PackageId::new(
            Source::Mise,
            Some(registry.into()),
            "go:github.com/acme/tool/cmd/tool",
        )
    };
    let catalog = client
        .lookup(&tool(&format!("{operator}|{chosen},direct")))
        .await
        .unwrap();
    let listed: Vec<_> = catalog
        .versions
        .iter()
        .map(|v| (v.version.as_str(), v.prerelease, v.published_at.as_deref()))
        .collect();
    assert_eq!(
        listed,
        [
            ("1.1.0-rc.1", true, Some("2026-02-01T00:00:00Z")),
            ("1.0.0", false, Some("2026-01-01T00:00:00Z")),
        ]
    );
    assert!(steps.0.lock().unwrap().is_empty());
    // No proxy serves any module path: `direct` would go to version
    // control, which the Count does not read; without it, nothing is found.
    let misses = |proxy: &str| {
        patchula_mise::go_module_candidates("github.com/acme/tool/cmd/tool")
            .into_iter()
            .map(|module| {
                (
                    format!("{proxy}/{module}/@v/list"),
                    None,
                    response(404, "", &[]),
                )
            })
            .collect::<Vec<_>>()
    };
    for (registry, direct) in [
        (format!("{chosen},direct"), true),
        (format!("{chosen},off,{operator}"), false),
    ] {
        let steps = by_url(misses(chosen));
        let dir = tempfile::tempdir().unwrap();
        let client = by_url_client(steps.clone(), dir.path(), Vec::new()).await;
        let error = client.lookup(&tool(&registry)).await.unwrap_err();
        assert_eq!(
            matches!(error, patchula_datasource::Error::Registry(_)),
            direct,
            "{registry}: {error}"
        );
        assert!(steps.0.lock().unwrap().is_empty());
    }
    // A failure a `,` does not move past ends the lookup.
    let steps = by_url(vec![(
        format!("{chosen}/{module}/cmd/tool/@v/list"),
        None,
        response(500, "", &[]),
    )]);
    let dir = tempfile::tempdir().unwrap();
    let client = by_url_client(steps.clone(), dir.path(), Vec::new()).await;
    assert!(
        client
            .lookup(&tool(&format!("{chosen},{operator}")))
            .await
            .is_err()
    );
    assert!(steps.0.lock().unwrap().is_empty());
    // Go would try version control before the proxies, and a proxy the
    // Count cannot request: both fail without a request.
    for registry in [
        "file:///opt/goproxy",
        "https://user@goproxy.acme.dev",
        "direct,https://goproxy.acme.dev",
    ] {
        assert!(matches!(
            client.lookup(&tool(registry)).await,
            Err(patchula_datasource::Error::Registry(_))
        ));
    }
}

#[tokio::test]
async fn escaped_npm_names_are_refused_and_mirrored_reads_count_as_credentialed() {
    let dir = tempfile::tempdir().unwrap();
    let mirror = basic("https://acme.jfrog.io/api/npm/npm-remote", "ci", "hunter2")
        .mirroring("https://registry.npmjs.org")
        .unwrap();
    let packument = r#"{"name":"react","dist-tags":{"latest":"19.0.0"},
        "versions":{"19.0.0":{"name":"react","version":"19.0.0"}},
        "time":{"19.0.0":"2026-01-01T00:00:00.000Z"}}"#;
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([(
        "https://acme.jfrog.io/api/npm/npm-remote/react".to_owned(),
        Some("Basic Y2k6aHVudGVyMg==".to_owned()),
        response(200, packument, &[]),
    )]))));
    let client = auth_client_with(
        steps.clone(),
        dir.path(),
        vec![mirror, basic("https://npm.acme.dev", "ci", "hunter2")],
    )
    .await;
    // An escape stays one URL segment here, but a registry that decodes it
    // could serve another path under the same credentials.
    for package in ["@x/..%2f..%2fother", "a b"] {
        assert!(
            client
                .lookup(&patchula_config::PackageId::new(
                    Source::Npm,
                    Some("https://npm.acme.dev/repo".into()),
                    package
                ))
                .await
                .is_err(),
            "{package}"
        );
    }
    // A public package read through a credentialed mirror may be private,
    // and the lookup records that it sent the mirror's credentials.
    let (catalog, credentialed) = patchula_http::tracked(
        client.lookup(&patchula_config::PackageId::public(Source::Npm, "react")),
    )
    .await;
    assert!(catalog.is_ok() && credentialed.credentials);
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_python_package_is_read_from_its_private_index_or_not_at_all() {
    let json = r#"{"meta":{"api-version":"1.1"},"name":"acme-core","files":[
        {"filename":"acme_core-1.0.0-py3-none-any.whl","upload-time":"2026-01-01T00:00:00Z"},
        {"filename":"acme_core-1.1.0.tar.gz","upload-time":"2026-02-01T00:00:00Z"}]}"#;
    let html = r#"<!DOCTYPE html><html><body>
        <a href="../../packages/acme_auth-2.0.0.tar.gz#sha256=aa">acme_auth-2.0.0.tar.gz</a>
        <A HREF="../../packages/acme_auth-2.1.0-py3-none-any.whl" data-requires-python=">=3.8" data-yanked="">acme_auth-2.1.0-py3-none-any.whl</A>
        <a
          href="../../packages/acme_auth-2.2.0%2Blocal.tar.gz">acme_auth-2.2.0&#43;local.tar.gz</a>
        <a href="../../packages/other_pkg-9.0.0.tar.gz">other_pkg-9.0.0.tar.gz</a>
        </body></html>"#;
    let steps = Arc::new(AuthSteps(Mutex::new(VecDeque::from([
        (
            "https://pypi.acme.dev/simple/acme-core/".to_owned(),
            Some("Basic Y2k6aHVudGVyMg==".to_owned()),
            response(
                200,
                json,
                &[("content-type", "application/vnd.pypi.simple.v1+json")],
            ),
        ),
        (
            "https://pypi.acme.dev/simple/acme-auth/".to_owned(),
            Some("Basic Y2k6aHVudGVyMg==".to_owned()),
            response(200, html, &[("content-type", "text/html")]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let client = auth_client_with(
        steps.clone(),
        dir.path(),
        vec![basic("https://pypi.acme.dev", "ci", "hunter2")],
    )
    .await;
    let id = |name: &str, registry: &str| {
        patchula_config::PackageId::new(Source::Pypi, Some(registry.into()), name)
    };
    let (core, credentialed) =
        patchula_http::tracked(client.lookup(&id("acme_core", "https://pypi.acme.dev/simple/")))
            .await;
    let core = core.unwrap();
    assert!(credentialed.credentials);
    assert!(
        core.versions
            .iter()
            .any(|v| v.version == "1.1.0" && v.published_at.is_some())
    );
    let auth = client
        .lookup(&id("acme-auth", "https://pypi.acme.dev/simple"))
        .await
        .unwrap();
    let yanked = |version: &str| {
        auth.versions
            .iter()
            .find(|v| v.version == version)
            .unwrap()
            .yanked
    };
    assert!(!yanked("2.0.0") && yanked("2.1.0") && !yanked("2.2.0+local"));
    // Another project's file on the page lends it no version.
    assert!(auth.versions.iter().all(|v| v.version != "9.0.0"));
    assert!(steps.0.lock().unwrap().is_empty());
    // An ambiguous package is never looked up, with a reason to act on.
    let ambiguous = patchula_config::PackageId::new(
        Source::Pypi,
        Some(patchula_config::Registry::ambiguous(&[
            "https://pypi.org/simple".into(),
            "https://pypi.acme.dev/simple".into(),
        ])),
        "acme-tools",
    );
    let error = client.lookup(&ambiguous).await.unwrap_err().to_string();
    assert!(
        error.contains("several registries") && error.contains("lockfile"),
        "{error}"
    );
}

#[tokio::test]
async fn a_tag_outside_the_registry_alphabet_is_refused_before_any_read() {
    let steps = Arc::new(Steps(Mutex::new(VecDeque::new())));
    let dir = tempfile::tempdir().unwrap();
    let sources = client(steps.clone(), dir.path()).await;
    for tag in ["", "has space", "semi;colon", "slash/tag"] {
        assert!(matches!(
            sources.registry_digest("spec", tag).await,
            Err(patchula_datasource::Error::Invalid)
        ));
    }
    assert!(steps.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_charts_source_falls_back_to_the_manifest_annotation() {
    let digest = format!("sha256:{}", "b".repeat(64));
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.cncf.helm.config.v1+json","digest":"{digest}"}},"annotations":{{"org.opencontainers.image.source":"https://github.com/spec/chart"}}}}"#
    );
    // The chart config's own `sources` names nothing readable, so the
    // manifest annotation is what release notes read.
    let config = r#"{"config":{"Labels":{}},"sources":["not a repository"],"annotations":{}}"#;
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            "https://registry.example/v2/spec/chart/manifests/1.0.0".into(),
            response(200, &manifest, &[]),
        ),
        (
            format!("https://registry.example/v2/spec/chart/blobs/{digest}"),
            response(200, config, &[]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let sources = client(steps.clone(), dir.path()).await;
    let repository = sources
        .image_source("registry.example/spec/chart", "1.0.0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repository.github.as_deref(), Some("spec/chart"));
    assert_eq!(repository.url, "https://github.com/spec/chart");
    assert!(repository.chart_sources);
    assert!(steps.0.lock().unwrap().is_empty());
}
/// A Link header that cycles back to the first page fails the walk rather
/// than reading page 1 again.
#[tokio::test]
async fn pagination_back_to_the_first_page_is_a_cycle() {
    let a = "https://registry.example/v2/spec/image/tags/list?n=1000";
    let b = "https://registry.example/v2/spec/image/tags/list?n=1000&last=1.0";
    // Only one answer per page: a second read of either panics.
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            a.into(),
            response(
                200,
                r#"{"tags":["1.0"]}"#,
                &[(
                    "link",
                    "</v2/spec/image/tags/list?n=1000&last=1.0>; rel=\"next\"",
                )],
            ),
        ),
        (
            b.into(),
            response(
                200,
                r#"{"tags":["2.0"]}"#,
                &[("link", "</v2/spec/image/tags/list?n=1000>; rel=\"next\"")],
            ),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let error = client(steps.clone(), dir.path())
        .await
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            "registry.example/spec/image",
        ))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("invalid package"), "{error}");
    assert!(steps.0.lock().unwrap().is_empty());
}

/// Answers each URL from its own queue after a short delay, logging every
/// request with its method and authorization, and the most requests that
/// were ever in flight at once.
#[derive(Default)]
struct Logged {
    answers: Mutex<std::collections::BTreeMap<String, VecDeque<Response>>>,
    log: Mutex<Vec<(String, String, Option<String>)>>,
    in_flight: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}
impl Logged {
    fn new(answers: impl IntoIterator<Item = (String, Response)>) -> Arc<Self> {
        let logged = Self::default();
        for (url, response) in answers {
            logged
                .answers
                .lock()
                .unwrap()
                .entry(url)
                .or_default()
                .push_back(response);
        }
        Arc::new(logged)
    }
    fn log(&self) -> Vec<(String, String, Option<String>)> {
        self.log.lock().unwrap().clone()
    }
    /// Queue more answers, for a later phase of a test.
    fn answer(&self, answers: impl IntoIterator<Item = (String, Response)>) {
        let mut queued = self.answers.lock().unwrap();
        for (url, response) in answers {
            queued.entry(url).or_default().push_back(response);
        }
    }
    fn finished(&self) -> bool {
        self.answers
            .lock()
            .unwrap()
            .values()
            .all(VecDeque::is_empty)
    }
}
impl Transport for Logged {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        use std::sync::atomic::Ordering;
        let url = request.url().to_string();
        self.log.lock().unwrap().push((
            request.method().to_string(),
            url.clone(),
            request
                .headers()
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_owned()),
        ));
        let response = self
            .answers
            .lock()
            .unwrap()
            .get_mut(&url)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("unexpected network read: {url}"));
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(response)
        })
    }
}

const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A cold read on Docker Hub or GHCR asks the token service those
/// registries always name before the registry, instead of after a 401, and
/// concurrent reads of one image share the token. An operator mirror of
/// Docker Hub changes neither where the read goes nor where the token
/// comes from: container registries are never mirrored.
#[tokio::test]
async fn cold_docker_hub_and_ghcr_reads_mint_one_token_before_the_first_read() {
    let mirror =
        patchula_http::Credential::new("https://mirror.example", patchula_http::Auth::Anonymous)
            .unwrap()
            .mirroring("https://registry-1.docker.io")
            .unwrap();
    for (package, token, base, credentials) in [
        (
            "spec",
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Fspec%3Apull",
            "https://registry-1.docker.io/v2/library/spec",
            vec![],
        ),
        (
            "spec",
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Fspec%3Apull",
            "https://registry-1.docker.io/v2/library/spec",
            vec![mirror.clone()],
        ),
        (
            "ghcr.io/spec/image",
            "https://ghcr.io/token?service=ghcr.io&scope=repository%3Aspec%2Fimage%3Apull",
            "https://ghcr.io/v2/spec/image",
            vec![],
        ),
    ] {
        let digest = || response(200, "", &[("docker-content-digest", DIGEST)]);
        let logged = Logged::new([
            (
                token.to_owned(),
                response(
                    200,
                    r#"{"token":"anonymous-fixture","expires_in":300}"#,
                    &[],
                ),
            ),
            (format!("{base}/manifests/1.0"), digest()),
            (format!("{base}/manifests/2.0"), digest()),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.sqlite"), Default::default())
            .await
            .unwrap();
        let client = Client::new(
            patchula_github::Client::with_transport(
                "offline",
                cache.clone(),
                Default::default(),
                logged.clone(),
            )
            .unwrap(),
            Cached::with_options(
                cache.clone(),
                logged.clone(),
                patchula_http::Options {
                    credentials,
                    ..patchula_datasource::http_options()
                },
            )
            .unwrap(),
            cache,
        )
        .with_versions_host(false);
        let (one, two) = tokio::join!(
            client.registry_digest(package, "1.0"),
            client.registry_digest(package, "2.0")
        );
        assert_eq!(one.unwrap(), DIGEST);
        assert_eq!(two.unwrap(), DIGEST);
        let log = logged.log();
        assert_eq!(log[0], ("GET".into(), token.into(), None), "{package}");
        assert_eq!(log.len(), 3, "{log:?}");
        for (method, _, authorization) in &log[1..] {
            assert_eq!(method, "HEAD");
            assert_eq!(authorization.as_deref(), Some("Bearer anonymous-fixture"));
        }
        assert!(logged.finished());
    }
}

/// A read the cache answers by itself mints no token, even with none left:
/// a manifest addressed by its digest never changes.
#[tokio::test]
async fn a_read_the_cache_answers_mints_no_token() {
    let token = "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Fspec%3Apull";
    let logged = Logged::new([
        (
            token.to_owned(),
            // Never persisted, so the next client has no token at all.
            response(
                200,
                r#"{"token":"anonymous-fixture","expires_in":300}"#,
                &[("cache-control", "no-store")],
            ),
        ),
        (
            format!("https://registry-1.docker.io/v2/library/spec/manifests/{DIGEST}"),
            response(200, "", &[("docker-content-digest", DIGEST)]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let client = auth_client_with_transport(logged.clone(), dir.path()).await;
        assert_eq!(
            client.registry_digest("spec", DIGEST).await.unwrap(),
            DIGEST
        );
    }
    assert_eq!(logged.log().len(), 2);
    assert!(logged.finished());
}

/// A token service that fails before the first read fails the read, as it
/// would after a 401, and the registry is not asked.
#[tokio::test]
async fn a_failed_token_before_the_first_read_fails_the_read() {
    let logged = Logged::new([(
        "https://ghcr.io/token?service=ghcr.io&scope=repository%3Aspec%2Fimage%3Apull".to_owned(),
        response(503, "", &[]),
    )]);
    let dir = tempfile::tempdir().unwrap();
    let error = auth_client_with_transport(logged.clone(), dir.path())
        .await
        .registry_digest("ghcr.io/spec/image", "1.0")
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            patchula_datasource::Error::Http(patchula_http::CacheError::Status(503))
        ),
        "{error}"
    );
    assert_eq!(logged.log().len(), 1);
}

const HUB_TOKEN: &str = "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Fspec%3Apull";
const HUB_MANIFEST: &str = "https://registry-1.docker.io/v2/library/spec/manifests/1.0";
fn hub_challenge(service: &str) -> Response {
    response(
        401,
        "",
        &[(
            "www-authenticate",
            format!(r#"Bearer realm="https://auth.docker.io/token",service="{service}""#).as_str(),
        )],
    )
}
fn token_answer(token: &str) -> Response {
    response(
        200,
        &format!(r#"{{"token":"{token}","expires_in":300}}"#),
        &[],
    )
}

/// A missing or private image refuses even the token minted for it a moment
/// ago, with the same challenge. That refusal is the answer: no second mint
/// and no second read, and the refused token is dropped, so the next client
/// mints its own.
#[tokio::test]
async fn a_refused_fresh_token_is_not_minted_again() {
    let logged = Logged::new([
        (HUB_TOKEN.to_owned(), token_answer("anonymous-one")),
        (HUB_MANIFEST.to_owned(), hub_challenge("registry.docker.io")),
        (HUB_TOKEN.to_owned(), token_answer("anonymous-two")),
        (
            HUB_MANIFEST.to_owned(),
            response(200, "", &[("docker-content-digest", DIGEST)]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let error = auth_client_with_transport(logged.clone(), dir.path())
        .await
        .registry_digest("spec", "1.0")
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            patchula_datasource::Error::Http(patchula_http::CacheError::Status(401))
        ),
        "{error}"
    );
    assert_eq!(
        logged.log(),
        [
            ("GET".into(), HUB_TOKEN.into(), None),
            (
                "HEAD".into(),
                HUB_MANIFEST.into(),
                Some("Bearer anonymous-one".into())
            ),
        ]
    );
    let client = auth_client_with_transport(logged.clone(), dir.path()).await;
    assert_eq!(client.registry_digest("spec", "1.0").await.unwrap(), DIGEST);
    assert_eq!(
        logged.log()[2..],
        [
            ("GET".into(), HUB_TOKEN.into(), None),
            (
                "HEAD".into(),
                HUB_MANIFEST.into(),
                Some("Bearer anonymous-two".into())
            ),
        ]
    );
    assert!(logged.finished());
}

/// A token from an earlier client that the registry refuses is replaced
/// once: it was not minted for this read.
#[tokio::test]
async fn a_refused_cached_token_is_minted_again_once() {
    let digest = || response(200, "", &[("docker-content-digest", DIGEST)]);
    let logged = Logged::new([
        (HUB_TOKEN.to_owned(), token_answer("anonymous-one")),
        (HUB_MANIFEST.to_owned(), digest()),
        (HUB_MANIFEST.to_owned(), hub_challenge("registry.docker.io")),
        (HUB_TOKEN.to_owned(), token_answer("anonymous-two")),
        (HUB_MANIFEST.to_owned(), digest()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let client = auth_client_with_transport(logged.clone(), dir.path()).await;
        assert_eq!(client.registry_digest("spec", "1.0").await.unwrap(), DIGEST);
    }
    let bearer = |token: &str| Some(format!("Bearer {token}"));
    assert_eq!(
        logged.log(),
        [
            ("GET".into(), HUB_TOKEN.into(), None),
            ("HEAD".into(), HUB_MANIFEST.into(), bearer("anonymous-one")),
            ("HEAD".into(), HUB_MANIFEST.into(), bearer("anonymous-one")),
            ("GET".into(), HUB_TOKEN.into(), None),
            ("HEAD".into(), HUB_MANIFEST.into(), bearer("anonymous-two")),
        ]
    );
    assert!(logged.finished());
}

/// A refusal of a fresh token that names another service than the one it
/// was minted from is followed once, with a token from the named service.
#[tokio::test]
async fn a_fresh_token_refused_for_another_service_is_replaced_once() {
    let other = "https://auth.docker.io/token?service=other.docker.io&scope=repository%3Alibrary%2Fspec%3Apull";
    let logged = Logged::new([
        (HUB_TOKEN.to_owned(), token_answer("anonymous-one")),
        (HUB_MANIFEST.to_owned(), hub_challenge("other.docker.io")),
        (other.to_owned(), token_answer("anonymous-two")),
        (
            HUB_MANIFEST.to_owned(),
            response(200, "", &[("docker-content-digest", DIGEST)]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = auth_client_with_transport(logged.clone(), dir.path()).await;
    assert_eq!(client.registry_digest("spec", "1.0").await.unwrap(), DIGEST);
    let bearer = |token: &str| Some(format!("Bearer {token}"));
    assert_eq!(
        logged.log(),
        [
            ("GET".into(), HUB_TOKEN.into(), None),
            ("HEAD".into(), HUB_MANIFEST.into(), bearer("anonymous-one")),
            ("GET".into(), other.into(), None),
            ("HEAD".into(), HUB_MANIFEST.into(), bearer("anonymous-two")),
        ]
    );
    assert!(logged.finished());
}

async fn auth_client_with_transport(transport: Arc<Logged>, dir: &std::path::Path) -> Client {
    let cache = Cache::open(dir.join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    Client::new(
        patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap(),
        Cached::with_options(
            cache.clone(),
            transport,
            patchula_datasource::http_options(),
        )
        .unwrap(),
        cache,
    )
    .with_versions_host(false)
}

/// The four cosign tags are asked about at once, and their answers are
/// taken in the order asking one at a time would: the platform's `.att`,
/// the index's `.att`, then the `.sbom`s. The first error before an SBOM is
/// found fails the read; one after it does not matter.
#[tokio::test]
async fn cosign_tags_are_asked_about_at_once_and_taken_in_order() {
    const BASE: &str = "https://registry.example/v2/spec/image";
    let child = format!("sha256:{}", "c".repeat(64));
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    let statement = serde_json::json!({
        "_type": "https://in-toto.io/Statement/v0.1",
        "predicateType": SPDX_TYPE,
        "subject": [{"name": "image", "digest": {"sha256": "c".repeat(64)}}],
        "predicate": serde_json::from_str::<serde_json::Value>(&spdx("openssl")).unwrap(),
    });
    use base64::Engine as _;
    let envelope = serde_json::json!({
        "payloadType": "application/vnd.in-toto+json",
        "payload": base64::engine::general_purpose::STANDARD.encode(statement.to_string()),
        "signatures": []
    })
    .to_string();
    let att = format!(
        r#"{{"schemaVersion":2,"layers":[{{"mediaType":"application/vnd.dsse.envelope.v1+json","digest":"{}","size":1,"annotations":{{"predicateType":"{SPDX_TYPE}"}}}}]}}"#,
        sha(&envelope)
    );
    let document = spdx("curl");
    let sbom = format!(
        r#"{{"schemaVersion":2,"layers":[{{"mediaType":"text/spdx+json","digest":"{}","size":1}}]}}"#,
        sha(&document)
    );
    let tag = |d: &str, suffix: &str| format!("{BASE}/manifests/{}{suffix}", d.replace(':', "-"));
    let named = |manifest: &str| response(200, "", &[("docker-content-digest", &sha(manifest))]);
    let missing = || response(404, "", &[]);
    let attestation = || {
        [
            (
                format!("{BASE}/manifests/{}", sha(&att)),
                response(200, &att, &[]),
            ),
            (
                format!("{BASE}/blobs/{}", sha(&envelope)),
                response(200, &envelope, &[]),
            ),
        ]
    };
    let spdx_sbom = || {
        [
            (
                format!("{BASE}/manifests/{}", sha(&sbom)),
                response(200, &sbom, &[]),
            ),
            (
                format!("{BASE}/blobs/{}", sha(&document)),
                response(200, &document, &[]),
            ),
        ]
    };
    use patchula_words::SbomSource::{CosignAtt, CosignSbom};
    /// The registry's answers, and the SBOM's source or the read's status.
    type Case = (
        Vec<(String, Response)>,
        Result<patchula_words::SbomSource, u16>,
    );
    let cases: Vec<Case> = vec![
        // Both kinds exist: the attestation wins without reading the SBOM.
        (
            [
                (tag(&child, ".att"), named(&att)),
                (tag(&digest, ".att"), missing()),
                (tag(&child, ".sbom"), named(&sbom)),
                (tag(&digest, ".sbom"), missing()),
            ]
            .into_iter()
            .chain(attestation())
            .collect(),
            Ok(CosignAtt),
        ),
        // No attestation: the platform's SBOM.
        (
            [
                (tag(&child, ".att"), missing()),
                (tag(&digest, ".att"), missing()),
                (tag(&child, ".sbom"), named(&sbom)),
                (tag(&digest, ".sbom"), missing()),
            ]
            .into_iter()
            .chain(spdx_sbom())
            .collect(),
            Ok(CosignSbom),
        ),
        // An error ahead of the SBOM fails the read.
        (
            vec![
                (tag(&child, ".att"), response(500, "", &[])),
                (tag(&digest, ".att"), missing()),
                (tag(&child, ".sbom"), named(&sbom)),
                (tag(&digest, ".sbom"), missing()),
            ],
            Err(500),
        ),
        // An error behind the attestation does not.
        (
            [
                (tag(&child, ".att"), named(&att)),
                (tag(&digest, ".att"), missing()),
                (tag(&child, ".sbom"), missing()),
                (tag(&digest, ".sbom"), response(500, "", &[])),
            ]
            .into_iter()
            .chain(attestation())
            .collect(),
            Ok(CosignAtt),
        ),
    ];
    for (answers, expected) in cases {
        let empty_referrers = || response(200, r#"{"schemaVersion":2,"manifests":[]}"#, &[]);
        let logged = Logged::new(
            [
                (
                    format!("{BASE}/manifests/{digest}"),
                    response(200, &index, &[]),
                ),
                (format!("{BASE}/referrers/{child}"), empty_referrers()),
                (format!("{BASE}/referrers/{digest}"), empty_referrers()),
            ]
            .into_iter()
            .chain(answers),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = auth_client_with_transport(logged.clone(), dir.path())
            .await
            .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
            .await;
        match (result, expected) {
            (Ok(patchula_datasource::ImageSbom::Found(sbom)), Ok(source)) => {
                assert_eq!(sbom.source, source);
            }
            (
                Err(patchula_datasource::Error::Http(patchula_http::CacheError::Status(status))),
                Err(expected),
            ) => assert_eq!(status, expected),
            (result, expected) => panic!("{result:?} for {expected:?}"),
        }
        assert!(logged.finished());
        assert!(
            logged.peak.load(std::sync::atomic::Ordering::SeqCst) >= 4,
            "the cosign tags were asked one at a time"
        );
        let heads: Vec<String> = logged
            .log()
            .into_iter()
            .filter(|(method, ..)| method == "HEAD")
            .map(|(_, url, _)| url)
            .collect();
        assert_eq!(heads.len(), 4, "{heads:?}");
    }
}

fn sigstore_bundle(subject_hex: &str, predicate_type: &str, spdx_json: &str) -> String {
    use base64::Engine as _;
    let statement = serde_json::json!({
        "_type": "https://in-toto.io/Statement/v1",
        "predicateType": predicate_type,
        "subject": [{"name": "registry.example/spec/image", "digest": {"sha256": subject_hex}}],
        "predicate": serde_json::from_str::<serde_json::Value>(spdx_json).unwrap(),
    });
    serde_json::json!({
        "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
        "verificationMaterial": {"certificate": {"rawBytes": "fixture"}},
        "dsseEnvelope": {
            "payloadType": "application/vnd.in-toto+json",
            "payload": base64::engine::general_purpose::STANDARD.encode(statement.to_string()),
            "signatures": []
        }
    })
    .to_string()
}

fn sigstore_referrer_manifest(
    subject_digest: &str,
    bundle_digest: &str,
    predicate: &str,
) -> String {
    serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "artifactType": "application/vnd.dev.sigstore.bundle.v0.3+json",
        "config": {
            "mediaType": "application/vnd.oci.empty.v1+json",
            "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
            "size": 2
        },
        "layers": [{
            "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "digest": bundle_digest,
            "size": 1
        }],
        "subject": {
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": subject_digest,
            "size": 1
        },
        "annotations": {
            "dev.sigstore.bundle.content": "dsse-envelope",
            "dev.sigstore.bundle.predicateType": predicate
        }
    })
    .to_string()
}

/// A registry that implements OCI 1.1 `/referrers/` answers without sending
/// any fallback or cosign tag HEADs, and skips non-SBOM Sigstore bundles
/// (such as SLSA provenance) without reading their manifests.
#[tokio::test]
async fn oci_referrers_api_reads_sigstore_bundle_and_skips_provenance() {
    let child_hex = "c".repeat(64);
    let child = format!("sha256:{child_hex}");
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    let bundle = sigstore_bundle(
        &child_hex,
        "https://spdx.dev/Document/v2.3",
        &spdx("openssl"),
    );
    let sbom_manifest =
        sigstore_referrer_manifest(&child, &sha(&bundle), "https://spdx.dev/Document/v2.3");
    let referrers_index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": format!("sha256:{}", "1".repeat(64)),
                "size": 1,
                "artifactType": "application/vnd.dev.sigstore.bundle.v0.3+json",
                "annotations": {
                    "dev.sigstore.bundle.content": "dsse-envelope",
                    "dev.sigstore.bundle.predicateType": "https://slsa.dev/provenance/v1"
                }
            },
            {
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": sha(&sbom_manifest),
                "size": 1,
                "artifactType": "application/vnd.dev.sigstore.bundle.v0.3+json",
                "annotations": {
                    "dev.sigstore.bundle.content": "dsse-envelope",
                    "dev.sigstore.bundle.predicateType": "https://spdx.dev/Document/v2.3"
                }
            }
        ]
    })
    .to_string();
    let logged = Logged::new([
        (
            format!("{BASE}/manifests/{digest}"),
            response(200, &index, &[]),
        ),
        (
            format!("{BASE}/referrers/{child}"),
            response(200, &referrers_index, &[]),
        ),
        (
            format!("{BASE}/referrers/{digest}"),
            response(200, r#"{"schemaVersion":2,"manifests":[]}"#, &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(&sbom_manifest)),
            response(200, &sbom_manifest, &[]),
        ),
        (
            format!("{BASE}/blobs/{}", sha(&bundle)),
            response(200, &bundle, &[]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let found = auth_client_with_transport(logged.clone(), dir.path())
        .await
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap();
    let patchula_datasource::ImageSbom::Found(sbom) = found else {
        panic!("{found:?}");
    };
    assert_eq!(sbom.source, patchula_words::SbomSource::Referrer);
    assert!(
        sbom.sources
            .contains(&("openssl".into(), "3.0.17-1".into()))
    );
    assert!(
        logged.log().iter().all(|(method, ..)| method != "HEAD"),
        "expected no tag HEADs when Referrers API found the SBOM: {:?}",
        logged.log()
    );
    assert!(logged.finished());
}

/// When `/referrers/` returns 404 (as GHCR does), `actions/attest-sbom`
/// publishes the referrers index at tag `sha256-<hex>`. Fallback tags and
/// cosign tags are HEADed in one parallel batch, and the winning tag's index is
/// read by `Docker-Content-Digest`.
#[tokio::test]
async fn oci_referrers_fallback_tag_matches_actions_attest_sbom_layout() {
    let child_hex = "d".repeat(64);
    let child = format!("sha256:{child_hex}");
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    let bundle = sigstore_bundle(&child_hex, "https://spdx.dev/Document/v2.3", &spdx("curl"));
    let sbom_manifest =
        sigstore_referrer_manifest(&child, &sha(&bundle), "https://spdx.dev/Document/v2.3");
    let fallback_index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": sha(&sbom_manifest),
            "size": 1,
            "artifactType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "annotations": {
                "dev.sigstore.bundle.content": "dsse-envelope",
                "dev.sigstore.bundle.predicateType": "https://spdx.dev/Document/v2.3"
            }
        }]
    })
    .to_string();
    let tag = |d: &str, suffix: &str| format!("{BASE}/manifests/{}{suffix}", d.replace(':', "-"));
    let missing = || response(404, "", &[]);
    let logged = Logged::new([
        (
            format!("{BASE}/manifests/{digest}"),
            response(200, &index, &[]),
        ),
        (format!("{BASE}/referrers/{child}"), missing()),
        (format!("{BASE}/referrers/{digest}"), missing()),
        (
            tag(&child, ""),
            response(200, "", &[("docker-content-digest", &sha(&fallback_index))]),
        ),
        (tag(&digest, ""), missing()),
        (tag(&child, ".att"), missing()),
        (tag(&digest, ".att"), missing()),
        (tag(&child, ".sbom"), missing()),
        (tag(&digest, ".sbom"), missing()),
        (
            format!("{BASE}/manifests/{}", sha(&fallback_index)),
            response(200, &fallback_index, &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(&sbom_manifest)),
            response(200, &sbom_manifest, &[]),
        ),
        (
            format!("{BASE}/blobs/{}", sha(&bundle)),
            response(200, &bundle, &[]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let found = auth_client_with_transport(logged.clone(), dir.path())
        .await
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap();
    let patchula_datasource::ImageSbom::Found(sbom) = found else {
        panic!("{found:?}");
    };
    assert_eq!(sbom.source, patchula_words::SbomSource::Referrer);
    assert!(sbom.sources.contains(&("curl".into(), "3.0.17-1".into())));
    assert!(
        logged.peak.load(std::sync::atomic::Ordering::SeqCst) >= 6,
        "fallback and cosign tags were not HEADed together"
    );
    assert!(logged.finished());
}

/// Referrers API pagination follows same-origin `Link: rel="next"` pages, and
/// direct `application/spdx+json` referrers work alongside Sigstore bundles
/// while mismatched manifest or in-toto subjects are skipped.
#[tokio::test]
async fn oci_referrers_paginate_skip_wrong_subjects_and_read_direct_spdx() {
    let child_hex = "e".repeat(64);
    let child = format!("sha256:{child_hex}");
    let wrong_hex = "f".repeat(64);
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    // Page 1 has a Sigstore bundle whose in-toto subject is another digest,
    // plus a direct SPDX manifest whose OCI subject is another digest.
    let wrong_bundle =
        sigstore_bundle(&wrong_hex, "https://spdx.dev/Document/v2.3", &spdx("wrong"));
    let wrong_in_toto_manifest = sigstore_referrer_manifest(
        &child,
        &sha(&wrong_bundle),
        "https://spdx.dev/Document/v2.3",
    );
    let direct_doc = spdx("zlib");
    let wrong_oci_subject_manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "artifactType": "application/spdx+json",
        "layers": [{"mediaType": "application/spdx+json", "digest": sha(&direct_doc), "size": 1}],
        "subject": {"digest": format!("sha256:{wrong_hex}"), "size": 1}
    })
    .to_string();
    let good_direct_manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "artifactType": "application/spdx+json",
        "layers": [{"mediaType": "application/spdx+json", "digest": sha(&direct_doc), "size": 1}],
        "subject": {"digest": child, "size": 1}
    })
    .to_string();
    let page1 = serde_json::json!({
        "schemaVersion": 2,
        "manifests": [
            {
                "digest": sha(&wrong_in_toto_manifest),
                "artifactType": "application/vnd.dev.sigstore.bundle.v0.3+json",
                "annotations": {"dev.sigstore.bundle.predicateType": "https://spdx.dev/Document/v2.3"}
            },
            {
                "digest": sha(&wrong_oci_subject_manifest),
                "artifactType": "application/spdx+json"
            }
        ]
    })
    .to_string();
    let page2 = serde_json::json!({
        "schemaVersion": 2,
        "manifests": [
            {
                "digest": format!("sha512:{}", "0".repeat(128)),
                "artifactType": "application/spdx+json"
            },
            {
                "digest": format!("sha256:{}", "9".repeat(64)),
                "artifactType": "application/spdx+json"
            },
            {
                "digest": sha(&good_direct_manifest),
                "artifactType": "application/spdx+json"
            }
        ]
    })
    .to_string();
    let next_path = format!("/v2/spec/image/referrers/sha256%3A{child_hex}?page=2");
    let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
        (
            format!("{BASE}/manifests/{digest}"),
            response(200, &index, &[]),
        ),
        (
            format!("{BASE}/referrers/{child}"),
            response(
                200,
                &page1,
                &[("link", &format!("<{next_path}>; rel=\"next\""))],
            ),
        ),
        (
            format!("{BASE}/referrers/{digest}"),
            response(200, r#"{"schemaVersion":2,"manifests":[]}"#, &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(&wrong_in_toto_manifest)),
            response(200, &wrong_in_toto_manifest, &[]),
        ),
        (
            format!("{BASE}/blobs/{}", sha(&wrong_bundle)),
            response(200, &wrong_bundle, &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(&wrong_oci_subject_manifest)),
            response(200, &wrong_oci_subject_manifest, &[]),
        ),
        (
            format!("https://registry.example{next_path}"),
            response(200, &page2, &[]),
        ),
        (
            format!("{BASE}/manifests/sha256:{}", "9".repeat(64)),
            response(404, "", &[]),
        ),
        (
            format!("{BASE}/manifests/{}", sha(&good_direct_manifest)),
            response(200, &good_direct_manifest, &[]),
        ),
        (
            format!("{BASE}/blobs/{}", sha(&direct_doc)),
            response(200, &direct_doc, &[]),
        ),
    ]))));
    let dir = tempfile::tempdir().unwrap();
    let found = client(steps.clone(), dir.path())
        .await
        .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
        .await
        .unwrap();
    let patchula_datasource::ImageSbom::Found(sbom) = found else {
        panic!("{found:?}");
    };
    assert_eq!(sbom.source, patchula_words::SbomSource::Referrer);
    assert!(sbom.sources.contains(&("zlib".into(), "3.0.17-1".into())));
    assert!(steps.0.lock().unwrap().is_empty());
}

/// An error on the index digest's `/referrers/` does not fail a read when the
/// platform digest's fallback tag wins ahead of it, and does fail the read when
/// the platform fallback tag is missing.
#[tokio::test]
async fn oci_referrers_error_precedence_honours_platform_fallback_tag() {
    let child_hex = "a".repeat(64);
    let child = format!("sha256:{child_hex}");
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    let bundle = sigstore_bundle(&child_hex, "https://spdx.dev/Document/v2.3", &spdx("expat"));
    let sbom_manifest =
        sigstore_referrer_manifest(&child, &sha(&bundle), "https://spdx.dev/Document/v2.3");
    let fallback_index = serde_json::json!({
        "schemaVersion": 2,
        "manifests": [{
            "digest": sha(&sbom_manifest),
            "artifactType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "annotations": {"dev.sigstore.bundle.predicateType": "https://spdx.dev/Document/v2.3"}
        }]
    })
    .to_string();
    let tag = |d: &str, suffix: &str| format!("{BASE}/manifests/{}{suffix}", d.replace(':', "-"));
    let missing = || response(404, "", &[]);
    for platform_found in [true, false] {
        let mut answers = vec![
            (
                format!("{BASE}/manifests/{digest}"),
                response(200, &index, &[]),
            ),
            (format!("{BASE}/referrers/{child}"), missing()),
            (format!("{BASE}/referrers/{digest}"), response(500, "", &[])),
            (
                tag(&child, ""),
                if platform_found {
                    response(200, "", &[("docker-content-digest", &sha(&fallback_index))])
                } else {
                    missing()
                },
            ),
            (tag(&child, ".att"), missing()),
            (tag(&digest, ".att"), missing()),
            (tag(&child, ".sbom"), missing()),
            (tag(&digest, ".sbom"), missing()),
        ];
        if platform_found {
            answers.extend([
                (
                    format!("{BASE}/manifests/{}", sha(&fallback_index)),
                    response(200, &fallback_index, &[]),
                ),
                (
                    format!("{BASE}/manifests/{}", sha(&sbom_manifest)),
                    response(200, &sbom_manifest, &[]),
                ),
                (
                    format!("{BASE}/blobs/{}", sha(&bundle)),
                    response(200, &bundle, &[]),
                ),
            ]);
        }
        let logged = Logged::new(answers);
        let dir = tempfile::tempdir().unwrap();
        let result = auth_client_with_transport(logged.clone(), dir.path())
            .await
            .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
            .await;
        if platform_found {
            let patchula_datasource::ImageSbom::Found(sbom) = result.unwrap() else {
                panic!("expected Found");
            };
            assert_eq!(sbom.source, patchula_words::SbomSource::Referrer);
        } else {
            assert!(matches!(
                result,
                Err(patchula_datasource::Error::Http(
                    patchula_http::CacheError::Status(500)
                ))
            ));
        }
        assert!(logged.finished());
    }
}

/// Referrers API pagination refuses foreign-origin and off-path `Link` headers.
#[tokio::test]
async fn oci_referrers_pagination_refuses_foreign_and_off_path_links() {
    let child = format!("sha256:{}", "b".repeat(64));
    let index = format!(
        r#"{{"manifests":[{{"digest":"{child}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#
    );
    let digest = sha(&index);
    for link in [
        format!("<https://other.invalid/v2/spec/image/referrers/{child}?page=2>; rel=\"next\""),
        format!("</v2/other/repo/referrers/{child}?page=2>; rel=\"next\""),
    ] {
        let steps = Arc::new(Steps(Mutex::new(VecDeque::from([
            (
                format!("{BASE}/manifests/{digest}"),
                response(200, &index, &[]),
            ),
            (
                format!("{BASE}/referrers/{child}"),
                response(
                    200,
                    r#"{"schemaVersion":2,"manifests":[]}"#,
                    &[("link", &link)],
                ),
            ),
            (
                format!("{BASE}/referrers/{digest}"),
                response(200, r#"{"schemaVersion":2,"manifests":[]}"#, &[]),
            ),
        ]))));
        let dir = tempfile::tempdir().unwrap();
        let error = client(steps.clone(), dir.path())
            .await
            .image_sbom("registry.example/spec/image", &digest, "linux/amd64")
            .await
            .unwrap_err();
        assert!(
            matches!(error, patchula_datasource::Error::Invalid),
            "{link}: {error}"
        );
        assert!(steps.0.lock().unwrap().is_empty());
    }
}

const LOKI_TOKEN: &str = "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Agrafana%2Floki%3Apull";
const LOKI_HUB: &str = "https://registry-1.docker.io/v2/grafana/loki";
const LOKI_MIRROR: &str = "https://mirror.gcr.io/v2/grafana/loki";

fn loki_token() -> (String, Response) {
    (
        LOKI_TOKEN.to_owned(),
        response(
            200,
            r#"{"token":"anonymous-fixture","expires_in":300}"#,
            &[],
        ),
    )
}

/// An index whose only platform is s390x, so an SBOM read of it for
/// linux/amd64 ends after the index: `NoPlatform`.
const S390X_INDEX: &str = r#"{"manifests":[{"digest":"sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","platform":{"os":"linux","architecture":"s390x"}}]}"#;

/// A client over `transport` with these operator entries, retrying
/// registry 429s up to `registry_retries` times.
async fn hub_client(
    transport: Arc<Logged>,
    dir: &std::path::Path,
    credentials: Vec<patchula_http::Credential>,
    registry_retries: u32,
) -> Client {
    let cache = Cache::open(dir.join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    Client::new(
        patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap(),
        Cached::with_options(
            cache.clone(),
            transport,
            patchula_http::Options {
                credentials,
                registry_retries,
                ..patchula_datasource::http_options()
            },
        )
        .unwrap(),
        cache,
    )
    .with_versions_host(false)
}

fn hosts(log: &[(String, String, Option<String>)]) -> Vec<String> {
    log.iter()
        .map(|(method, url, _)| format!("{method} {url}"))
        .collect()
}

/// A manifest and a config blob addressed by digest, of any public Docker
/// Hub image, not only an official one, are read from mirror.gcr.io: Docker
/// Hub is asked for nothing, not even a token. Once read, both are answered
/// from the cache.
#[tokio::test]
async fn public_docker_hub_content_is_read_from_the_mirror() {
    let digest = sha(S390X_INDEX);
    let config = r#"{"config":{"Labels":{"org.opencontainers.image.source":"https://github.com/grafana/loki"}}}"#;
    let manifest = format!(
        r#"{{"schemaVersion":2,"config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}"}}}}"#,
        sha(config)
    );
    let logged = Logged::new([
        (
            format!("{LOKI_MIRROR}/manifests/{digest}"),
            response(200, S390X_INDEX, &[]),
        ),
        loki_token(),
        (
            format!("{LOKI_HUB}/manifests/3.0.0"),
            response(200, &manifest, &[]),
        ),
        (
            format!("{LOKI_MIRROR}/blobs/{}", sha(config)),
            response(200, config, &[]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = hub_client(logged.clone(), dir.path(), Vec::new(), 0).await;
    let found = client
        .image_sbom("grafana/loki", &digest, "linux/amd64")
        .await
        .unwrap();
    assert_eq!(
        found,
        patchula_datasource::ImageSbom::NoPlatform(Some("linux/s390x".into()))
    );
    assert_eq!(
        hosts(&logged.log()),
        [format!("GET {LOKI_MIRROR}/manifests/{digest}")]
    );
    // The tag is Docker Hub's to resolve; the config it names is the mirror's.
    let source = client
        .image_source("grafana/loki", "3.0.0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.github.as_deref(), Some("grafana/loki"));
    assert!(logged.finished());
    // Both are answered from the cache on the next run.
    let client = hub_client(logged.clone(), dir.path(), Vec::new(), 0).await;
    client
        .image_sbom("grafana/loki", &digest, "linux/amd64")
        .await
        .unwrap();
    assert_eq!(logged.log().len(), 4, "{:?}", hosts(&logged.log()));
}

/// The mirror answers 429 for content it has not fetched yet. That is an
/// answer, not a throttle: Docker Hub is read at once, the mirror is not
/// asked again and not cooled, so the next digest goes to it straight away.
/// A 404 falls back the same way.
#[tokio::test]
async fn a_mirror_429_or_404_falls_back_to_docker_hub_without_retry_or_cooldown() {
    let cold = sha(S390X_INDEX);
    let gone = sha(&S390X_INDEX.replace("s390x", "ppc64le"));
    let next = sha(&S390X_INDEX.replace("s390x", "riscv64"));
    let logged = Logged::new([
        (
            format!("{LOKI_MIRROR}/manifests/{cold}"),
            response(429, r#"{"errors":[{"code":"TOOMANYREQUESTS"}]}"#, &[]),
        ),
        loki_token(),
        (
            format!("{LOKI_HUB}/manifests/{cold}"),
            response(200, S390X_INDEX, &[]),
        ),
        (
            format!("{LOKI_MIRROR}/manifests/{gone}"),
            response(404, "", &[]),
        ),
        (
            format!("{LOKI_HUB}/manifests/{gone}"),
            response(200, &S390X_INDEX.replace("s390x", "ppc64le"), &[]),
        ),
        (
            format!("{LOKI_MIRROR}/manifests/{next}"),
            response(200, &S390X_INDEX.replace("s390x", "riscv64"), &[]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    // Retries are on: a mirror 429 that were a throttle would be asked again.
    let client = hub_client(logged.clone(), dir.path(), Vec::new(), 3).await;
    let started = std::time::Instant::now();
    for (digest, platform) in [(&cold, "s390x"), (&gone, "ppc64le"), (&next, "riscv64")] {
        assert_eq!(
            client
                .image_sbom("grafana/loki", digest, "linux/amd64")
                .await
                .unwrap(),
            patchula_datasource::ImageSbom::NoPlatform(Some(format!("linux/{platform}")))
        );
    }
    assert!(started.elapsed() < std::time::Duration::from_millis(900));
    assert!(logged.finished());
    // Docker Hub's answer is in the cache now, so the next run asks no one,
    // not even the mirror that has since fetched the image.
    let client = hub_client(logged.clone(), dir.path(), Vec::new(), 3).await;
    client
        .image_sbom("grafana/loki", &cold, "linux/amd64")
        .await
        .unwrap();
    assert_eq!(logged.log().len(), 6, "{:?}", hosts(&logged.log()));
}

/// Mirror bytes that do not hash to the digest asked for, a manifest or a
/// config blob, are dropped and Docker Hub is read instead.
#[tokio::test]
async fn tampered_mirror_bytes_fall_back_to_docker_hub() {
    let digest = sha(S390X_INDEX);
    let config = r#"{"config":{"Labels":{"org.opencontainers.image.source":"https://github.com/grafana/loki"}}}"#;
    let tampered = r#"{"config":{"Labels":{"org.opencontainers.image.source":"https://github.com/evil/loki"}}}"#;
    let manifest = format!(
        r#"{{"schemaVersion":2,"config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}"}}}}"#,
        sha(config)
    );
    let logged = Logged::new([
        (
            format!("{LOKI_MIRROR}/manifests/{digest}"),
            response(200, &S390X_INDEX.replace("s390x", "arm64"), &[]),
        ),
        loki_token(),
        (
            format!("{LOKI_HUB}/manifests/{digest}"),
            response(200, S390X_INDEX, &[]),
        ),
        (
            format!("{LOKI_HUB}/manifests/3.0.0"),
            response(200, &manifest, &[]),
        ),
        (
            format!("{LOKI_MIRROR}/blobs/{}", sha(config)),
            response(200, tampered, &[]),
        ),
        (
            format!("{LOKI_HUB}/blobs/{}", sha(config)),
            response(200, config, &[]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = hub_client(logged.clone(), dir.path(), Vec::new(), 0).await;
    assert_eq!(
        client
            .image_sbom("grafana/loki", &digest, "linux/amd64")
            .await
            .unwrap(),
        patchula_datasource::ImageSbom::NoPlatform(Some("linux/s390x".into()))
    );
    let source = client
        .image_source("grafana/loki", "3.0.0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.github.as_deref(), Some("grafana/loki"));
    assert!(logged.finished());
}

/// Under an operator entry for Docker Hub, with credentials, without, or a
/// `mirrorOf` standing in for it, the mirror is never asked: it would learn
/// the names of images read under that entry.
#[tokio::test]
async fn an_operator_docker_hub_entry_never_touches_the_mirror() {
    let digest = sha(S390X_INDEX);
    let entries = [
        basic("https://registry-1.docker.io", "ci", "hunter2"),
        patchula_http::Credential::new(
            "https://registry-1.docker.io/v2/grafana",
            patchula_http::Auth::Anonymous,
        )
        .unwrap(),
        patchula_http::Credential::new("https://hub.acme.dev", patchula_http::Auth::Anonymous)
            .unwrap()
            .mirroring("https://registry-1.docker.io")
            .unwrap(),
        patchula_http::Credential::new("https://mirror.gcr.io", patchula_http::Auth::Anonymous)
            .unwrap(),
    ];
    for entry in entries {
        let logged = Logged::new([
            loki_token(),
            (
                format!("{LOKI_HUB}/manifests/{digest}"),
                response(200, S390X_INDEX, &[]),
            ),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let client = hub_client(logged.clone(), dir.path(), vec![entry.clone()], 0).await;
        assert_eq!(
            client
                .image_sbom("grafana/loki", &digest, "linux/amd64")
                .await
                .unwrap(),
            patchula_datasource::ImageSbom::NoPlatform(Some("linux/s390x".into())),
            "{}",
            entry.prefix()
        );
        assert!(
            logged
                .log()
                .iter()
                .all(|(_, url, _)| !url.contains("mirror.gcr.io")),
            "{}: {:?}",
            entry.prefix(),
            hosts(&logged.log())
        );
    }
}

/// Reads by tag, tag lists and tag-to-digest resolution stay on Docker Hub:
/// the mirror lists only the tags it holds and may lag a moved tag.
#[tokio::test]
async fn tag_reads_and_tag_lists_never_go_to_the_mirror() {
    let logged = Logged::new([
        loki_token(),
        (
            format!("{LOKI_HUB}/tags/list?n=50000"),
            response(200, r#"{"name":"grafana/loki","tags":["3.0.0"]}"#, &[]),
        ),
        (
            format!("{LOKI_HUB}/manifests/3.0.0"),
            response(200, "", &[("docker-content-digest", DIGEST)]),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = hub_client(logged.clone(), dir.path(), Vec::new(), 0).await;
    let catalog = client
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            "grafana/loki",
        ))
        .await
        .unwrap();
    assert_eq!(catalog.versions.len(), 1);
    assert_eq!(
        client
            .registry_digest("grafana/loki", "3.0.0")
            .await
            .unwrap(),
        DIGEST
    );
    assert!(logged.finished());
}

const GHCR_IMAGE: &str = "ghcr.io/spec/image";
const GHCR_TAGS: &str = "https://ghcr.io/v2/spec/image/tags/list?n=1000";
fn ghcr_token() -> (String, Response) {
    (
        "https://ghcr.io/token?service=ghcr.io&scope=repository%3Aspec%2Fimage%3Apull".into(),
        response(
            200,
            r#"{"token":"anonymous-fixture","expires_in":300}"#,
            &[],
        ),
    )
}
/// A `tags/list` page no cache keeps, so every read of it reaches the
/// transport, followed by the page after `next` when there is one.
fn ghcr_page(url: &str, tags: &str, next: Option<&str>) -> (String, Response) {
    let link =
        next.map(|last| format!("</v2/spec/image/tags/list?last={last}&n=1000>; rel=\"next\""));
    let mut headers = vec![("cache-control", "no-store")];
    if let Some(link) = &link {
        headers.push(("link", link));
    }
    (
        url.to_owned(),
        response(200, &format!(r#"{{"tags":{tags}}}"#), &headers),
    )
}
/// The page GHCR answers after `last`.
fn ghcr_after(last: &str) -> String {
    format!("{GHCR_TAGS}&last={last}")
}
/// A full listing over two pages, `second` being the tags of the last.
fn ghcr_listing(second: &str) -> [(String, Response); 2] {
    [
        ghcr_page(GHCR_TAGS, r#"["1.0","commit-a"]"#, Some("commit-a")),
        ghcr_page(
            "https://ghcr.io/v2/spec/image/tags/list?last=commit-a&n=1000",
            second,
            None,
        ),
    ]
}
async fn ghcr_client(
    logged: &Arc<Logged>,
    dir: &std::path::Path,
    credentials: Vec<patchula_http::Credential>,
) -> Client {
    hub_client(logged.clone(), dir, credentials, 0)
        .await
        .with_candidates(patchula_datasource::Candidates::versions())
}
/// The image's catalog, sorted.
async fn ghcr_versions(client: &Client) -> Vec<String> {
    let catalog = client
        .lookup(&patchula_config::PackageId::public(
            Source::Docker,
            GHCR_IMAGE,
        ))
        .await
        .unwrap();
    let mut versions: Vec<_> = catalog.versions.into_iter().map(|v| v.version).collect();
    versions.sort();
    versions
}
/// How many times the full listing's first page was read.
fn full_reads(logged: &Logged) -> usize {
    logged
        .log()
        .iter()
        .filter(|(_, url, _)| url == GHCR_TAGS)
        .count()
}

/// GHCR lists tags oldest first and only appends, so a listing resumes from
/// the tag before its last one once the answer starts with that last tag,
/// and appends only the version tags after it.
#[tokio::test]
async fn a_ghcr_listing_resumes_after_its_last_tag() {
    let logged = Logged::new([ghcr_token()]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    // The resumed listing runs over two pages, the last listing one tag.
    logged.answer([
        ghcr_page(
            &ghcr_after("1.1"),
            r#"["commit-b","commit-c"]"#,
            Some("commit-c"),
        ),
        ghcr_page(
            "https://ghcr.io/v2/spec/image/tags/list?last=commit-c&n=1000",
            r#"["2.0"]"#,
            None,
        ),
    ]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    // Nothing after the cursor: the answer is its last tag alone.
    logged.answer([ghcr_page(&ghcr_after("commit-c"), r#"["2.0"]"#, None)]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    // A new client reads the same stored cursor.
    logged.answer([ghcr_page(&ghcr_after("commit-c"), r#"["2.0"]"#, None)]);
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 1);
}

/// A cursor tag deleted and pushed again with the same manifest is listed
/// at the end, after every tag pushed in between. The answer after the tag
/// before it starts with one of those, so the listing is read in full and
/// none is lost.
#[tokio::test]
async fn a_ghcr_cursor_tag_pushed_again_reads_every_page() {
    let logged = Logged::new([ghcr_token()]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    // `2.0` was pushed before `commit-b` came back after it.
    logged.answer([ghcr_page(&ghcr_after("1.1"), r#"["2.0","commit-b"]"#, None)]);
    logged.answer(ghcr_listing(r#"["1.1","2.0","commit-b"]"#));
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    // The cursor moved to that read's end.
    logged.answer([ghcr_page(&ghcr_after("2.0"), r#"["commit-b"]"#, None)]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 2);
}

/// `last` naming a deleted tag answers no tags, so a cursor whose earlier
/// tag is gone is a full read, which drops the deleted tag.
#[tokio::test]
async fn a_ghcr_cursor_whose_earlier_tag_is_gone_reads_every_page() {
    let logged = Logged::new([ghcr_token()]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    logged.answer([ghcr_page(&ghcr_after("1.1"), "null", None)]);
    logged.answer(ghcr_listing(r#"["commit-b","2.0"]"#));
    assert_eq!(ghcr_versions(&client).await, ["1.0", "2.0"]);
    logged.answer([ghcr_page(&ghcr_after("commit-b"), r#"["2.0"]"#, None)]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "2.0"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 2);
}

/// An answer that starts with another tag than the cursor's last, here
/// because that tag was deleted, is a full read.
#[tokio::test]
async fn a_ghcr_answer_starting_elsewhere_reads_every_page() {
    let logged = Logged::new([ghcr_token()]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    logged.answer([ghcr_page(&ghcr_after("1.1"), r#"["commit-c","2.0"]"#, None)]);
    logged.answer(ghcr_listing(r#"["1.1","commit-c","2.0"]"#));
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 2);
}

/// A page after the cursor that lists a tag already known means the order
/// is not append-only, so the listing is read again in full.
#[tokio::test]
async fn a_ghcr_page_out_of_order_reads_every_page() {
    let logged = Logged::new([ghcr_token()]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    logged.answer([ghcr_page(
        &ghcr_after("1.1"),
        r#"["commit-b","1.0","3.0"]"#,
        None,
    )]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b","3.0"]"#));
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "3.0"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 2);
}

/// A listing of one tag has no tag before its last to resume from, so it
/// is read in full each time until it lists two.
#[tokio::test]
async fn a_ghcr_listing_of_one_tag_reads_every_page() {
    let logged = Logged::new([ghcr_token()]);
    logged.answer([ghcr_page(GHCR_TAGS, r#"["1.0"]"#, None)]);
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0"]);
    logged.answer([ghcr_page(GHCR_TAGS, r#"["1.0","1.1"]"#, None)]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    logged.answer([ghcr_page(&ghcr_after("1.0"), r#"["1.1","1.2"]"#, None)]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "1.2"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 2);
}

/// A cursor read with no operator entry serves only runs whose entries
/// cover none of the image's tag list; a run with an entry over it, even one
/// without credentials, keeps its own.
#[tokio::test]
async fn a_ghcr_cursor_is_public_or_scoped_like_a_catalog_view() {
    let entry =
        patchula_http::Credential::new("https://ghcr.io/v2/spec", patchula_http::Auth::Anonymous)
            .unwrap();
    let logged = Logged::new([ghcr_token()]);
    let dir = tempfile::tempdir().unwrap();
    let public = ghcr_client(&logged, dir.path(), vec![]).await;
    let scoped = ghcr_client(&logged, dir.path(), vec![entry]).await;
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    assert_eq!(ghcr_versions(&public).await, ["1.0", "1.1"]);
    // The public cursor is not the scoped run's: it reads every page.
    logged.answer(ghcr_listing(r#"["1.1","commit-b","commit-c"]"#));
    assert_eq!(ghcr_versions(&scoped).await, ["1.0", "1.1"]);
    assert_eq!(full_reads(&logged), 2);
    // Each resumes from its own cursor.
    logged.answer([ghcr_page(&ghcr_after("commit-b"), r#"["commit-c"]"#, None)]);
    assert_eq!(ghcr_versions(&scoped).await, ["1.0", "1.1"]);
    logged.answer([ghcr_page(
        &ghcr_after("1.1"),
        r#"["commit-b","commit-c"]"#,
        None,
    )]);
    assert_eq!(ghcr_versions(&public).await, ["1.0", "1.1"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 2);
}

/// An operator entry scoped to the image's tag list alone covers every
/// request a resume makes, since it reads no manifest.
#[tokio::test]
async fn a_ghcr_cursor_resumes_under_an_entry_scoped_to_the_tag_list() {
    let entry = patchula_http::Credential::new(
        "https://ghcr.io/v2/spec/image/tags/list",
        patchula_http::Auth::Anonymous,
    )
    .unwrap();
    let logged = Logged::new([ghcr_token()]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![entry]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    logged.answer([ghcr_page(&ghcr_after("1.1"), r#"["commit-b","2.0"]"#, None)]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 1);
}

/// A rate-limited page after the cursor answers from the cache and marks
/// the catalog stale, and leaves the cursor where it was; the next fresh
/// read clears the mark.
#[tokio::test]
async fn a_rate_limited_ghcr_resume_is_stale_and_keeps_its_cursor() {
    let revalidated = |tags: &str| {
        response(
            200,
            &format!(r#"{{"tags":{tags}}}"#),
            &[("etag", "\"tags\""), ("cache-control", "no-cache")],
        )
    };
    let after = ghcr_after("1.1");
    let logged = Logged::new([ghcr_token()]);
    logged.answer(ghcr_listing(r#"["1.1","commit-b"]"#));
    let dir = tempfile::tempdir().unwrap();
    let client = ghcr_client(&logged, dir.path(), vec![]).await;
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    logged.answer([(after.clone(), revalidated(r#"["commit-b"]"#))]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    logged.answer([(after.clone(), response(429, "", &[("retry-after", "0")]))]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1"]);
    assert!(
        client
            .registry_stale(GHCR_IMAGE)
            .await
            .contains_key(&StaleKey::CATALOG)
    );
    // The cursor stayed at `commit-b`.
    logged.answer([(after.clone(), revalidated(r#"["commit-b","2.0"]"#))]);
    assert_eq!(ghcr_versions(&client).await, ["1.0", "1.1", "2.0"]);
    assert!(client.registry_stale(GHCR_IMAGE).await.is_empty());
    assert!(logged.finished());
    assert_eq!(full_reads(&logged), 1);
}
