//! A vulnerable package only `package-lock.json` records moves through the
//! real pinned npm, whatever engine keeps the lock otherwise: exactly to
//! its fix, only where every package that depends on it allows the fix,
//! and never with the run's temporary override left in the manifest.
use super::real_node_sources::NodeRegistry;
use super::*;

/// The registry: `leaf-pkg` at three releases, and two packages that
/// depend on it, one by a caret range and one by an exact version.
fn registry() -> (Arc<NodeRegistry>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let registry = NodeRegistry::start(temp.path().join("git"));
    for version in ["1.0.0", "1.0.1", "1.0.2"] {
        registry.publish(
            "leaf-pkg",
            serde_json::json!({"name": "leaf-pkg", "version": version}),
        );
    }
    for (name, range) in [("mid-caret", "^1.0.0"), ("mid-exact", "1.0.0")] {
        registry.publish(
            name,
            serde_json::json!({
                "name": name,
                "version": "1.0.0",
                "dependencies": {"leaf-pkg": range},
            }),
        );
    }
    (registry, temp)
}

/// A v3 `package-lock.json` for a project depending on `parent`, which
/// npm locked with `leaf-pkg` at 1.0.0.
fn seed(registry: &NodeRegistry, parent: &str, range: &str) -> String {
    let entry = |name: &str, version: &str| {
        serde_json::json!({
            "version": version,
            "resolved": registry.tarball_url(name, version),
            "integrity": registry.integrity(name, version),
        })
    };
    let mut mid = entry(parent, "1.0.0");
    mid["dependencies"] = serde_json::json!({"leaf-pkg": range});
    serde_json::to_string_pretty(&serde_json::json!({
        "name": "fixture",
        "version": "1.0.0",
        "lockfileVersion": 3,
        "requires": true,
        "packages": {
            "": {"name": "fixture", "version": "1.0.0", "dependencies": {parent: "1.0.0"}},
            format!("node_modules/{parent}"): mid,
            "node_modules/leaf-pkg": entry("leaf-pkg", "1.0.0"),
        }
    }))
    .unwrap()
        + "\n"
}

/// What one move left: the plan's status and reason, and the files it
/// would publish.
struct Moved {
    status: BranchStatus,
    reason: String,
    contents: BTreeMap<String, String>,
    npm_ran: bool,
}

/// Plan the advisory fix moving `leaf-pkg` from 1.0.0 to 1.0.1 in a
/// project depending on `parent`, and run it through the runner with the
/// default engine (aube).
async fn move_leaf(parent: &str, range: &str) -> Moved {
    move_leaf_beside(parent, range, false).await
}

