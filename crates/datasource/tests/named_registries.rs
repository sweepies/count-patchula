//! Registries a repository names for Composer, NuGet, RubyGems and
//! Terraform packages, read through simulated servers, never live HTTP.
//! Each request is checked for the credentials it carries: an operator
//! entry's go only to the host it covers, and every other host is asked
//! anonymously.
use patchula_cache::Cache;
use patchula_config::PackageId;
use patchula_datasource::Client;
use patchula_http::{Cached, Exchange, Response, Transport};
use patchula_words::Source;
use std::sync::{Arc, Mutex};

/// The requests a test expects, by URL, each with the authorization it must
/// carry and the response it gets. Requests may come in any order; each is
/// answered once, and any other request fails the test.
struct Server(Mutex<Vec<(String, Option<String>, Response)>>);
impl Transport for Server {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        let url = request.url().to_string();
        let mut expected = self.0.lock().unwrap();
        let at = expected
            .iter()
            .position(|(expected, _, _)| *expected == url)
            .unwrap_or_else(|| panic!("unexpected request: {url}"));
        let (_, auth, response) = expected.remove(at);
        assert_eq!(
            request
                .headers()
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_owned()),
            auth,
            "{url}"
        );
        Box::pin(async { Ok(response) })
    }
}
impl Server {
    fn new(expected: Vec<(&str, Option<&str>, Response)>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(
            expected
                .into_iter()
                .map(|(url, auth, response)| (url.to_owned(), auth.map(str::to_owned), response))
                .collect(),
        )))
    }
    fn done(&self) {
        let left: Vec<String> = self.0.lock().unwrap().iter().map(|e| e.0.clone()).collect();
        assert!(left.is_empty(), "never requested: {left:?}");
    }
}

fn response(status: u16, body: &str) -> Response {
    Response {
        status: reqwest::StatusCode::from_u16(status).unwrap(),
        body: body.as_bytes().to_vec().into(),
        headers: Default::default(),
        stale: None,
    }
}

/// A response the cache may reuse for an hour, for a document several
/// lookups read.
fn lasting(body: &str) -> Response {
    let mut response = response(200, body);
    response.headers.insert(
        reqwest::header::CACHE_CONTROL,
        reqwest::header::HeaderValue::from_static("max-age=3600"),
    );
    response
}

/// `Basic ci:hunter2`, the operator entry's credentials.
const BASIC: &str = "Basic Y2k6aHVudGVyMg==";

/// A client whose operator entry covers `covered` with `BASIC`.
async fn client(server: Arc<Server>, dir: &std::path::Path, covered: &str) -> Client {
    let cache = Cache::open(dir.join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    Client::new(
        patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            server.clone(),
        )
        .unwrap(),
        Cached::with_options(
            cache.clone(),
            server,
            patchula_http::Options {
                registry_retries: 0,
                credentials: vec![
                    patchula_http::Credential::new(
                        covered,
                        patchula_http::Auth::Basic {
                            username: "ci".into(),
                            password: "hunter2".into(),
                        },
                    )
                    .unwrap(),
                ],
                ..patchula_datasource::http_options()
            },
        )
        .unwrap(),
        cache,
    )
    .with_versions_host(false)
}

fn id(source: Source, registry: &str, name: &str) -> PackageId {
    PackageId::new(source, Some(registry.into()), name)
}

/// The catalog's versions, oldest first.
fn versions(catalog: &patchula_datasource::Catalog) -> Vec<&str> {
    let mut versions: Vec<&str> = catalog
        .versions
        .iter()
        .map(|v| v.version.as_str())
        .collect();
    versions.reverse();
    versions
}

