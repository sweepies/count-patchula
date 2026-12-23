//! The real APM through the runner, over a real Git repository.
//!
//! Each test commits a repository with real `git`, and the runner's clone
//! fetches that commit in place of GitHub's, so the tree APM runs in and
//! what Git ignores are the real ones. The packages are local paths inside
//! the repository, which APM installs without the network.
use super::*;
use std::process::Command;

const SKILL: &str = "---\nname: hello\ndescription: Say hello\n---\n# Hello\n";
const INSTRUCTION: &str = "---\napplyTo: \"**\"\ndescription: style\n---\nUse tabs.\n";
const MANIFEST: &str = "name: demo\nversion: 1.0.0\ndependencies:\n  apm:\n    - ./packages/pack\n";
/// A lock from before any install, which maintenance refreshes.
const EMPTY_LOCK: &str = "lockfile_version: '1'\n";

/// A repository committed with real `git`, which the runner's clone
/// fetches as `demo/app`.
struct Repo {
    source: tempfile::TempDir,
    commit: String,
    calls: Mutex<Vec<Vec<String>>>,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

impl Repo {
    /// Commit `files`, and `links` as symbolic links to their targets.
    fn commit(files: &BTreeMap<String, String>, links: &[(&str, &str)]) -> Arc<Self> {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        git(root, &["init", "--quiet", "--initial-branch=main"]);
        // The clone asks for the commit by its OID.
        git(root, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        for (path, text) in files {
            write(root, path, text).unwrap();
        }
        for (path, target) in links {
            let link = root.join(path);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        // The fixture's own ignore rules must not keep a file out.
        git(root, &["add", "--all", "--force"]);
        git(root, &["commit", "--quiet", "--message", "fixture"]);
        Arc::new(Self {
            commit: git(root, &["rev-parse", "HEAD"]),
            source,
            calls: Mutex::new(Vec::new()),
        })
    }
    /// The APM runs, as their arguments after `apm`.
    fn apm_runs(&self) -> Vec<Vec<String>> {
        recorded(&self.calls.lock().unwrap())
            .into_iter()
            .filter(|(_, args)| args.first().is_some_and(|arg| arg == "apm"))
            .map(|(_, args)| args[1..].to_vec())
            .collect()
    }
}

impl Executor for Repo {
    fn run(
        &self,
        mut spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            // The tools come from the developer's store, which tests never
            // modify.
            if store_command(&spec.args).is_some() {
                return Ok(Vec::new());
            }
            self.calls.lock().unwrap().push(command_line(&spec));
            if is_git(&spec) {
                assert_git_guards(&spec);
                // The one change to the runner's Git: the fetch reads the
                // fixture's repository, over the one transport that
                // reaches it.
                let fetch = spec.args.iter().any(|arg| arg == "fetch");
                if fetch && let Some(remote) = spec.args.iter_mut().find(|arg| *arg == "origin") {
                    *remote = format!("file://{}", self.source.path().display());
                    spec.env.insert("GIT_ALLOW_PROTOCOL".into(), "file".into());
                }
                return SystemExecutor.run(spec).await;
            }
            spec.env
                .insert("MISE_DATA_DIR".into(), mise_store().into_os_string());
            for key in ["MISE_AUTO_INSTALL", "MISE_EXEC_AUTO_INSTALL"] {
                spec.env.insert(key.into(), "false".into());
            }
            SystemExecutor.run(spec).await
        })
    }
}

fn files(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

/// A project that installs the local package `packages/pack`, a skill and
/// an instruction. `.claude/` is the one harness the repository has.
fn project() -> BTreeMap<String, String> {
    files(&[
        ("apm.yml", MANIFEST),
        ("apm.lock.yaml", EMPTY_LOCK),
        (".claude/keep.md", "keep\n"),
        ("packages/pack/apm.yml", "name: pack\nversion: 1.0.0\n"),
        ("packages/pack/.apm/skills/hello/SKILL.md", SKILL),
        (
            "packages/pack/.apm/instructions/style.instructions.md",
            INSTRUCTION,
        ),
    ])
}

/// The snapshot extraction would hold of `files`.
fn snapshot_of(files: &BTreeMap<String, String>) -> Snapshot {
    let mut snapshot = snapshot(files);
    snapshot.paths = files.keys().cloned().collect();
    snapshot
}

/// A maintenance plan for the repository at `commit`.
fn refresh_at(commit: &str, config: &Config, snapshot: &Snapshot) -> Plan {
    let repository = Repository {
        commit: Some(commit.to_owned()),
        ..repo()
    };
    let config = refreshing(config);
    let planning = patchula_update::Planning::new(&config, &[], snapshot).unwrap();
    maintenance(
        &repository,
        &planning,
        None,
        monday(),
        None,
        &Default::default(),
    )
    .unwrap()
    .unwrap()
}

/// Run lockfile maintenance over `files`, with `links` committed beside
/// them.
async fn maintain_with(
    files: &BTreeMap<String, String>,
    links: &[(&str, &str)],
) -> (Plan, Arc<Repo>) {
    let repo = Repo::commit(files, links);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), repo.clone());
    let mut snapshot = snapshot_of(files);
    let config = config();
    let mut plan = refresh_at(&repo.commit, &config, &snapshot);
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    (plan, repo)
}
async fn maintain(files: &BTreeMap<String, String>) -> (Plan, Arc<Repo>) {
    maintain_with(files, &[]).await
}

