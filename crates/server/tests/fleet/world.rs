//! The scripted upstreams: every package's versions, digests and
//! advisories as state machines the event schedule moves, served to the
//! server through `Hosts` (npm, an OCI registry, OSV.dev) and `FakeGitHub`
//! (action tags and releases). A fresh lookup at any simulated instant
//! therefore has one right answer: whatever this state says now.
use patchula_http::Response;
use patchula_testkit::github::{FakeGitHub, Hosts};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The registry host the simulated images live on. Not Docker Hub, whose
/// token and mirror dance is a datasource test's business, not the fleet's.
pub const REGISTRY: &str = "registry.example";
/// The operator mirror of npm some installations read through.
pub const NPM_MIRROR: &str = "npm-mirror.example";
/// The owner of every simulated action repository.
pub const ACTIONS_OWNER: &str = "act-org";

/// What a package is and where it is looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An npm package a `package.json` names.
    Npm,
    /// An npm package only lockfiles name: queried on OSV.dev, never
    /// proposed except as a fix.
    Lock,
    /// An image tag on [`REGISTRY`].
    Image,
    /// A GitHub action, tagged and released on `FakeGitHub`.
    Action,
}

/// One published version.
#[derive(Clone, Debug)]
pub struct Version {
    pub version: String,
    /// Unix milliseconds.
    pub published: i64,
    pub prerelease: bool,
    pub deprecated: bool,
    /// The image digest or the action tag's commit; moves with a tag move.
    pub digest: String,
}

#[derive(Clone, Debug)]
pub struct Package {
    pub kind: Kind,
    pub name: String,
    /// Publication order.
    pub versions: Vec<Version>,
}

impl Package {
    /// The newest version that is not a prerelease.
    pub fn latest(&self) -> &Version {
        self.versions
            .iter()
            .filter(|v| !v.prerelease)
            .max_by(|a, b| semver(&a.version).cmp(&semver(&b.version)))
            .expect("every package has a stable version")
    }
    pub fn version(&self, version: &str) -> Option<&Version> {
        self.versions.iter().find(|v| v.version == version)
    }
    pub fn version_mut(&mut self, version: &str) -> Option<&mut Version> {
        self.versions.iter_mut().find(|v| v.version == version)
    }
}

/// An OSV advisory over one npm package: every version below `fixed`.
#[derive(Clone, Debug)]
pub struct Advisory {
    pub id: String,
    pub package: String,
    pub fixed: String,
    /// Unix milliseconds.
    pub modified: i64,
}

#[derive(Default)]
pub struct World {
    pub packages: Vec<Package>,
    pub advisories: Vec<Advisory>,
    /// Package index by name.
    pub index: BTreeMap<String, usize>,
    /// OSV.dev answers 500 to every request while set.
    pub osv_down: bool,
}

/// `M.m.p[-pre]` as a sortable key; a prerelease sorts below its release.
pub fn semver(version: &str) -> (u64, u64, u64, bool, String) {
    let (core, pre) = version
        .split_once('-')
        .map_or((version, None), |(c, p)| (c, Some(p)));
    let mut parts = core
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        pre.is_none(),
        pre.unwrap_or_default().to_owned(),
    )
}

pub fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .expect("a simulated instant")
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A stable fake digest or commit for `seed`.
pub fn digest(seed: &str, hex_len: usize) -> String {
    use sha2::Digest as _;
    let hash = sha2::Sha256::digest(seed.as_bytes());
    let mut text = String::new();
    while text.len() < hex_len {
        for byte in hash.iter() {
            text.push_str(&format!("{byte:02x}"));
        }
    }
    text.truncate(hex_len);
    text
}

impl World {
    pub fn add(&mut self, package: Package) -> usize {
        let index = self.packages.len();
        self.index.insert(package.name.clone(), index);
        self.packages.push(package);
        index
    }
    fn npm(&self, name: &str) -> Option<&Package> {
        let package = &self.packages[*self.index.get(name)?];
        matches!(package.kind, Kind::Npm | Kind::Lock).then_some(package)
    }
    /// The npm packument, with publish times and deprecations.
    fn packument(&self, name: &str) -> Option<Value> {
        let package = self.npm(name)?;
        let mut versions = serde_json::Map::new();
        let mut time = serde_json::Map::new();
        for v in &package.versions {
            let mut node = json!({"name":name,"version":v.version});
            if v.deprecated {
                node["deprecated"] = json!("this version is no longer supported");
            }
            versions.insert(v.version.clone(), node);
            time.insert(v.version.clone(), json!(iso(v.published)));
        }
        Some(
            json!({"name":name,"dist-tags":{"latest":package.latest().version},
            "versions":versions,"time":time}),
        )
    }
    fn image(&self, path: &str) -> Option<&Package> {
        let package = &self.packages[*self.index.get(path)?];
        (package.kind == Kind::Image).then_some(package)
    }
    /// OSV `querybatch`: each query's advisories, by version.
    fn querybatch(&self, body: &Value) -> Value {
        let results: Vec<Value> = body["queries"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|query| {
                let (ecosystem, name, version) = (
                    query["package"]["ecosystem"].as_str().unwrap_or_default(),
                    query["package"]["name"].as_str().unwrap_or_default(),
                    query["version"].as_str().unwrap_or_default(),
                );
                let vulns: Vec<Value> = self
                    .advisories
                    .iter()
                    .filter(|a| {
                        ecosystem == "npm"
                            && a.package == name
                            && semver(version) < semver(&a.fixed)
                    })
                    .map(|a| json!({"id":a.id,"modified":iso(a.modified)}))
                    .collect();
                if vulns.is_empty() {
                    json!({})
                } else {
                    json!({ "vulns": vulns })
                }
            })
            .collect();
        json!({ "results": results })
    }
    fn advisory(&self, id: &str) -> Option<Value> {
        let a = self.advisories.iter().find(|a| a.id == id)?;
        Some(
            json!({"id":a.id,"modified":iso(a.modified),"published":iso(a.modified),
            "summary":format!("Simulated advisory in {}", a.package),
            "database_specific":{"severity":"HIGH"},
            "affected":[{"package":{"ecosystem":"npm","name":a.package},
                "ranges":[{"type":"SEMVER","events":[{"introduced":"0"},{"fixed":a.fixed}]}]}]}),
        )
    }
}

