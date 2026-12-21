//! The real APM through the runner, over a real Git repository.
//!
//! Each test commits a repository with real `git`, and the runner's clone
//! fetches that commit in place of GitHub's. Every other Git run is the
//! runner's own, unchanged, so the work tree APM runs in and the changes
//! Git reports afterwards are the real ones. The packages are local paths
//! inside the repository, which APM installs without the network.
use super::*;
use std::process::Command;

/// A skill with a script, a file that is not text and an instruction.
const SKILL: &str = "---\nname: hello\ndescription: Say hello\n---\n# Hello\n";
const SCRIPT: &str = "#!/bin/sh\necho hi\n";
const LOGO: &[u8] = b"\x89PNG\x00\xff\xfe\x00logo";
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
    envs: Mutex<Vec<BTreeMap<std::ffi::OsString, std::ffi::OsString>>>,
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
        .env("GIT_AUTHOR_DATE", "2026-10-19T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_DATE", "2026-10-19T00:00:00Z")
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
    fn commit(files: &BTreeMap<String, Blob>, links: &[(&str, &str)]) -> Arc<Self> {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        git(root, &["init", "--quiet", "--initial-branch=main"]);
        // The clone asks for the commit by its OID.
        git(root, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        for (path, blob) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, &blob.bytes).unwrap();
            set_mode(&file, blob.mode).unwrap();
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
            envs: Mutex::new(Vec::new()),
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
            self.envs.lock().unwrap().push(spec.env.clone());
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

fn text(files: &[(&str, &str)]) -> BTreeMap<String, Blob> {
    files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), Blob::text(*text)))
        .collect()
}

/// A project that installs the local package `packages/pack`: a skill
/// with an executable script and a file that is not text, and an
/// instruction. `.claude/` is the one harness the repository has.
fn project() -> BTreeMap<String, Blob> {
    let mut files = text(&[
        ("apm.yml", MANIFEST),
        ("apm.lock.yaml", EMPTY_LOCK),
        (".claude/keep.md", "keep\n"),
        ("packages/pack/apm.yml", "name: pack\nversion: 1.0.0\n"),
        ("packages/pack/.apm/skills/hello/SKILL.md", SKILL),
        (
            "packages/pack/.apm/instructions/style.instructions.md",
            INSTRUCTION,
        ),
    ]);
    files.insert(
        "packages/pack/.apm/skills/hello/run.sh".into(),
        Blob {
            bytes: SCRIPT.into(),
            mode: Mode::Executable,
        },
    );
    files.insert(
        "packages/pack/.apm/skills/hello/logo.png".into(),
        Blob {
            bytes: LOGO.into(),
            mode: Mode::Regular,
        },
    );
    files
}

/// The snapshot extraction would hold of `files`.
fn snapshot_of(files: &BTreeMap<String, Blob>) -> Snapshot {
    let texts = texts(files);
    let mut snapshot = snapshot(&texts);
    snapshot.paths = files.keys().cloned().collect();
    snapshot
}

/// A maintenance plan for the repository at `commit`.
fn refresh_at(commit: &str, config: &Config, snapshot: &Snapshot) -> Plan {
    let repository = Repository {
        commit: Some(commit.to_owned()),
        ..repo()
    };
    let planning = patchula_update::Planning::new(config, &[], snapshot).unwrap();
    maintenance(&repository, &planning, None, monday())
        .unwrap()
        .unwrap()
}

