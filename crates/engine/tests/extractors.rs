//! A custom extractor's `digest` capture: the image's tag and digest move
//! together through a real run, against a scripted registry.
use patchula_cache::Cache;
use patchula_engine::{Engine, Options};
use patchula_http::{Exchange, Response, Transport};
use patchula_testkit::github::{FakeGitHub, Hosts};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

const OLD: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const REBUILT: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const NEXT: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
const FILE: &str = "apps/openbao/helmrelease.yaml";

struct Sandbox {
    github: Arc<FakeGitHub>,
    hosts: Arc<Hosts>,
}

impl Transport for Sandbox {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        self.hosts.send(request)
    }
}

/// `demo/app` whose HelmRelease pins a plugin image inside HCL, read by an
/// extractor with `pattern`. The registry lists `tags`, each with its
/// digest.
fn sandbox(pattern: &str, image: &str, tags: &'static [(&'static str, &'static str)]) -> Sandbox {
    repository(
        pattern,
        "source = \"docker\"\n    scheme = \"docker\"",
        helmrelease(image),
        tags,
    )
}

/// `demo/app` holding `text` at [`FILE`], read by an extractor with
/// `pattern` and `settings`; `registry.example` lists `tags`.
fn repository(
    pattern: &str,
    settings: &str,
    text: String,
    tags: &'static [(&'static str, &'static str)],
) -> Sandbox {
    let github = Arc::new(FakeGitHub::new("demo/app"));
    let files = BTreeMap::from([
        (
            "patchula.pkl".to_owned(),
            format!(
                "amends \"PatchulaConfig.pkl\"\nprs {{ dashboard = false }}\ndefaults {{ waitHours = 0 }}\nmanagers = new Listing {{ \"regex\" }}\nextractors {{\n  new Extractor {{\n    paths {{ \"{FILE}\" }}\n    patterns {{ #\"{pattern}\"# }}\n    {settings}\n  }}\n}}\n"
            ),
        ),
        (FILE.to_owned(), text),
    ]);
    github.seed_files("main", "head", &files, vec![]);
    github.state().repo_mut().checks =
        vec![json!({"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"})];
    let hosts = Arc::new(Hosts::new(github.clone()));
    hosts.script("registry.example", move |request, _| {
        let path = request.url().path();
        let mut headers = reqwest::header::HeaderMap::new();
        let names: Vec<_> = tags.iter().map(|(tag, _)| *tag).collect();
        let (status, body) = if path.ends_with("/tags/list") {
            (200, serde_json::to_vec(&json!({ "tags": names })).unwrap())
        } else if let Some((_, digest)) = path
            .strip_prefix("/v2/acme/plugin/manifests/")
            .and_then(|tag| tags.iter().find(|(name, _)| *name == tag))
        {
            headers.insert("docker-content-digest", digest.parse().unwrap());
            (200, Vec::new())
        } else {
            (404, Vec::new())
        };
        Response {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            headers,
            body: body.into(),
            stale: None,
        }
    });
    hosts.script("mise-versions.jdx.dev", |_, _| Response {
        status: reqwest::StatusCode::NOT_FOUND,
        headers: Default::default(),
        body: Default::default(),
        stale: None,
    });
    Sandbox { github, hosts }
}

fn helmrelease(image: &str) -> String {
    format!(
        "spec:\n  values:\n    server:\n      extraConfig: |\n        plugin \"secret\" \"onepassword\" {{\n          image = \"{image}\"\n        }}\n"
    )
}

