//! Independent Go proxy contract fixtures; no network client is constructed.
use patchula_cache::Cache;
use patchula_datasource::{Candidates, Catalog, Client};
use patchula_http::{Exchange, Response, Transport};
use patchula_words::{Scheme, Source};
use std::sync::{Arc, Mutex};

/// A module proxy whose listing, undescribable (404), failing (500) and
/// moved (`go.mod` declares another path) versions a test sets, recording
/// every `.info` request.
struct Proxy {
    list: Mutex<Vec<String>>,
    missing: Vec<String>,
    failing: Mutex<Vec<String>>,
    moved: Vec<String>,
    infos: Mutex<Vec<String>>,
    /// The `Cache-Control` every answer carries.
    cache_control: &'static str,
}
impl Proxy {
    fn new(list: Vec<String>, missing: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            list: Mutex::new(list),
            missing: missing.iter().map(|v| (*v).to_owned()).collect(),
            failing: Mutex::new(Vec::new()),
            moved: Vec::new(),
            infos: Mutex::new(Vec::new()),
            cache_control: "no-store",
        })
    }
    fn infos(&self) -> Vec<String> {
        let mut infos = std::mem::take(&mut *self.infos.lock().unwrap());
        infos.sort();
        infos
    }
}
impl Transport for Proxy {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        Box::pin(async move {
            let path = request.url().path().to_string();
            let (status, body) = if path.ends_with("/@v/list") {
                (200, self.list.lock().unwrap().join("\n"))
            } else if let Some(version) = path
                .strip_prefix("/example.com/mod/@v/")
                .and_then(|p| p.strip_suffix(".info"))
            {
                self.infos.lock().unwrap().push(version.to_string());
                if self.missing.iter().any(|v| v == version) {
                    (404, "not found: unknown revision".to_string())
                } else if self.failing.lock().unwrap().iter().any(|v| v == version) {
                    (500, "unavailable".to_string())
                } else {
                    (
                        200,
                        format!(r#"{{"Version":"{version}","Time":"2026-01-01T00:00:00Z"}}"#),
                    )
                }
            } else if let Some(version) = path
                .strip_prefix("/example.com/mod/@v/")
                .and_then(|p| p.strip_suffix(".mod"))
            {
                let module = if self.moved.iter().any(|v| v == version) {
                    "example.com/moved"
                } else {
                    "example.com/mod"
                };
                (
                    200,
                    format!("// Deprecated: moved.\nmodule {module} // here\n\ngo 1.23\n"),
                )
            } else {
                panic!("unexpected request {path}");
            };
            Ok(Response {
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                headers: [(
                    reqwest::header::CACHE_CONTROL,
                    self.cache_control.parse().unwrap(),
                )]
                .into_iter()
                .collect(),
                body: body.into_bytes().into(),
                stale: None,
            })
        })
    }
}
fn client(proxy: &Arc<Proxy>, cache: &Cache, candidates: Candidates) -> Client {
    let github = patchula_github::Client::with_transport(
        "offline",
        cache.clone(),
        Default::default(),
        proxy.clone(),
    )
    .unwrap();
    Client::new(
        github,
        patchula_datasource::cached(cache.clone(), proxy.clone(), 4).unwrap(),
        cache.clone(),
    )
    .with_versions_host(false)
    .with_candidates(candidates)
}
fn id() -> patchula_config::PackageId {
    patchula_config::PackageId::public(Source::Go, "example.com/mod")
}
async fn lookup(proxy: &Arc<Proxy>, cache: &Cache) -> Catalog {
    lookup_for(proxy, cache, Candidates::all()).await
}
async fn lookup_for(proxy: &Arc<Proxy>, cache: &Cache, candidates: Candidates) -> Catalog {
    client(proxy, cache, candidates)
        .lookup(&id())
        .await
        .unwrap()
}
/// `catalog` with `wanted` dated, and whether a request failed.
async fn date(proxy: &Arc<Proxy>, cache: &Cache, catalog: &mut Catalog, wanted: &[&str]) -> bool {
    let wanted = wanted.iter().map(|v| (*v).to_owned()).collect();
    client(proxy, cache, Candidates::all())
        .date_pending(&id(), catalog, &wanted)
        .await
        .unwrap()
}
fn version<'a>(catalog: &'a Catalog, version: &str) -> &'a patchula_datasource::Version {
    catalog
        .versions
        .iter()
        .find(|v| v.version == version)
        .unwrap_or_else(|| panic!("{version} is listed"))
}
fn listed(catalog: &Catalog) -> Vec<&str> {
    catalog
        .versions
        .iter()
        .map(|v| v.version.as_str())
        .collect()
}