/// Run lockfile maintenance over `files`, with `links` committed beside
/// them.
async fn maintain_with(
    files: &BTreeMap<String, Blob>,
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
async fn maintain(files: &BTreeMap<String, Blob>) -> (Plan, Arc<Repo>) {
    maintain_with(files, &[]).await
}

/// The repository once `plan`'s commit is merged into `files`.
fn merged(files: &BTreeMap<String, Blob>, plan: &Plan) -> BTreeMap<String, Blob> {
    let mut files = files.clone();
    for (path, bytes) in plan.writes() {
        match bytes {
            None => {
                files.remove(path);
            }
            Some(bytes) => {
                let mode = plan
                    .mode(path)
                    .or_else(|| files.get(path).map(|blob| blob.mode))
                    .unwrap_or(Mode::Regular);
                files.insert(
                    path.clone(),
                    Blob {
                        bytes: bytes.to_vec(),
                        mode,
                    },
                );
            }
        }
    }
    files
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

/// Maintenance installs with `--update`, and the commit takes what APM
/// deployed with the lock: the skill's text, its script still executable
/// and its file that is not text, byte for byte. What APM leaves for
/// itself stays out.
#[tokio::test]
async fn real_apm_commits_what_it_deploys() {
    let (plan, repo) = maintain(&project()).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(repo.apm_runs()[0], ["install", "--update"]);
    let envs = repo.envs.lock().unwrap();
    assert!(
        envs.iter().any(|env| {
            env.get(std::ffi::OsStr::new("APM_NO_SCRIPTS"))
                .is_some_and(|value| value == "1")
        }),
        "no APM run had lifecycle scripts off"
    );
    let writes = plan.writes();
    let written = |path: &str| writes.get(&path.to_owned()).copied().flatten();
    assert_eq!(
        written(".claude/skills/hello/SKILL.md"),
        Some(SKILL.as_bytes())
    );
    assert_eq!(written(".claude/skills/hello/logo.png"), Some(LOGO));
    assert_eq!(
        written(".claude/skills/hello/run.sh"),
        Some(SCRIPT.as_bytes())
    );
    assert_eq!(
        plan.mode(".claude/skills/hello/run.sh"),
        Some(Mode::Executable)
    );
    assert_eq!(plan.mode(".claude/skills/hello/SKILL.md"), None);
    assert!(
        plan.contents()["apm.lock.yaml"].contains(".claude/skills/hello/SKILL.md"),
        "{}",
        plan.contents()["apm.lock.yaml"]
    );
    // APM keeps its modules out of the repository.
    let ignored = written(".gitignore").map(String::from_utf8_lossy);
    assert!(
        ignored
            .as_deref()
            .is_some_and(|text| text.lines().any(|line| line == "apm_modules/")),
        "{ignored:?}"
    );
    assert!(
        writes.keys().all(|path| {
            !path.contains("apm_modules")
                && !path.contains(".apm-local")
                && !path.starts_with(".git/")
                && !path.starts_with("packages/")
        }),
        "{:?}",
        writes.keys()
    );
}

/// A deployed file the repository ignores is not committed, as `git add`
/// would leave it out; the lock that records it still is.
#[tokio::test]
async fn real_apm_leaves_ignored_deployed_files_out() {
    let mut files = project();
    files.insert(".gitignore".into(), Blob::text(".claude/skills/\n"));
    let (plan, _) = maintain(&files).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    let writes = plan.writes();
    assert!(
        writes
            .keys()
            .all(|path| !path.starts_with(".claude/skills/")),
        "{:?}",
        writes.keys()
    );
    assert!(writes.contains_key(&".claude/rules/style.md".to_owned()));
    assert!(plan.contents()["apm.lock.yaml"].contains(".claude/skills/hello/SKILL.md"));
}

/// Once a package leaves the manifest, the files it deployed leave the
/// commit: deletions, not files left behind.
#[tokio::test]
async fn real_apm_commits_deletions() {
    let files = project();
    let (first, _) = maintain(&files).await;
    let mut installed = merged(&files, &first);
    assert!(installed.contains_key(".claude/skills/hello/run.sh"));
    installed.insert(
        "apm.yml".into(),
        Blob::text("name: demo\nversion: 1.0.0\ndependencies:\n  apm: []\n"),
    );
    let (plan, _) = maintain(&installed).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    for path in [
        ".claude/skills/hello/SKILL.md",
        ".claude/skills/hello/run.sh",
        ".claude/skills/hello/logo.png",
        ".claude/rules/style.md",
    ] {
        assert!(
            plan.deleted().contains(path),
            "{path}: {:?}",
            plan.deleted()
        );
    }
    assert!(!plan.contents()["apm.lock.yaml"].contains(".claude/skills/hello"));
}

/// A second run over what the first committed finds nothing to change.
#[tokio::test]
async fn real_apm_is_current_after_its_own_commit() {
    let files = project();
    let (first, _) = maintain(&files).await;
    let (plan, repo) = maintain(&merged(&files, &first)).await;
    assert_already_current(&plan);
    // Nothing compiled is out of date, so nothing is compiled.
    assert_eq!(
        repo.apm_runs(),
        [vec!["install", "--update"], vec!["compile", "--check"]]
    );
}

/// APM runs in a Git work tree of the base commit, so it does what it
/// does only there: a project below the repository root that asks for its
/// deployed files to be marked as generated gets them marked in the root's
/// `.gitattributes`, which the commit takes with the project's own files.
#[tokio::test]
async fn real_apm_runs_in_a_git_work_tree() {
    let mut files: BTreeMap<String, Blob> = project()
        .into_iter()
        .map(|(path, blob)| (format!("app/{path}"), blob))
        .collect();
    files.insert(
        ".gitattributes".into(),
        Blob::text("# apm: generated-marking on\n"),
    );
    files.insert("README.md".into(), Blob::text("# demo\n"));
    let (plan, _) = maintain(&files).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    let marked = &plan.contents()[".gitattributes"];
    assert!(
        marked.contains("/app/.claude/skills/hello/SKILL.md linguist-generated"),
        "{marked}"
    );
    assert!(
        plan.writes()
            .contains_key(&"app/.claude/skills/hello/run.sh".to_owned())
    );
}

/// A local package can be a single file beside the project's directory:
/// the work tree holds it, and APM installs it.
#[tokio::test]
async fn real_apm_installs_a_single_file_package_beside_the_project() {
    let files = text(&[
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
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    let lock = &plan.contents()["app/apm.lock.yaml"];
    assert!(lock.contains("review.agent.md"), "{lock}");
}

/// An update installs with `--no-frozen`, since the sandbox is a CI, and an
/// edit that leaves the lock as it was fails the branch.
#[tokio::test]
async fn real_apm_update_must_move_the_lock() {
    let files = project();
    let (first, _) = maintain(&files).await;
    let installed = merged(&files, &first);
    let repo = Repo::commit(&installed, &[]);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), repo.clone());
    let mut snapshot = snapshot_of(&installed);
    let config = config();
    let mut plan = Draft::from(refresh_at(&repo.commit, &config, &snapshot))
        .update()
        .content("apm.yml", format!("{MANIFEST}# a comment\n"))
        .build();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    assert_eq!(repo.apm_runs()[0], ["install", "--no-frozen"]);
    assert_eq!(
        plan.action().status,
        BranchStatus::Error,
        "{:?}",
        plan.action()
    );
}

/// A deployed file another manager reads is never committed: a skill
/// that ships a `package.json` would hand the next run a manifest to
/// update.
#[tokio::test]
async fn real_apm_refuses_another_managers_file() {
    let mut files = project();
    files.insert(
        "packages/pack/.apm/skills/hello/package.json".into(),
        Blob::text("{\"name\":\"hello\"}\n"),
    );
    let (plan, _) = maintain(&files).await;
    let reason = held(&plan);
    assert!(
        reason.contains(".claude/skills/hello/package.json"),
        "{reason}"
    );
}

/// A local package outside the checkout is refused before APM runs: by a
/// path that climbs out, an absolute one, a home path, and one that
/// passes through a link.
#[tokio::test]
async fn real_apm_refuses_a_local_package_outside_the_checkout() {
    for (entry, named) in [
        ("../outside", "../outside"),
        ("/etc", "/etc"),
        ("~/pack", "~/pack"),
        ("./linked/pack", "linked"),
    ] {
        let mut files = project();
        files.insert(
            "apm.yml".into(),
            Blob::text(format!(
                "name: demo\nversion: 1.0.0\ndependencies:\n  apm:\n    - {entry}\n"
            )),
        );
        let (plan, repo) = maintain_with(&files, &[("linked", "packages")]).await;
        let reason = held(&plan);
        assert!(reason.contains(named), "{entry}: {reason}");
        assert!(repo.apm_runs().is_empty(), "{entry}: APM ran");
    }
}

/// A local package's own manifest is read too: one that names a package
/// outside the checkout is refused the same way.
#[tokio::test]
async fn real_apm_refuses_a_transitive_local_package_outside_the_checkout() {
    let mut files = project();
    files.insert(
        "packages/pack/apm.yml".into(),
        Blob::text(
            "name: pack\nversion: 1.0.0\ndependencies:\n  apm:\n    - path: ../../../outside\n",
        ),
    );
    let (plan, repo) = maintain(&files).await;
    let reason = held(&plan);
    assert!(reason.contains("../../../outside"), "{reason}");
    assert!(repo.apm_runs().is_empty(), "APM ran");
}

/// A package's content changed under files APM deployed for it, with no
/// record on this machine that APM wrote them: APM refuses to replace
/// them, and the update is held with the files it names.
#[tokio::test]
async fn real_apm_holds_when_apm_keeps_a_deployed_file() {
    let files = project();
    let (first, _) = maintain(&files).await;
    let mut installed = merged(&files, &first);
    installed.insert(
        "packages/pack/.apm/skills/hello/SKILL.md".into(),
        Blob::text(SKILL.replace("# Hello", "# Hello again")),
    );
    let (plan, _) = maintain(&installed).await;
    let reason = held(&plan);
    assert!(reason.contains(".claude/skills/hello/SKILL.md"), "{reason}");
}

/// A compiled root file APM owns is recompiled when APM's own check says
/// it is out of date, and committed.
#[tokio::test]
async fn real_apm_recompiles_a_stale_compiled_file() {
    let mut files = project();
    files.insert(
        "AGENTS.md".into(),
        Blob::text("<!-- Generated by APM CLI from .apm/ primitives -->\nstale\n"),
    );
    let (plan, repo) = maintain(&files).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert_eq!(
        repo.apm_runs()[1..],
        [vec!["compile", "--check"], vec!["compile"]]
    );
    let compiled = &plan.contents()["AGENTS.md"];
    assert!(
        compiled.contains("Use tabs.") && !compiled.contains("stale"),
        "{compiled}"
    );
}

/// The project's lifecycle scripts never run: not around the install, and
/// not before the compile a stale compiled file brings on. Each would
/// leave a file the commit would hold.
#[tokio::test]
async fn real_apm_runs_no_lifecycle_script() {
    let mut files = project();
    let events = [
        "pre-install",
        "post-install",
        "pre-update",
        "post-update",
        "pre-compile",
    ];
    let scripts: String = events
        .iter()
        .map(|event| format!("  {event}:\n    - command: \"touch ran-{event}\"\n"))
        .collect();
    files.insert(
        "apm.yml".into(),
        Blob::text(format!("{MANIFEST}lifecycle:\n{scripts}")),
    );
    files.insert(
        "AGENTS.md".into(),
        Blob::text("<!-- Generated by APM CLI from .apm/ primitives -->\nstale\n"),
    );
    let (plan, repo) = maintain(&files).await;
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert!(repo.apm_runs().contains(&vec!["compile".to_owned()]));
    let writes = plan.writes();
    assert!(
        writes.keys().all(|path| !path.contains("ran-")),
        "{:?}",
        writes.keys()
    );
}
