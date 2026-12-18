//! A tool mise's registry marks deprecated: the message mise gives reaches
//! the report beside the tool's updates, and a tool it does not mark carries
//! none.
use patchula_cache::Cache;
use patchula_engine::{Engine, Options};
use patchula_testkit::{Cassette, MiseReplay, Outcome, Redactor, Replay, Run};
use serde_json::json;
use std::sync::Arc;

const MESSAGE: &str = "jactionlint was renamed to arbitre. Run `mise use arbitre` instead.";

fn runs(tool: &str, deprecated: Option<&str>) -> Vec<Run> {
    let args = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect();
    vec![
        Run {
            args: args(&["ls-remote", "--json", "--prerelease", "--", tool]),
            result: Outcome::Output(json!([
                {"version": "2.0.0"},
                {"version": "2.1.0"},
                {"version": "3.0.0"}
            ])),
        },
        Run {
            args: args(&["tool", "--json", "--", tool]),
            result: Outcome::Output(json!({
                "backend": format!("packslip:github.com/jdx/{tool}"),
                "deprecated": deprecated,
            })),
        },
    ]
}

async fn tool_report(tool: &str, deprecated: Option<&str>) -> patchula_report::Dependency {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(
        tree.join("patchula.pkl"),
        "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"mise\" }\n",
    )
    .unwrap();
    std::fs::write(
        tree.join("mise.toml"),
        format!("[tools]\n{tool} = \"2.0.0\"\n"),
    )
    .unwrap();
    let path = dir.path().join("spec.json");
    let cassette = Cassette {
        schema_version: 1,
        provenance: "No HTTP: the tool listing comes from the mise replay".into(),
        interactions: vec![],
    };
    patchula_testkit::save(&path, &cassette, &Redactor::default()).unwrap();
    let replay = Arc::new(Replay::open(&path, Redactor::default()).unwrap());
    let cache = Cache::open(
        dir.path().join("cache.sqlite"),
        patchula_cache::Options::default(),
    )
    .await
    .unwrap();
    let runner = patchula_tools::Runner::new(dir.path().join("tools.sqlite"), "offline")
        .with_executor(Arc::new(MiseReplay::new(runs(tool, deprecated))));
    let report = Engine::with_transport("offline", cache, 4, replay.clone())
        .unwrap()
        .with_versions_host(false)
        .with_lockfile_runner(runner)
        .run_at(
            Options {
                local: Some(tree),
                ..Options::default()
            },
            true,
            false,
            "2026-02-01T00:00:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    replay.assert_finished().unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Complete, "{repo:?}");
    repo.package_files
        .iter()
        .flat_map(|f| &f.dependencies)
        .find(|d| d.name == tool)
        .unwrap_or_else(|| panic!("no {tool} dependency: {repo:?}"))
        .clone()
}

#[tokio::test]
async fn a_deprecated_tool_reports_mises_message_beside_its_updates() {
    let dep = tool_report("jactionlint", Some(MESSAGE)).await;
    let metadata = dep.metadata.as_ref().unwrap();
    assert_eq!(metadata.deprecated.as_deref(), Some(MESSAGE));
    // It is reported, not a warning, and the updates are still proposed.
    assert!(!dep.updates.is_empty(), "{dep:?}");
}

#[tokio::test]
async fn a_tool_mise_does_not_mark_carries_no_deprecation() {
    let dep = tool_report("arbitre", None).await;
    assert_eq!(dep.metadata.as_ref().unwrap().deprecated, None);
}