#[tokio::test]
async fn a_gem_source_is_read_through_its_compact_index() {
    let server = Server::new(vec![
        (
            "https://gems.acme.dev/info/acme-ui",
            Some(BASIC),
            response(
                200,
                "---\n1.0.0 |checksum:a\n1.1.0-java |checksum:c,created_at:2026-02-01T00:00:00Z\n1.1.0 rake:>= 1|checksum:b,ruby:>= 3.0,created_at:2026-03-01T00:00:00Z\n",
            ),
        ),
        (
            "https://gems.other.dev/info/acme-ui",
            None,
            response(200, "---\n2.0.0 |checksum:d\n"),
        ),
        (
            "https://gems.other.dev/info/missing",
            None,
            response(404, "not found"),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://gems.acme.dev").await;
    let acme = client
        .lookup(&id(Source::Rubygems, "https://gems.acme.dev", "acme-ui"))
        .await
        .unwrap();
    assert_eq!(versions(&acme), ["1.0.0", "1.1.0"]);
    // The plain build's date, where the server records one.
    let dated = acme.versions.iter().find(|v| v.version == "1.1.0").unwrap();
    assert_eq!(
        dated.published_at,
        patchula_datasource::Published::parse("2026-03-01T00:00:00Z")
    );
    let other = client
        .lookup(&id(Source::Rubygems, "https://gems.other.dev", "acme-ui"))
        .await
        .unwrap();
    assert_eq!(versions(&other), ["2.0.0"]);
    assert!(
        client
            .lookup(&id(Source::Rubygems, "https://gems.other.dev", "missing"))
            .await
            .is_err()
    );
    server.done();
}

fn service_index(base: &str, registrations: bool) -> String {
    let registrations = if registrations {
        format!(r#",{{"@id":"{base}/registration/","@type":"RegistrationsBaseUrl/3.6.0"}}"#)
    } else {
        String::new()
    };
    format!(
        r#"{{"version":"3.0.0","resources":[{{"@id":"{base}/flat/","@type":"PackageBaseAddress/3.0.0"}}{registrations}]}}"#
    )
}

#[tokio::test]
async fn nuget_feeds_are_merged_as_a_restore_sees_them() {
    let feed = "https://nuget.acme.dev/v3/index.json";
    let bare = "https://bare.acme.dev/v3/index.json";
    let server = Server::new(vec![
        // The covered feed, with registrations that date its versions.
        (
            feed,
            Some(BASIC),
            response(200, &service_index("https://nuget.acme.dev", true)),
        ),
        (
            "https://nuget.acme.dev/flat/acme.lib/index.json",
            Some(BASIC),
            response(200, r#"{"versions":["1.0.0","2.0.0"]}"#),
        ),
        (
            "https://nuget.acme.dev/registration/acme.lib/index.json",
            Some(BASIC),
            response(
                200,
                r#"{"items":[{"lower":"1.0.0","upper":"2.0.0","items":[
                    {"catalogEntry":{"version":"1.0.0","published":"2026-01-01T00:00:00Z","listed":true}},
                    {"catalogEntry":{"version":"2.0.0","published":"2026-02-01T00:00:00Z","listed":false}}]}]}"#,
            ),
        ),
        // A feed without registrations lists undated versions, asked
        // anonymously.
        (
            bare,
            None,
            response(200, &service_index("https://bare.acme.dev", false)),
        ),
        (
            "https://bare.acme.dev/flat/acme.lib/index.json",
            None,
            response(200, r#"{"versions":["2.0.0","3.0.0"]}"#),
        ),
        // nuget.org does not have it.
        (
            "https://api.nuget.org/v3-flatcontainer/acme.lib/index.json",
            None,
            response(404, "not found"),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://nuget.acme.dev").await;
    let merged = format!("merged: {feed}, {bare}, https://api.nuget.org/v3/index.json");
    let catalog = client
        .lookup(&id(Source::Nuget, &merged, "Acme.Lib"))
        .await
        .unwrap();
    assert_eq!(versions(&catalog), ["1.0.0", "2.0.0", "3.0.0"]);
    // The earlier feed's entry for a version both list wins.
    let two = catalog
        .versions
        .iter()
        .find(|v| v.version == "2.0.0")
        .unwrap();
    assert!(two.yanked);
    let three = catalog
        .versions
        .iter()
        .find(|v| v.version == "3.0.0")
        .unwrap();
    assert_eq!(three.published_at, None);
    server.done();
}

#[tokio::test]
async fn a_nuget_feed_that_fails_or_links_elsewhere_fails_the_lookup() {
    let feed = "https://nuget.acme.dev/v3/index.json";
    let server = Server::new(vec![
        (
            feed,
            None,
            lasting(&service_index("https://nuget.acme.dev", true)),
        ),
        (
            "https://nuget.acme.dev/flat/acme.lib/index.json",
            None,
            response(200, r#"{"versions":["1.0.0"]}"#),
        ),
        (
            "https://nuget.acme.dev/registration/acme.lib/index.json",
            None,
            response(
                200,
                r#"{"items":[{"@id":"https://elsewhere.dev/page.json","lower":"1.0.0","upper":"1.0.0"}]}"#,
            ),
        ),
        (
            "https://nuget.acme.dev/flat/acme.other/index.json",
            None,
            response(500, "down"),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    assert!(
        client
            .lookup(&id(Source::Nuget, feed, "Acme.Lib"))
            .await
            .is_err()
    );
    // A failing feed is not skipped for nuget.org, which is never asked.
    let merged = format!("merged: {feed}, https://api.nuget.org/v3/index.json");
    assert!(
        client
            .lookup(&id(Source::Nuget, &merged, "Acme.Other"))
            .await
            .is_err()
    );
    server.done();
}

#[tokio::test]
async fn a_terraform_registry_is_found_through_its_hosts_discovery() {
    let server = Server::new(vec![
        (
            "https://tf.acme.dev/.well-known/terraform.json",
            Some(BASIC),
            lasting(
                r#"{"providers.v1":"/api/registry/v1/providers/","modules.v1":"https://modules.acme.dev/v1/modules"}"#,
            ),
        ),
        (
            "https://tf.acme.dev/api/registry/v1/providers/acme/cloud/versions",
            Some(BASIC),
            response(
                200,
                r#"{"versions":[{"version":"1.0.0"},{"version":"1.2.0"}]}"#,
            ),
        ),
        // The module service lives on a host the entry does not cover.
        (
            "https://modules.acme.dev/v1/modules/acme/network/aws/versions",
            None,
            response(200, r#"{"modules":[{"versions":[{"version":"3.1.0"}]}]}"#),
        ),
        (
            "https://plain.acme.dev/.well-known/terraform.json",
            None,
            response(
                200,
                r#"{"providers.v1":"http://plain.acme.dev/v1/providers/"}"#,
            ),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://tf.acme.dev").await;
    let provider = client
        .lookup(&id(Source::Terraform, "https://tf.acme.dev", "acme/cloud"))
        .await
        .unwrap();
    assert_eq!(versions(&provider), ["1.0.0", "1.2.0"]);
    let module = client
        .lookup(&id(
            Source::Terraform,
            "https://tf.acme.dev",
            "acme/network/aws",
        ))
        .await
        .unwrap();
    assert_eq!(versions(&module), ["3.1.0"]);
    // A plain-http service is not requested.
    assert!(
        client
            .lookup(&id(
                Source::Terraform,
                "https://plain.acme.dev",
                "acme/cloud"
            ))
            .await
            .is_err()
    );
    // A registry is a host, not a path on one.
    assert!(
        client
            .lookup(&id(
                Source::Terraform,
                "https://tf.acme.dev/v1",
                "acme/cloud"
            ))
            .await
            .is_err()
    );
    server.done();
}

/// A Composer 2 repository: metadata per package, and the list of packages
/// it has.
const COMPOSER2: &str =
    r#"{"packages":[],"metadata-url":"/p2/%package%.json","available-packages":["acme/a"]}"#;
/// A static repository that includes its packages, as Satis writes one.
const SATIS: &str = r#"{"includes":{"include/all$1.json":{"sha1":"1"}}}"#;

fn p2(name: &str, versions: &[&str]) -> String {
    let entries: Vec<String> = versions
        .iter()
        .map(|v| format!(r#"{{"version":"{v}","time":"2026-01-01T00:00:00+00:00"}}"#))
        .collect();
    format!(
        r#"{{"packages":{{"{name}":[{}]}},"minified":"composer/2.0"}}"#,
        entries.join(",")
    )
}

#[tokio::test]
async fn composer_repositories_are_asked_in_order_until_a_canonical_one_has_the_package() {
    let chain = "composer: https://repo.acme.dev (not canonical), https://satis.acme.dev, https://repo.packagist.org";
    let server = Server::new(vec![
        (
            "https://repo.acme.dev/packages.json",
            Some(BASIC),
            lasting(COMPOSER2),
        ),
        (
            "https://repo.acme.dev/p2/acme/a.json",
            Some(BASIC),
            response(200, &p2("acme/a", &["1.0.0", "1.1.0"])),
        ),
        ("https://satis.acme.dev/packages.json", None, lasting(SATIS)),
        (
            "https://satis.acme.dev/include/all%241.json",
            None,
            lasting(
                r#"{"packages":{"acme/a":{"1.1.0":{"version":"1.1.0"},"2.0.0":{"version":"2.0.0"},"dev-main":{"version":"dev-main"}}}}"#,
            ),
        ),
        // Only a package no earlier repository has reaches Packagist.
        (
            "https://repo.packagist.org/p2/psr/log.json",
            None,
            response(200, &p2("psr/log", &["3.0.0"])),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://repo.acme.dev").await;
    let a = client
        .lookup(&id(Source::Packagist, chain, "acme/a"))
        .await
        .unwrap();
    assert_eq!(versions(&a), ["1.0.0", "1.1.0", "2.0.0"]);
    // The earlier repository's 1.1.0 wins: it has a time.
    let shared = a.versions.iter().find(|v| v.version == "1.1.0").unwrap();
    assert!(shared.published_at.is_some());
    // repo.acme.dev lists what it has, so it is not asked for psr/log.
    let log = client
        .lookup(&id(Source::Packagist, chain, "psr/log"))
        .await
        .unwrap();
    assert_eq!(versions(&log), ["3.0.0"]);
    server.done();
}

/// Composer reads the root's own packages and every file it includes, in
/// the root's order, and takes a package's versions from all of them.
#[tokio::test]
async fn a_composer_repository_merges_every_include_that_lists_the_package() {
    let server = Server::new(vec![
        (
            "https://satis.acme.dev/packages.json",
            None,
            lasting(
                r#"{"packages":{"acme/a":{"0.9.0":{"version":"0.9.0"}}},"includes":{"z/all.json":{"sha1":"1"},"a/all.json":{"sha1":"2"},"m/all.json":{"sha1":"3"}}}"#,
            ),
        ),
        (
            "https://satis.acme.dev/z/all.json",
            None,
            lasting(
                r#"{"packages":{"acme/a":{"1.0.0":{"version":"1.0.0"},"1.1.0":{"version":"1.1.0","time":"2026-01-01T00:00:00+00:00"}}}}"#,
            ),
        ),
        (
            "https://satis.acme.dev/a/all.json",
            None,
            lasting(
                r#"{"packages":{"acme/a":{"1.1.0":{"version":"1.1.0"},"2.0.0":{"version":"2.0.0"}}}}"#,
            ),
        ),
        (
            "https://satis.acme.dev/m/all.json",
            None,
            lasting(r#"{"packages":{"acme/other":{"1.0.0":{"version":"1.0.0"}}}}"#),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    let a = client
        .lookup(&id(Source::Packagist, "https://satis.acme.dev", "acme/a"))
        .await
        .unwrap();
    assert_eq!(versions(&a), ["0.9.0", "1.0.0", "1.1.0", "2.0.0"]);
    // The first include in the root's order gives 1.1.0: it has a time.
    let shared = a.versions.iter().find(|v| v.version == "1.1.0").unwrap();
    assert!(shared.published_at.is_some());
    server.done();
}

/// Composer fetches every include from the repository's base, its URL
/// without a trailing `/<file>.json`: the base, a `/`, and the name as
/// written, even a URL or a name starting with `/`. It reads an include's
/// own includes from the same base, and skips a null `includes`.
#[tokio::test]
async fn composer_includes_are_read_from_the_repositorys_base() {
    let package =
        |version: &str| format!(r#"{{"acme/a":{{"{version}":{{"version":"{version}"}}}}}}"#);
    let base = "https://satis.acme.dev/a.json/sub";
    let server = Server::new(vec![
        (
            base,
            None,
            lasting(
                r#"{"includes":{"https://other.dev/all.json":{},"/slash.json":{},"nested.json":{}}}"#,
            ),
        ),
        (
            "https://satis.acme.dev/a.json/sub/https://other.dev/all.json",
            None,
            lasting(&format!(r#"{{"packages":{}}}"#, package("1.0.0"))),
        ),
        (
            "https://satis.acme.dev/a.json/sub//slash.json",
            None,
            lasting(&format!(r#"{{"packages":{}}}"#, package("1.1.0"))),
        ),
        (
            "https://satis.acme.dev/a.json/sub/nested.json",
            None,
            lasting(&format!(
                r#"{{"packages":{},"includes":{{"deeper.json":{{}},"/slash.json":{{}}}}}}"#,
                package("1.2.0")
            )),
        ),
        (
            "https://satis.acme.dev/a.json/sub/deeper.json",
            None,
            lasting(&format!(
                r#"{{"packages":{},"includes":null}}"#,
                package("2.0.0")
            )),
        ),
        (
            "https://root.acme.dev/repo/root.json",
            None,
            lasting(r#"{"includes":{"inc.json":{}}}"#),
        ),
        (
            "https://root.acme.dev/repo/inc.json",
            None,
            lasting(&format!(r#"{{"packages":{}}}"#, package("3.0.0"))),
        ),
        (
            "https://loop.acme.dev/packages.json",
            None,
            lasting(r#"{"includes":{"one.json":{}}}"#),
        ),
        (
            "https://loop.acme.dev/one.json",
            None,
            lasting(r#"{"includes":{"two.json":{}}}"#),
        ),
        (
            "https://loop.acme.dev/two.json",
            None,
            lasting(r#"{"includes":{"one.json":{}}}"#),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    let a = client
        .lookup(&id(Source::Packagist, base, "acme/a"))
        .await
        .unwrap();
    assert_eq!(versions(&a), ["1.0.0", "1.1.0", "1.2.0", "2.0.0"]);
    let root = client
        .lookup(&id(
            Source::Packagist,
            "https://root.acme.dev/repo/root.json",
            "acme/a",
        ))
        .await
        .unwrap();
    assert_eq!(versions(&root), ["3.0.0"]);
    // Composer reads includes that include each other without end.
    assert!(
        client
            .lookup(&id(Source::Packagist, "https://loop.acme.dev", "acme/a"))
            .await
            .is_err()
    );
    server.done();
}

#[tokio::test]
async fn composer_repositories_the_count_cannot_read_fail_when_reached() {
    let server = Server::new(vec![
        (
            "https://repo.acme.dev/packages.json",
            None,
            lasting(COMPOSER2),
        ),
        (
            "https://repo.acme.dev/p2/acme/a.json",
            None,
            response(200, &p2("acme/a", &["1.0.0"])),
        ),
        (
            "https://legacy.acme.dev/packages.json",
            None,
            response(
                200,
                r#"{"packages":[],"providers-url":"/p/%package%$%hash%.json","provider-includes":{}}"#,
            ),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    // Found in a canonical repository before the one the Count cannot read.
    let before = "composer: https://repo.acme.dev, [a VCS repository]";
    let a = client
        .lookup(&id(Source::Packagist, before, "acme/a"))
        .await
        .unwrap();
    assert_eq!(versions(&a), ["1.0.0"]);
    // Not found there, so Composer would go on to it.
    assert!(
        client
            .lookup(&id(Source::Packagist, before, "acme/b"))
            .await
            .is_err()
    );
    // Composer 1's provider protocol is not read.
    assert!(
        client
            .lookup(&id(Source::Packagist, "https://legacy.acme.dev", "acme/a"))
            .await
            .is_err()
    );
    server.done();
}

/// A repository's root or included file that cannot be fetched, even one
/// that is not there, stops Composer before it asks a later repository, so
/// the lookup fails. A metadata document that is not there only means the
/// repository lists no versions, and Composer goes on.
#[tokio::test]
async fn a_composer_repository_whose_root_or_include_is_missing_fails_the_lookup() {
    let good = (
        "https://good.acme.dev/packages.json",
        None,
        lasting(r#"{"packages":{"acme/a":{"1.0.0":{"version":"1.0.0"}}}}"#),
    );
    let server = Server::new(vec![
        (
            "https://gone.acme.dev/packages.json",
            None,
            response(404, ""),
        ),
        (
            "https://removed.acme.dev/packages.json",
            None,
            response(410, ""),
        ),
        (
            "https://satis.acme.dev/packages.json",
            None,
            lasting(r#"{"includes":{"gone.json":{}}}"#),
        ),
        ("https://satis.acme.dev/gone.json", None, response(404, "")),
        (
            "https://meta.acme.dev/packages.json",
            None,
            lasting(r#"{"metadata-url":"/p2/%package%.json"}"#),
        ),
        (
            "https://meta.acme.dev/p2/acme/a.json",
            None,
            response(404, ""),
        ),
        good,
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    for first in [
        "https://gone.acme.dev",
        "https://removed.acme.dev",
        "https://satis.acme.dev",
    ] {
        let chain = format!("composer: {first}, https://good.acme.dev");
        assert!(
            client
                .lookup(&id(Source::Packagist, &chain, "acme/a"))
                .await
                .is_err(),
            "{first}"
        );
    }
    let chain = "composer: https://meta.acme.dev, https://good.acme.dev";
    let a = client
        .lookup(&id(Source::Packagist, chain, "acme/a"))
        .await
        .unwrap();
    assert_eq!(versions(&a), ["1.0.0"]);
    server.done();
}

/// Composer ignores an empty `available-packages` or
/// `available-package-patterns` list and asks the metadata URL.
#[tokio::test]
async fn empty_available_package_lists_do_not_hide_a_composer_package() {
    let server = Server::new(vec![
        (
            "https://repo.acme.dev/packages.json",
            None,
            lasting(
                r#"{"metadata-url":"/p2/%package%.json","available-packages":[],"available-package-patterns":[]}"#,
            ),
        ),
        (
            "https://repo.acme.dev/p2/acme/a.json",
            None,
            response(200, &p2("acme/a", &["2.0.0"])),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    let a = client
        .lookup(&id(Source::Packagist, "https://repo.acme.dev", "acme/a"))
        .await
        .unwrap();
    assert_eq!(versions(&a), ["2.0.0"]);
    server.done();
}

/// Composer reads only the requested package's entry in a metadata
/// document; a document without one lists no versions, and Composer asks
/// the next repository.
#[tokio::test]
async fn a_composer_metadata_document_gives_only_the_requested_package() {
    let other = r#"{"packages":{"aaa/first":[{"version":"9.0.0"}]}}"#;
    let server = Server::new(vec![
        (
            "https://repo.acme.dev/packages.json",
            None,
            lasting(r#"{"metadata-url":"/p2/%package%.json"}"#),
        ),
        (
            "https://repo.acme.dev/p2/acme/a.json",
            None,
            response(
                200,
                r#"{"packages":{"aaa/first":[{"version":"9.0.0"}],"acme/a":[{"version":"3.0.0"}]}}"#,
            ),
        ),
        (
            "https://repo.acme.dev/p2/acme/b.json",
            None,
            response(200, other),
        ),
        (
            "https://repo.packagist.org/p2/acme/b.json",
            None,
            response(200, &p2("acme/b", &["1.0.0"])),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    let a = client
        .lookup(&id(Source::Packagist, "https://repo.acme.dev", "acme/a"))
        .await
        .unwrap();
    assert_eq!(versions(&a), ["3.0.0"]);
    let chain = "composer: https://repo.acme.dev, https://repo.packagist.org";
    let b = client
        .lookup(&id(Source::Packagist, chain, "acme/b"))
        .await
        .unwrap();
    assert_eq!(versions(&b), ["1.0.0"]);
    server.done();
}

#[tokio::test]
async fn registries_the_count_cannot_use_make_no_request() {
    let server = Server::new(Vec::new());
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://unrelated.dev").await;
    for (source, registry, name) in [
        (Source::Rubygems, "https://${GEM_HOST}", "rake"),
        (Source::Rubygems, "http://gems.acme.dev", "rake"),
        (
            Source::Nuget,
            "merged: https://nuget.acme.dev/v3/index.json, ./packages",
            "Acme.Lib",
        ),
        (Source::Terraform, "tf.acme.dev", "acme/cloud"),
        (
            Source::Packagist,
            "composer: [a VCS repository], https://repo.packagist.org",
            "acme/a",
        ),
        // A note the manager records in brackets, whatever it says.
        (
            Source::Packagist,
            "[composer: https://repo.acme.dev, which the Count cannot read]",
            "acme/a",
        ),
        (
            Source::Nuget,
            "[merged: https://nuget.acme.dev/v3/index.json]",
            "Acme.Lib",
        ),
        // A source that takes no registry.
        (Source::Crates, "https://crates.acme.dev", "serde"),
        (Source::Maven, "https://maven.acme.dev", "com.acme:lib"),
    ] {
        assert!(
            client.lookup(&id(source, registry, name)).await.is_err(),
            "{source} {registry}"
        );
    }
    server.done();
}

/// A Pkl package's metadata is read from the host its URI names, with the
/// operator's credentials only where an operator entry covers that host. A
/// package whose metadata downloads from no GitHub release has no versions
/// to list, and its lookup fails rather than guess.
#[tokio::test]
async fn pkl_metadata_carries_operator_credentials_only_to_covered_hosts() {
    let metadata = |zip: &str| {
        lasting(&format!(
            r#"{{"name": "lib", "version": "1.0.0", "packageZipUrl": "{zip}"}}"#
        ))
    };
    let server = Server::new(vec![
        (
            "https://pkl.corp.example/pkgs/lib@1.0.0",
            Some(BASIC),
            metadata("https://github.com/corp/lib/releases/download/v1.0.0/lib@1.0.0.zip"),
        ),
        (
            "https://pkl.elsewhere.example/pkgs/lib@1.0.0",
            None,
            metadata("https://pkl.elsewhere.example/pkgs/lib@1.0.0.zip"),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let client = client(server.clone(), dir.path(), "https://pkl.corp.example/").await;
    let stream = client
        .pkl_released("pkl.corp.example/pkgs/lib", "1.0.0")
        .await
        .unwrap();
    assert_eq!(
        (stream.repository.as_str(), stream.prefix.as_str()),
        ("corp/lib", "v")
    );
    let error = client
        .pkl_released("pkl.elsewhere.example/pkgs/lib", "1.0.0")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), patchula_words::LookupErrorKind::Other);
    server.done();
}