/// Run once and return what each created branch committed to the file.
async fn written(fake: Sandbox) -> Vec<String> {
    let fake = Arc::new(fake);
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::open(directory.path().join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let engine = Engine::with_transport("offline-installation", cache, 4, fake.clone())
        .unwrap()
        .with_versions_host(false);
    let report = engine
        .run(
            Options {
                repositories: vec!["demo/app".into()],
                ..Default::default()
            },
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        report.repositories[0].status,
        patchula_report::Status::Complete,
        "{report:#?}"
    );
    let written = fake
        .github
        .writes()
        .iter()
        .filter(|(path, _)| path.ends_with("/git/trees"))
        .flat_map(|(_, body)| body["tree"].as_array().cloned().unwrap_or_default())
        .filter(|entry| entry["path"] == FILE)
        .filter_map(|entry| entry["content"].as_str().map(str::to_owned))
        .collect();
    let snapshot = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/transcripts.tsv");
    patchula_testkit::transcripts::check(&snapshot);
    written
}

const PINNED: &str = r#"image\s*=\s*"(?<dependency>registry\.example/[^:"]+):(?<current>v[^@"]+)@(?<digest>sha256:[0-9a-f]{64})""#;

/// A new tag is written with its own digest, never beside the old one.
#[tokio::test(start_paused = true)]
async fn an_extracted_image_moves_its_tag_and_digest_together() {
    let image = format!("registry.example/acme/plugin:v0.2.0@{OLD}");
    let fake = sandbox(
        PINNED,
        &image,
        &[("v0.2.0", OLD), ("v0.2.1", REBUILT), ("v0.3.0", NEXT)],
    );
    assert_eq!(
        written(fake).await,
        [helmrelease(&format!(
            "registry.example/acme/plugin:v0.3.0@{NEXT}"
        ))]
    );
}

/// An unchanged tag whose image was rebuilt gets the new digest alone.
#[tokio::test(start_paused = true)]
async fn an_extracted_image_refreshes_the_digest_of_an_unchanged_tag() {
    let image = format!("registry.example/acme/plugin:v0.2.0@{OLD}");
    let fake = sandbox(PINNED, &image, &[("v0.2.0", REBUILT)]);
    assert_eq!(
        written(fake).await,
        [helmrelease(&format!(
            "registry.example/acme/plugin:v0.2.0@{REBUILT}"
        ))]
    );
}

/// An extractor without the capture edits the tag alone, as before.
#[tokio::test(start_paused = true)]
async fn an_extractor_without_a_digest_capture_moves_the_tag_alone() {
    let fake = sandbox(
        r#"image\s*=\s*"(?<dependency>registry\.example/[^:"]+):(?<current>v[^@"]+)""#,
        "registry.example/acme/plugin:v0.2.0",
        &[("v0.2.0", OLD), ("v0.3.0", NEXT)],
    );
    assert_eq!(
        written(fake).await,
        [helmrelease("registry.example/acme/plugin:v0.3.0")]
    );
}

const OLD_COMMIT: &str = "1111111111111111111111111111111111111111";
const MOVED_COMMIT: &str = "2222222222222222222222222222222222222222";
const NEXT_COMMIT: &str = "3333333333333333333333333333333333333333";

fn tool_line(tag: &str, commit: &str) -> String {
    format!("TOOL := acme/tool@{tag} # {commit}\n")
}

/// What a run commits for `TOOL := acme/tool@v1.0.0 # <OLD_COMMIT>`, read
/// by an extractor with `settings`, when `acme/tool` tags `tags`.
async fn tool(settings: &str, tags: &[(&str, &str)]) -> Vec<String> {
    let fake = repository(
        r"(?<dependency>acme/tool)@(?<current>v[^ ]+) # (?<digest>[0-9a-f]{40})",
        settings,
        tool_line("v1.0.0", OLD_COMMIT),
        &[],
    );
    fake.github.add_repository("acme/tool", false);
    {
        let mut state = fake.github.state();
        let repo = state.repositories.get_mut("acme/tool").unwrap();
        for (name, sha) in tags {
            repo.refs.insert(format!("refs/tags/{name}"), (*sha).into());
            repo.commits.insert((*sha).into(), json!({ "sha": sha }));
            repo.releases.push(json!({
                "tagName":name,"publishedAt":"2026-10-01T00:00:00Z",
                "isDraft":false,"isPrerelease":false}));
        }
    }
    written(fake).await
}

/// A git tag's commit, captured beside the tag, moves with it.
#[tokio::test(start_paused = true)]
async fn an_extracted_tag_moves_its_commit_with_it() {
    assert_eq!(
        tool(
            "source = \"github-tags\"\n    scheme = \"docker\"",
            &[("v1.0.0", OLD_COMMIT), ("v1.1.0", NEXT_COMMIT)]
        )
        .await,
        [tool_line("v1.1.0", NEXT_COMMIT)]
    );
}

/// A tag moved to another commit refreshes the captured commit alone.
#[tokio::test(start_paused = true)]
async fn an_extracted_tag_moved_to_another_commit_refreshes_it() {
    assert_eq!(
        tool(
            "source = \"github-tags\"\n    scheme = \"docker\"",
            &[("v1.0.0", MOVED_COMMIT)]
        )
        .await,
        [tool_line("v1.0.0", MOVED_COMMIT)]
    );
}

/// A release's tag is read for its commit the same way.
#[tokio::test(start_paused = true)]
async fn an_extracted_release_moves_its_commit_with_it() {
    assert_eq!(
        tool(
            "source = \"github-releases\"\n    scheme = \"docker\"",
            &[("v1.0.0", OLD_COMMIT), ("v1.1.0", NEXT_COMMIT)]
        )
        .await,
        [tool_line("v1.1.0", NEXT_COMMIT)]
    );
}

/// An `extract` pattern reads the versions, and the tag is still written as
/// the repository names it, with that tag's commit.
#[tokio::test(start_paused = true)]
async fn an_extract_pattern_never_changes_the_tag_whose_commit_is_written() {
    assert_eq!(
        tool(
            "source = \"github-tags\"\n    scheme = \"semver\"\n    extract = #\"^v(?<version>.+)$\"#",
            &[("v1.0.0", OLD_COMMIT), ("v1.1.0", NEXT_COMMIT)]
        )
        .await,
        [tool_line("v1.1.0", NEXT_COMMIT)]
    );
}