fn respond(status: u16, headers: &[(&str, String)], body: Vec<u8>) -> Response {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    Response {
        status: reqwest::StatusCode::from_u16(status).unwrap(),
        headers: map,
        body: body.into(),
        stale: None,
    }
}

/// A JSON answer with an ETag of its content, or 304 when the request
/// already holds it: the revalidations a real registry answers.
fn conditional(request: &reqwest::Request, value: &Value) -> Response {
    let body = serde_json::to_vec(value).unwrap();
    let etag = format!("\"{}\"", digest(&String::from_utf8_lossy(&body), 16));
    let matches = request
        .headers()
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == etag);
    if matches {
        respond(304, &[("etag", etag)], Vec::new())
    } else {
        respond(
            200,
            &[("etag", etag), ("content-type", "application/json".into())],
            body,
        )
    }
}

/// Routes npm, the OCI registry and OSV.dev on `hosts` to `world`.
pub fn script(hosts: &Hosts, world: &Arc<Mutex<World>>) {
    // The mirror serves npm's packuments under the same paths.
    for host in ["registry.npmjs.org", NPM_MIRROR] {
        let npm = world.clone();
        hosts.script(host, move |request, _| {
            let name = request.url().path().trim_start_matches('/').to_owned();
            let name = percent_decode(&name);
            match npm.lock().unwrap().packument(&name) {
                Some(value) => conditional(request, &value),
                None => respond(404, &[], b"{}".to_vec()),
            }
        });
    }
    let registry = world.clone();
    hosts.script(REGISTRY, move |request, _| {
        let path = request.url().path().to_owned();
        let world = registry.lock().unwrap();
        if path == "/v2/" {
            return respond(200, &[], b"{}".to_vec());
        }
        let Some(rest) = path.strip_prefix("/v2/") else {
            return respond(404, &[], Vec::new());
        };
        if let Some(repo) = rest.strip_suffix("/tags/list") {
            return match world.image(repo) {
                Some(package) => {
                    let tags: Vec<&str> = package
                        .versions
                        .iter()
                        .map(|v| v.version.as_str())
                        .collect();
                    conditional(request, &json!({"name":repo,"tags":tags}))
                }
                None => respond(404, &[], Vec::new()),
            };
        }
        if let Some((repo, reference)) = rest.split_once("/manifests/")
            && let Some(package) = world.image(repo)
        {
            let found = package
                .versions
                .iter()
                .find(|v| v.version == reference || v.digest == reference);
            if let Some(v) = found {
                // Every image shares one config, which names no source
                // repository.
                let manifest =
                    json!({"config":{"digest":format!("sha256:{}", digest("config", 64))}});
                return respond(
                    200,
                    &[("docker-content-digest", v.digest.clone())],
                    serde_json::to_vec(&manifest).unwrap(),
                );
            }
        }
        if rest.contains("/blobs/") {
            return respond(200, &[], b"{\"config\":{}}".to_vec());
        }
        respond(404, &[], Vec::new())
    });
    let osv = world.clone();
    hosts.script("api.osv.dev", move |request, body| {
        let world = osv.lock().unwrap();
        if world.osv_down {
            return respond(500, &[], b"{}".to_vec());
        }
        let path = request.url().path();
        if path == "/v1/querybatch" {
            return respond(
                200,
                &[("content-type", "application/json".into())],
                serde_json::to_vec(&world.querybatch(body)).unwrap(),
            );
        }
        match path
            .strip_prefix("/v1/vulns/")
            .and_then(|id| world.advisory(id))
        {
            Some(record) => respond(
                200,
                &[("content-type", "application/json".into())],
                serde_json::to_vec(&record).unwrap(),
            ),
            None => respond(404, &[], b"{}".to_vec()),
        }
    });
}

fn percent_decode(text: &str) -> String {
    text.replace("%2f", "/")
        .replace("%2F", "/")
        .replace("%40", "@")
}

/// Mirrors an action package's tags and releases into `github`: each tag a
/// ref to its commit, each stable or prerelease version a release node,
/// newest first.
pub fn publish_action(github: &FakeGitHub, package: &Package) {
    let mut state = github.state();
    let repo = state
        .repositories
        .get_mut(&package.name)
        .expect("a registered action repository");
    repo.releases.clear();
    for v in &package.versions {
        let tag = format!("v{}", v.version);
        repo.refs
            .insert(format!("refs/tags/{tag}"), v.digest.clone());
        repo.commits
            .insert(v.digest.clone(), json!({"sha":v.digest}));
        repo.releases.insert(
            0,
            json!({"tagName":tag,"publishedAt":iso(v.published),
                "isDraft":false,"isPrerelease":v.prerelease}),
        );
    }
}