/// [`move_leaf`], with a Yarn Berry `yarn.lock` committed beside
/// `package-lock.json` when `yarn` is set.
async fn move_leaf_beside(parent: &str, range: &str, yarn: bool) -> Moved {
    let (registry, _temp) = registry();
    let mut manifest = serde_json::json!({
        "name": "fixture",
        "version": "1.0.0",
        "dependencies": {parent: "1.0.0"},
    });
    if yarn {
        manifest["packageManager"] = format!("yarn@{}", default_version("yarn")).into();
    }
    let mut files = BTreeMap::from([
        (
            ".npmrc".to_string(),
            format!("registry={}/\n", registry.base()),
        ),
        (
            "package.json".to_string(),
            serde_json::to_string_pretty(&manifest).unwrap() + "\n",
        ),
        (
            "package-lock.json".to_string(),
            seed(&registry, parent, range),
        ),
    ]);
    if yarn {
        files.insert(
            ".yarnrc.yml".to_string(),
            format!(
                "nodeLinker: node-modules\nnpmRegistryServer: \"{}\"\nunsafeHttpWhitelist:\n  - 127.0.0.1\n",
                registry.base()
            ),
        );
        files.insert("yarn.lock".to_string(), BERRY_LOCK.to_string());
    }
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let dependencies: Vec<_> = extraction
        .locked
        .iter()
        .filter(|locked| locked.package == "leaf-pkg")
        .map(|locked| locked.dependency())
        .collect();
    assert_eq!(dependencies.len(), 1, "{:?}", extraction.locked);
    let dep = &dependencies[0];
    assert!(dep.proposing().lock.transitive_movable);
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": "package-lock.json",
        "dependencies": [{
            "manager": "npm", "name": "leaf-pkg", "package": "leaf-pkg",
            "registry": dep.registry.as_ref().map(|r| r.recorded().to_owned()),
            "current": {"value": "1.0.0", "version": "1.0.0", "digest": null},
            "updates": [{"newValue": null, "newVersion": "1.0.1", "newDigest": null,
                "updateType": "patch", "group": null, "fixes": ["GHSA-leaf"]}],
            "metadata": {"source": "npm", "kinds": ["transitive"], "locations": [],
                "via": [parent],
                "advisories": [{"id": "GHSA-leaf", "url": "https://osv.dev/vulnerability/GHSA-leaf"}]}
        }]
    }]))
    .unwrap();
    let mut snapshot = snapshot(&files);
    let mut plans = patchula_update::plan(
        &repository,
        &patchula_update::Planning::new(
            &config,
            &dependencies.iter().collect::<Vec<_>>(),
            &snapshot,
        )
        .unwrap(),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert_eq!(plans.len(), 1);
    let plan = &mut plans[0];
    assert_eq!(plan.changes()[0].via, [parent]);
    let mut executor = fixture(files.clone(), false, true);
    Arc::get_mut(&mut executor).unwrap().node_registry = Some(registry.clone());
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    prepare_one(&runner, plan, &mut snapshot, &config).await;
    let calls = executor.calls.lock().unwrap();
    let commands = recorded(&calls);
    Moved {
        status: plan.action().status,
        reason: plan.action().reason.clone().unwrap_or_default(),
        contents: plan.contents().clone(),
        npm_ran: commands
            .iter()
            .any(|(_, command)| command.first().map(String::as_str) == Some("npm")),
    }
}

#[tokio::test]
async fn real_npm_moves_a_lockfile_only_package_exactly_to_its_fix() {
    let moved = move_leaf("mid-caret", "^1.0.0").await;
    assert_eq!(moved.status, BranchStatus::Planned, "{}", moved.reason);
    assert!(moved.npm_ran, "npm moves the package under the aube engine");
    // The fix, not the newest release the range allows, and no override
    // left behind.
    assert!(!moved.contents.contains_key("package.json"));
    let lock = &moved.contents["package-lock.json"];
    assert_eq!(
        node::npm_locked_versions(lock, "leaf-pkg"),
        BTreeSet::from(["1.0.1".to_owned()]),
        "{lock}"
    );
    assert!(!lock.contains("\"overrides\""), "{lock}");
}

#[tokio::test]
async fn real_npm_holds_a_fix_a_dependent_does_not_allow() {
    let moved = move_leaf("mid-exact", "1.0.0").await;
    assert_eq!(moved.status, BranchStatus::Skipped, "{}", moved.reason);
    assert!(
        moved.reason.contains("has to move first"),
        "{}",
        moved.reason
    );
    assert!(moved.contents.is_empty(), "{:?}", moved.contents.keys());
}

/// A Yarn lock beside `package-lock.json` regenerates as it would without
/// the move, and neither tool undoes the other's lock.
#[tokio::test]
async fn real_npm_moves_beside_a_yarn_lock() {
    let moved = move_leaf_beside("mid-caret", "^1.0.0", true).await;
    assert_eq!(moved.status, BranchStatus::Planned, "{}", moved.reason);
    assert!(!moved.contents.contains_key("package.json"));
    let lock = &moved.contents["package-lock.json"];
    assert_eq!(
        node::npm_locked_versions(lock, "leaf-pkg"),
        BTreeSet::from(["1.0.1".to_owned()]),
        "{lock}"
    );
    assert!(!lock.contains("\"overrides\""), "{lock}");
    let yarn = &moved.contents["yarn.lock"];
    assert_eq!(node::family(yarn), Some(node::Family::Berry), "{yarn}");
    assert!(yarn.contains("mid-caret@npm:1.0.0"), "{yarn}");
}
