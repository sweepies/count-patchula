//! Repository rules from AGENTS.md that a test can check.
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Every file under `dir`, skipping directories named in `skip`.
fn files_under(dir: &Path, skip: &[&str]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if !skip.iter().any(|name| entry.file_name() == *name) {
                    pending.push(path);
                }
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn relative(path: &Path) -> String {
    path.strip_prefix(repo_root())
        .unwrap()
        .display()
        .to_string()
}

/// The version lives only in the workspace's `Cargo.toml`.
#[test]
fn workspace_crates_inherit_the_workspace_version() {
    let manifests: Vec<PathBuf> = std::fs::read_dir(repo_root().join("crates"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("Cargo.toml"))
        .filter(|manifest| manifest.is_file())
        .collect();
    assert!(!manifests.is_empty());
    for manifest in manifests {
        let text = std::fs::read_to_string(&manifest).unwrap();
        let doc: toml_edit::DocumentMut = text
            .parse()
            .unwrap_or_else(|e| panic!("{}: {e}", relative(&manifest)));
        // `version.workspace = true`, however it is written.
        let inherited = doc
            .get("package")
            .and_then(|package| package.get("version"))
            .and_then(|version| version.get("workspace"))
            .and_then(|workspace| workspace.as_bool())
            == Some(true);
        assert!(
            inherited,
            "{}: take the version from the workspace",
            relative(&manifest)
        );
    }
}

/// Hard cutovers leave no deprecated paths behind in the workspace's own code.
#[test]
fn no_deprecated_attributes_in_workspace_sources() {
    let sources = std::fs::read_dir(repo_root().join("crates"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("src"))
        .filter(|src| src.is_dir());
    for file in sources
        .flat_map(|src| files_under(&src, &[]))
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
    {
        let text = std::fs::read_to_string(&file).unwrap();
        for (index, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap();
            assert!(
                !code.contains("#[deprecated"),
                "{}:{}: remove the deprecated path instead",
                relative(&file),
                index + 1
            );
        }
    }
}

/// File tasks are nu with a description, except the sh wrappers that run on
/// every C compile.
#[test]
fn mise_file_tasks_are_nu_with_a_description() {
    let root = repo_root();
    let tasks = files_under(&root.join("mise-tasks"), &[]);
    assert!(!tasks.is_empty());
    for task in tasks {
        let name = relative(&task);
        if matches!(name.as_str(), "mise-tasks/cc" | "mise-tasks/ar")
            || task.extension().is_some_and(|ext| ext == "tsv")
        {
            continue;
        }
        let text = std::fs::read_to_string(&task).unwrap();
        assert_eq!(
            text.lines().next(),
            Some("#!/usr/bin/env nu"),
            "{name}: file tasks are nu"
        );
        assert!(
            text.lines()
                .any(|line| line.starts_with("#MISE description=")),
            "{name}: give the task a `#MISE description=` header"
        );
    }
}

/// JavaScript packages go through aube: no other package manager's lockfile
/// or commands.
#[test]
fn javascript_packages_go_through_aube() {
    let root = repo_root();
    const OTHER_LOCKFILES: &[&str] = &[
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lock",
        "bun.lockb",
    ];
    // The corpus and fixtures hold other projects' files as test data.
    let skip = [
        ".git",
        "target",
        "node_modules",
        "dist",
        ".astro",
        "fixtures",
        "tests",
        "generated",
    ];
    for file in files_under(&root, &skip) {
        let name = file.file_name().unwrap().to_string_lossy();
        assert!(
            !OTHER_LOCKFILES.contains(&name.as_ref()),
            "{}: JavaScript packages go through aube",
            relative(&file)
        );
    }

    let mut scripts = vec![root.join("tasks.toml"), root.join("mise.toml")];
    scripts.extend(files_under(&root.join(".github/workflows"), &[]));
    scripts.extend(files_under(&root.join("mise-tasks"), &[]));
    for file in scripts {
        let text = std::fs::read_to_string(&file).unwrap();
        for (index, line) in text.lines().enumerate() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            // Words as a shell or nu would see them: quotes, nu's `^` and
            // separators are not part of a command's name.
            let words: Vec<&str> = line
                .split(|c: char| c.is_whitespace() || "\"'`;&|()=,[]{}".contains(c))
                .map(|word| word.trim_start_matches('^'))
                .filter(|word| !word.is_empty())
                .collect();
            let other = words.windows(2).find(|pair| {
                matches!(pair[0], "npm" | "pnpm" | "yarn" | "bun")
                    && matches!(
                        pair[1],
                        "ci" | "i"
                            | "install"
                            | "add"
                            | "run"
                            | "exec"
                            | "x"
                            | "dlx"
                            | "test"
                            | "publish"
                    )
            });
            let npx = words
                .iter()
                .any(|word| matches!(*word, "npx" | "pnpx" | "bunx"));
            assert!(
                other.is_none() && !npx,
                "{}:{}: use aube",
                relative(&file),
                index + 1
            );
        }
    }
}

/// Workflow steps run a mise task or a single command, never a shell script.
#[test]
fn workflows_run_no_multi_line_shell() {
    let root = repo_root();
    for workflow in files_under(&root.join(".github/workflows"), &[])
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == "yml" || ext == "yaml")
        })
    {
        let text = std::fs::read_to_string(&workflow).unwrap();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim_start().trim_start_matches("- ");
            let literal = line
                .strip_prefix("run:")
                .is_some_and(|value| value.trim_start().starts_with('|'));
            assert!(
                !literal,
                "{}:{}: move the script into a nu mise task",
                relative(&workflow),
                index + 1
            );
        }
    }
}

/// Every image the bot's bodies embed from the repository's `assets/`
/// exists there, so a rename or a removal cannot leave PRs and dashboards
/// showing a broken image once a release tags the tree.
#[test]
fn embedded_assets_exist() {
    let root = repo_root();
    let sources = std::fs::read_dir(root.join("crates"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("src"))
        .filter(|src| src.is_dir());
    let mut seen = 0;
    for file in sources
        .flat_map(|src| files_under(&src, &[]))
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
    {
        let text = std::fs::read_to_string(&file).unwrap();
        for (index, line) in text.lines().enumerate() {
            for (at, _) in line.match_indices("/assets/") {
                let asset: String = line[at + "/assets/".len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || "._-/".contains(*c))
                    .collect();
                // A prefix such as `"/v<version>/assets/"` names no file.
                if asset.is_empty() || asset.ends_with('/') {
                    continue;
                }
                seen += 1;
                assert!(
                    root.join("assets").join(&asset).is_file(),
                    "{}:{}: assets/{asset} does not exist",
                    relative(&file),
                    index + 1
                );
            }
        }
    }
    assert!(seen > 0, "no embedded asset found; the scan is broken");
}