/// A lookup lists every version pending and asks `.info` about none, so
/// the catalog is the listing alone, whatever the candidates.
#[tokio::test]
async fn a_lookup_lists_every_version_pending_and_dates_none() {
    let list: Vec<String> = (0..30).map(|n| format!("v1.{n}.0")).collect();
    let proxy = Proxy::new(list, &["v1.28.0"]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let all = lookup(&proxy, &cache).await;
    let floored = lookup_for(
        &proxy,
        &cache,
        Candidates::after(Scheme::Go, Source::Go, "v1.20.0", false),
    )
    .await;
    assert_eq!(proxy.infos(), Vec::<String>::new());
    for catalog in [&all, &floored] {
        assert_eq!(catalog.versions.len(), 30);
        assert_eq!(catalog.versions[0].version, "v1.29.0");
        assert!(
            catalog
                .versions
                .iter()
                .all(|v| v.pending && v.published_at.is_none() && !v.unchecked)
        );
    }
    assert_eq!(listed(&all), listed(&floored));
}

/// Settling dates exactly the wanted versions; a version the proxy cannot
/// describe is dropped, and the rest stay pending.
#[tokio::test]
async fn only_wanted_versions_are_dated_and_undescribed_ones_are_dropped() {
    let list: Vec<String> = (0..5).map(|n| format!("v1.{n}.0")).collect();
    let proxy = Proxy::new(list, &["v1.3.0"]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut catalog = lookup(&proxy, &cache).await;
    assert!(!date(&proxy, &cache, &mut catalog, &["v1.4.0", "v1.3.0"]).await);
    assert_eq!(proxy.infos(), ["v1.3.0", "v1.4.0"]);
    assert_eq!(listed(&catalog), ["v1.4.0", "v1.2.0", "v1.1.0", "v1.0.0"]);
    let dated = version(&catalog, "v1.4.0");
    assert!(!dated.pending && !dated.unchecked);
    assert_eq!(
        dated.published_at,
        patchula_datasource::Published::parse("2026-01-01T00:00:00Z")
    );
    assert!(catalog.versions[1..].iter().all(|v| v.pending));
}

/// A version whose `go.mod` declares another module path cannot be
/// required under this one: it is dropped like an undescribed one, and the
/// answer is kept.
#[tokio::test]
async fn versions_that_declare_another_module_path_are_dropped() {
    let proxy = Arc::new(Proxy {
        moved: vec!["v1.2.0".into(), "v1.3.0".into()],
        ..Arc::into_inner(Proxy::new(
            (0..4).map(|n| format!("v1.{n}.0")).collect(),
            &[],
        ))
        .unwrap()
    });
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut catalog = lookup(&proxy, &cache).await;
    assert!(
        !date(
            &proxy,
            &cache,
            &mut catalog,
            &["v1.3.0", "v1.2.0", "v1.1.0"]
        )
        .await
    );
    assert_eq!(proxy.infos(), ["v1.1.0", "v1.2.0", "v1.3.0"]);
    assert_eq!(listed(&catalog), ["v1.1.0", "v1.0.0"]);
    let mut catalog = lookup(&proxy, &cache).await;
    date(&proxy, &cache, &mut catalog, &["v1.3.0", "v1.2.0"]).await;
    assert_eq!(proxy.infos(), Vec::<String>::new());
    assert_eq!(listed(&catalog), ["v1.1.0", "v1.0.0"]);
}

/// Answers are kept: a later settle, of a fresh listing, takes every
/// answer the store has, wanted or not, and asks only about wanted
/// versions it has none for, a new patch on an older line included.
#[tokio::test]
async fn kept_answers_settle_without_requests() {
    let proxy = Proxy::new(vec!["v0.29.3".into(), "v0.30.0".into()], &["v0.29.3"]);
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut catalog = lookup(&proxy, &cache).await;
    date(&proxy, &cache, &mut catalog, &["v0.30.0", "v0.29.3"]).await;
    proxy.infos();
    proxy.list.lock().unwrap().push("v0.29.4".into());
    let mut catalog = lookup(&proxy, &cache).await;
    date(&proxy, &cache, &mut catalog, &["v0.29.4"]).await;
    assert_eq!(proxy.infos(), ["v0.29.4"]);
    assert_eq!(listed(&catalog), ["v0.30.0", "v0.29.4"]);
    assert!(
        catalog
            .versions
            .iter()
            .all(|v| !v.pending && v.published_at.is_some())
    );
}

/// A version whose `.info` request fails is unchecked, not undated, and
/// nothing is kept for it: the next settle asks again.
#[tokio::test]
async fn a_failed_date_request_leaves_the_version_unchecked_and_is_retried() {
    let proxy = Proxy::new(vec!["v1.0.0".into(), "v1.0.1".into()], &[]);
    proxy.failing.lock().unwrap().push("v1.0.1".into());
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut catalog = lookup(&proxy, &cache).await;
    assert!(date(&proxy, &cache, &mut catalog, &["v1.0.1", "v1.0.0"]).await);
    let failed = version(&catalog, "v1.0.1");
    assert!(failed.unchecked && !failed.pending && failed.published_at.is_none());
    assert!(!version(&catalog, "v1.0.0").unchecked);
    proxy.infos();
    proxy.failing.lock().unwrap().clear();
    let mut catalog = lookup(&proxy, &cache).await;
    assert!(!date(&proxy, &cache, &mut catalog, &["v1.0.1"]).await);
    assert_eq!(proxy.infos(), ["v1.0.1"]);
    let dated = version(&catalog, "v1.0.1");
    assert!(!dated.unchecked && dated.published_at.is_some());
}

/// A `.info` or `.mod` answer is kept as release-dates state only: neither
/// is written to the HTTP cache, even when the proxy lets it be cached.
#[tokio::test]
async fn date_requests_never_enter_the_http_cache() {
    let proxy = Arc::new(Proxy {
        cache_control: "public, max-age=600",
        ..Arc::into_inner(Proxy::new(vec!["v1.0.0".into()], &[])).unwrap()
    });
    let cache = Cache::open(":memory:", Default::default()).await.unwrap();
    let mut catalog = lookup(&proxy, &cache).await;
    date(&proxy, &cache, &mut catalog, &["v1.0.0"]).await;
    assert_eq!(proxy.infos(), ["v1.0.0"]);
    for (kind, accept) in [("info", "application/json"), ("mod", "text/plain")] {
        let url = format!("https://proxy.golang.org/example.com/mod/@v/v1.0.0.{kind}");
        let key = patchula_http::conditional::key("GET", &url, &[("accept", accept)], None, None)
            .unwrap();
        assert!(cache.http_get(&key).await.unwrap().is_none());
    }
}