/// The repository once `plan`'s commit is merged into `files`.
fn merged(files: &BTreeMap<String, String>, plan: &Plan) -> BTreeMap<String, String> {
    let mut files = files.clone();
    for path in plan.deleted() {
        files.remove(path);
    }
    files.extend(plan.contents().clone());
    files
}

fn planned(plan: &Plan) {
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
}

fn held(plan: &Plan) -> String {
    assert_eq!(
        plan.action().status,
        BranchStatus::Skipped,
        "{:?}",
        plan.action()
    );
    plan.action().reason.clone().unwrap_or_default()
}

/// Maintenance installs with `--update` and lifecycle scripts off, and
/// commits what APM deployed with the lock. What APM keeps for itself
/// stays out.
#[tokio::test]
async fn real_apm_commits_what_it_deploys() {
    let (plan, repo) = maintain(&project()).await;
    planned(&plan);
    assert_eq!(repo.apm_runs()[0], ["install", "--update"]);
    let contents = plan.contents();
    assert_eq!(
        contents
            .get(".claude/skills/hello/SKILL.md")
            .map(String::as_str),
        Some(SKILL)
    );
    assert!(
        contents["apm.lock.yaml"].contains(".claude/skills/hello/SKILL.md"),
        "{}",
        contents["apm.lock.yaml"]
    );
    assert!(
        contents
            .keys()
            .all(|path| !path.contains("apm_modules") && !path.starts_with("packages/")),
        "{:?}",
        contents.keys()
    );
}

/// A deployed file the repository ignores is not committed, as `git add`
/// would leave it out; the lock that records it still is.
#[tokio::test]
async fn real_apm_leaves_ignored_deployed_files_out() {
    let mut files = project();
    files.insert(".gitignore".into(), ".claude/skills/\n".into());
    let (plan, _) = maintain(&files).await;
    planned(&plan);
    let contents = plan.contents();
    assert!(
        contents
            .keys()
            .all(|path| !path.starts_with(".claude/skills/")),
        "{:?}",
        contents.keys()
    );
    assert!(contents["apm.lock.yaml"].contains(".claude/skills/hello/SKILL.md"));
}

/// Once a package leaves the manifest, the files it deployed leave the
/// commit, and a second run over what the first committed finds nothing
/// to change.
#[tokio::test]
async fn real_apm_commits_deletions_and_settles() {
    let files = project();
    let (first, _) = maintain(&files).await;
    let installed = merged(&files, &first);
    let (again, _) = maintain(&installed).await;
    assert_already_current(&again);
    let mut dropped = installed;
    dropped.insert(
        "apm.yml".into(),
        "name: demo\nversion: 1.0.0\ndependencies:\n  apm: []\n".into(),
    );
    let (plan, _) = maintain(&dropped).await;
    planned(&plan);
    assert!(
        plan.deleted().contains(".claude/skills/hello/SKILL.md"),
        "{:?}",
        plan.deleted()
    );
}

/// A project below the repository root deploys into its own directory,
/// and a single-file package beside it is installed from the repository.
#[tokio::test]
async fn real_apm_installs_a_project_below_the_root() {
    let files = files(&[
        (
            "app/apm.yml",
            "name: demo\nversion: 1.0.0\ndependencies:\n  apm:\n    - ../shared/review.agent.md\n",
        ),
        ("app/apm.lock.yaml", EMPTY_LOCK),
        ("app/.claude/keep.md", "keep\n"),
        (
            "shared/review.agent.md",
            "---\ndescription: Review code\n---\nReview carefully.\n",
        ),
    ]);
    let (plan, _) = maintain(&files).await;
    planned(&plan);
    let lock = &plan.contents()["app/apm.lock.yaml"];
    assert!(lock.contains("review.agent.md"), "{lock}");
    assert!(
        plan.contents().keys().all(|path| path.starts_with("app/")),
        "{:?}",
        plan.contents().keys()
    );
}

/// A local package outside the repository is never read: a path that
/// climbs out, an absolute one, a home path, and one through a link.
#[tokio::test]
async fn real_apm_refuses_a_local_package_outside_the_checkout() {
    for (entry, named) in [
        ("../outside", "../outside"),
        ("/etc", "/etc"),
        ("~/pack", "~/pack"),
        ("./linked/pack", "./linked/pack"),
    ] {
        let mut files = project();
        files.insert(
            "apm.yml".into(),
            format!("name: demo\nversion: 1.0.0\ndependencies:\n  apm:\n    - {entry}\n"),
        );
        let (plan, repo) = maintain_with(&files, &[("linked", "packages")]).await;
        let reason = held(&plan);
        assert!(reason.contains(named), "{entry}: {reason}");
        assert!(repo.apm_runs().is_empty(), "{entry}: APM ran");
    }
}

/// A file another manager reads is never APM's to change.
#[tokio::test]
async fn real_apm_refuses_another_managers_file() {
    let mut files = project();
    files.insert(
        "packages/pack/.apm/skills/hello/package.json".into(),
        "{\"name\": \"hello\"}\n".into(),
    );
    let (plan, _) = maintain(&files).await;
    let reason = held(&plan);
    assert!(reason.contains("package.json"), "{reason}");
}

/// Where APM compiled AGENTS.md, an install that changes what it is built
/// from holds: apm install leaves it stale.
#[tokio::test]
async fn real_apm_holds_where_apm_compiles() {
    let mut files = project();
    files.insert(
        "AGENTS.md".into(),
        "# Rules\n<!-- Generated by APM CLI from .apm/ primitives -->\nold\n".into(),
    );
    let (plan, _) = maintain(&files).await;
    let reason = held(&plan);
    assert!(reason.contains("AGENTS.md"), "{reason}");
}
