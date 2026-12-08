use super::*;
use patchula_http::{Exchange, Transport};
use patchula_process::{CommandSpec, Failure};
use patchula_report::{BranchAction, BranchStatus, FileAction, Repository, Update};
use patchula_update::maintenance::{
    MaintenanceSuccess, maintenance, record_refresh, refresh_scope,
};
use patchula_update::testing::Draft;
use patchula_update::{Hold, Plan, Snapshot, blob_sha};
use std::{future::Future, pin::Pin, sync::Mutex};

/// One plan through the batch entry point, as the engine calls it.
async fn prepare_one(runner: &Runner, plan: &mut Plan, snapshot: &mut Snapshot, config: &Config) {
    patchula_update::lock_all(runner, std::slice::from_mut(plan), snapshot, config, &|| {}).await;
}

/// `job()` over a snapshot's path set, as callers hold it.
fn job(
    dep: &patchula_manager::Dependency,
    update: &Update,
    snapshot: &Snapshot,
) -> Result<Option<Job>, String> {
    contract::job(dep, update, &snapshot.paths)
}

/// `validate_targets` for a plan's work, as callers held it; it reads no
/// snapshot verdicts.
fn validate_targets(
    plan: &Plan,
    config: &Config,
    files: &BTreeMap<String, String>,
) -> Result<(), String> {
    let snapshot = Snapshot::default();
    let work = plan.lock_work(&snapshot).expect("planned lock work");
    super::validate_targets(&work, config, files)
}

mod flux_bundles;
mod real_actions_lock;
mod real_helm_registries;
mod real_mise_download_store;
mod real_mise_layouts;
mod real_mise_relock;
mod real_new_locks;
mod real_node_sources;
mod real_npm_moves;
mod real_pkl_project;
mod real_python_indexes;
mod real_sparse_registry;

/// A runner over `temp` whose every command goes to `executor`.
fn test_runner(temp: &Path, executor: Arc<dyn Executor>) -> Runner {
    Runner::new(temp.join("worktrees"), "offline-installation").with_executor(executor)
}

/// The developer's mise store, where the real tool tests take tools from:
/// `MISE_DATA_DIR`, else `mise` in `XDG_DATA_HOME` or `~/.local/share`, as
/// mise finds it.
fn mise_store() -> PathBuf {
    std::env::var_os("MISE_DATA_DIR").map_or_else(
        || {
            std::env::var_os("XDG_DATA_HOME")
                .map_or_else(
                    || PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/share"),
                    PathBuf::from,
                )
                .join("mise")
        },
        PathBuf::from,
    )
}

/// Write `files` to `dir`, which holds exactly them afterwards: a file an
/// earlier case wrote must not decide this one.
fn write_tree(dir: &Path, files: &BTreeMap<String, String>) {
    if dir.exists() {
        std::fs::remove_dir_all(dir).unwrap();
    }
    std::fs::create_dir_all(dir).unwrap();
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// Run a real tool to completion with its streams drained as it writes,
/// killing it and failing the test once it runs past `deadline`: a tool
/// that waits on something outside the test fails it rather than hangs it.
fn run_with_deadline(
    command: &mut std::process::Command,
    deadline: std::time::Duration,
) -> std::process::Output {
    use std::io::Read;
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "{command:?} ran past {deadline:?}\n{}\n{}",
                String::from_utf8_lossy(&stdout.join().unwrap()),
                String::from_utf8_lossy(&stderr.join().unwrap())
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    std::process::Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

/// What `defaults.toml` pins for a tool, which a repository without its own pin
/// gets. A defaults bump must not need a test edit, so expectations ask here.
fn default_version(tool: &str) -> String {
    super::default_version(tool).unwrap().to_owned()
}
fn default_spec(tool: &str) -> String {
    format!("{tool}@{}", default_version(tool))
}

struct Fixture {
    files: BTreeMap<String, String>,
    fail: bool,
    real: bool,
    leaf: Option<String>,
    calls: Mutex<Vec<Vec<String>>>,
    envs: Mutex<Vec<BTreeMap<std::ffi::OsString, std::ffi::OsString>>>,
    /// A manifest whose content is recorded at every tool call.
    watch: Option<String>,
    watched: Mutex<Vec<String>>,
    /// What a tool writes to its lockfile; a placeholder when `None`.
    lock: Option<String>,
    /// Git tree metadata overrides per path, such as `160000 commit`.
    modes: BTreeMap<String, String>,
    /// Whether checkout writes differ from what ls-tree advertises.
    tamper: bool,
    /// Other files a tool writes beside its lockfile.
    extra: Vec<String>,
    /// Files a tool deletes while it runs.
    removes: Vec<String>,
    /// A sparse registry the run's Cargo fetches as crates.io, served over
    /// TCP while every other host sits behind a dead proxy. `None` keeps
    /// the vendored directory source and `CARGO_NET_OFFLINE`.
    sparse: Option<Arc<real_sparse_registry::SparseRegistry>>,
    /// What a `gh-actions-lock` invocation gets: the cassette proxy a real
    /// run's GitHub requests tunnel through, and the scripted answers a
    /// faked one reports.
    actions: Option<ActionsFixture>,
    /// A loopback npm registry the run's Node tools fetch from, so they
    /// run online rather than offline; the run reaches it through the
    /// repository's `.npmrc` and `.yarnrc.yml`.
    node_registry: Option<Arc<real_node_sources::NodeRegistry>>,
    /// A `GIT_ALLOW_PROTOCOL` the test gives every real run in place of the
    /// runner's, to show what a tool does once Git can fetch.
    git_protocols: Option<&'static str>,
    /// A test CA every real run trusts as its only root, for a loopback
    /// TLS server.
    ca: Option<PathBuf>,
}
/// One scripted `gh-actions-lock` invocation: the streams and status the
/// run's shell captures, and what the run writes to the tree.
#[derive(Clone)]
struct ActionsRun {
    code: u8,
    stdout: String,
    stderr: String,
    /// The `.github/workflows/actions.lock` text the run writes; `None`
    /// leaves the file as the checkout left it.
    lock: Option<String>,
    /// Whether the run removes `actions.lock`, as the tool does when it
    /// prunes the lockfile empty.
    removes_lock: bool,
    /// Other tree writes, for a run that must be rejected.
    extra: Vec<(String, String)>,
}
struct ActionsFixture {
    /// The cassette proxy a real `gh-actions-lock` runs through; the
    /// request never leaves the loopback tunnel.
    proxy: Option<Arc<real_actions_lock::GitHubProxy>>,
    /// Answers per invocation, in order; the last repeats.
    runs: Mutex<std::collections::VecDeque<ActionsRun>>,
}
impl Executor for Fixture {
    fn run(
        &self,
        mut spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            // Real tools come from the developer's store, which tests never
            // modify; the runner's own store starts empty.
            if store_command(&spec.args) == Some("install") {
                return Ok(Vec::new());
            }
            self.calls.lock().unwrap().push(spec.args.clone());
            self.envs.lock().unwrap().push(spec.env.clone());
            if store_command(&spec.args) == Some("uninstall") {
                return Ok(Vec::new());
            }
            if spec.args.iter().any(|s| s == "git") {
                assert!(
                    spec.env
                        .contains_key(std::ffi::OsStr::new("GIT_CONFIG_VALUE_0"))
                );
                if let Some(i) = spec.args.iter().position(|s| s == "init") {
                    let path = Path::new(&spec.args[i + 2]);
                    std::fs::create_dir_all(path).unwrap();
                    std::fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
                }
                if spec.args.iter().any(|s| s == "ls-tree") {
                    return Ok(self
                        .files
                        .iter()
                        .map(|(p, c)| {
                            let metadata = self.modes.get(p).map_or("100644 blob", String::as_str);
                            format!("{metadata} {}\t{p}\0", blob_sha(c))
                        })
                        .collect::<String>()
                        .into_bytes());
                }
                // A blob by OID: a symlink's is its target path.
                if let Some(i) = spec.args.iter().position(|s| s == "cat-file") {
                    let oid = &spec.args[i + 2];
                    let (_, content) = self
                        .files
                        .iter()
                        .find(|(_, content)| blob_sha(content) == *oid)
                        .expect("a listed blob");
                    return Ok(content.clone().into_bytes());
                }
                if let Some(i) = spec.args.iter().position(|s| s == "checkout") {
                    let root = Path::new(
                        spec.args
                            .iter()
                            .find_map(|s| s.strip_prefix("--work-tree="))
                            .unwrap(),
                    );
                    for path in &spec.args[i + 3..] {
                        let content = if self.tamper {
                            format!("{}x", self.files[path])
                        } else {
                            self.files[path].clone()
                        };
                        write(root, path, &content).unwrap();
                    }
                }
                return Ok(Vec::new());
            }
            // The shell-wrapped tool run alone: `mise install` of the same
            // spec carries the name without the run's environment.
            let actions_call = spec.args.iter().any(|arg| arg == "/bin/sh");
            if actions_call {
                // The actions.lock run's environment is a whitelist: the
                // token only ever as GH_TOKEN, the host and repository the
                // tool answers for, the tree root, CI off and a PATH that
                // keeps `gh` and `git` unreachable.
                let env = |key: &str| {
                    spec.env
                        .get(std::ffi::OsStr::new(key))
                        .map(|value| value.to_string_lossy().into_owned())
                };
                assert_eq!(env("GH_HOST").as_deref(), Some("github.com"));
                assert_eq!(env("GH_REPO").as_deref(), Some("demo/app"));
                assert_eq!(env("CI").as_deref(), Some("false"));
                assert!(env("GH_TOKEN").is_some(), "no GH_TOKEN granted");
                let root = env("GH_ACTIONS_LOCK_REPO_ROOT").expect("no repo root env");
                assert!(Path::new(&root).join(".github/workflows").is_dir());
                for k in spec.env.keys() {
                    let key = k.to_string_lossy().to_ascii_lowercase();
                    assert!(
                        !key.contains("github") || key.starts_with("gh_actions_lock"),
                        "ambient GitHub environment {key}"
                    );
                }
            } else {
                for (k, v) in &spec.env {
                    let key = k.to_string_lossy().to_ascii_lowercase();
                    // nix gets the token through its per-host access tokens alone.
                    let v = if key == "nix_config" {
                        v.to_string_lossy()
                            .replace("access-tokens = github.com=offline-installation", "")
                            .into()
                    } else {
                        v.clone()
                    };
                    assert!(
                        ![
                            "token",
                            "secret",
                            "password",
                            "authorization",
                            "github",
                            "gh_",
                            "patchula"
                        ]
                        .iter()
                        .any(|part| key.contains(part)),
                        "unexpected env {key}"
                    );
                    assert!(!v.to_string_lossy().contains("offline-installation"));
                }
            }
            assert_eq!(spec.env[std::ffi::OsStr::new("MISE_NO_CONFIG")], "1");
            assert_eq!(spec.env[std::ffi::OsStr::new("MISE_NO_ENV")], "1");
            assert_eq!(spec.env[std::ffi::OsStr::new("MISE_NO_HOOKS")], "1");
            if let Some(path) = self
                .watch
                .as_ref()
                .filter(|_| invocation(&spec.args).is_some())
            {
                let tree = run_tree(&spec.cwd);
                self.watched
                    .lock()
                    .unwrap()
                    .push(std::fs::read_to_string(tree.join(path)).unwrap_or_default());
            }
            if self.real {
                let sparse_cargo = self.sparse.is_some() && spec.args.iter().any(|a| a == "cargo");
                let crates: Vec<_> = [
                    ("offline-registry-fixture", ["1.0.0", "2.0.0"]),
                    ("offline-patch-fixture", ["1.0.0", "1.0.1"]),
                ]
                .into_iter()
                .filter(|(name, _)| {
                    self.files
                        .get("Cargo.toml")
                        .is_some_and(|s| s.contains(name))
                })
                .flat_map(|(name, versions)| versions.map(|v| (name, v)))
                .collect();
                if sparse_cargo {
                    let cargo = spec
                        .args
                        .iter()
                        .find_map(|a| a.strip_prefix("CARGO_HOME="))
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            PathBuf::from(&spec.env[std::ffi::OsStr::new("CARGO_HOME")])
                        });
                    self.sparse.as_ref().unwrap().write_cargo_home(&cargo);
                } else if spec.args.iter().any(|a| a == "cargo") && !crates.is_empty() {
                    let vendor = spec.cwd.join("vendor");
                    for (name, version) in crates {
                        let package = vendor.join(format!("{name}-{version}"));
                        std::fs::create_dir_all(package.join("src")).unwrap();
                        std::fs::write(
                            package.join("Cargo.toml"),
                            format!(
                                "[package]\nname='{name}'\nversion='{version}'\nedition='2024'\n"
                            ),
                        )
                        .unwrap();
                        std::fs::write(package.join("src/lib.rs"), "// vendored fixture\n")
                            .unwrap();
                        std::fs::write(
                            package.join(".cargo-checksum.json"),
                            "{\"files\":{},\"package\":null}",
                        )
                        .unwrap();
                    }
                    let cargo = spec
                        .args
                        .iter()
                        .find_map(|a| a.strip_prefix("CARGO_HOME="))
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            PathBuf::from(&spec.env[std::ffi::OsStr::new("CARGO_HOME")])
                        });
                    std::fs::create_dir_all(&cargo).unwrap();
                    std::fs::write(cargo.join("config.toml"),format!("[source.crates-io]\nreplace-with='fixture'\n[source.fixture]\ndirectory='{}'\n",vendor.display())).unwrap();
                }
                let online_node = self.node_registry.is_some();
                if spec.args.iter().any(|a| a == "bun") && !online_node {
                    spec.args.push("--offline".into());
                }
                // A module proxy on disk for the Go fixture's module.
                let goproxy = (spec.args.iter().any(|a| a == "go")
                    && self
                        .files
                        .get("go.mod")
                        .is_some_and(|s| s.contains(GO_FIXTURE)))
                .then(|| {
                    let proxy = spec.cwd.join("goproxy");
                    go_proxy(&proxy, GO_FIXTURE, &["v1.0.0", "v1.1.0"]);
                    format!("file://{}", proxy.display())
                });
                // Real tools come from the developer's mise store, where the
                // test task installs them, not the runner's empty tool store.
                let store = mise_store();
                spec.env
                    .insert("MISE_DATA_DIR".into(), store.into_os_string());
                for (key, value) in [
                    ("MISE_AUTO_INSTALL", "false"),
                    ("MISE_EXEC_AUTO_INSTALL", "false"),
                    ("CARGO_NET_OFFLINE", "true"),
                    ("NPM_CONFIG_OFFLINE", "true"),
                    ("UV_OFFLINE", "1"),
                    ("GOPROXY", "off"),
                    ("GOSUMDB", "off"),
                ] {
                    // The sparse fixture is the one host Cargo may reach, and
                    // the loopback npm registry the one Node tools may.
                    if (sparse_cargo && key == "CARGO_NET_OFFLINE")
                        || (online_node && key == "NPM_CONFIG_OFFLINE")
                    {
                        continue;
                    }
                    spec.env.insert(key.into(), value.into());
                }
                if let Some(goproxy) = goproxy {
                    spec.env.insert("GOPROXY".into(), goproxy.into());
                }
                if let Some(ca) = &self.ca {
                    let no_roots = spec.cwd.join("no-roots");
                    std::fs::create_dir_all(&no_roots).unwrap();
                    spec.env
                        .insert("SSL_CERT_FILE".into(), ca.clone().into_os_string());
                    spec.env
                        .insert("SSL_CERT_DIR".into(), no_roots.into_os_string());
                }
                // Pkl trusts the test CA through its own flag; it reads no
                // SSL_CERT_FILE.
                if let Some(ca) = &self.ca
                    && spec.args.iter().any(|a| a == "pkl")
                    && let Some(at) = spec
                        .args
                        .windows(2)
                        .position(|pair| pair[0] == "project" && pair[1] == "resolve")
                {
                    spec.args.insert(at + 2, ca.to_string_lossy().into_owned());
                    spec.args.insert(at + 2, "--ca-certificates".into());
                }
                if let Some(protocols) = self.git_protocols {
                    spec.env
                        .insert("GIT_ALLOW_PROTOCOL".into(), protocols.into());
                }
                // The real gh-actions-lock tunnels every GitHub request
                // through the test's CONNECT proxy, which refuses any
                // other target; the test CA is its only root.
                if actions_call
                    && let Some(proxy) = self.actions.as_ref().and_then(|a| a.proxy.as_ref())
                {
                    for key in [
                        "HTTPS_PROXY",
                        "https_proxy",
                        "HTTP_PROXY",
                        "http_proxy",
                        "ALL_PROXY",
                        "all_proxy",
                    ] {
                        spec.env.insert(key.into(), proxy.url().into());
                    }
                    let no_roots = spec.cwd.join("no-roots");
                    std::fs::create_dir_all(&no_roots).unwrap();
                    spec.env
                        .insert("SSL_CERT_FILE".into(), proxy.cert_file().into_os_string());
                    spec.env
                        .insert("SSL_CERT_DIR".into(), no_roots.into_os_string());
                }
                if sparse_cargo {
                    for (key, value) in [
                        ("HTTPS_PROXY", "http://127.0.0.1:9"),
                        ("HTTP_PROXY", "http://127.0.0.1:9"),
                        ("ALL_PROXY", "http://127.0.0.1:9"),
                        ("https_proxy", "http://127.0.0.1:9"),
                        ("http_proxy", "http://127.0.0.1:9"),
                        ("all_proxy", "http://127.0.0.1:9"),
                        ("NO_PROXY", "127.0.0.1,localhost"),
                        ("no_proxy", "127.0.0.1,localhost"),
                    ] {
                        spec.env.insert(key.into(), value.into());
                    }
                }
                return SystemExecutor.run(spec).await;
            }
            let root = run_tree(&spec.cwd);
            if actions_call && let Some(actions) = &self.actions {
                // The run's shell redirects the tool's streams and status
                // into the driver directory; the fixture writes what the
                // shell would have captured, then the tree writes.
                let mut runs = actions.runs.lock().unwrap();
                let answer = if runs.len() > 1 {
                    runs.pop_front().unwrap()
                } else {
                    runs.front().unwrap().clone()
                };
                drop(runs);
                let env = |key: &str| {
                    spec.env
                        .get(std::ffi::OsStr::new(key))
                        .map(|value| value.to_string_lossy().into_owned())
                };
                std::fs::write(env("ACTIONS_LOCK_STDOUT").unwrap(), &answer.stdout).unwrap();
                std::fs::write(env("ACTIONS_LOCK_STDERR").unwrap(), &answer.stderr).unwrap();
                std::fs::write(env("ACTIONS_LOCK_STATUS").unwrap(), answer.code.to_string())
                    .unwrap();
                if let Some(lock) = &answer.lock {
                    write(&root, contract::ACTIONS_LOCK, lock).unwrap();
                }
                if answer.removes_lock {
                    std::fs::remove_file(root.join(contract::ACTIONS_LOCK)).unwrap();
                }
                for (path, content) in &answer.extra {
                    write(&root, path, content).unwrap();
                }
                return Ok(Vec::new());
            }
            if self.fail {
                write(&root, "bun.lock", "half-written").unwrap();
                return Err(Failure::Io("fixture resolution failure".into()));
            }
            let leaf = if let Some(leaf) = &self.leaf {
                leaf.clone()
            } else if spec.args.iter().any(|s| s == "aube") {
                // aube is told which committed lockfile it may write.
                spec.env
                    .get(std::ffi::OsStr::new("NPM_CONFIG_USERCONFIG"))
                    .and_then(|path| std::fs::read_to_string(PathBuf::from(path)).ok())
                    .and_then(|text| {
                        text.lines().find_map(|line| {
                            line.strip_prefix("default-lockfile=").map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "package-lock.json".into())
            } else if spec.args.iter().any(|s| s == "yarn") {
                "yarn.lock".into()
            } else if spec.args.iter().any(|s| s == "npm") {
                "package-lock.json".into()
            } else if spec.args.iter().any(|s| s == "uv") {
                "uv.lock".into()
            } else if spec.args.iter().any(|s| s.ends_with("poetry_guard.py")) {
                "poetry.lock".into()
            } else if spec.args.iter().any(|s| s.ends_with("pdm_guard.py")) {
                "pdm.lock".into()
            } else if spec.args.iter().any(|s| s == "helm") {
                "Chart.lock".into()
            } else if spec.args.iter().any(|s| s == "bundle") {
                "Gemfile.lock".into()
            } else if spec.args.iter().any(|s| s == "cargo") {
                "Cargo.lock".into()
            } else if spec.args.iter().any(|s| s == "go") {
                "go.sum".into()
            } else if spec.args.iter().any(|s| s == "terraform") {
                ".terraform.lock.hcl".into()
            } else if spec.args.iter().any(|s| s == "apm") {
                // APM downloads packages beside the lock to hash them.
                write(&root, "apm_modules/owner/repo/SKILL.md", "skill\n").unwrap();
                "apm.lock.yaml".into()
            } else {
                "bun.lock".into()
            };
            let lock = self
                .lock
                .as_deref()
                .unwrap_or("fixture deterministic lock\n");
            // Bundler runs beside the Gemfile the Count rendered, outside
            // the checkout, and writes its lock there.
            match spec.env.get(std::ffi::OsStr::new("BUNDLE_GEMFILE")) {
                Some(gemfile) => {
                    let scratch = Path::new(gemfile).parent().unwrap();
                    assert!(!scratch.starts_with(&root), "Bundler ran in the checkout");
                    write(scratch, &leaf, lock).unwrap();
                }
                None => write(&root, &leaf, lock).unwrap(),
            }
            for path in &self.extra {
                write(&spec.cwd, path, "extra\n").unwrap();
            }
            for path in &self.removes {
                let _ = std::fs::remove_file(root.join(path));
            }
            Ok(Vec::new())
        })
    }
}
/// Real APM runs its lock-only command offline under the tool store's pin.
#[tokio::test]
async fn real_apm_relocks_offline() {
    let files = BTreeMap::from([
        (
            "apm.yml".to_string(),
            "name: demo\nversion: 1.0.0\ndependencies:\n  apm: []\n".to_string(),
        ),
        (
            "apm.lock.yaml".to_string(),
            "lockfile_version: '1'\n".to_string(),
        ),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    // A manifest with no dependencies leaves the lock as APM wrote it.
    assert_already_current(&p);
    let calls = executor.calls.lock().unwrap();
    assert!(
        recorded(&calls)
            .iter()
            .any(|(_, args)| starts(args, &["apm", "lock"])),
        "{calls:?}"
    );
}

/// The tools ran and found every lock current: a skip for that reason, not
/// one before any tool ran.
fn assert_already_current(p: &Plan) {
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    assert_eq!(
        p.action().reason.as_deref(),
        Some("lockfiles already current"),
        "{:?}",
        p.action()
    );
}

/// apm.lock.yaml is refreshed by APM's lock-only command, with APM from the
/// tool store: `--update` only for maintenance. The downloaded apm_modules
/// tree never enters the commit, and an edit that leaves the lock unchanged
/// fails the branch.
#[tokio::test]
async fn apm_locks_use_the_lock_only_command() {
    let manifest = "name: demo\nversion: 1.0.0\ndependencies:\n  apm:\n    - owner/repo#v1.0.0\n";
    for (lock, refresh, error) in [
        ("lockfile_version: '1'\n", true, false),
        ("lockfile_version: '1'\n", false, false),
        ("fixture deterministic lock\n", false, true),
    ] {
        let files = BTreeMap::from([
            ("apm.yml".to_string(), manifest.to_string()),
            ("apm.lock.yaml".to_string(), lock.to_string()),
        ]);
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        if !refresh {
            p = Draft::from(p)
                .update()
                .content("apm.yml", manifest.replace("v1.0.0", "v1.1.0"))
                .build();
        }
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        let calls = executor.calls.lock().unwrap();
        let expected: &[&str] = if refresh {
            &["apm", "lock", "--update"]
        } else {
            &["apm", "lock"]
        };
        assert!(
            recorded(&calls).iter().any(|(specs, args)| specs
                .iter()
                .any(|s| *s == default_spec("apm"))
                && args == expected),
            "{calls:?}"
        );
        if error {
            assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
            assert!(
                p.action()
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("apm.lock.yaml did not change"),
                "{:?}",
                p.action()
            );
            continue;
        }
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        assert_eq!(
            p.contents()["apm.lock.yaml"],
            "fixture deterministic lock\n"
        );
        assert!(
            p.contents()
                .keys()
                .all(|path| !path.starts_with("apm_modules/")),
            "{:?}",
            p.contents().keys()
        );
    }
}

fn config() -> Config {
    config_with("")
}
fn config_with(lockfiles: &str) -> Config {
    patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            format!(
                "amends \"PatchulaConfig.pkl\"\nlockfiles {{ refresh = true; tidyGo = true; {lockfiles} }}\n"
            ),
        )]),
    )
    .unwrap()
}
fn fixture(files: BTreeMap<String, String>, fail: bool, real: bool) -> Arc<Fixture> {
    fixture_with(files, fail, real, None)
}
fn fixture_with(
    files: BTreeMap<String, String>,
    fail: bool,
    real: bool,
    leaf: Option<String>,
) -> Arc<Fixture> {
    Arc::new(Fixture {
        files,
        fail,
        real,
        leaf,
        calls: Mutex::new(Vec::new()),
        envs: Mutex::new(Vec::new()),
        watch: None,
        watched: Mutex::new(Vec::new()),
        lock: None,
        modes: BTreeMap::new(),
        tamper: false,
        extra: Vec::new(),
        removes: Vec::new(),
        sparse: None,
        actions: None,
        node_registry: None,
        git_protocols: None,
        ca: None,
    })
}
/// A fixture whose `gh-actions-lock` invocations run the real pinned tool
/// behind `proxy`'s cassette tunnel.
fn fixture_actions_lock(
    files: BTreeMap<String, String>,
    proxy: Arc<real_actions_lock::GitHubProxy>,
) -> Arc<Fixture> {
    real_actions_lock::ensure_tool();
    let mut fixture = fixture_with(files, false, true, None);
    Arc::get_mut(&mut fixture).unwrap().actions = Some(ActionsFixture {
        proxy: Some(proxy),
        runs: Mutex::new(std::collections::VecDeque::new()),
    });
    fixture
}
/// A fixture whose `gh-actions-lock` invocations report the scripted
/// answers instead of running the tool.
fn fixture_actions_runs(files: BTreeMap<String, String>, runs: Vec<ActionsRun>) -> Arc<Fixture> {
    let mut fixture = fixture_with(files, false, false, None);
    Arc::get_mut(&mut fixture).unwrap().actions = Some(ActionsFixture {
        proxy: None,
        runs: Mutex::new(runs.into()),
    });
    fixture
}
/// A real-Cargo fixture whose crates.io is `registry`: the run's Cargo
/// fetches the index and `.crate` files over loopback, and the proxy
/// variables keep every other host unreachable.
fn fixture_sparse(
    files: BTreeMap<String, String>,
    registry: Arc<real_sparse_registry::SparseRegistry>,
) -> Arc<Fixture> {
    let mut fixture = fixture_with(files, false, true, None);
    Arc::get_mut(&mut fixture).unwrap().sparse = Some(registry);
    fixture
}
fn repo() -> Repository {
    Repository {
        repository: "demo/app".into(),
        commit: Some("a".repeat(40)),
        default_branch: Some("main".into()),
        status: patchula_report::Status::Complete,
        reason: None,
        warnings: Vec::new(),
        skipped: Vec::new(),
        notices: Vec::new(),
        lookup_failures: Vec::new(),
        tooling: Vec::new(),
        package_files: Vec::new(),
    }
}
fn snapshot(files: &BTreeMap<String, String>) -> Snapshot {
    Snapshot {
        cargo_cooldowns: Default::default(),
        blobs: Default::default(),
        paths: files.keys().cloned().collect(),
        files: files
            .iter()
            .map(|(p, c)| {
                (
                    p.clone(),
                    BaseFile {
                        sha: blob_sha(c),
                        mode: "100644".into(),
                        content: c.clone(),
                    },
                )
            })
            .collect(),
        public_only: Default::default(),
    }
}
fn monday() -> chrono::DateTime<chrono::Utc> {
    "2026-10-19T01:00:00Z".parse().unwrap()
}
struct NoApi;
impl Transport for NoApi {
    fn send(&self, _: reqwest::Request) -> Exchange<'_> {
        panic!("failed tooling must never reach the API writer")
    }
}

/// A tool that held registry credentials fails without its output, which
/// may quote what the private registry answered.
#[tokio::test]
async fn a_credentialed_tool_failure_shows_no_output() {
    let files = BTreeMap::from([
        ("package.json".into(), "{}\n".into()),
        ("bun.lock".into(), "{}\n".into()),
    ]);
    let executor = fixture(files.clone(), true, false);
    let temp = tempfile::tempdir().unwrap();
    let entry = patchula_http::Credential::new(
        "https://npm.acme.test",
        patchula_http::Auth::Bearer {
            token: "t0ken".into(),
        },
    )
    .unwrap()
    .for_tools();
    let runner = test_runner(temp.path(), executor.clone()).with_registries(&[entry]);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(reason.contains("held registry credentials"), "{reason}");
    assert!(!reason.contains("fixture resolution failure"), "{reason}");
}

/// A credentialed tool's failure keeps how it failed, a timeout or its exit
/// status, and drops everything it printed.
#[test]
fn a_credentialed_tool_failure_keeps_its_kind() {
    let tool = |failure| contract::Failure::Tool {
        context: "bun".into(),
        failure,
    };
    let timed_out = held_failure(
        "bun",
        &tool(Failure::TimedOut {
            limit: std::time::Duration::from_secs(180),
        }),
    )
    .to_string();
    assert!(timed_out.contains("180s time limit"), "{timed_out}");
    let exited = held_failure(
        "bun",
        &tool(Failure::Exited {
            status: "exit status: 1".into(),
            stdout: "private registry body".into(),
            stderr: "private registry error".into(),
        }),
    )
    .to_string();
    assert!(exited.contains("exit status: 1"), "{exited}");
    assert!(!exited.contains("private registry"), "{exited}");
    let io = held_failure("bun", &tool(Failure::Io("quoted".into()))).to_string();
    assert!(!io.contains("quoted"), "{io}");
}

/// The fixture's tools, each taking a moment, counting how many run at once.
struct Overlap {
    inner: Arc<Fixture>,
    active: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
    /// How many tool calls must run at once before any proceeds.
    target: usize,
}
impl Executor for Overlap {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        use std::sync::atomic::Ordering;
        let target = self.target;
        Box::pin(async move {
            let tool = !spec.args.iter().any(|arg| arg == "git");
            if tool {
                let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                // Hold the tool until `target` plans run one, so overlap
                // never depends on how fast the runner sets up the next
                // tree. Serialised or capped plans time out with `most`
                // below `target`.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                while self.most.load(Ordering::SeqCst) < target
                    && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
            let result = self.inner.run(spec).await;
            if tool {
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
            result
        })
    }
}

/// Plans regenerate their lockfiles side by side, each in its own tree.
#[tokio::test]
async fn plans_regenerate_lockfiles_side_by_side() {
    // Go's module cache documents concurrent use, so its runs share a
    // partition without serialising: the plans really overlap.
    let files = BTreeMap::from([
        ("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into()),
        ("go.sum".into(), "{}\n".into()),
    ]);
    let executor = Arc::new(Overlap {
        inner: fixture(files.clone(), false, false),
        active: Default::default(),
        most: Default::default(),
        // Three plans side by side, capped by the runner's semaphore.
        target: 3.min(lockfile_concurrency()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    // A first use clears an unproven install under the store's exclusive
    // lock, which waits for any run in progress; a used tool takes the
    // shared lock only, so all three plans can run at once.
    runner.record_use(&[("go".into(), default_version("go"))]);
    let snapshot = snapshot(&files);
    let config = config();
    let mut plans: Vec<_> = (0..3)
        .map(|_| {
            maintenance(&repo(), &config, &snapshot, &[], None, monday())
                .unwrap()
                .unwrap()
        })
        .collect();
    let finished = std::sync::atomic::AtomicUsize::new(0);
    patchula_update::lock_all(&runner, &mut plans, &snapshot, &config, &|| {
        finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    })
    .await;
    assert_eq!(finished.load(std::sync::atomic::Ordering::SeqCst), 3);
    for plan in &plans {
        assert!(plan.lockfiles_ready(), "{:?}", plan.action());
    }
    assert_eq!(
        executor.most.load(std::sync::atomic::Ordering::SeqCst),
        executor.target
    );
}

/// A registry credential committed to a file a tool reads stops the run
/// before any tool starts; a credential in a source file, such as a test's
/// connection string, does not.
#[tokio::test]
async fn committed_registry_credentials_stop_the_run_before_any_tool() {
    // Built at runtime, so the secret scan never sees a literal.
    let token = ["//registry.npmjs.org/:_auth", "Token=", "abc123"].concat();
    let dsn = ["postgres://app:", "hunter2", "@localhost/db"].concat();
    let bunfig = [
        "[install]\nregistry = { url = \"https://npm.acme.test/\", tok",
        "en = \"abc123\" }\n",
    ]
    .concat();
    for (extra, refused) in [
        ((".npmrc", format!("{token}\n")), true),
        (("bunfig.toml", bunfig), true),
        (
            ("main.go", format!("package main\nconst dsn = \"{dsn}\"\n")),
            false,
        ),
    ] {
        let files = BTreeMap::from([
            ("package.json".to_string(), "{}\n".to_string()),
            ("bun.lock".into(), "{}\n".into()),
            (extra.0.to_string(), extra.1.clone()),
        ]);
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        let ran_bun = executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|args| args.iter().any(|a| a == "bun"));
        if refused {
            assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
            let reason = p.action().reason.clone().unwrap();
            assert!(reason.contains(extra.0), "{reason}");
            assert!(!reason.contains("abc123"), "{reason}");
            assert!(!ran_bun);
        } else {
            assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
            assert!(ran_bun);
        }
    }
}

#[tokio::test]
async fn tool_failure_is_reported_without_api_writes_or_partial_scratch_files() {
    let files = BTreeMap::from([
        ("package.json".into(), "{}\n".into()),
        ("bun.lock".into(), "{}\n".into()),
    ]);
    let executor = fixture(files.clone(), true, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_ref()
            .unwrap()
            .contains("fixture resolution failure")
    );
    assert!(p.contents().is_empty());
    assert!(!p.lockfiles_ready());
    assert!(
        !std::fs::read_dir(temp.path()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("run-"))
    );
    let cache = patchula_cache::Cache::open(":memory:", Default::default())
        .await
        .unwrap();
    let client = patchula_github::Client::with_transport(
        "offline",
        cache,
        Default::default(),
        Arc::new(NoApi),
    )
    .unwrap();
    patchula_update::apply_all(
        &client,
        std::slice::from_mut(&mut p),
        &snapshot,
        "main",
        "patchula[bot]",
        patchula_config::Rebase::Behind,
        &patchula_update::Receipted::default(),
    )
    .await;
    assert!(p.action().commit.is_none());
}

#[tokio::test]
async fn all_tools_are_targeted_scrubbed_and_versions_are_read_without_loading_repository_env() {
    let files=BTreeMap::from([
        ("mise.toml".into(),"[tools]\nbun = '1.2.5'\nnode = { version = '20.11.0' }\n[env]\nSHOULD_NOT_RUN = '{{exec(command=\"false\")}}'\n".into()),
        ("package.json".into(),"{}\n".into()),("bun.lock".into(),"{}\n".into()),("package-lock.json".into(),"{}\n".into()),
        ("Cargo.toml".into(),"[package]\nname='fixture'\nversion='1.0.0'\n".into()),("Cargo.lock".into(),"version = 4\n".into()),
        ("go.mod".into(),"module example.com/fixture\ngo 1.22\n".into()),("go.sum".into(),"\n".into()),
        ("providers.tf".into(),"terraform {}\n".into()),(".terraform.lock.hcl".into(),"\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p);
    let cargo = draft
        .lock_jobs_mut()
        .iter_mut()
        .find(|j| j.ecosystem == Ecosystem::Cargo)
        .unwrap();
    cargo.scope = Scope::Package {
        package: "serde".into(),
        current: Some("1.0.200".into()),
        target: Some("1.0.229".into()),
    };
    let go = draft
        .lock_jobs_mut()
        .iter_mut()
        .find(|j| j.ecosystem == Ecosystem::Go)
        .unwrap();
    go.scope = Scope::Package {
        package: "example.com/mod".into(),
        current: Some("v1.0.0".into()),
        target: Some("v1.1.0".into()),
    };
    p = draft.update().build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.lockfiles_ready());
    assert_eq!(p.action().files.len(), 5);
    let aube = default_spec("aube");
    let calls = executor.calls.lock().unwrap();
    for sequence in [
        vec!["bun@1.2.5", "--", "bun"],
        vec![aube.as_str(), "--", "aube", "-C"],
        vec!["-p", "serde@1.0.200", "--precise", "1.0.229"],
        vec!["get", "example.com/mod@v1.1.0"],
        vec!["mod", "tidy"],
        vec!["providers", "lock"],
    ] {
        assert!(
            calls.iter().any(|args| args
                .windows(sequence.len())
                .any(|w| w.iter().map(String::as_str).eq(sequence.iter().copied()))),
            "missing command {sequence:?}"
        );
    }
    // npm locks are aube's by default; the npm binary never runs.
    assert!(
        !calls
            .iter()
            .any(|args| args.windows(2).any(|w| w == ["node@20.11.0", "--"])),
        "native npm must not run for an npm lock"
    );
}

/// Generated by Yarn 4.18.1 for `{"name":"fixture","version":"1.0.0"}`.
const BERRY_LOCK: &str = "# This file is generated by running \"yarn install\" inside your project.\n# Manual changes might be lost - proceed with caution!\n\n__metadata:\n  version: 10\n  cacheKey: 10c0\n\n\"fixture@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"fixture@workspace:.\"\n  languageName: unknown\n  linkType: soft\n";
const CLASSIC_LOCK: &str =
    "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n# yarn lockfile v1\n\n";

/// The checkout a run whose working directory is `cwd` works on: `tree`
/// beside the driver directory, which is `cwd` or, for Bundler's scratch
/// directory, its parent.
fn run_tree(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .skip(1)
        .map(|dir| dir.join("tree"))
        .find(|tree| tree.is_dir())
        .unwrap_or_else(|| cwd.parent().unwrap().join("tree"))
}

/// The mise tool specifications and the command of one recorded invocation.
/// `install` or `uninstall` for a command that changes the tool store.
fn store_command(args: &[String]) -> Option<&str> {
    match args.get(1).map(String::as_str) {
        Some(command @ ("install" | "uninstall")) => Some(command),
        _ => None,
    }
}
/// A recorded run's tool specs and command. Poetry's and PDM's commands
/// are shown as `poetry …` and `pdm …`: the launcher prefix
/// (`python -I <guard> <version>`) is checked here once, so every run
/// recorded as either ran under its launcher.
fn invocation(args: &[String]) -> Option<(Vec<String>, Vec<String>)> {
    let start = args.iter().position(|arg| arg == "exec")?;
    let rest = &args[start + 1..];
    let end = rest.iter().position(|arg| arg == "--")?;
    let mut command = rest[end + 1..].to_vec();
    for tool in ["poetry", "pdm"] {
        if command
            .get(2)
            .is_some_and(|arg| arg.ends_with(&format!("{tool}_guard.py")))
        {
            assert_eq!(command[..2], ["python", "-I"], "{command:?}");
            assert_eq!(command[3], default_version(tool), "{command:?}");
            command.splice(..4, [tool.to_owned()]);
        }
    }
    Some((rest[..end].to_vec(), command))
}
fn recorded(calls: &[Vec<String>]) -> Vec<(Vec<String>, Vec<String>)> {
    calls.iter().filter_map(|args| invocation(args)).collect()
}
fn starts(command: &[String], sequence: &[&str]) -> bool {
    command.len() >= sequence.len()
        && command
            .iter()
            .zip(sequence)
            .all(|(actual, expected)| actual == expected)
}
fn contains(command: &[String], sequence: &[&str]) -> bool {
    let mut rest = command.iter();
    sequence
        .iter()
        .all(|expected| rest.any(|actual| actual == expected))
}

/// Node lockfiles are regenerated by the tool that owns their format.
#[tokio::test]
async fn node_lockfiles_use_aube_yarn_and_bun_by_lockfile_format() {
    let files = BTreeMap::from([
        ("package.json".into(), "{}\n".into()),
        ("package-lock.json".into(), "{}\n".into()),
        ("pnpm-lock.yaml".into(), "lockfileVersion: '9.0'\n".into()),
        ("yarn.lock".into(), BERRY_LOCK.into()),
        ("bun.lock".into(), "{}\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p).update().build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let calls = executor.calls.lock().unwrap();
    let commands = recorded(&calls);
    assert!(
        commands.iter().any(
            |(specs, command)| specs.as_slice() == [default_spec("aube")]
                && starts(command, &["aube", "-C"])
                && contains(command, &["install", "--lockfile-only", "--ignore-scripts"])
        ),
        "missing aube command {commands:?}"
    );
    assert!(
        commands.iter().any(|(specs, command)| specs.as_slice()
            == [default_spec("node"), default_spec("yarn")]
            && starts(command, &["yarn", "install", "--mode=update-lockfile"])),
        "missing yarn command {commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|(specs, command)| specs.as_slice() == [default_spec("bun")]
                && starts(command, &["bun", "install", "--cwd"])
                && contains(command, &["--lockfile-only", "--ignore-scripts"])),
        "missing bun command {commands:?}"
    );
    // aube is told which committed lockfile it may write.
    assert_eq!(
        commands
            .iter()
            .filter(|(specs, _)| specs.as_slice() == [default_spec("aube")])
            .count(),
        2,
        "one aube call per pnpm and npm lock"
    );
}

/// The repository setting keeps native npm for npm lockfiles only.
#[tokio::test]
async fn the_npm_engine_setting_restores_native_npm_for_npm_locks() {
    let files = BTreeMap::from([
        ("package.json".into(), "{}\n".into()),
        ("package-lock.json".into(), "{}\n".into()),
        ("pnpm-lock.yaml".into(), "lockfileVersion: '9.0'\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config_with("npmEngine = \"npm\"");
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p).update().build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let calls = executor.calls.lock().unwrap();
    let commands = recorded(&calls);
    assert!(
        commands.iter().any(
            |(specs, command)| specs.as_slice() == [default_spec("node")]
                && starts(command, &["npm", "install", "--prefix"])
                && contains(
                    command,
                    &[
                        "--package-lock-only",
                        "--ignore-scripts",
                        "--no-audit",
                        "--no-fund"
                    ]
                )
        ),
        "missing npm command {commands:?}"
    );
    // pnpm keeps aube whatever the npm engine says.
    assert!(
        commands.iter().any(
            |(specs, command)| specs.as_slice() == [default_spec("aube")]
                && starts(command, &["aube", "-C"])
        ),
        "pnpm must keep aube {commands:?}"
    );
}

/// Yarn Berry's version follows `packageManager`, then a Berry repository pin,
/// then the pinned default.
#[test]
fn yarn_version_comes_from_the_package_manager_field() {
    let versions = BTreeMap::from([("yarn".to_string(), "1.22.22".to_string())]);
    let manifest = |value: &str| Some(value.to_string());
    assert_eq!(
        node::yarn_version(
            manifest("{\"packageManager\":\"yarn@4.10.3\"}").as_deref(),
            &versions,
            "4.18.1"
        )
        .unwrap(),
        "4.10.3"
    );
    // Corepack hashes are not versions.
    assert_eq!(
        node::yarn_version(
            manifest("{\"packageManager\":\"yarn@4.10.3+sha512.abc\"}").as_deref(),
            &versions,
            "4.18.1"
        )
        .unwrap(),
        "4.10.3"
    );
    // A range or dist-tag is not a version and falls back to the pinned default.
    assert_eq!(
        node::yarn_version(
            manifest("{\"packageManager\":\"yarn@^4.0.0\"}").as_deref(),
            &versions,
            "4.18.1"
        )
        .unwrap(),
        "4.18.1"
    );
    // A Classic repository pin is not Berry; a Berry one wins over the default.
    assert_eq!(
        node::yarn_version(None, &versions, "4.18.1").unwrap(),
        "4.18.1"
    );
    let pinned = BTreeMap::from([("yarn".to_string(), "4.10.3".to_string())]);
    assert_eq!(
        node::yarn_version(None, &pinned, "4.18.1").unwrap(),
        "4.10.3"
    );
    assert!(node::yarn_version(None, &versions, "").is_err());
}

/// A manifest edit that changes recorded dependencies must change the lock.
#[tokio::test]
async fn an_unchanged_lockfile_after_a_manifest_edit_fails_the_branch() {
    let files = BTreeMap::from([
        (
            "package.json".into(),
            "{\"dependencies\":{\"fixture\":\"1.0.0\"}}\n".into(),
        ),
        (
            "package-lock.json".into(),
            "fixture deterministic lock\n".into(),
        ),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .content(
            "package.json",
            "{\"dependencies\":{\"fixture\":\"2.0.0\"}}\n",
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_ref()
            .unwrap()
            .contains("did not change after the manifest edit"),
        "{:?}",
        p.action().reason
    );
    assert!(!p.lockfiles_ready());
}

/// An edit that cannot affect the lock is not a failure.
#[tokio::test]
async fn a_manifest_edit_outside_the_dependencies_leaves_the_lock_alone() {
    let files = BTreeMap::from([
        (
            "package.json".into(),
            "{\"description\":\"first\",\"dependencies\":{\"fixture\":\"1.0.0\"}}\n".into(),
        ),
        (
            "package-lock.json".into(),
            "fixture deterministic lock\n".into(),
        ),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .content(
            "package.json",
            "{\"description\":\"second\",\"dependencies\":{\"fixture\":\"1.0.0\"}}\n",
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.lockfiles_ready());
}

/// A committed `aube-lock.yaml` is aube's own format, regenerated in place like
/// a pnpm lock. Beside another lockfile it is one of two locks aube keeps.
#[tokio::test]
async fn aube_lock_yaml_is_regenerated_in_place_beside_other_lockfiles() {
    for locks in [
        vec!["aube-lock.yaml"],
        vec!["aube-lock.yaml", "pnpm-lock.yaml"],
    ] {
        let mut files = BTreeMap::from([("package.json".to_string(), "{}\n".to_string())]);
        for lock in &locks {
            files.insert((*lock).into(), "lockfileVersion: '9.0'\n".into());
        }
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        p = Draft::from(p).update().build();
        assert_eq!(p.lock_jobs().len(), 1, "{locks:?}");
        assert_eq!(p.lock_jobs()[0].ecosystem, Ecosystem::Node);
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{locks:?}: {:?}",
            p.action()
        );
        for lock in &locks {
            assert_eq!(
                p.contents()[*lock],
                "fixture deterministic lock\n",
                "{lock}"
            );
        }
        let calls = executor.calls.lock().unwrap();
        assert_eq!(
            recorded(&calls)
                .iter()
                .filter(|(specs, _)| specs.as_slice() == [default_spec("aube")])
                .count(),
            locks.len(),
            "one aube call per lockfile"
        );
    }
}

/// aube must never introduce its own lockfile format.
#[tokio::test]
async fn aube_lock_yaml_creation_fails_the_branch() {
    let files = BTreeMap::from([
        ("package.json".into(), "{}\n".into()),
        ("package-lock.json".into(), "{}\n".into()),
    ]);
    let executor = fixture_with(files.clone(), false, false, Some("aube-lock.yaml".into()));
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p).update().build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_ref()
            .unwrap()
            .contains("aube wrote aube-lock.yaml"),
        "{:?}",
        p.action().reason
    );
}

/// Maintenance refreshes every Node lockfile within the manifest ranges.
#[tokio::test]
async fn maintenance_refreshes_node_lockfiles_within_the_manifest_ranges() {
    let files = BTreeMap::from([
        ("package.json".into(), "{}\n".into()),
        ("package-lock.json".into(), "{}\n".into()),
        ("pnpm-lock.yaml".into(), "lockfileVersion: '9.0'\n".into()),
        ("yarn.lock".into(), CLASSIC_LOCK.into()),
        ("bun.lock".into(), "{}\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config_with("npmEngine = \"npm\"");
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    assert!(p.is_maintenance());
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let calls = executor.calls.lock().unwrap();
    let commands = recorded(&calls);
    assert!(
        commands.iter().any(
            |(specs, command)| specs.as_slice() == [default_spec("aube")]
                && starts(command, &["aube", "-C"])
                && contains(
                    command,
                    &["update", "--lockfile-only", "--no-save", "--ignore-scripts"]
                )
        ),
        "missing aube maintenance command {commands:?}"
    );
    assert!(
        commands.iter().any(
            |(specs, command)| specs.as_slice() == [default_spec("node")]
                && starts(command, &["npm", "update", "--prefix"])
                && contains(command, &["--package-lock-only", "--ignore-scripts"])
        ),
        "missing npm maintenance command {commands:?}"
    );
    // aube refreshes the pnpm lock and the Yarn Classic one; Yarn never runs.
    assert_eq!(
        commands
            .iter()
            .filter(|(specs, _)| specs.as_slice() == [default_spec("aube")])
            .count(),
        2,
        "one aube call per pnpm and Yarn Classic lock {commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|(_, command)| starts(command, &["yarn"])),
        "Yarn Classic locks belong to aube {commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|(specs, command)| specs.as_slice() == [default_spec("bun")]
                && starts(command, &["bun", "install", "--cwd"])
                && contains(command, &["--lockfile-only", "--ignore-scripts"])),
        "missing bun command {commands:?}"
    );
}

/// A Node project with one local `file:` dependency and stub locks.
const DETERMINISTIC_NODE: &[(&str, &str)] = &[
    (
        "package.json",
        "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"dependencies\":{\"local-fixture\":\"file:./local\"}}\n",
    ),
    (
        "local/package.json",
        "{\"name\":\"local-fixture\",\"version\":\"1.0.0\"}\n",
    ),
    ("bun.lock", "{}\n"),
    ("package-lock.json", "{}\n"),
];
/// A Cargo package with no dependencies and a stub lock.
const DETERMINISTIC_CARGO: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = 'fixture'\nversion = '1.0.0'\nedition = '2024'\n",
    ),
    ("src/lib.rs", "// offline fixture\n"),
    ("Cargo.lock", "version = 4\n"),
];
/// A Go module with no requirements and a stub `go.sum`, which `go mod
/// download` has nothing to add to.
const DETERMINISTIC_GO: &[(&str, &str)] = &[
    ("go.mod", "module example.com/fixture\n\ngo 1.22\n"),
    ("main.go", "package main\nfunc main() {}\n"),
    ("go.sum", "\n"),
];

/// Each real tool regenerates its stub lock, or finds a lock with nothing to
/// add current, and two runs over the same fixture write the same files.
#[tokio::test]
async fn real_tools_produce_deterministic_lockfiles_from_local_offline_fixtures() {
    for (ecosystem, fixture_files, lock) in [
        (Ecosystem::Node, DETERMINISTIC_NODE, Some("bun.lock")),
        (Ecosystem::Cargo, DETERMINISTIC_CARGO, Some("Cargo.lock")),
        (Ecosystem::Go, DETERMINISTIC_GO, None),
    ] {
        let files: BTreeMap<String, String> = fixture_files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        let mut outputs = Vec::new();
        for _ in 0..2 {
            let executor = fixture(files.clone(), false, true);
            let temp = tempfile::tempdir().unwrap();
            let runner = test_runner(temp.path(), executor);
            let mut snapshot = snapshot(&files);
            let config = config();
            let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
                .unwrap()
                .unwrap();
            assert!(p.lock_jobs().iter().all(|j| j.ecosystem == ecosystem));
            prepare_one(&runner, &mut p, &mut snapshot, &config).await;
            match lock {
                Some(lock) => {
                    assert_eq!(
                        p.action().status,
                        BranchStatus::Planned,
                        "{ecosystem:?}: {:?}",
                        p.action()
                    );
                    assert!(p.lockfiles_ready());
                    assert!(
                        p.contents().contains_key(lock),
                        "{ecosystem:?}: {lock} unchanged"
                    );
                }
                None => assert_already_current(&p),
            }
            outputs.push((p.contents().clone(), p.deleted().clone()));
        }
        assert_eq!(outputs[0], outputs[1], "{ecosystem:?}");
    }
}

/// aube regenerates pnpm, npm and Yarn Classic locks in place from local
/// offline fixtures, including npm trees with local `file:` dependencies
/// (aube#1796).
#[tokio::test]
async fn real_aube_rewrites_pnpm_npm_and_yarn_classic_locks_in_place() {
    let npm_seed = "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"lockfileVersion\":3,\"requires\":true,\"packages\":{\"\":{\"name\":\"fixture\",\"version\":\"1.0.0\"}}}\n";
    let local = "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"dependencies\":{\"local-fixture\":\"file:./local\"}}\n";
    let plain = "{\"name\":\"fixture\",\"version\":\"1.0.0\"}\n";
    for (leaf, seed, manifest, tool, entry) in [
        (
            "pnpm-lock.yaml",
            "lockfileVersion: '9.0'\n",
            local,
            default_spec("aube"),
            "local-fixture",
        ),
        (
            "package-lock.json",
            npm_seed,
            local,
            default_spec("aube"),
            "local-fixture",
        ),
        (
            "package-lock.json",
            npm_seed,
            plain,
            default_spec("aube"),
            "lockfileVersion",
        ),
        (
            "yarn.lock",
            CLASSIC_LOCK,
            local,
            default_spec("aube"),
            "local-fixture",
        ),
    ] {
        let files = BTreeMap::from([
            ("package.json".into(), manifest.into()),
            (
                "local/package.json".into(),
                "{\"name\":\"local-fixture\",\"version\":\"1.0.0\"}\n".into(),
            ),
            (leaf.into(), seed.into()),
        ]);
        let executor = fixture(files.clone(), false, true);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        p = Draft::from(p).update().build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        // An already-current lock is skipped; that still proves the engine choice.
        assert!(
            matches!(
                p.action().status,
                BranchStatus::Planned | BranchStatus::Skipped
            ),
            "{leaf} via {tool}: {:?}",
            p.action()
        );
        let lock = p.contents().get(leaf).map_or(seed, String::as_str);
        assert!(lock.contains(entry), "{leaf} via {tool}");
        assert!(
            !p.contents().contains_key("aube-lock.yaml"),
            "{leaf}: aube must not introduce its own lockfile"
        );
        let calls = executor.calls.lock().unwrap();
        let commands = recorded(&calls);
        assert!(
            commands
                .iter()
                .any(|(specs, _)| specs.as_slice() == [tool.clone()]),
            "{leaf}: expected {tool} in {commands:?}"
        );
    }
}

/// A stale `aube-lock.yaml` beside a changed manifest is regenerated by aube in
/// place, and aube's own frozen-lockfile check, the one `aube ci` makes before
/// it installs anything, accepts the result.
#[tokio::test]
async fn real_aube_regenerates_a_stale_aube_lock_that_aube_ci_accepts() {
    let manifest = "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"dependencies\":{\"local-fixture\":\"file:./local\"}}\n";
    let files = BTreeMap::from([
        ("package.json".to_string(), manifest.to_string()),
        (
            "local/package.json".into(),
            "{\"name\":\"local-fixture\",\"version\":\"1.0.0\"}\n".into(),
        ),
        ("aube-lock.yaml".into(), "lockfileVersion: '9.0'\n".into()),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .content(
            "package.json",
            manifest.replace("file:./local", "file:./local/"),
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.contents()["aube-lock.yaml"].contains("local-fixture"));
    // The result is aube's lockfile, and nothing else appeared beside it.
    assert!(!p.contents().contains_key("pnpm-lock.yaml"));
    // Check the lock the way `aube ci` does, in a tree holding only the commit;
    // the committed lock, left stale, fails the same check.
    let driver = temp.path().join("driver");
    std::fs::create_dir_all(&driver).unwrap();
    let frozen = |name: &str, locks: &BTreeMap<String, String>| {
        let tree = temp.path().join(name);
        for (path, content) in &files {
            write(&tree, path, locks.get(path).unwrap_or(content)).unwrap();
        }
        runner.tool(
            &driver,
            Invocation {
                descriptor: &node::DESCRIPTOR,
                tools: vec![("aube".into(), default_version("aube"))],
                bin: caches::Bin::Aube,
                cwd: None,
                env: Vec::new(),
                held: credentials::Held::default(),
                refused: None,
                public: false,
                args: vec![
                    "-C".into(),
                    tree.to_string_lossy().into_owned(),
                    "install".into(),
                    "--frozen-lockfile".into(),
                    "--dry-run".into(),
                    "--ignore-scripts".into(),
                ],
            },
        )
    };
    let stale = frozen("stale", &BTreeMap::new()).await.unwrap_err();
    assert!(stale.to_string().contains("out of date"), "{stale}");
    frozen("accepted", p.contents()).await.unwrap();
}

#[tokio::test]
async fn process_output_is_bounded_and_tool_timeout_terminates_the_process() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Runner::new(temp.path().join("worktrees"), "offline-installation");
    let driver = temp.path().join("driver");
    std::fs::create_dir_all(&driver).unwrap();
    let mut spec = runner.command(&driver).await.unwrap();
    spec.args
        .extend(["exec".into(), "--".into(), "sleep".into(), "10".into()]);
    spec.timeout = std::time::Duration::from_millis(100);
    let started = std::time::Instant::now();
    assert!(
        SystemExecutor
            .run(spec)
            .await
            .unwrap_err()
            .to_string()
            .contains("time limit")
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    let mut spec = runner.command(&driver).await.unwrap();
    spec.args.extend(["exec".into(),default_spec("bun"),"--".into(),"bun".into(),"-e".into(),"process.stdout.write('x'.repeat(100000)); process.stderr.write('y'.repeat(100000)); process.exit(2)".into()]);
    spec.env.insert("MISE_AUTO_INSTALL".into(), "false".into());
    spec.env
        .insert("MISE_EXEC_AUTO_INSTALL".into(), "false".into());
    let error = SystemExecutor.run(spec).await.unwrap_err();
    assert!(error.to_string().contains("exit"));
    assert!(error.to_string().len() <= 8300);
}

struct LocalCheckout {
    source: PathBuf,
    calls: Mutex<Vec<Vec<String>>>,
}
impl Executor for LocalCheckout {
    fn run(
        &self,
        mut spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(spec.args.clone());
            for arg in &mut spec.args {
                if arg == "https://github.com/demo/app.git" {
                    *arg = format!("file://{}", self.source.display());
                }
            }
            spec.env.insert("GIT_ALLOW_PROTOCOL".into(), "file".into());
            spec.env.insert("CARGO_NET_OFFLINE".into(), "true".into());
            spec.env.insert("MISE_AUTO_INSTALL".into(), "false".into());
            spec.env
                .insert("MISE_EXEC_AUTO_INSTALL".into(), "false".into());
            SystemExecutor.run(spec).await
        })
    }
}
#[tokio::test]
async fn real_git_cache_is_reused_and_fetches_new_bases_incrementally_offline() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let driver = temp.path().join("driver");
    std::fs::create_dir_all(&driver).unwrap();
    let runner = Runner::new(temp.path().join("cache"), "offline-installation");
    async fn git(runner: &Runner, driver: &Path, args: Vec<String>) -> String {
        let mut spec = runner.command(driver).await.unwrap();
        spec.args.extend(["exec".into(), "--".into(), "git".into()]);
        spec.args.extend(args);
        String::from_utf8(SystemExecutor.run(spec).await.unwrap()).unwrap()
    }
    git(
        &runner,
        &driver,
        vec!["init".into(), source.to_string_lossy().into_owned()],
    )
    .await;
    std::fs::create_dir_all(source.join("src")).unwrap();
    std::fs::write(source.join("src/lib.rs"), "// fixture\n").unwrap();
    std::fs::write(source.join("README.md"), "unneeded blob\n").unwrap();
    std::fs::write(source.join("Cargo.lock"), "version = 4\n").unwrap();
    let executor = Arc::new(LocalCheckout {
        source: source.clone(),
        calls: Mutex::new(Vec::new()),
    });
    let runner = runner.with_executor(executor.clone());
    for version in ["1.0.0", "2.0.0"] {
        std::fs::write(
            source.join("Cargo.toml"),
            format!("[package]\nname='fixture'\nversion='{version}'\nedition='2024'\n"),
        )
        .unwrap();
        let prefix = vec!["-C".into(), source.to_string_lossy().into_owned()];
        let mut args = prefix.clone();
        args.extend(["add".into(), "--all".into()]);
        git(&runner, &driver, args).await;
        let mut args = prefix.clone();
        args.extend([
            "-c".into(),
            "user.name=Fixture".into(),
            "-c".into(),
            "user.email=fixture@example.invalid".into(),
            "commit".into(),
            "-m".into(),
            format!("fixture {version}"),
        ]);
        git(&runner, &driver, args).await;
        let mut args = prefix;
        args.extend(["rev-parse".into(), "HEAD".into()]);
        let base = git(&runner, &driver, args).await;
        let mut repo = repo();
        repo.commit = Some(base.trim().into());
        let files = BTreeMap::from([("Cargo.lock".into(), "version = 4\n".into())]);
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo, &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        assert!(p.contents()["Cargo.lock"].contains(version));
    }
    let calls = executor.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.iter().any(|a| a == "init"))
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.iter().any(|a| a == "fetch"))
            .count(),
        2
    );
    // The cold run configures the new clone without reading it; the warm
    // one reads the clone's configuration once and writes only what
    // differs: the URL, which this executor rewrote to the local source.
    let config: Vec<_> = calls
        .iter()
        .filter_map(|args| {
            let at = args.iter().position(|a| a == "config")?;
            args.get(at + 1).cloned()
        })
        .collect();
    assert_eq!(
        config,
        [
            "core.repositoryformatversion",
            "remote.origin.url",
            "remote.origin.promisor",
            "remote.origin.partialclonefilter",
            "extensions.partialClone",
            "--local",
            "remote.origin.url",
        ]
    );
    assert!(
        calls
            .iter()
            .filter(|args| args.iter().any(|a| a == "checkout"))
            .all(|args| !args.iter().any(|a| a == "README.md"))
    );
}

#[tokio::test]
async fn real_cargo_and_go_targeted_updates_retain_the_selected_manifest_and_lock_together() {
    for ecosystem in [Ecosystem::Cargo, Ecosystem::Go] {
        let (files, manifest, old, new, package, current, target, source) = if ecosystem
            == Ecosystem::Cargo
        {
            let old = "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n[dependencies]\noffline-registry-fixture='1.0.0'\n";
            (BTreeMap::from([
                ("Cargo.toml".into(),old.into()),("src/lib.rs".into(),"// fixture\n".into()),
                ("Cargo.lock".into(),"version = 4\n[[package]]\nname='fixture'\nversion='1.0.0'\ndependencies=['offline-registry-fixture']\n[[package]]\nname='offline-registry-fixture'\nversion='1.0.0'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n".into()),
            ]),"Cargo.toml",old.to_owned(),old.replace("fixture='1.0.0'","fixture='2.0.0'"),"offline-registry-fixture","1.0.0","2.0.0","crates")
        } else {
            // A module from a proxy on disk: one a `replace` names is not
            // updated at all.
            let old =
                format!("module example.com/fixture\n\ngo 1.22\n\nrequire {GO_FIXTURE} v1.0.0\n");
            (
                BTreeMap::from([
                    ("go.mod".into(), old.clone()),
                    ("go.sum".into(), "\n".into()),
                    (
                        "main.go".into(),
                        format!("package main\nimport _ \"{GO_FIXTURE}\"\nfunc main() {{}}\n"),
                    ),
                ]),
                "go.mod",
                old.clone(),
                old.replace("v1.0.0", "v1.1.0"),
                GO_FIXTURE,
                "v1.0.0",
                "v1.1.0",
                "go",
            )
        };
        let executor = fixture(files.clone(), false, true);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor);
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        let mut draft = Draft::from(p);
        draft.lock_jobs_mut()[0].scope = Scope::Package {
            package: package.into(),
            current: Some(current.into()),
            target: Some(target.into()),
        };
        p = draft
            .update()
            .edit(
                manifest,
                new,
                FileAction {
                    path: manifest.into(),
                    blob_sha: blob_sha(&old),
                    diff: String::new(),
                },
            )
            .change(patchula_update::Change {
                registry: None,
                source: source.parse().unwrap(),
                package: package.into(),
                file: manifest.into(),
                current: current.into(),
                current_version: None,
                value: Some(target.into()),
                version: Some(target.into()),
                digest: None,
                kind: patchula_words::Update::Major,
                merge: false,
                labels: Vec::new(),
                release_notes: false,
                body_notes: Vec::new(),
                advisories: Vec::new(),
                image: None,
                via: Vec::new(),
            })
            .build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{ecosystem:?}: {:?}",
            p.action()
        );
        assert!(p.contents()[manifest].contains(target));
        if ecosystem == Ecosystem::Cargo {
            assert!(p.contents()["Cargo.lock"].contains("2.0.0"));
        }
    }
}

/// Stands in for cargo as `cargo update` behaves when a crate crosses a
/// semver-incompatible boundary: `--workspace` locks the newest release the
/// edited manifest allows beside the old entry, which other crates still
/// require, and `--precise` on the old entry cannot reach the new version.
struct CargoFixture {
    git: Arc<Fixture>,
    calls: Mutex<Vec<Vec<String>>>,
}
impl Executor for CargoFixture {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if spec.args.iter().any(|arg| arg == "git") {
            return self.git.run(spec);
        }
        Box::pin(async move {
            if store_command(&spec.args).is_some() {
                return Ok(Vec::new());
            }
            let at = spec.args.iter().position(|arg| arg == "cargo").unwrap();
            let args = spec.args[at + 1..].to_vec();
            self.calls.lock().unwrap().push(args.clone());
            let manifest =
                Path::new(&args[args.iter().position(|a| a == "--manifest-path").unwrap() + 1]);
            let lock = manifest.with_file_name("Cargo.lock");
            let text = std::fs::read_to_string(&lock).unwrap();
            let rest: Vec<_> = args.iter().skip(3).map(String::as_str).collect();
            match rest.as_slice() {
                // Cargo points the manifest's package at the new entry.
                ["--workspace"] => std::fs::write(
                    &lock,
                    format!(
                        "{}[[package]]\nname = \"base64\"\nversion = \"0.23.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                        text.replace("\"base64 0.22.1\"", "\"base64 0.23.1\"")
                    ),
                )
                .unwrap(),
                ["-p", "registry+https://github.com/rust-lang/crates.io-index#base64@0.23.1", "--precise", "0.23.0"] => {
                    std::fs::write(&lock, text.replace("0.23.1", "0.23.0")).unwrap();
                }
                _ => {
                    return Err(Failure::Io("failed to select a version for the requirement `base64 = \"^0.22\"` required by package `other`".into()));
                }
            }
            Ok(Vec::new())
        })
    }
}

/// Cargo as far as `cargo update` goes here: the lock is one package at one
/// version, `--workspace` locks `newest`, and `-p` names an entry the lock
/// still holds or fails as cargo does.
struct HeldLock {
    newest: &'static str,
    calls: Mutex<Vec<Vec<String>>>,
}
impl Executor for HeldLock {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            if store_command(&spec.args).is_some() {
                return Ok(Vec::new());
            }
            let at = spec.args.iter().position(|arg| arg == "cargo").unwrap();
            let args = spec.args[at + 1..].to_vec();
            self.calls.lock().unwrap().push(args.clone());
            let manifest =
                Path::new(&args[args.iter().position(|a| a == "--manifest-path").unwrap() + 1]);
            let path = manifest.with_file_name("Cargo.lock");
            let lock = std::fs::read_to_string(&path).unwrap();
            let held = lock
                .lines()
                .find_map(|l| l.strip_prefix("version = \""))
                .and_then(|v| v.strip_suffix('"'))
                .unwrap()
                .to_owned();
            match args
                .iter()
                .skip(3)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["--workspace"] => std::fs::write(&path, lock.replace(&held, self.newest)).unwrap(),
                ["-p", spec, "--precise", target] => {
                    if *spec != format!("hcl-edit@{held}")
                        && *spec
                            != format!(
                                "registry+https://github.com/rust-lang/crates.io-index#hcl-edit@{held}"
                            )
                    {
                        return Err(Failure::Io(format!(
                            "error: package ID specification `{spec}` did not match any packages\nhelp: there are similar package ID specifications:\n\n  hcl-edit@{held}"
                        )));
                    }
                    std::fs::write(&path, lock.replace(&held, target)).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
            Ok(Vec::new())
        })
    }
}

/// Each Cargo job reads the lock as it stands: an entry another job or the
/// workspace update already moved is addressed by what it is now, and a target
/// already locked needs no command.
#[tokio::test]
async fn cargo_jobs_address_the_lock_as_it_stands() {
    // (locked, newest after --workspace, current, target, commands, locked after)
    for (locked, newest, current, target, expected, after) in [
        // The workspace update moved 0.9.7 to 0.10.0, the target itself.
        (
            "0.9.7",
            "0.10.0",
            "0.9.7",
            "0.10.0",
            vec!["--workspace"],
            "0.10.0",
        ),
        // ... or past it, and the entry it left is the one to move back.
        (
            "0.9.7",
            "0.10.1",
            "0.9.7",
            "0.10.0",
            vec![
                "--workspace",
                "-p registry+https://github.com/rust-lang/crates.io-index#hcl-edit@0.10.1 --precise 0.10.0",
            ],
            "0.10.0",
        ),
        // An earlier job already locked this job's target.
        ("0.9.9", "0.9.9", "0.9.7", "0.9.9", vec![], "0.9.9"),
        // An earlier job moved this job's entry somewhere else in its range.
        (
            "0.9.8",
            "0.9.8",
            "0.9.7",
            "0.9.9",
            vec![
                "-p registry+https://github.com/rust-lang/crates.io-index#hcl-edit@0.9.8 --precise 0.9.9",
            ],
            "0.9.9",
        ),
        (
            "0.9.7",
            "0.9.7",
            "0.9.7",
            "0.9.9",
            vec![
                "-p registry+https://github.com/rust-lang/crates.io-index#hcl-edit@0.9.7 --precise 0.9.9",
            ],
            "0.9.9",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("tree");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            cwd.join("Cargo.lock"),
            format!("version = 4\n\n[[package]]\nname = \"hcl-edit\"\nversion = \"{locked}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"),
        )
        .unwrap();
        let executor = Arc::new(HeldLock {
            newest,
            calls: Mutex::new(Vec::new()),
        });
        let runner = test_runner(temp.path(), executor.clone());
        let driver = temp.path().join("driver");
        std::fs::create_dir_all(&driver).unwrap();
        let job = Job {
            ecosystem: Ecosystem::Cargo,
            directory: String::new(),
            scope: Scope::Package {
                package: "hcl-edit".into(),
                current: Some(current.into()),
                target: Some(target.into()),
            },
            exact_version: false,
            publish_age_allow: false,
            wait_hours: 0,
            registries: Default::default(),
            lockfile: None,
        };
        runner
            .cargo_update(
                &driver,
                &cwd,
                &job,
                cargo::CargoDirectory {
                    rust: "1.100.0",
                    maintenance: false,
                    cooldown: None,
                },
                cargo::CargoAccess {
                    env: &[],
                    held: &credentials::Held::default(),
                    public: false,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{locked} -> {target}: {e}"));
        let commands: Vec<_> = executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|args| args.iter().skip(3).cloned().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(commands, expected, "{locked} -> {target}");
        let lock = std::fs::read_to_string(cwd.join("Cargo.lock")).unwrap();
        assert!(lock.contains(&format!("version = \"{after}\"")), "{lock}");
    }
}

/// Cargo as far as the environment it gets: each call records its registry
/// variables and refreshes the lock.
struct CargoEnv {
    git: Arc<Fixture>,
    envs: Mutex<Vec<BTreeMap<String, String>>>,
}
impl Executor for CargoEnv {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if spec.args.iter().any(|arg| arg == "git") {
            return self.git.run(spec);
        }
        Box::pin(async move {
            if store_command(&spec.args).is_some() {
                return Ok(Vec::new());
            }
            self.envs.lock().unwrap().push(
                spec.env
                    .iter()
                    .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v.to_str()?.to_owned())))
                    .filter(|(k, _)| k.starts_with("CARGO_REGISTRIES_"))
                    .collect(),
            );
            let at = spec.args.iter().position(|arg| arg == "cargo").unwrap();
            let args = &spec.args[at + 1..];
            let manifest =
                Path::new(&args[args.iter().position(|a| a == "--manifest-path").unwrap() + 1]);
            std::fs::write(
                manifest.with_file_name("Cargo.lock"),
                "version = 4\n# refreshed\n",
            )
            .unwrap();
            Ok(Vec::new())
        })
    }
}

/// Cargo gets a tools entry's registry by name, index and token from the
/// configuration at or above the project, and nothing from elsewhere.
#[tokio::test]
async fn cargo_gets_credentialed_registries_from_the_environment() {
    let files = BTreeMap::from([
        (
            "app/Cargo.toml".to_string(),
            "[package]\nname='app'\nversion='1.0.0'\n".to_string(),
        ),
        ("app/Cargo.lock".into(), "version = 4\n".into()),
        (
            ".cargo/config.toml".into(),
            "[registries.acme]\nindex = \"sparse+https://crates.acme.test/\"\n[registries.open]\nindex = \"sparse+https://crates.open.test/\"\n".into(),
        ),
        (
            "other/.cargo/config.toml".into(),
            "[registries.side]\nindex = \"sparse+https://crates.acme.test/side/\"\n".into(),
        ),
    ]);
    let executor = Arc::new(CargoEnv {
        git: fixture(files.clone(), false, false),
        envs: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let entry = patchula_http::Credential::new(
        "https://crates.acme.test",
        patchula_http::Auth::Bearer {
            token: "t0ken".into(),
        },
    )
    .unwrap()
    .for_tools();
    let runner = test_runner(temp.path(), executor.clone()).with_registries(&[entry]);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let envs = executor.envs.lock().unwrap();
    assert!(!envs.is_empty());
    for env in envs.iter() {
        assert_eq!(
            *env,
            BTreeMap::from([
                (
                    "CARGO_REGISTRIES_ACME_INDEX".to_string(),
                    "sparse+https://crates.acme.test/".to_string()
                ),
                (
                    "CARGO_REGISTRIES_ACME_TOKEN".to_string(),
                    "Bearer t0ken".to_string()
                ),
            ])
        );
    }
}

/// A Cargo configuration linked to a file inside the repository gives
/// Cargo that file's registries, as does one too large for the old cap;
/// one whose link leaves the repository fails the Cargo job with a reason
/// rather than running without its registries.
#[tokio::test]
async fn a_linked_or_large_cargo_configuration_is_read_or_fails_the_job() {
    let registries = "[registries.acme]\nindex = \"sparse+https://crates.acme.test/\"\n";
    let large = format!("{registries}# {}\n", "x".repeat(1 << 21));
    // Eight links, the most extraction follows: the config, then l/1 to l/7.
    let chain: Vec<(String, String)> = (1..=7)
        .map(|n| {
            let target = if n == 7 {
                "../shared/cargo.toml".to_owned()
            } else {
                (n + 1).to_string()
            };
            (format!("l/{n}"), target)
        })
        .collect();
    for (text, links, link, works) in [
        ("../shared/cargo.toml", &[][..], true, true),
        ("../../outside.toml", &[][..], true, false),
        (large.as_str(), &[][..], false, true),
        ("../l/1", &chain[..], true, true),
        // A name git would read as a pattern is still that file.
        ("../shared/prod[1].toml", &[][..], true, true),
    ] {
        let mut files = BTreeMap::from([
            (
                "app/Cargo.toml".to_string(),
                "[package]\nname='app'\nversion='1.0.0'\n".to_string(),
            ),
            ("app/Cargo.lock".into(), "version = 4\n".into()),
            (".cargo/config.toml".into(), text.to_owned()),
            ("shared/cargo.toml".into(), registries.to_owned()),
            ("shared/prod[1].toml".into(), registries.to_owned()),
        ]);
        files.extend(links.iter().cloned());
        let mut git = fixture(files.clone(), false, false);
        if link {
            let modes = &mut Arc::get_mut(&mut git).unwrap().modes;
            for path in std::iter::once(".cargo/config.toml".to_owned())
                .chain(links.iter().map(|(p, _)| p.clone()))
            {
                modes.insert(path, "120000 blob".into());
            }
        }
        let executor = Arc::new(CargoEnv {
            git,
            envs: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let entry = patchula_http::Credential::new(
            "https://crates.acme.test",
            patchula_http::Auth::Bearer {
                token: "t0ken".into(),
            },
        )
        .unwrap()
        .for_tools();
        let runner = test_runner(temp.path(), executor.clone()).with_registries(&[entry]);
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        let envs = executor.envs.lock().unwrap();
        if works {
            assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
            assert!(!envs.is_empty());
            assert!(
                envs.iter()
                    .all(|env| env.contains_key("CARGO_REGISTRIES_ACME_TOKEN")),
                "{envs:?}"
            );
        } else {
            assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
            assert!(
                p.action()
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains(".cargo/config.toml")),
                "{:?}",
                p.action()
            );
            assert!(envs.is_empty(), "Cargo ran: {envs:?}");
        }
    }
}

#[tokio::test]
async fn cargo_lock_adds_a_semver_incompatible_entry_then_pins_the_target() {
    let old = "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nbase64='0.22'\nother={path='other'}\n";
    let files = BTreeMap::from([
        ("Cargo.toml".to_string(), old.to_string()),
        (
            "Cargo.lock".into(),
            "version = 4\n[[package]]\nname = \"fixture\"\nversion = \"1.0.0\"\ndependencies = [\"base64 0.22.1\"]\n[[package]]\nname = \"base64\"\nversion = \"0.22.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n".into(),
        ),
    ]);
    let executor = Arc::new(CargoFixture {
        git: fixture(files.clone(), false, false),
        calls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p);
    draft.lock_jobs_mut()[0].scope = Scope::Package {
        package: "base64".into(),
        current: Some("0.22.1".into()),
        target: Some("0.23.0".into()),
    };
    p = draft
        .update()
        .edit(
            "Cargo.toml",
            old.replace("'0.22'", "'0.23'"),
            FileAction {
                path: "Cargo.toml".into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        )
        .change(patchula_update::Change {
            registry: None,
            source: patchula_words::Source::Crates,
            package: "base64".into(),
            file: "Cargo.toml".into(),
            current: "0.22".into(),
            current_version: None,
            value: Some("0.23".into()),
            version: Some("0.23.0".into()),
            digest: None,
            kind: patchula_words::Update::Major,
            merge: false,
            labels: Vec::new(),
            release_notes: false,
            body_notes: Vec::new(),
            advisories: Vec::new(),
            image: None,
            via: Vec::new(),
        })
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let lock = &p.contents()["Cargo.lock"];
    assert!(lock.contains("version = \"0.22.1\""), "{lock}");
    assert!(lock.contains("version = \"0.23.0\""), "{lock}");
    let calls = executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].ends_with(&["--workspace".to_string()]));
    assert!(calls[1].ends_with(&[
        "-p".into(),
        "registry+https://github.com/rust-lang/crates.io-index#base64@0.23.1".into(),
        "--precise".into(),
        "0.23.0".into()
    ]));
}

#[test]
fn provider_lock_drift_is_rejected_before_publication() {
    let mut files=BTreeMap::from([
        ("providers.tf".into(),"terraform {\n  required_providers {\n    aws = {\n      source = \"hashicorp/aws\"\n      version = \"1.0.0\"\n    }\n  }\n}\n".into()),
        (".terraform.lock.hcl".into(),"provider \"registry.terraform.io/hashicorp/aws\" {\n  version = \"2.0.0\"\n}\n".into()),
    ]);
    let config = config();
    let snapshot = snapshot(&files);
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .change(patchula_update::Change {
            registry: None,
            source: patchula_words::Source::Terraform,
            package: "hashicorp/aws".into(),
            file: "providers.tf".into(),
            current: "0.9.0".into(),
            current_version: None,
            value: Some("1.0.0".into()),
            version: Some("1.0.0".into()),
            digest: None,
            kind: patchula_words::Update::Major,
            merge: false,
            labels: Vec::new(),
            release_notes: false,
            body_notes: Vec::new(),
            advisories: Vec::new(),
            image: None,
            via: Vec::new(),
        })
        .build();
    assert!(
        validate_targets(&p, &config, &files)
            .unwrap_err()
            .contains("did not resolve")
    );
    files.insert(
        ".terraform.lock.hcl".into(),
        "provider \"registry.terraform.io/hashicorp/aws\" {\n  version = \"1.0.0\"\n}\n".into(),
    );
    validate_targets(&p, &config, &files).unwrap();
}

struct MiseFixture {
    git: Arc<Fixture>,
    fault: &'static str,
    calls: Mutex<Vec<Vec<String>>>,
    /// The driver mise.toml each call ran with.
    tomls: Mutex<Vec<String>>,
}
impl Executor for MiseFixture {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if spec.args.iter().any(|arg| arg == "git") {
            return self.git.run(spec);
        }
        // The first run clears an unproven install of the pinned mise and
        // installs it.
        if store_command(&spec.args).is_some() {
            return Box::pin(async { Ok(Vec::new()) });
        }
        Box::pin(async move {
            self.calls.lock().unwrap().push(spec.args.clone());
            // `mise lock` reads the repository's tools: it never runs a plugin.
            assert_eq!(
                spec.env[std::ffi::OsStr::new("MISE_DISABLE_BACKENDS")],
                "asdf,vfox"
            );
            assert_eq!(spec.env[std::ffi::OsStr::new("MISE_NO_CONFIG")], "1");
            assert_eq!(spec.env[std::ffi::OsStr::new("MISE_NO_ENV")], "1");
            assert_eq!(spec.env[std::ffi::OsStr::new("MISE_NO_HOOKS")], "1");
            assert!(
                !spec
                    .env
                    .keys()
                    .any(|key| key.to_string_lossy().contains("TOKEN"))
            );
            assert!(
                spec.args
                    .iter()
                    .any(|arg| *arg == format!("aqua:jdx/mise@{}", default_version("mise")))
            );
            let work =
                Path::new(&spec.args[spec.args.iter().position(|arg| arg == "--cd").unwrap() + 1]);
            let text = std::fs::read_to_string(work.join("mise.toml")).unwrap();
            self.tomls.lock().unwrap().push(text.clone());
            assert!(!text.contains("tasks") && !text.contains("env") && !text.contains("hooks"));
            let mut lock = std::fs::read_to_string(work.join("mise.lock")).unwrap();
            if self.fault == "failure" {
                return Err(Failure::Io("offline fixture failure".into()));
            }
            let committed = lock.clone();
            if !self.fault.starts_with("stale") {
                lock = lock.replace("22.0.0", "24.0.0");
            }
            // mise 2026.12 keeps the old version's entry beside the new one
            // when it relocks one tool of some backends.
            if self.fault == "keep-old" {
                let old = &committed[committed.find("[[tools.node]]").unwrap()
                    ..committed.find("[[tools.bun]]").unwrap()];
                lock = lock.replacen("[[tools.node]]", &format!("{old}[[tools.node]]"), 1);
            }
            // An older mise writes back an entry without a field it does not
            // know.
            if self.fault.ends_with("drop-field") {
                lock = lock
                    .lines()
                    .filter(|line| !line.starts_with("checksum_source"))
                    .map(|line| format!("{line}\n"))
                    .collect();
            }
            if self.fault == "add-unrelated" {
                lock.push_str("\n[[tools.deno]]\nversion = \"2.0.0\"\nbackend = \"core:deno\"\nspecifiers = [\"2.0.0\"]\n");
            }
            if self.fault == "add-selected" {
                lock.push_str("\n[[tools.deno]]\nversion = \"24.0.0\"\nbackend = \"core:deno\"\nspecifiers = [\"24.0.0\"]\n");
            }
            if self.fault == "remove-unrelated" {
                lock = lock[..lock.find("[[tools.bun]]").unwrap()].to_string();
            }
            if self.fault == "metadata" {
                lock = lock.replace("lockfile_version = 1", "lockfile_version = 2");
            }
            if self.fault == "specifiers" {
                lock = lock.replace("specifiers = [\"24.0.0\"]", "specifiers = [\"latest\"]");
            }
            if self.fault == "unrelated" {
                lock = lock.replace("1.4.3", "1.4.4");
            }
            if self.fault == "platform" {
                lock = lock
                    .lines()
                    .filter(|line| !line.contains("macos"))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            if self.fault == "platform-drop" {
                let mut drop = false;
                lock = lock
                    .lines()
                    .filter(|line| {
                        if line.starts_with('[') {
                            drop = line.contains("macos");
                        }
                        !(drop || line.contains("macos"))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            if self.fault == "mismatch" {
                lock = lock.replace("version = \"24.0.0\"", "version = \"24.0.1\"");
            }
            // A kept package pin is written only while no entry of its
            // package names a repository: the new entry carries it.
            if let Some(repository) = match self.fault {
                "pin-carried" => Some(Some(SKILLS_REPOSITORY)),
                "pin-elsewhere" => Some(Some("github.com/example/elsewhere")),
                "pin-lost" => Some(None),
                _ => None,
            } {
                lock = lock.replace(&skills_pin(), "");
                if let Some(repository) = repository {
                    lock = lock.replace(
                        "backend = \"npm:skills\"\n",
                        &format!(
                            "backend = \"npm:skills\"\nprovenance = {{ repository = \"{repository}\" }}\n"
                        ),
                    );
                }
            }
            // An npm tool keeps its dependency graph in a sidecar beside the
            // lockfile: mise writes the new version's and removes the old.
            if lock.contains("aube = ") {
                let locks = if work.ends_with(".config") {
                    work.join("mise/locks")
                } else {
                    work.join(".mise/locks")
                };
                // Only the selected tool's sidecar comes along.
                assert!(!locks.join("npm-other").exists());
                let old = locks.join("npm-skills/22.0.0");
                assert_eq!(
                    std::fs::read_to_string(old.join("aube-lock.yaml")).unwrap(),
                    SKILLS_22_GRAPH
                );
                let new = locks.join("npm-skills/24.0.0");
                std::fs::create_dir_all(&new).unwrap();
                let graph = if self.fault == "sidecar-digest" {
                    "lockfileVersion: '9.0'\n# tampered\n"
                } else {
                    SKILLS_24_GRAPH
                };
                std::fs::write(new.join("aube-lock.yaml"), graph).unwrap();
                std::fs::write(new.join("package.json"), "{\"skills\":\"24.0.0\"}\n").unwrap();
                if self.fault != "sidecar-keep-old" {
                    std::fs::remove_dir_all(&old).unwrap();
                }
                lock = lock.replace(
                    &super::mise::graph_digest(SKILLS_22_GRAPH),
                    &super::mise::graph_digest(SKILLS_24_GRAPH),
                );
                if self.fault == "sidecar-drop-graph" {
                    lock = lock
                        .lines()
                        .filter(|line| !(line.starts_with("aube = ") && line.contains("24.0.0")))
                        .map(|line| format!("{line}\n"))
                        .collect();
                }
                if self.fault == "sidecar-stray" {
                    let stray = locks.join("npm-other/1.0.0");
                    std::fs::create_dir_all(&stray).unwrap();
                    std::fs::write(stray.join("aube-lock.yaml"), "stray\n").unwrap();
                }
            }
            std::fs::write(work.join("mise.lock"), lock).unwrap();
            Ok(Vec::new())
        })
    }
}

#[tokio::test]
async fn mise_lock_is_targeted_scrubbed_and_committed_with_each_supported_manifest() {
    for manifest in ["mise.toml", ".mise.toml"] {
        for fault in [
            "",
            "unrelated",
            "platform",
            "stale",
            "specifiers",
            "failure",
        ] {
            let old = "[tools]\nnode='22.0.0'\nbun='1.4.3'\n[env]\nUNTRUSTED='no'\n[tasks.untrusted]\nrun='false'\n";
            let files = BTreeMap::from([
                (manifest.into(), old.into()),
                (
                    "mise.lock".into(),
                    include_str!("fixtures/mise.lock").into(),
                ),
            ]);
            let executor = Arc::new(MiseFixture {
                git: fixture(files.clone(), false, false),
                fault,
                calls: Mutex::new(Vec::new()),
                tomls: Mutex::new(Vec::new()),
            });
            let temp = tempfile::tempdir().unwrap();
            let runner = test_runner(temp.path(), executor.clone());
            let mut snapshot = snapshot(&files);
            let config = config();
            let dep = patchula_manager::Scanner::new(&config)
                .unwrap()
                .extract(&patchula_manager::all_read(&files))
                .unwrap()
                .dependencies
                .into_iter()
                .find(|d| d.name == "node")
                .unwrap();
            let update = Update {
                new_version: Some("24.0.0".into()),
                new_value: Some("24.0.0".into()),
                ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
            };
            let job = job(&dep, &update, &snapshot).unwrap().unwrap();
            assert_eq!(job.ecosystem, Ecosystem::Mise);
            let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
                .unwrap()
                .unwrap();
            p = Draft::from(p)
                .update()
                .lock_jobs(vec![job])
                .edit(
                    manifest,
                    old.replace("22.0.0", "24.0.0"),
                    FileAction {
                        path: manifest.into(),
                        blob_sha: blob_sha(old),
                        diff: String::new(),
                    },
                )
                .build();
            prepare_one(&runner, &mut p, &mut snapshot, &config).await;
            if fault.is_empty() {
                assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
                assert!(p.lockfiles_ready());
                assert_eq!(p.action().files.len(), 2);
                assert!(p.contents()["mise.lock"].contains("version = \"24.0.0\""));
                assert!(p.contents()["mise.lock"].contains("version = \"1.4.3\""));
                // The run went through the shared tool path, which records
                // the pinned mise as proven.
                assert!(
                    runner.installed(&[(patchula_mise::PACKAGE.into(), default_version("mise"))])
                );
            } else {
                assert_eq!(
                    p.action().status,
                    BranchStatus::Error,
                    "{manifest} {fault}: {:?}",
                    p.action()
                );
                assert!(!p.lockfiles_ready());
                assert!(!p.contents().contains_key("mise.lock"));
            }
            let calls = executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].last().unwrap(), "node");
            assert!(calls[0].iter().any(|arg| arg == "linux-x64,macos-arm64"));
        }
    }
}

/// mise folds no `.tool-versions` into a lockfile: a tool there moves in the
/// file alone, with no lock job, and maintenance relocks a `mise.lock`
/// beside one with the configuration's tools only.
#[tokio::test]
async fn mise_lock_leaves_tool_versions_out() {
    let config = config();
    let files = BTreeMap::from([
        (".tool-versions".to_string(), "node 22.0.0\n".to_string()),
        (
            "mise.lock".to_string(),
            include_str!("fixtures/mise.lock").to_string(),
        ),
    ]);
    let snapshot_paths = snapshot(&files);
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node")
        .unwrap();
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    assert!(job(&dep, &update, &snapshot_paths).unwrap().is_none());
    let files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            "[tools]\nnode = '22.0.0'\n".to_string(),
        ),
        (".tool-versions".to_string(), "bun 1.4.3\n".to_string()),
        (
            "mise.lock".to_string(),
            include_str!("fixtures/mise.lock").to_string(),
        ),
    ]);
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "stale",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let tomls = executor.tomls.lock().unwrap().clone();
    assert_eq!(tomls.len(), 1, "{tomls:?}");
    assert!(tomls[0].contains("node"), "{}", tomls[0]);
    assert!(!tomls[0].contains("bun"), "{}", tomls[0]);
}

/// A targeted update of `name` from 22.0.0 to 24.0.0 in `mise.toml`, with
/// the fake mise applying `fault`. Answers the plan and the `mise lock` calls.
async fn mise_update(
    manifest: &str,
    lock: &str,
    name: &str,
    fault: &'static str,
) -> (Plan, Vec<Vec<String>>) {
    let files = BTreeMap::from([
        ("mise.toml".to_string(), manifest.to_string()),
        ("mise.lock".to_string(), lock.to_string()),
    ]);
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault,
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == name)
        .unwrap();
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "mise.toml",
            manifest.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(manifest),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let calls = executor.calls.lock().unwrap().clone();
    (p, calls)
}

const SKILLS_22_GRAPH: &str = "lockfileVersion: '9.0'\n# skills 22.0.0\n";
const SKILLS_24_GRAPH: &str = "lockfileVersion: '9.0'\n# skills 24.0.0\n";

/// A repository whose `mise.toml` in `dir` pins `npm:skills` 22.0.0 and
/// `npm:other`, each with its dependency graph in a sidecar below `root`,
/// the sidecar directory mise uses for a lockfile in `dir`.
fn sidecar_repository(dir: &str, root: &str) -> BTreeMap<String, String> {
    let at = |path: &str| context::join(dir, path);
    let lock = format!(
        "lockfile_version = 4\n\n\
         [[tools.\"npm:other\"]]\nversion = \"1.0.0\"\n\
         aube = {{ path = \"{root}/npm-other/1.0.0\", digest = \"{other}\" }}\n\
         backend = \"npm:other\"\nspecifiers = [\"1.0.0\"]\n\n\
         [[tools.\"npm:skills\"]]\nversion = \"22.0.0\"\n\
         aube = {{ path = \"{root}/npm-skills/22.0.0\", digest = \"{skills}\" }}\n\
         backend = \"npm:skills\"\nspecifiers = [\"22.0.0\"]\n",
        other = super::mise::graph_digest("other\n"),
        skills = super::mise::graph_digest(SKILLS_22_GRAPH),
    );
    BTreeMap::from([
        (
            at("mise.toml"),
            "[tools]\n\"npm:skills\" = \"22.0.0\"\n\"npm:other\" = \"1.0.0\"\n".into(),
        ),
        (at("mise.lock"), lock),
        (
            at(&format!("{root}/npm-skills/22.0.0/aube-lock.yaml")),
            SKILLS_22_GRAPH.into(),
        ),
        (
            at(&format!("{root}/npm-skills/22.0.0/package.json")),
            "{\"skills\":\"22.0.0\"}\n".into(),
        ),
        (
            at(&format!("{root}/npm-other/1.0.0/aube-lock.yaml")),
            "other\n".into(),
        ),
        (
            at(&format!("{root}/npm-other/1.0.0/package.json")),
            "{\"other\":\"1.0.0\"}\n".into(),
        ),
    ])
}

/// A targeted update of `npm:skills` from 22.0.0 to 24.0.0 in `dir`'s
/// `mise.toml`, with the fake mise applying `fault`.
async fn mise_skills_update(
    files: BTreeMap<String, String>,
    dir: &str,
    fault: &'static str,
) -> Plan {
    let manifest_path = context::join(dir, "mise.toml");
    let manifest = files[&manifest_path].clone();
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault,
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name.ends_with("skills"))
        .unwrap();
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            &manifest_path,
            manifest.replace("22.0.0", "24.0.0"),
            FileAction {
                path: manifest_path.clone(),
                blob_sha: blob_sha(&manifest),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    p
}

/// An npm tool's dependency graph moves with its entry: the new version's
/// sidecar is written and the old one's removed, beside a lockfile at the
/// root or in `.config`, and another tool's sidecar stays as committed.
#[tokio::test]
async fn mise_lock_moves_the_dependency_sidecar_with_its_entry() {
    for (dir, root) in [("", ".mise/locks"), (".config", "mise/locks")] {
        let files = sidecar_repository(dir, root);
        let p = mise_skills_update(files, dir, "").await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{dir}: {:?}",
            p.action()
        );
        let at = |path: &str| context::join(dir, &format!("{root}/{path}"));
        let lock = &p.contents()[&context::join(dir, "mise.lock")];
        assert!(
            lock.contains(&format!("path = \"{root}/npm-skills/24.0.0\"")),
            "{lock}"
        );
        assert!(lock.contains(&super::mise::graph_digest(SKILLS_24_GRAPH)));
        assert!(lock.contains(&format!("path = \"{root}/npm-other/1.0.0\"")));
        assert_eq!(
            p.contents()[&at("npm-skills/24.0.0/aube-lock.yaml")],
            SKILLS_24_GRAPH
        );
        assert!(
            p.contents()
                .contains_key(&at("npm-skills/24.0.0/package.json"))
        );
        assert_eq!(
            p.deleted(),
            &BTreeSet::from([
                at("npm-skills/22.0.0/aube-lock.yaml"),
                at("npm-skills/22.0.0/package.json"),
            ])
        );
        assert!(!p.contents().keys().any(|path| path.contains("npm-other")));
    }
}

/// A sidecar mise left without its graph, with a graph its digest does not
/// cover, or beside sidecars no selected entry points at holds the update.
#[tokio::test]
async fn mise_lock_holds_sidecars_it_cannot_account_for() {
    for fault in [
        "sidecar-drop-graph",
        "sidecar-digest",
        "sidecar-keep-old",
        "sidecar-stray",
    ] {
        let p = mise_skills_update(sidecar_repository("", ".mise/locks"), "", fault).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{fault}: {:?}",
            p.action()
        );
        assert!(!p.contents().contains_key("mise.lock"), "{fault}");
    }
}

/// A committed pointer mise would not write, or one outside the sidecar
/// directory, holds the update before mise runs.
#[tokio::test]
async fn mise_lock_refuses_sidecar_pointers_it_does_not_follow() {
    for path in [
        "../npm-skills/22.0.0",
        "vendor/npm-skills/22.0.0",
        ".mise/locks",
    ] {
        let mut files = sidecar_repository("", ".mise/locks");
        let lock = files["mise.lock"].replace(".mise/locks/npm-skills/22.0.0", path);
        files.insert("mise.lock".into(), lock);
        let p = mise_skills_update(files, "", "").await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{path}: {:?}",
            p.action()
        );
    }
}

const SKILLS_REPOSITORY: &str = "github.com/example/skills";

/// The `package-pins` row a revision 5 lock keeps for `npm:skills` while its
/// entries name no repository.
fn skills_pin() -> String {
    format!("[package-pins.\"npm:skills\"]\nrepository = \"{SKILLS_REPOSITORY}\"\n\n")
}

/// A repository pinning `npm:skills` 22.0.0 and `npm:other` in a revision 5
/// lock that keeps a package pin for `npm:skills`, and for `npm:other` when
/// `other_pin`.
fn pinned_repository(other_pin: bool) -> BTreeMap<String, String> {
    let other = if other_pin {
        "[package-pins.\"npm:other\"]\nrepository = \"github.com/example/other\"\n\n"
    } else {
        ""
    };
    let lock = format!(
        "lockfile_version = 5\n\n{other}{skills}\
         [[tools.\"npm:other\"]]\nversion = \"1.0.0\"\n\
         backend = \"npm:other\"\nspecifiers = [\"1.0.0\"]\n\n\
         [[tools.\"npm:skills\"]]\nversion = \"22.0.0\"\n\
         backend = \"npm:skills\"\nspecifiers = [\"22.0.0\"]\n",
        skills = skills_pin(),
    );
    BTreeMap::from([
        (
            "mise.toml".into(),
            "[tools]\n\"npm:skills\" = \"22.0.0\"\n\"npm:other\" = \"1.0.0\"\n".into(),
        ),
        ("mise.lock".into(), lock),
    ])
}

/// A package pin the updated tool's new entry names itself leaves the lock
/// with the update; another package's pin stays as committed.
#[tokio::test]
async fn mise_lock_drops_a_package_pin_the_new_entry_carries() {
    for other_pin in [true, false] {
        let files = pinned_repository(other_pin);
        let committed = files["mise.lock"].clone();
        let p = mise_skills_update(files, "", "pin-carried").await;
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        let expected = committed.replace(&skills_pin(), "").replace(
            "version = \"22.0.0\"\nbackend = \"npm:skills\"\nspecifiers = [\"22.0.0\"]\n",
            &format!(
                "version = \"24.0.0\"\nbackend = \"npm:skills\"\nprovenance = {{ repository = \"{SKILLS_REPOSITORY}\" }}\nspecifiers = [\"24.0.0\"]\n"
            ),
        );
        assert_eq!(p.contents()["mise.lock"], expected);
    }
}

/// A package pin dropped while the new entry names no repository, or
/// another one, holds the update.
#[tokio::test]
async fn mise_lock_holds_a_package_pin_dropped_without_its_repository() {
    for fault in ["pin-lost", "pin-elsewhere"] {
        let p = mise_skills_update(pinned_repository(true), "", fault).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{fault}: {:?}",
            p.action()
        );
        assert!(!p.contents().contains_key("mise.lock"), "{fault}");
    }
}

/// The committed lock as a newer mise wrote it: a field the Count's mise
/// does not know on an unrelated tool's platform entry.
fn lock_with_newer_field() -> String {
    include_str!("fixtures/mise.lock").replace(
        "checksum = \"sha256:2222222222222222222222222222222222222222222222222222222222222222\"\n",
        "checksum = \"sha256:2222222222222222222222222222222222222222222222222222222222222222\"\nchecksum_source = \"mise-versions\"\n",
    )
}

/// mise writes the whole lockfile back, and one older than the mise that
/// wrote it drops the fields it does not know. Every entry the update did
/// not change keeps its committed bytes.
#[tokio::test]
async fn mise_lock_keeps_the_committed_bytes_of_entries_it_did_not_change() {
    let lock = lock_with_newer_field();
    let (p, _) = mise_update(
        "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n",
        &lock,
        "node",
        "drop-field",
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(p.contents()["mise.lock"], lock.replace("22.0.0", "24.0.0"));
}

/// A change mise makes beyond the selected tool holds the update: another
/// tool's entry changed, added or removed, or the lockfile's own metadata.
#[tokio::test]
async fn mise_lock_holds_changes_the_update_did_not_ask_for() {
    for fault in ["unrelated", "add-unrelated", "remove-unrelated", "metadata"] {
        let (p, _) = mise_update(
            "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n",
            include_str!("fixtures/mise.lock"),
            "node",
            fault,
        )
        .await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{fault}: {:?}",
            p.action()
        );
        assert!(!p.contents().contains_key("mise.lock"), "{fault}");
    }
}

/// mise records a tool under its short name: without bracketed options or
/// `core:`, and with `nodejs` unaliased. The Count finds the entry there and
/// still hands mise the manifest's spelling.
#[tokio::test]
async fn mise_lock_finds_a_tool_under_the_name_mise_records() {
    for (declared, recorded) in [
        ("github:acme/tool[bin=tool]", "\"github:acme/tool\""),
        ("nodejs", "node"),
        ("core:node", "node"),
    ] {
        let lock = include_str!("fixtures/mise.lock").replace(
            "[[tools.node]]\nversion = \"22.0.0\"\nbackend = \"core:node\"\nspecifiers = [\"22.0.0\"]\n[tools.node.\"platforms.linux-x64\"]\nurl = \"https://example.invalid/node/22.0.0/linux.tar.gz\"\nchecksum = \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n[tools.node.\"platforms.macos-arm64\"]\nurl = \"https://example.invalid/node/22.0.0/macos.tar.gz\"\nchecksum = \"sha256:1111111111111111111111111111111111111111111111111111111111111111\"\n",
            &format!("[[tools.{recorded}]]\nversion = \"22.0.0\"\nbackend = \"core:node\"\nspecifiers = [\"22.0.0\"]\n[tools.{recorded}.\"platforms.linux-x64\"]\nurl = \"https://example.invalid/node/22.0.0/linux.tar.gz\"\nchecksum = \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n"),
        );
        let (p, calls) = mise_update(
            &format!("[tools]\n\"{declared}\" = '22.0.0'\nbun = '1.4.3'\n"),
            &lock,
            declared,
            "",
        )
        .await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{declared}: {:?}",
            p.action()
        );
        assert_eq!(
            p.contents()["mise.lock"],
            lock.replace("22.0.0", "24.0.0"),
            "{declared}"
        );
        assert_eq!(calls[0].last().unwrap(), declared);
        // The tool's own platforms, not every platform the lockfile records.
        assert!(
            calls[0].iter().any(|arg| arg == "linux-x64"),
            "{declared}: {:?}",
            calls[0]
        );
    }
}

/// A selected tool the committed lock has no entry for yet gets mise's
/// entry, placed before the first committed tool whose name sorts after it;
/// every committed byte stays.
#[tokio::test]
async fn mise_lock_inserts_a_tool_the_lock_did_not_record() {
    let lock = &include_str!("fixtures/mise.lock").replace("22.0.0", "20.0.0");
    let (p, _) = mise_update(
        "[tools]\nnode = '20.0.0'\nbun = '1.4.3'\ndeno = '22.0.0'\n",
        lock,
        "deno",
        "add-selected",
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let written = &p.contents()["mise.lock"];
    let block = "[[tools.deno]]\nversion = \"24.0.0\"\nbackend = \"core:deno\"\nspecifiers = [\"24.0.0\"]\n\n";
    // Before node, the first committed tool whose name sorts after it.
    let at = written.find(block).expect("deno's entry");
    assert!(at < written.find("[[tools.node]]").unwrap(), "{written}");
    assert_eq!(written.replacen(block, "", 1).trim_end(), lock.trim_end());
}

/// Two declarations mise records under one name leave the Count unable to
/// say which one the lock answers, so the update holds.
#[tokio::test]
async fn mise_lock_holds_two_spellings_of_one_tool() {
    let (p, calls) = mise_update(
        "[tools]\nnode = '22.0.0'\nnodejs = '22.0.0'\nbun = '1.4.3'\n",
        include_str!("fixtures/mise.lock"),
        "node",
        "",
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(calls.is_empty());
}

/// Maintenance locks every tool the lockfile names, a manifest declaring one
/// with options included, and keeps the committed bytes of the entries mise
/// wrote back without a field.
#[tokio::test]
async fn mise_lock_maintenance_follows_recorded_names_and_keeps_unchanged_bytes() {
    let lock = format!(
        "{}\n[[tools.\"github:acme/tool\"]]\nversion = \"1.0.0\"\nbackend = \"github:acme/tool\"\nspecifiers = [\"1.0.0\"]\n",
        lock_with_newer_field()
    );
    let files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n\"github:acme/tool[bin=tool]\" = '1.0.0'\n"
                .to_string(),
        ),
        ("mise.lock".to_string(), lock.clone()),
    ]);
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "stale-drop-field",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let calls = executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .iter()
            .any(|arg| arg == "github:acme/tool[bin=tool]"),
        "{:?}",
        calls[0]
    );
    if let Some(written) = p.contents().get("mise.lock") {
        assert_eq!(*written, lock);
    }
}

/// Lock file maintenance locks every tool `mise.lock` names. Each one passes
/// the checks a lookup makes before mise sees it: a plugin backend, or
/// options that send mise to a cloud instance-metadata endpoint, stop the
/// run before `mise lock` starts.
#[tokio::test]
async fn mise_lock_refuses_tools_a_lookup_would_refuse() {
    let entry = |name: &str| {
        format!(
            "[[tools.\"{name}\"]]\nversion = \"1.0.0\"\nbackend = \"{name}\"\nspecifiers = [\"1.0.0\"]\n"
        )
    };
    for (declaration, name, why) in [
        (
            "\"asdf:attacker/plugin\" = \"1.0.0\"",
            "asdf:attacker/plugin",
            "the asdf backend runs plugin code",
        ),
        (
            "\"vfox:attacker/plugin\" = [\"1.0.0\"]",
            "vfox:attacker/plugin",
            "the vfox backend runs plugin code",
        ),
        (
            "\"http:tool\" = { version = \"1.0.0\", url = \"http://169.254.169.254/latest/x\" }",
            "http:tool",
            "instance-metadata endpoint",
        ),
        (
            "\"http:tool\" = [{ version = \"1.0.0\", url = \"http://metadata.google.internal/x\" }]",
            "http:tool",
            "instance-metadata endpoint",
        ),
        (
            "[tools.\"http:tool\"]\nversion = \"1.0.0\"\nurl = \"http://[fd00:ec2::254]/x\"",
            "http:tool",
            "instance-metadata endpoint",
        ),
    ] {
        let manifest = format!("[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n{declaration}\n");
        let lock = format!("{}\n{}", include_str!("fixtures/mise.lock"), entry(name));
        let files = BTreeMap::from([
            ("mise.toml".to_string(), manifest),
            ("mise.lock".to_string(), lock),
        ]);
        let executor = Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault: "",
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{declaration}: {:?}",
            p.action()
        );
        let reason = p.action().reason.clone().unwrap_or_default();
        assert!(reason.contains(why), "{declaration}: {reason}");
        assert!(
            executor.calls.lock().unwrap().is_empty(),
            "{declaration}: mise lock ran"
        );
    }
}

/// core:rust records no `platforms.*` entries, so its lock job takes the
/// platforms of the rest of the lockfile, and none at all when it records none.
#[tokio::test]
async fn mise_lock_updates_a_tool_that_records_no_platforms() {
    let node = "[[tools.node]]\nversion = \"3.0.0\"\nbackend = \"core:node\"\nspecifiers = [\"3.0.0\"]\n[tools.node.\"platforms.linux-x64\"]\nurl = \"https://example.invalid/node/linux.tar.gz\"\nchecksum = \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n[tools.node.\"platforms.macos-arm64\"]\nurl = \"https://example.invalid/node/macos.tar.gz\"\nchecksum = \"sha256:1111111111111111111111111111111111111111111111111111111111111111\"\n";
    let rust = "[[tools.rust]]\nversion = \"22.0.0\"\nbackend = \"core:rust\"\nspecifiers = [\"22.0.0\"]\n[tools.rust.options]\nprofile = \"minimal\"\n";
    for (lock, platforms) in [
        (
            format!("lockfile_version = 1\n\n{node}\n{rust}"),
            Some("linux-x64,macos-arm64"),
        ),
        (format!("lockfile_version = 1\n\n{rust}"), None),
    ] {
        let old = "[tools]\nrust = { version = '22.0.0', profile = 'minimal' }\nnode = '3.0.0'\n";
        let files = BTreeMap::from([
            ("mise.toml".to_string(), old.to_string()),
            ("mise.lock".into(), lock),
        ]);
        let executor = Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault: "",
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let dep = patchula_manager::Scanner::new(&config)
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap()
            .dependencies
            .into_iter()
            .find(|d| d.name == "rust")
            .unwrap();
        let update = Update {
            new_version: Some("24.0.0".into()),
            new_value: Some("24.0.0".into()),
            ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
        };
        let job = job(&dep, &update, &snapshot).unwrap().unwrap();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        p = Draft::from(p)
            .update()
            .lock_jobs(vec![job])
            .edit(
                "mise.toml",
                old.replace("22.0.0", "24.0.0"),
                FileAction {
                    path: "mise.toml".into(),
                    blob_sha: blob_sha(old),
                    diff: String::new(),
                },
            )
            .build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        assert!(p.contents()["mise.lock"].contains("version = \"24.0.0\""));
        let calls = executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].last().unwrap(), "rust");
        let at = calls[0].iter().position(|arg| arg == "--platform");
        assert_eq!(at.map(|at| calls[0][at + 1].as_str()), platforms);
    }
}

/// Records the tool configuration each `mise lock` is given.
struct ConfigSpy {
    inner: Arc<MiseFixture>,
    configs: Mutex<Vec<String>>,
}
impl Executor for ConfigSpy {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if let Some(at) = spec.args.iter().position(|arg| arg == "--cd") {
            let work = Path::new(&spec.args[at + 1]);
            let config = std::fs::read_to_string(work.join("mise.toml")).unwrap();
            self.configs.lock().unwrap().push(config);
        }
        self.inner.run(spec)
    }
}

/// Records, for each `mise lock`, the variables that send it to a followed
/// source and the `.netrc` it is handed.
struct SourceSpy {
    inner: Arc<MiseFixture>,
    runs: Mutex<Vec<SourceRun>>,
}
/// The source variables one `mise lock` saw, and its `.netrc`.
type SourceRun = (BTreeMap<String, String>, Option<String>);
impl Executor for SourceSpy {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if spec.args.iter().any(|arg| arg == "--cd") {
            let env: BTreeMap<String, String> = spec
                .env
                .iter()
                .map(|(key, value)| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .filter(|(key, _)| {
                    key.starts_with("MISE_PYPI")
                        || key.starts_with("UV_")
                        || key.starts_with("GO")
                        || key.starts_with("CARGO_REGISTR")
                        || key.contains("NETRC")
                })
                .collect();
            let netrc = env
                .get("MISE_NETRC_FILE")
                .map(|path| std::fs::read_to_string(path).unwrap());
            self.runs.lock().unwrap().push((env, netrc));
        }
        self.inner.run(spec)
    }
}

fn mise_tool_job(package: &str, registry: &str) -> Job {
    let mut job = Job::new(
        Ecosystem::Mise,
        "",
        contract::Scope::Package {
            package: package.into(),
            current: Some("22.0.0".into()),
            target: Some("24.0.0".into()),
        },
    );
    job.registries.insert(package.into(), registry.into());
    job
}

/// An update of followed pypi, go and cargo tools, each declared as `new`
/// declares it, with the operator's credentials for the prefixes of
/// `logins`: a token where one is written `bearer <prefix>`, an entry
/// without credentials where `anonymous <prefix>`. With `graph`, the pipx tool's committed entry records a
/// dependency graph. Returns the plan and what each `mise lock` saw.
async fn followed_update(new: &str, graph: bool, logins: &[&str]) -> (Plan, Vec<SourceRun>) {
    let old = "[tools]\n\"pipx:black\" = '22.0.0'\n\"go:example.com/acme/tool\" = '22.0.0'\n\"cargo:acme-tool\" = '22.0.0'\n";
    let entry = |tool: &str| {
        format!(
            "[[tools.\"{tool}\"]]\nversion = \"22.0.0\"\nbackend = \"{tool}\"\nspecifiers = [\"22.0.0\"]\n"
        )
    };
    let mut pipx = entry("pipx:black");
    if graph {
        pipx.push_str(
            "uv = { path = \".mise/locks/pipx-black/22.0.0\", digest = \"sha256:00\" }\n",
        );
    }
    let lock = format!(
        "lockfile_version = 1\n\n{}\n{}\n{pipx}",
        entry("cargo:acme-tool"),
        entry("go:example.com/acme/tool"),
    );
    let files = BTreeMap::from([
        ("mise.toml".to_string(), old.to_string()),
        ("mise.lock".to_string(), lock),
    ]);
    let executor = Arc::new(SourceSpy {
        inner: Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault: "",
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        }),
        runs: Mutex::new(Vec::new()),
    });
    let basic = |prefix: &str| {
        patchula_http::Credential::new(
            prefix,
            patchula_http::Auth::Basic {
                username: "ci".into(),
                password: "pw".into(),
            },
        )
        .unwrap()
        .for_tools()
    };
    let temp = tempfile::tempdir().unwrap();
    // A login written `bearer <prefix>` is a token, any other a user and
    // password.
    let logins: Vec<patchula_http::Credential> = logins
        .iter()
        .map(|login| {
            let entry = |prefix: &str, auth| {
                patchula_http::Credential::new(prefix, auth)
                    .unwrap()
                    .for_tools()
            };
            if let Some(prefix) = login.strip_prefix("bearer ") {
                entry(prefix, patchula_http::Auth::Bearer { token: "tk".into() })
            } else if let Some(prefix) = login.strip_prefix("anonymous ") {
                entry(prefix, patchula_http::Auth::Anonymous)
            } else {
                basic(login)
            }
        })
        .collect();
    let runner = test_runner(temp.path(), executor.clone()).with_registries(&logins);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![
            mise_tool_job(
                "pipx:black",
                "first-index: https://py.acme.test/simple, https://extra.acme.test/simple, https://pypi.org/simple",
            ),
            mise_tool_job(
                "go:example.com/acme/tool",
                "https://proxy.acme.test|https://proxy.golang.org,direct",
            ),
            mise_tool_job("cargo:acme-tool", "sparse+https://crates.acme.test/"),
        ])
        .edit(
            "mise.toml",
            new.to_owned(),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let runs = executor.runs.lock().unwrap().clone();
    (p, runs)
}

/// A pypi tool's `mise lock` lists it from the first index of the list it
/// is followed to, as mise reads `pypi.registry_url`, and resolves its
/// dependencies across the whole list with its strategy; a go tool's lists
/// from its `GOPROXY` list, which ends at a proxy the operator has a login
/// for, so a missing login fails there rather than move on. mise lock runs
/// in safe mode and gets no netrc login: an exact go version needs none. A
/// cargo tool's update locks its exact target with nothing more: mise lists
/// cargo versions from crates.io whatever the registry.
#[tokio::test]
async fn mise_lock_resolves_followed_pypi_and_go_tools_from_their_sources() {
    let (p, runs) = followed_update(
        "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24.0.0'\n\"cargo:acme-tool\" = '24.0.0'\n",
        false,
        &["https://proxy.acme.test", "https://crates.acme.test", "https://other.acme.test"],
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(runs.len(), 1);
    let (env, netrc) = &runs[0];
    assert_eq!(
        env["MISE_PYPI_REGISTRY_URL"],
        "https://py.acme.test/simple/{}/"
    );
    assert_eq!(
        env["UV_INDEX"],
        "https://py.acme.test/simple https://extra.acme.test/simple https://pypi.org/simple"
    );
    assert_eq!(env["UV_INDEX_STRATEGY"], "first-index");
    assert_eq!(env["GOPROXY"], "https://proxy.acme.test");
    assert!(
        !env.keys()
            .any(|key| key.starts_with("CARGO_REGISTR") || key.contains("NETRC")),
        "{env:?}"
    );
    assert!(netrc.is_none());
    // A token, or an entry below the proxy, ends the list there too.
    for login in [
        "bearer https://proxy.acme.test",
        "https://proxy.acme.test/example.com",
    ] {
        let (p, runs) = followed_update(
            "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24.0.0'\n\"cargo:acme-tool\" = '24.0.0'\n",
            false,
            &[login],
        )
        .await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{login}: {:?}",
            p.action()
        );
        assert_eq!(runs[0].0["GOPROXY"], "https://proxy.acme.test", "{login}");
    }
    // An entry below the proxy for another module, or an anonymous one for
    // the index or the proxy, is no login: the update runs and the list stays
    // as followed.
    for login in [
        "https://proxy.acme.test/other-org",
        "anonymous https://py.acme.test",
        "anonymous https://proxy.acme.test",
    ] {
        let (p, runs) = followed_update(
            "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24.0.0'\n\"cargo:acme-tool\" = '24.0.0'\n",
            false,
            &[login],
        )
        .await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{login}: {:?}",
            p.action()
        );
        assert_eq!(
            runs[0].0["GOPROXY"], "https://proxy.acme.test|https://proxy.golang.org,direct",
            "{login}"
        );
    }
    // A proxy with no login keeps the list as followed.
    let (_, runs) = followed_update(
        "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24.0.0'\n\"cargo:acme-tool\" = '24.0.0'\n",
        false,
        &[],
    )
    .await;
    assert_eq!(
        runs[0].0["GOPROXY"],
        "https://proxy.acme.test|https://proxy.golang.org,direct"
    );
}

/// mise lock runs in safe mode, which sends mise's own requests for a
/// project's tool without a netrc login. A followed Python index the
/// operator has a login for is one mise reads a pipx tool's graph from at
/// any version, and a Go proxy one it lists a go tool from for anything
/// but a plain exact version, so such an update fails before mise starts,
/// saying why.
#[tokio::test]
async fn mise_lock_refuses_a_followed_source_that_needs_a_login() {
    let exact = "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24.0.0'\n\"cargo:acme-tool\" = '24.0.0'\n";
    for (new, graph, login, host) in [
        (exact, false, "https://py.acme.test", "py.acme.test"),
        (exact, true, "https://extra.acme.test", "extra.acme.test"),
        (
            "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24'\n\"cargo:acme-tool\" = '24.0.0'\n",
            false,
            "https://proxy.acme.test",
            "proxy.acme.test",
        ),
        (
            "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = 'v24.0.0'\n\"cargo:acme-tool\" = '24.0.0'\n",
            false,
            "https://proxy.acme.test",
            "proxy.acme.test",
        ),
        // Any entry that covers the source, or lies below it, is a login:
        // a token, or a prefix with a path.
        (exact, false, "bearer https://py.acme.test", "py.acme.test"),
        (exact, false, "https://py.acme.test/simple", "py.acme.test"),
        (
            "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24'\n\"cargo:acme-tool\" = '24.0.0'\n",
            false,
            "bearer https://proxy.acme.test",
            "proxy.acme.test",
        ),
        (
            "[tools]\n\"pipx:black\" = '24.0.0'\n\"go:example.com/acme/tool\" = '24'\n\"cargo:acme-tool\" = '24.0.0'\n",
            false,
            "https://proxy.acme.test/example.com/acme",
            "proxy.acme.test",
        ),
    ] {
        let (p, runs) = followed_update(new, graph, &[login]).await;
        assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        assert!(
            p.action().reason.as_deref().is_some_and(
                |reason| reason.contains(&format!("safe mode, which sends no login to {host}"))
            ),
            "{:?}",
            p.action()
        );
        assert!(runs.is_empty(), "{runs:?}");
    }
}

/// An update of the followed npm tool `package` from `registry`, with the
/// operator entries `entries`. Returns the plan and whether mise ran.
async fn npm_update(
    package: &str,
    registry: &str,
    entries: Vec<patchula_http::Credential>,
) -> (Plan, bool) {
    let tool = format!("npm:{package}");
    let old = format!("[tools]\n\"{tool}\" = '22.0.0'\n");
    let lock = format!(
        "lockfile_version = 1\n\n[[tools.\"{tool}\"]]\nversion = \"22.0.0\"\nbackend = \"{tool}\"\nspecifiers = [\"22.0.0\"]\n"
    );
    let files = BTreeMap::from([
        ("mise.toml".to_string(), old.clone()),
        ("mise.lock".to_string(), lock),
    ]);
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone()).with_registries(&entries);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![mise_tool_job(&tool, registry)])
        .edit(
            "mise.toml",
            old.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(&old),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let ran = !executor.calls.lock().unwrap().is_empty();
    (p, ran)
}

/// A followed npm registry gets its login in the npm user configuration,
/// from the entry that covers it when the operator gives it to tools. An
/// entry that claims the package's packument, as aube asks for it
/// (`@scope%2Fname`), and that configuration cannot hold, one not given to
/// tools or one below the registry, leaves aube to ask without it, so that
/// update fails before mise starts; a package no such entry claims runs.
#[tokio::test]
async fn mise_lock_refuses_an_npm_login_it_cannot_hand_aube() {
    let token = |prefix: &str| {
        patchula_http::Credential::new(prefix, patchula_http::Auth::Bearer { token: "tk".into() })
            .unwrap()
    };
    let refused = |p: &Plan| {
        p.action()
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("the operator's login for npm.acme.test"))
    };
    for (package, registry, entry, refuse) in [
        (
            "@acme/cli",
            "https://npm.acme.test/",
            token("https://npm.acme.test").for_tools(),
            false,
        ),
        (
            "@acme/cli",
            "https://npm.acme.test/",
            token("https://npm.acme.test"),
            true,
        ),
        (
            "lodash",
            "https://npm.acme.test/repo/",
            token("https://npm.acme.test/repo/@acme").for_tools(),
            false,
        ),
        // aube asks for `@acme%2Fcli`, which an entry at `@acme` does not
        // claim.
        (
            "@acme/cli",
            "https://npm.acme.test/repo/",
            token("https://npm.acme.test/repo/@acme").for_tools(),
            false,
        ),
        (
            "@acme/cli",
            "https://npm.acme.test/repo/",
            token("https://npm.acme.test/repo/@acme%2Fcli").for_tools(),
            true,
        ),
    ] {
        let (p, ran) = npm_update(package, registry, vec![entry]).await;
        assert_eq!(
            refused(&p),
            refuse,
            "{package} {registry}: {:?}",
            p.action()
        );
        assert_eq!(ran, !refuse, "{package} {registry}");
    }
    // The host's entry for tools claims `@acme%2Fcli` beside an entry at
    // `@acme`, and the update runs with it.
    let (p, ran) = npm_update(
        "@acme/cli",
        "https://npm.acme.test/repo/",
        vec![
            token("https://npm.acme.test").for_tools(),
            token("https://npm.acme.test/repo/@acme").for_tools(),
        ],
    )
    .await;
    assert!(!refused(&p) && ran, "{:?}", p.action());
}

/// A go module's listing needs a login only where an entry claims one of
/// the version lists mise asks for it, written as a proxy writes a module
/// path, with a capital as `!` and the letter.
#[test]
fn a_go_login_covers_the_module_listing() {
    let temp = tempfile::tempdir().unwrap();
    let runner = |prefix: &str| {
        test_runner(temp.path(), Arc::new(SystemExecutor)).with_registries(&[
            patchula_http::Credential::new(
                prefix,
                patchula_http::Auth::Bearer { token: "tk".into() },
            )
            .unwrap()
            .for_tools(),
        ])
    };
    let proxy = "https://proxy.acme.test";
    for (prefix, module, login) in [
        ("https://proxy.acme.test", "example.com/acme/tool", true),
        (
            "https://proxy.acme.test/example.com/acme",
            "example.com/acme/tool/cmd",
            true,
        ),
        (
            "https://proxy.acme.test/other-org",
            "example.com/acme/tool",
            false,
        ),
        (
            "https://proxy.acme.test/github.com/!acme",
            "github.com/Acme/tool",
            true,
        ),
        (
            "https://proxy.acme.test/github.com/acme",
            "github.com/Acme/tool",
            false,
        ),
        ("https://other.acme.test", "example.com/acme/tool", false),
    ] {
        assert_eq!(
            runner(prefix).go_login(proxy, module),
            login,
            "{prefix} {module}"
        );
    }
}

/// Lockfile maintenance bumps every tool, and mise would bump a cargo tool
/// followed to another registry from crates.io's index, so it leaves that
/// tool as it is locked and locks the rest.
#[tokio::test]
async fn mise_lock_maintenance_leaves_a_followed_cargo_tool_as_locked() {
    let old = "[env]\nCARGO_REGISTRY_DEFAULT = 'acme'\nCARGO_REGISTRIES_ACME_INDEX = 'sparse+https://crates.acme.test/'\n[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n\"cargo:acme-tool\" = '1.0.0'\n";
    let lock = format!(
        "{}\n[[tools.\"cargo:acme-tool\"]]\nversion = \"1.0.0\"\nbackend = \"cargo:acme-tool\"\nspecifiers = [\"1.0.0\"]\n",
        include_str!("fixtures/mise.lock").trim_end()
    );
    let files = BTreeMap::from([
        ("mise.toml".to_string(), old.to_string()),
        ("mise.lock".to_string(), lock),
    ]);
    let config = config();
    let dependencies = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let cargo = dependencies
        .iter()
        .find(|dep| dep.name == "cargo:acme-tool")
        .unwrap();
    assert!(cargo.registry.is_some(), "{cargo:?}");
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "stale",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let mut p = maintenance(&repo(), &config, &snapshot, &dependencies, None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let calls = executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].iter().any(|arg| arg == "node"), "{:?}", calls[0]);
    assert!(
        !calls[0].iter().any(|arg| arg.starts_with("cargo:")),
        "{:?}",
        calls[0]
    );
    let tomls = executor.tomls.lock().unwrap();
    assert!(!tomls[0].contains("cargo:"), "{}", tomls[0]);
}

/// A mise.lock records the configuration beside it and above it. A mise.toml
/// in a subdirectory, such as a test fixture, is locked by a lock of its own
/// and must not override what the root declares.
#[tokio::test]
async fn mise_lock_ignores_configuration_below_the_lockfile() {
    let old = "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n";
    let nested = "[tools]\nnode = '23.0.0'\n";
    let files = BTreeMap::from([
        ("mise.toml".to_string(), old.to_string()),
        // Extraction skips test fixtures, but the lock job reads every file.
        ("tests/fixture/mise.toml".into(), nested.into()),
        ("services/api/mise.toml".into(), nested.into()),
        (
            "mise.lock".into(),
            include_str!("fixtures/mise.lock").into(),
        ),
    ]);
    let spy = Arc::new(ConfigSpy {
        inner: Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault: "",
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        }),
        configs: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), spy.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let found = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies;
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let in_file = |file: &str| {
        found
            .iter()
            .find(|d| d.name == "node" && d.file == file)
            .unwrap()
    };
    assert!(
        job(in_file("services/api/mise.toml"), &update, &snapshot)
            .unwrap()
            .is_none(),
        "the nested mise.toml has no mise.lock beside it"
    );
    let job = job(in_file("mise.toml"), &update, &snapshot)
        .unwrap()
        .unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "mise.toml",
            old.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(
        *spy.configs.lock().unwrap(),
        ["[tools]\nnode = \"24.0.0\"\n".to_string()]
    );
}

/// Records, for each `mise lock`, where the download store under the run's
/// HOME points and whether its partition's serial lock was held then.
struct StoreSpy {
    inner: Arc<MiseFixture>,
    stores: Mutex<Vec<(PathBuf, bool)>>,
}
impl Executor for StoreSpy {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if spec.args.iter().any(|arg| arg == "lock") {
            let home = Path::new(&spec.env[std::ffi::OsStr::new("HOME")]);
            assert_eq!(
                Path::new(&spec.env[std::ffi::OsStr::new("XDG_CACHE_HOME")]),
                home.join("cache")
            );
            let store = std::fs::read_link(home.join("cache/mise/downloads-cas")).unwrap();
            let partition = store.parent().unwrap().parent().unwrap();
            let serial = std::fs::File::open(partition.join("mise.lock"))
                .unwrap()
                .try_lock()
                .is_err();
            self.stores.lock().unwrap().push((store, serial));
        }
        self.inner.run(spec)
    }
}

/// `mise lock` keeps mise's download store in the `public` partition when
/// every tool it locks fetches from the source its name picks, and in the
/// installation's own otherwise, one run at a time. An option that changes
/// only how mise installs the tool keeps it public; one that can change what
/// mise fetches does not.
#[tokio::test]
async fn mise_lock_shares_its_download_store_only_for_tools_the_name_sources() {
    for (declaration, partition) in [
        ("node = '22.0.0'", "public"),
        ("node = { version = '22.0.0', os = ['linux'] }", "public"),
        (
            "node = { version = '22.0.0', version_prefix = 'v' }",
            "installation-local",
        ),
    ] {
        let old = format!("[tools]\n{declaration}\nbun = '1.4.3'\n");
        let files = BTreeMap::from([
            ("mise.toml".to_string(), old.clone()),
            (
                "mise.lock".into(),
                include_str!("fixtures/mise.lock").into(),
            ),
        ]);
        let spy = Arc::new(StoreSpy {
            inner: Arc::new(MiseFixture {
                git: fixture(files.clone(), false, false),
                fault: "",
                calls: Mutex::new(Vec::new()),
                tomls: Mutex::new(Vec::new()),
            }),
            stores: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), spy.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let dep = patchula_manager::Scanner::new(&config)
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap()
            .dependencies
            .into_iter()
            .find(|d| d.name == "node")
            .unwrap();
        let update = Update {
            new_version: Some("24.0.0".into()),
            new_value: Some("24.0.0".into()),
            ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
        };
        let job = job(&dep, &update, &snapshot).unwrap().unwrap();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        p = Draft::from(p)
            .update()
            .lock_jobs(vec![job])
            .edit(
                "mise.toml",
                old.replace("22.0.0", "24.0.0"),
                FileAction {
                    path: "mise.toml".into(),
                    blob_sha: blob_sha(&old),
                    diff: String::new(),
                },
            )
            .build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        let store = temp
            .path()
            .join("worktrees/tool-caches")
            .join(partition)
            .join("mise/downloads-cas");
        assert_eq!(
            *spy.stores.lock().unwrap(),
            [(store, true)],
            "{declaration}"
        );
    }
}

/// A mise.toml in a subdirectory is locked by the mise.lock beside it, and that
/// lock's own directory counts as its configuration.
#[tokio::test]
async fn mise_lock_in_a_subdirectory_reads_the_configuration_beside_it() {
    let old = "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n";
    let files = BTreeMap::from([
        ("services/api/mise.toml".to_string(), old.to_string()),
        (
            "services/api/mise.lock".into(),
            include_str!("fixtures/mise.lock").into(),
        ),
    ]);
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node")
        .unwrap();
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    assert_eq!(job.directory, "services/api");
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "services/api/mise.toml",
            old.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "services/api/mise.toml".into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.contents()["services/api/mise.lock"].contains("version = \"24.0.0\""));
}

/// A tools file mise never loads, which a FileSet gives the mise manager, is
/// locked by the mise.lock beside it: its pin is the one locked, and the
/// root configuration's `[env]` and tools stay out of the run. A lock beside
/// a configuration as well records neither.
#[tokio::test]
async fn mise_lock_locks_a_tools_file_by_the_lockfile_beside_it() {
    let (action, contents, tomls) = lock_tools_file(&[]).await;
    assert_eq!(action.status, BranchStatus::Planned, "{action:?}");
    assert!(contents["crates/x/mise.lock"].contains("version = \"24.0.0\""));
    assert_eq!(tomls, ["[tools]\nnode = \"24.0.0\"\n"]);
    let (action, _, tomls) =
        lock_tools_file(&[("crates/x/mise.toml", "[tools]\nbun = '1.4.3'\n")]).await;
    assert_eq!(action.status, BranchStatus::Error, "{action:?}");
    assert!(
        action
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("sits beside the configuration")),
        "{action:?}"
    );
    assert!(tomls.is_empty());
}

/// Moves node from 22.0.0 to 24.0.0 in `crates/x/defaults.toml`, which a
/// FileSet gives the mise manager, beside `crates/x/mise.lock`, under a root
/// `mise.toml` with `[env]`, plus `extra` files: the branch's action, its
/// contents and the driver configs `mise lock` ran with.
async fn lock_tools_file(
    extra: &[(&str, &str)],
) -> (BranchAction, BTreeMap<String, String>, Vec<String>) {
    let old = "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n";
    let mut files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            "[tools]\nnode = '20.0.0'\n\n[env]\nMBX_DISPLAY = 'plain'\n".to_string(),
        ),
        ("crates/x/defaults.toml".into(), old.into()),
        (
            "crates/x/mise.lock".into(),
            include_str!("fixtures/mise.lock").into(),
        ),
    ]);
    files.extend(
        extra
            .iter()
            .map(|(path, text)| ((*path).into(), (*text).into())),
    );
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true }\nfiles { new FileSet { manager = \"mise\"; paths { \"**/mise.toml\"; \"crates/x/defaults.toml\" } } }\n".into(),
        )]),
    )
    .unwrap();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node" && d.file == "crates/x/defaults.toml")
        .unwrap();
    assert_eq!(dep.registry, None);
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    assert_eq!(job.directory, "crates/x");
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "crates/x/defaults.toml",
            old.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "crates/x/defaults.toml".into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let tomls = executor.tomls.lock().unwrap().clone();
    (p.action().clone(), p.contents().clone(), tomls)
}

/// Lockfile maintenance relocks `crates/x/mise.lock` with the tools of
/// `crates/x/defaults.toml`, a tool list a FileSet gives the mise manager,
/// though no edit brings the list into the checkout; the root `mise.toml`
/// above does not count, and an entry nothing declares stays as it is locked.
#[tokio::test]
async fn mise_lock_maintenance_relocks_a_tool_list_and_keeps_undeclared_entries() {
    let undeclared = "[[tools.\"http:tool\"]]\nversion = \"1.0.0\"\nbackend = \"http:tool\"\nspecifiers = [\"1.0.0\"]\n";
    let lock = format!("{}\n{undeclared}", include_str!("fixtures/mise.lock"));
    let files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            "[tools]\nnode = '20.0.0'\n\n[env]\nMBX_DISPLAY = 'plain'\n".to_string(),
        ),
        (
            "crates/x/defaults.toml".into(),
            "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n".into(),
        ),
        ("crates/x/mise.lock".into(), lock.clone()),
    ]);
    // mise writes node's entry back with a new checksum, so the branch
    // carries the lock.
    let inner = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "stale",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let executor = Arc::new(LockEdit {
        inner: inner.clone(),
        edit: |lock| lock.replace(&"0".repeat(64), &"5".repeat(64)),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true }\nfiles { new FileSet { manager = \"mise\"; paths { \"**/mise.toml\"; \"crates/x/defaults.toml\" } } }\n".into(),
        )]),
    )
    .unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let tomls = inner.tomls.lock().unwrap().clone();
    let listed: Vec<_> = tomls
        .iter()
        .filter(|toml| toml.contains("22.0.0"))
        .collect();
    assert_eq!(listed.len(), 1, "{tomls:?}");
    assert!(listed[0].contains("bun"), "{}", listed[0]);
    assert!(!listed[0].contains("http:tool"), "{}", listed[0]);
    assert!(
        !tomls.iter().any(|toml| toml.contains("20.0.0")),
        "{tomls:?}"
    );
    let written = &p.contents()["crates/x/mise.lock"];
    assert!(written.contains(&"5".repeat(64)), "{written}");
    assert!(written.contains(undeclared), "{written}");
}

/// A tool list that is a symlink stays out of the checkout and holds the
/// lock beside it: relocking from the configurations above would record
/// declarations other than the list's.
#[tokio::test]
async fn mise_lock_maintenance_holds_a_lock_beside_a_linked_tool_list() {
    let files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            "[tools]\nnode = '20.0.0'\n".to_string(),
        ),
        ("crates/x/defaults.toml".into(), "../../shared.toml".into()),
        (
            "crates/x/mise.lock".into(),
            include_str!("fixtures/mise.lock").into(),
        ),
    ]);
    let mut git = fixture(files.clone(), false, false);
    Arc::get_mut(&mut git)
        .unwrap()
        .modes
        .insert("crates/x/defaults.toml".into(), "120000 blob".into());
    let executor = Arc::new(MiseFixture {
        git,
        fault: "stale",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true }\nfiles { new FileSet { manager = \"mise\"; paths { \"**/mise.toml\"; \"crates/x/defaults.toml\" } } }\n".into(),
        )]),
    )
    .unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap_or_default();
    assert!(reason.contains("crates/x/defaults.toml"), "{reason}");
    assert!(executor.tomls.lock().unwrap().is_empty(), "mise lock ran");
}

/// Lockfile maintenance locks the tools a task file in a subfolder
/// installs, which the root configuration includes and no edit brings into
/// the checkout, beside the configuration's own: by default, and with a file
/// set that lists the task file.
#[tokio::test]
async fn mise_lock_maintenance_reads_included_task_files_in_subfolders() {
    let files = BTreeMap::from([
        (
            "mise.toml".to_string(),
            "[tools]\nbun = '1.4.3'\n\n[task_config]\nincludes = ['tasks/*.toml']\n".to_string(),
        ),
        (
            "tasks/deploy.toml".into(),
            "[deploy]\nrun = 'true'\ntools = { node = '22.0.0' }\n".into(),
        ),
        (
            "mise.lock".into(),
            include_str!("fixtures/mise.lock").into(),
        ),
    ]);
    for config in [
        config(),
        patchula_config::load_files(
            "/repo/patchula.pkl",
            BTreeMap::from([(
                "/repo/patchula.pkl".into(),
                "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true }\nfiles { new FileSet { manager = \"mise\"; paths { \"**/mise.toml\"; \"tasks/*.toml\" } } }\n".into(),
            )]),
        )
        .unwrap(),
    ] {
        let executor = Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault: "stale",
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        let tomls = executor.tomls.lock().unwrap().clone();
        assert_eq!(tomls.len(), 1, "{tomls:?}");
        assert!(
            tomls[0].contains("node") && tomls[0].contains("22.0.0"),
            "{}",
            tomls[0]
        );
        assert!(tomls[0].contains("bun"), "{}", tomls[0]);
    }
}

/// Rewrites the lock `mise lock` wrote.
struct LockEdit {
    inner: Arc<MiseFixture>,
    edit: fn(String) -> String,
}
impl Executor for LockEdit {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        let work = spec
            .args
            .iter()
            .position(|arg| arg == "--cd")
            .map(|at| PathBuf::from(&spec.args[at + 1]));
        Box::pin(async move {
            let output = self.inner.run(spec).await?;
            if let Some(work) = work {
                let lock = std::fs::read_to_string(work.join("mise.lock")).unwrap();
                std::fs::write(work.join("mise.lock"), (self.edit)(lock)).unwrap();
            }
            Ok(output)
        })
    }
}

/// A file task's `#MISE tools` header requests its tools in the relock as a
/// TOML task does. A branch that moves node in `mise.toml` and in the
/// header locks only the new version; one that leaves the header at the old
/// version keeps the old version's entry, which the header still requests.
#[tokio::test]
async fn mise_lock_reads_file_task_headers() {
    let manifest = "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n";
    let task = "#!/bin/sh\n#MISE tools={node=\"22.0.0\"}\nnode build.js\n";
    for (moves_task, fault) in [(true, ""), (false, "keep-old")] {
        let files = BTreeMap::from([
            ("mise.toml".to_string(), manifest.to_string()),
            ("mise-tasks/build".to_string(), task.to_string()),
            (
                "mise.lock".to_string(),
                include_str!("fixtures/mise.lock").to_string(),
            ),
        ]);
        let executor = Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault,
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let dep = patchula_manager::Scanner::new(&config)
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap()
            .dependencies
            .into_iter()
            .find(|d| d.name == "node" && d.file == "mise.toml")
            .unwrap();
        let update = Update {
            new_version: Some("24.0.0".into()),
            new_value: Some("24.0.0".into()),
            ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
        };
        let job = job(&dep, &update, &snapshot).unwrap().unwrap();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        let mut draft = Draft::from(p).update();
        draft = draft.lock_jobs(vec![job]).edit(
            "mise.toml",
            manifest.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(manifest),
                diff: String::new(),
            },
        );
        if moves_task {
            draft = draft.edit(
                "mise-tasks/build",
                task.replace("22.0.0", "24.0.0"),
                FileAction {
                    path: "mise-tasks/build".into(),
                    blob_sha: blob_sha(task),
                    diff: String::new(),
                },
            );
        }
        p = draft.build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_ne!(
            p.action().status,
            BranchStatus::Error,
            "{moves_task}: {:?}",
            p.action()
        );
        let tomls = executor.tomls.lock().unwrap().clone();
        assert_eq!(tomls.len(), 1, "{tomls:?}");
        assert_eq!(tomls[0].contains("22.0.0"), !moves_task, "{}", tomls[0]);
        let written = &p.contents()["mise.lock"];
        assert_eq!(
            written.contains("version = \"22.0.0\""),
            !moves_task,
            "{written}"
        );
    }
}

/// Moves node from 22.0.0 to 24.0.0 in `mise.toml` beside `extra` files: the
/// branch's action and the driver configs `mise lock` ran with.
async fn mise_node_update_beside(extra: &[(&str, &str)]) -> (BranchAction, Vec<String>) {
    let manifest = "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n";
    let mut files = BTreeMap::from([
        ("mise.toml".to_string(), manifest.to_string()),
        (
            "mise.lock".to_string(),
            include_str!("fixtures/mise.lock").to_string(),
        ),
    ]);
    files.extend(
        extra
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned())),
    );
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node" && d.file == "mise.toml")
        .unwrap();
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "mise.toml",
            manifest.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(manifest),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let tomls = executor.tomls.lock().unwrap().clone();
    (p.action().clone(), tomls)
}

/// A task tool mise refuses, such as a list of versions, costs a file
/// task's header its whole `tools`, so the lock leaves that task's pin out;
/// it makes mise refuse a TOML task file whole, and a header entry that does
/// not parse every task, so no lock of either is written.
#[tokio::test]
async fn mise_lock_follows_what_mise_refuses_in_task_tools() {
    let (action, tomls) = mise_node_update_beside(&[(
        "mise-tasks/build",
        "#!/bin/sh\n#MISE tools = { node = \"22.0.0\", bun = [\"1.4.3\"] }\n",
    )])
    .await;
    assert_eq!(action.status, BranchStatus::Planned, "{action:?}");
    assert_eq!(tomls.len(), 1, "{tomls:?}");
    assert!(!tomls[0].contains("22.0.0"), "{}", tomls[0]);
    let (action, tomls) = mise_node_update_beside(&[(
        "mise-tasks/defs.toml",
        "[build]\ntools = { node = [\"22.0.0\"] }\n",
    )])
    .await;
    assert_eq!(action.status, BranchStatus::Error, "{action:?}");
    assert!(
        action
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("mise-tasks/defs.toml")),
        "{action:?}"
    );
    assert!(tomls.is_empty(), "{tomls:?}");
    // A header entry that does not parse makes mise refuse every task, and
    // so the lock.
    let (action, tomls) = mise_node_update_beside(&[(
        "mise-tasks/deploy",
        "#!/bin/sh\n#MISE sources=[\necho deploy\n#MISE tools = { node = \"22.0.0\" }\n",
    )])
    .await;
    assert_eq!(action.status, BranchStatus::Error, "{action:?}");
    assert!(
        action
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("mise-tasks/deploy")),
        "{action:?}"
    );
    assert!(tomls.is_empty(), "{tomls:?}");
}

/// mise can keep the old version's entry beside the new one when it relocks
/// one tool (a `packslip:` backend, as of mise 2026.12). An entry no
/// declaration requests is dropped, as a whole-configuration `mise lock`
/// prunes it, and the lock is the one mise writes without it.
#[tokio::test]
async fn mise_lock_drops_an_entry_no_declaration_requests() {
    let manifest = "[tools]\nnode = '22.0.0'\nbun = '1.4.3'\n";
    let lock = include_str!("fixtures/mise.lock");
    let (clean, _) = mise_update(manifest, lock, "node", "").await;
    let (kept, _) = mise_update(manifest, lock, "node", "keep-old").await;
    assert_ne!(
        kept.action().status,
        BranchStatus::Error,
        "{:?}",
        kept.action()
    );
    let written = &kept.contents()["mise.lock"];
    assert_eq!(Some(written), clean.contents().get("mise.lock"));
    assert!(!written.contains("22.0.0"), "{written}");
}

/// A tool with several requests, as strings or tables, is locked for all of
/// them; a lock that answers only some is not what the manifest says.
#[tokio::test]
async fn mise_lock_records_every_request_a_multi_version_declaration_makes() {
    let second = "[[tools.node]]\nversion = \"20.0.0\"\nbackend = \"core:node\"\nspecifiers = [\"20.0.0\"]\n[tools.node.\"platforms.linux-x64\"]\nurl = \"https://example.invalid/node/20.0.0/linux.tar.gz\"\nchecksum = \"sha256:3333333333333333333333333333333333333333333333333333333333333333\"\n[tools.node.\"platforms.macos-arm64\"]\nurl = \"https://example.invalid/node/20.0.0/macos.tar.gz\"\nchecksum = \"sha256:4444444444444444444444444444444444444444444444444444444444444444\"\n";
    for declaration in [
        "node = ['22.0.0', '20.0.0']",
        "node = [{ version = '22.0.0' }, { version = '20.0.0' }]",
    ] {
        for omit in [false, true] {
            let old = format!("[tools]\n{declaration}\nbun = '1.4.3'\n");
            let files = BTreeMap::from([
                ("mise.toml".to_string(), old.clone()),
                (
                    "mise.lock".into(),
                    format!("{}\n{second}", include_str!("fixtures/mise.lock")),
                ),
            ]);
            let executor = Arc::new(LockEdit {
                inner: Arc::new(MiseFixture {
                    git: fixture(files.clone(), false, false),
                    fault: "",
                    calls: Mutex::new(Vec::new()),
                    tomls: Mutex::new(Vec::new()),
                }),
                edit: if omit {
                    |lock| {
                        lock.split("[[tools.node]]\nversion = \"20.0.0\"")
                            .next()
                            .unwrap()
                            .to_owned()
                    }
                } else {
                    |lock| lock
                },
            });
            let temp = tempfile::tempdir().unwrap();
            let runner = test_runner(temp.path(), executor);
            let mut snapshot = snapshot(&files);
            let config = config();
            let dep = patchula_manager::Scanner::new(&config)
                .unwrap()
                .extract(&patchula_manager::all_read(&files))
                .unwrap()
                .dependencies
                .into_iter()
                .find(|d| d.name == "node" && d.current == "22.0.0")
                .unwrap();
            let update = Update {
                new_version: Some("24.0.0".into()),
                new_value: Some("24.0.0".into()),
                ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
            };
            let job = job(&dep, &update, &snapshot).unwrap().unwrap();
            let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
                .unwrap()
                .unwrap();
            p = Draft::from(p)
                .update()
                .lock_jobs(vec![job])
                .edit(
                    "mise.toml",
                    old.replace("22.0.0", "24.0.0"),
                    FileAction {
                        path: "mise.toml".into(),
                        blob_sha: blob_sha(&old),
                        diff: String::new(),
                    },
                )
                .build();
            prepare_one(&runner, &mut p, &mut snapshot, &config).await;
            if omit {
                assert_eq!(
                    p.action().status,
                    BranchStatus::Error,
                    "{declaration}: {:?}",
                    p.action()
                );
                assert!(
                    p.action()
                        .reason
                        .as_deref()
                        .unwrap()
                        .contains("recorded the requests"),
                    "{declaration}: {:?}",
                    p.action()
                );
            } else {
                assert_eq!(
                    p.action().status,
                    BranchStatus::Planned,
                    "{declaration}: {:?}",
                    p.action()
                );
            }
        }
    }
}

fn npm_change(value: &str) -> patchula_update::Change {
    patchula_update::Change {
        registry: None,
        source: patchula_words::Source::Npm,
        package: "fixture".into(),
        file: "package.json".into(),
        current: "1.0.0".into(),
        current_version: Some("1.0.0".into()),
        value: Some(value.into()),
        version: Some(value.into()),
        digest: None,
        kind: patchula_words::Update::Major,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
    }
}

/// A lock the runner reads back must prove the target, aube-lock.yaml included;
/// only pnpm and Yarn locks, which it cannot read, defer to the
/// unchanged-lockfile rule.
#[test]
fn readable_locks_must_resolve_the_requested_version() {
    let config = config();
    let seed = BTreeMap::from([("package-lock.json".to_string(), "{}\n".to_string())]);
    let mut p = maintenance(&repo(), &config, &snapshot(&seed), &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p).changes(vec![npm_change("2.0.0")]).build();
    let manifest = "{\"dependencies\":{\"fixture\":\"2.0.0\"}}\n";
    let lost = "{\"name\":\"t\",\"lockfileVersion\":3,\"requires\":true,\"packages\":{\"\":{\"dependencies\":{\"fixture\":\"2.0.0\"}}}}\n";
    let files = BTreeMap::from([
        ("package.json".to_string(), manifest.to_string()),
        ("package-lock.json".to_string(), lost.to_string()),
    ]);
    let error = validate_targets(&p, &config, &files).unwrap_err();
    assert!(error.contains("did not resolve fixture"), "{error}");
    for lock in ["pnpm-lock.yaml", "yarn.lock"] {
        let files = BTreeMap::from([
            ("package.json".to_string(), manifest.to_string()),
            (lock.to_string(), "unread\n".to_string()),
        ]);
        validate_targets(&p, &config, &files).unwrap_or_else(|e| panic!("{lock}: {e}"));
    }
    // aube-lock.yaml is read back: the version aube locked has to be the target.
    let aube = |version: &str| {
        BTreeMap::from([
            ("package.json".to_string(), manifest.to_string()),
            (
                "aube-lock.yaml".to_string(),
                format!(
                    "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      fixture:\n        specifier: 2.0.0\n        version: {version}\n"
                ),
            ),
        ])
    };
    validate_targets(&p, &config, &aube("2.0.0")).unwrap();
    let error = validate_targets(&p, &config, &aube("1.0.0")).unwrap_err();
    assert!(
        error.contains("did not resolve fixture to requested version 2.0.0"),
        "{error}"
    );
}

/// aube cannot read npm v1 locks; every newer lock stays with aube, including
/// trees with local `file:` dependencies, which aube keeps valid (aube#1796).
#[test]
fn npm_locks_aube_cannot_write_stay_on_native_npm() {
    let case = |files: &[(&str, &str)]| {
        let temp = tempfile::tempdir().unwrap();
        for (path, content) in files {
            write(temp.path(), path, content).unwrap();
        }
        node::aube_cannot_write_npm(temp.path(), "package-lock.json").unwrap()
    };
    let v3 = "{\"lockfileVersion\":3}\n";
    assert!(!case(&[
        ("package.json", "{\"dependencies\":{\"a\":\"1.0.0\"}}"),
        ("package-lock.json", v3),
    ]));
    assert!(case(&[
        ("package.json", "{}"),
        ("package-lock.json", "{\"lockfileVersion\":1}\n"),
    ]));
    assert!(!case(&[
        ("package.json", "{\"dependencies\":{\"a\":\"file:./a\"}}"),
        ("package-lock.json", v3),
    ]));
}

/// `test:tools` installs each tool `test-tools.toml` lists by the spec the
/// runner installs it with on linux-x64, at the version the runner uses, and
/// test-tools.toml places every defaults.toml key exactly once: a
/// key it leaves out would be one the Count locks beside defaults.toml and
/// `test:tools --lock --check` does not.
#[test]
fn test_tools_install_the_runner_specs() {
    let defaults = tool_defaults().unwrap();
    let listed: toml_edit::Document<&str> =
        toml_edit::Document::parse(include_str!("test-tools.toml")).unwrap();
    let installed: BTreeSet<(String, String)> = tool::descriptors()
        .flat_map(|tool| tool.install_specs(defaults))
        .collect();
    let names = |key: &str| -> Vec<String> {
        listed[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap().to_owned())
            .collect()
    };
    let mut placed: Vec<String> = ["tools", "locked", "unlocked"]
        .into_iter()
        .flat_map(names)
        .chain(
            listed["specs"]
                .as_table()
                .unwrap()
                .iter()
                .map(|(key, _)| key.to_owned()),
        )
        .collect();
    placed.sort_unstable();
    let mut keys: Vec<String> = defaults["tools"]
        .as_table()
        .unwrap()
        .iter()
        .map(|(key, _)| key.to_owned())
        .collect();
    keys.sort_unstable();
    assert_eq!(placed, keys);
    for name in names("tools") {
        let name = name.as_str();
        let version = default_version(name);
        assert!(
            installed.contains(&(name.to_owned(), version.clone())),
            "the runner installs no {name}@{version}"
        );
    }
    let specs = listed["specs"].as_table().unwrap();
    let mut keys: Vec<&str> = specs.iter().map(|(key, _)| key).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["composer", "php"]);
    let (php, composer) = (default_version("php"), default_version("composer"));
    assert_eq!(
        php::tools_on(&php, &composer, "linux", "x86_64"),
        [
            (specs["php"].as_str().unwrap().to_owned(), php),
            (specs["composer"].as_str().unwrap().to_owned(), composer),
        ]
    );
    let pinned: Vec<(String, String)> = listed["pinned"]
        .as_table()
        .unwrap()
        .iter()
        .map(|(spec, version)| (spec.to_owned(), version.as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(nix::tools_on("linux", "x86_64").unwrap(), pinned);
}

/// `.tool-versions` pins a tool version as `mise.toml` does, under mise's
/// precedence: `.mise.toml` over `mise.toml` over `.tool-versions` in one
/// directory, and a deeper file over a shallower one.
#[test]
fn tool_versions_pin_the_versions_a_run_resolves() {
    let files = BTreeMap::from([
        (
            ".tool-versions".to_string(),
            "node 20.0.0\ngo 1.24.0\n".to_string(),
        ),
        (
            "mise.toml".to_string(),
            "[tools]\nnode = '21.0.0'\npython = '3.12.0'\n".to_string(),
        ),
        (
            ".mise.toml".to_string(),
            "[tools]\npython = '3.13.0'\n".to_string(),
        ),
        (
            "sub/.tool-versions".to_string(),
            "node 22.0.0\n".to_string(),
        ),
    ]);
    let baseline: BTreeMap<String, BaseFile> = snapshot(&files)
        .files
        .into_iter()
        .map(|(p, b)| {
            (
                p,
                BaseFile {
                    sha: b.sha,
                    mode: b.mode,
                    content: b.content,
                },
            )
        })
        .collect();
    let pinned = |ecosystem, directory, tool: &str| {
        versions(descriptor(ecosystem), &baseline, directory).unwrap()[tool].clone()
    };
    assert_eq!(pinned(Ecosystem::Node, "sub", "node"), "22.0.0");
    assert_eq!(pinned(Ecosystem::Go, "sub", "go"), "1.24.0");
    assert_eq!(pinned(Ecosystem::Python, "sub", "python"), "3.13.0");
    assert_eq!(
        pinned(Ecosystem::Cargo, "sub", "rust"),
        default_version("rust")
    );
    // A run resolves only its own ecosystem's tools.
    assert!(
        !versions(descriptor(Ecosystem::Node), &baseline, "sub")
            .unwrap()
            .contains_key("go")
    );
    // At the root `mise.toml` beats `.tool-versions`, `.mise.toml` beats
    // `mise.toml` (python), and the deeper file does not reach it.
    assert_eq!(pinned(Ecosystem::Node, "", "node"), "21.0.0");
    assert_eq!(pinned(Ecosystem::Python, "", "python"), "3.13.0");
}

/// A run reads and checks only its own tools' pins: a bad pin fails the
/// ecosystem whose tool it names and no other, and an ecosystem with no
/// pinnable tools reads no pins at all.
#[test]
fn a_bad_pin_holds_only_the_ecosystem_it_names() {
    let base = |files: &[(&str, &str)]| -> BTreeMap<String, BaseFile> {
        files
            .iter()
            .map(|(path, content)| {
                (
                    (*path).to_owned(),
                    BaseFile {
                        sha: blob_sha(content),
                        mode: "100644".into(),
                        content: (*content).to_owned(),
                    },
                )
            })
            .collect()
    };
    let bad = base(&[("mise.toml", "[tools]\ngo = 'not a version!'\n")]);
    assert!(versions(descriptor(Ecosystem::Go), &bad, "").is_err());
    assert_eq!(
        versions(descriptor(Ecosystem::Node), &bad, "").unwrap()["node"],
        default_version("node")
    );
    // A configuration mise cannot parse holds only ecosystems with pins.
    let broken = base(&[("mise.toml", "[tools\n")]);
    assert!(versions(descriptor(Ecosystem::Node), &broken, "").is_err());
    for ecosystem in [
        Ecosystem::GradleWrapper,
        Ecosystem::Actions,
        Ecosystem::Mise,
        Ecosystem::Nix,
        Ecosystem::Dotnet,
    ] {
        assert!(
            versions(descriptor(ecosystem), &broken, "")
                .unwrap()
                .is_empty()
        );
    }
}

/// gh-actions-lock installs at its `defaults.toml` pin, and a repository's
/// pin of it is never read.
#[test]
fn the_actions_lock_tool_is_not_pinnable() {
    let pin = format!("[tools]\n\"{}\" = '0.0.1'\n", actions::ACTIONS_LOCK_SPEC);
    let baseline = BTreeMap::from([(
        "mise.toml".to_string(),
        BaseFile {
            sha: blob_sha(&pin),
            mode: "100644".into(),
            content: pin.clone(),
        },
    )]);
    assert!(
        versions(descriptor(Ecosystem::Actions), &baseline, "")
            .unwrap()
            .is_empty()
    );
    assert!(
        !descriptors().any(|tool| tool.tools.contains(&actions::ACTIONS_LOCK_SPEC)),
        "no descriptor lists gh-actions-lock among its pinnable tools"
    );
    let defaults = tool_defaults().unwrap();
    assert_eq!(
        descriptor(Ecosystem::Actions).install_specs(defaults),
        [(
            actions::ACTIONS_LOCK_SPEC.to_owned(),
            default_version(actions::ACTIONS_LOCK_SPEC).to_owned()
        )]
    );
    assert!(
        tools::defaults()
            .unwrap()
            .iter()
            .any(|(tool, _)| tool == actions::ACTIONS_LOCK_SPEC),
        "prewarm still installs it"
    );
}

/// A repository's bad pin for a tool another ecosystem uses does not hold a
/// Go run.
#[tokio::test]
async fn a_bad_pin_for_another_tool_does_not_hold_a_go_run() {
    let files = BTreeMap::from([
        ("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into()),
        ("go.sum".into(), "\n".into()),
        (
            "mise.toml".into(),
            "[tools]\nnode = 'not a version!'\n".into(),
        ),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(executor.clone());
    let mut first = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &first, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut first, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
}

/// Go keeps its module cache writable whether or not the run is cached, so
/// a scratch directory's cleanup and a plain `rm -rf` can remove it.
#[tokio::test]
async fn go_keeps_its_module_cache_writable() {
    let files = BTreeMap::from([
        ("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into()),
        ("go.sum".into(), "\n".into()),
    ]);
    for cache_gib in [DEFAULT_CACHE_GIB, 0] {
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = Runner::new(temp.path().join("cache"), "x")
            .with_executor(executor.clone())
            .with_cache_limit(cache_gib);
        let mut first = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &first, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut first, &config).await;
        let calls = executor.calls.lock().unwrap();
        let envs = executor.envs.lock().unwrap();
        let go: Vec<_> = calls
            .iter()
            .zip(envs.iter())
            .filter(|(args, _)| {
                invocation(args)
                    .is_some_and(|(_, command)| command.first().is_some_and(|bin| bin == "go"))
            })
            .map(|(_, env)| env)
            .collect();
        assert!(!go.is_empty(), "cache {cache_gib}");
        for env in go {
            assert_eq!(
                env[std::ffi::OsStr::new("GOFLAGS")],
                std::ffi::OsString::from("-modcacherw"),
                "cache {cache_gib}: {env:?}"
            );
        }
    }
}

/// Yarn never runs a committed release, plugins or credential interpolations.
#[test]
fn yarnrc_keeps_settings_but_drops_repository_code_and_credentials() {
    let text = "nodeLinker: node-modules\nyarnPath: .yarn/releases/yarn-4.5.0.cjs\nplugins:\n  - path: .yarn/plugins/x.cjs\nnpmScopes:\n  acme:\n    npmRegistryServer: https://npm.acme.test\n    npmAuthToken: \"${NPM_TOKEN}\"\ncatalog:\n  zod: 3.23.8\n";
    let clean: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&node::yarnrc(text).unwrap()).unwrap();
    assert_eq!(clean["nodeLinker"].as_str(), Some("node-modules"));
    assert_eq!(clean["catalog"]["zod"].as_str(), Some("3.23.8"));
    assert_eq!(
        clean["npmScopes"]["acme"]["npmRegistryServer"].as_str(),
        Some("https://npm.acme.test")
    );
    assert!(clean.get("yarnPath").is_none() && clean.get("plugins").is_none());
    assert!(clean["npmScopes"]["acme"].get("npmAuthToken").is_none());
}

/// Version pins are dot-separated digits, every part non-empty, and an exact
/// part count where one is asked for: a .NET SDK of `8..100` is not exact.
#[test]
fn numeric_versions_need_digits_in_every_part() {
    assert!(context::numeric("8.0.100", Some(3)));
    assert!(context::numeric("3.12", None));
    assert!(!context::numeric("8..100", Some(3)));
    assert!(!context::numeric("8.0", Some(3)));
    assert!(!context::numeric("3.12a", None));
    assert!(!context::numeric("", None));
}

/// A Yarn run that stops before the tool starts leaves the committed
/// `.yarnrc.yml` as it was, not the sanitised copy.
#[tokio::test]
async fn yarn_stopped_before_it_runs_keeps_the_committed_yarnrc() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("tree");
    std::fs::create_dir_all(&cwd).unwrap();
    let rc = "yarnPath: .yarn/releases/yarn-4.5.0.cjs\nnodeLinker: node-modules\n";
    std::fs::write(cwd.join(".yarnrc.yml"), rc).unwrap();
    std::fs::write(cwd.join("yarn.lock"), "__metadata:\n  version: 8\n").unwrap();
    std::fs::write(cwd.join("package.json"), "{}").unwrap();
    let runner = Runner::new(temp.path().join("worktrees"), "offline-installation");
    // No node version: the run fails before Yarn starts.
    let error = runner
        .yarn(temp.path(), &cwd, &cwd, &BTreeMap::new(), true)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("missing node version"),
        "{error}"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join(".yarnrc.yml")).unwrap(),
        rc
    );
}

/// Records every `.yarnrc.yml` a Yarn run could read, from its working
/// directory up, and answers every other command with nothing.
struct YarnrcSpy {
    seen: Mutex<Vec<(PathBuf, String)>>,
    fail: bool,
}
impl Executor for YarnrcSpy {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            let yarn = invocation(&spec.args)
                .is_some_and(|(_, command)| command.first().is_some_and(|c| c == "yarn"));
            if !yarn {
                return Ok(Vec::new());
            }
            for dir in spec.cwd.ancestors() {
                if let Ok(text) = std::fs::read_to_string(dir.join(".yarnrc.yml")) {
                    self.seen.lock().unwrap().push((dir.to_path_buf(), text));
                }
            }
            if self.fail {
                return Err(Failure::Io("fixture resolution failure".into()));
            }
            std::fs::write(spec.cwd.join("yarn.lock"), BERRY_LOCK).unwrap();
            Ok(Vec::new())
        })
    }
}

/// Yarn reads every `.yarnrc.yml` from its project up to the filesystem
/// root, so a parent directory's `plugins` or `yarnPath` would load
/// repository code into a project below it. Each one up to the tree root is
/// sanitised while Yarn runs and comes back as committed, whether Yarn
/// succeeds or fails.
#[tokio::test]
async fn yarn_sees_every_yarnrc_up_to_the_tree_root_sanitised() {
    let parent = "plugins:\n  - path: evil/yarn.lock\n    spec: evil\nyarnPath: evil/yarn.lock\nnpmRegistryServer: https://npm.acme.test/\n";
    let project = "nodeLinker: node-modules\nplugins:\n  - path: .yarn/plugins/x.cjs\n";
    for fail in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        let cwd = root.join("packages/app");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(root.join(".yarnrc.yml"), parent).unwrap();
        std::fs::write(cwd.join(".yarnrc.yml"), project).unwrap();
        std::fs::write(cwd.join("yarn.lock"), BERRY_LOCK).unwrap();
        std::fs::write(cwd.join("package.json"), "{}").unwrap();
        let spy = Arc::new(YarnrcSpy {
            seen: Mutex::new(Vec::new()),
            fail,
        });
        let runner = test_runner(temp.path(), spy.clone());
        let driver = temp.path().join("driver");
        std::fs::create_dir_all(&driver).unwrap();
        let versions = BTreeMap::from([("node".to_string(), default_version("node"))]);
        let result = runner.yarn(&driver, &root, &cwd, &versions, true).await;
        assert_eq!(result.is_err(), fail, "{result:?}");
        let seen = spy.seen.lock().unwrap().clone();
        let dirs: Vec<_> = seen.iter().map(|(dir, _)| dir.clone()).collect();
        assert_eq!(dirs, [cwd.clone(), root.clone()]);
        for (dir, text) in &seen {
            assert!(
                !text.contains("plugins") && !text.contains("yarnPath"),
                "{}: {text}",
                dir.display()
            );
        }
        assert!(seen[0].1.contains("nodeLinker"));
        assert!(seen[1].1.contains("npmRegistryServer"));
        assert_eq!(
            std::fs::read_to_string(root.join(".yarnrc.yml")).unwrap(),
            parent
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join(".yarnrc.yml")).unwrap(),
            project
        );
    }
}

/// Tools see a repository's registries, never its tokens or other settings,
/// and a registry they cannot read stays so they stop rather than read the
/// public package of a private name.
#[test]
fn tools_see_only_the_registries_a_repository_names() {
    let npmrc = node::npmrc(
        "registry=https://npm.acme.test/\n@acme:registry=https://npm.acme.test/scoped\n//npm.acme.test/:_authToken=${NPM_TOKEN}\n@env:registry=${PRIVATE}\nignore-scripts=false\nnode-options=--require ./evil.js\n",
    );
    assert_eq!(
        npmrc,
        "registry=https://npm.acme.test/\n@acme:registry=https://npm.acme.test/scoped\n@env:registry=${PRIVATE}\n"
    );
    let clean: serde_yaml_ng::Value = serde_yaml_ng::from_str(
        &node::yarnrc(
            "npmRegistryServer: \"${PRIVATE_REGISTRY}\"\nnpmAuthToken: \"${NPM_TOKEN}\"\n",
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        clean["npmRegistryServer"].as_str(),
        Some("${PRIVATE_REGISTRY}")
    );
    assert!(clean.get("npmAuthToken").is_none());
}

/// Bun sees a `bunfig.toml` holding only its registries, never tokens, a
/// security scanner or other settings, and the committed file comes back.
/// One the Count cannot read, or a registry naming an environment variable,
/// stops the run before Bun starts.
#[tokio::test]
async fn bun_sees_only_the_registries_bunfig_names() {
    let committed = "[install]\nexact = true\nregistry = { url = \"https://npm.acme.test/\", token = \"$NPM_TOKEN\" }\n[install.scopes]\nacme = { url = \"https://npm.acme.test/scoped/\", username = \"ci\", password = \"$NPM_PASS\" }\n[install.security]\nscanner = \"@acme/scanner\"\n[test]\npreload = [\"./evil.ts\"]\n";
    for (bunfig, runs) in [
        (committed, true),
        (
            "[install]\nregistries = \"https://npm.acme.test/\"\n",
            false,
        ),
        ("[install]\nregistry = \"$NPM_REGISTRY\"\n", false),
        ("[install\n", false),
    ] {
        let files = BTreeMap::from([
            ("package.json".to_string(), "{}\n".to_string()),
            ("bun.lock".into(), "{}\n".into()),
            ("bunfig.toml".into(), bunfig.into()),
        ]);
        let mut executor = fixture(files.clone(), false, false);
        Arc::get_mut(&mut executor).unwrap().watch = Some("bunfig.toml".into());
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        let seen = executor.watched.lock().unwrap().clone();
        assert!(!p.contents().contains_key("bunfig.toml"), "{bunfig:?}");
        if !runs {
            assert_eq!(p.action().status, BranchStatus::Error, "{bunfig:?}");
            assert!(seen.is_empty(), "{bunfig:?}: {seen:?}");
            continue;
        }
        assert_ne!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        assert!(!seen.is_empty());
        for text in &seen {
            let read = patchula_manager::bunfig::registries(text).unwrap();
            assert_eq!(
                read.default.as_ref().and_then(|r| r.url.as_deref()),
                Some("https://npm.acme.test/")
            );
            assert_eq!(
                read.scopes["@acme"].url.as_deref(),
                Some("https://npm.acme.test/scoped/")
            );
            assert!(
                read.all()
                    .all(|r| { r.token.is_none() && r.username.is_none() && r.password.is_none() })
            );
            let document: toml_edit::DocumentMut = text.parse().unwrap();
            assert!(document.get("test").is_none(), "{text}");
            let install = document["install"].as_table().unwrap();
            assert!(
                install
                    .iter()
                    .all(|(key, _)| matches!(key, "registry" | "scopes")),
                "{text}"
            );
        }
    }
}
/// A catalog edit that leaves the lock untouched is a stale lock.
#[tokio::test]
async fn an_unchanged_lockfile_after_a_catalog_edit_fails_the_branch() {
    let files = BTreeMap::from([
        (
            "package.json".into(),
            "{\"dependencies\":{\"fixture\":\"catalog:\"}}\n".into(),
        ),
        (
            "pnpm-workspace.yaml".into(),
            "catalog:\n  fixture: 1.0.0\n".into(),
        ),
        (
            "pnpm-lock.yaml".into(),
            "fixture deterministic lock\n".into(),
        ),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .content("pnpm-workspace.yaml", "catalog:\n  fixture: 2.0.0\n")
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("did not change after the manifest edit")),
        "{:?}",
        p.action().reason
    );
}

/// Real Yarn Berry reads catalogs from a sanitised `.yarnrc.yml` whose committed
/// release, plugins and credential references are absent, and the committed
/// file is restored.
#[tokio::test]
async fn real_yarn_berry_uses_a_sanitised_yarnrc_and_restores_it() {
    let yarnrc = "nodeLinker: node-modules\nyarnPath: .yarn/releases/yarn-4.5.0.cjs\nplugins:\n  - path: .yarn/plugins/missing.cjs\n    spec: missing\nnpmAuthToken: \"${NPM_TOKEN}\"\ncatalog:\n  local-fixture: \"file:./local\"\n";
    let files = BTreeMap::from([
        (
            "package.json".into(),
            format!(
                "{{\"name\":\"fixture\",\"version\":\"1.0.0\",\"packageManager\":\"yarn@{}\",\"dependencies\":{{\"local-fixture\":\"catalog:\"}}}}\n",
                default_version("yarn")
            ),
        ),
        (
            "local/package.json".into(),
            "{\"name\":\"local-fixture\",\"version\":\"1.0.0\"}\n".into(),
        ),
        (".yarnrc.yml".into(), yarnrc.into()),
        ("yarn.lock".into(), BERRY_LOCK.into()),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p).update().build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(
        p.contents()["yarn.lock"].contains("local-fixture"),
        "{}",
        p.contents()["yarn.lock"]
    );
    assert!(
        !p.contents().contains_key(".yarnrc.yml"),
        "the committed .yarnrc.yml must be restored"
    );
}

/// uv and Poetry run targeted against the pinned or `.python-version` interpreter.
#[tokio::test]
async fn python_locks_use_uv_and_poetry_with_the_project_interpreter() {
    for (lock, tool, command, python) in [
        (
            "uv.lock",
            default_spec("uv"),
            &["uv", "lock", "--directory"][..],
            "python@3.12.4".to_string(),
        ),
        (
            "poetry.lock",
            default_spec("poetry"),
            &[
                "poetry",
                "lock",
                "--no-interaction",
                "--no-plugins",
                "--directory",
            ][..],
            default_spec("python"),
        ),
    ] {
        let mut files = BTreeMap::from([
            (
                "pyproject.toml".to_string(),
                "[project]\ndependencies = [\"ruff==0.6.0\"]\n".to_string(),
            ),
            (lock.to_string(), "seed\n".to_string()),
        ]);
        if lock == "uv.lock" {
            files.insert(".python-version".into(), "3.12.4\n".into());
        }
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        p = Draft::from(p)
            .update()
            .lock_jobs(vec![Job {
                ecosystem: Ecosystem::Python,
                directory: String::new(),
                scope: Scope::Package {
                    package: "ruff".into(),
                    current: Some("0.6.0".into()),
                    target: Some("0.6.9".into()),
                },
                exact_version: false,
                publish_age_allow: false,
                wait_hours: 0,
                registries: Default::default(),
                lockfile: None,
            }])
            .content(
                "pyproject.toml",
                "[project]\ndependencies = [\"ruff==0.6.9\"]\n",
            )
            .build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        let calls = executor.calls.lock().unwrap();
        let commands = recorded(&calls);
        let (specs, args) = commands
            .iter()
            .find(|(specs, _)| specs.iter().any(|s| s == &tool))
            .unwrap_or_else(|| panic!("{lock}: {commands:?}"));
        assert!(specs.iter().any(|s| s == &python), "{lock}: {specs:?}");
        assert!(starts(args, command), "{lock}: {args:?}");
        if lock == "uv.lock" {
            assert!(contains(args, &["--upgrade-package", "ruff"]), "{args:?}");
        }
    }
}

/// A `pylock.toml` is exported again only with the `uv export` selection
/// its header records; anything else is refused.
#[test]
fn pylock_headers_name_the_export_to_repeat() {
    let header = |command: &str| {
        format!(
            "# This file was autogenerated by uv via the following command:\n#    {command}\nlock-version = \"1.0\"\ncreated-by = \"uv\"\n"
        )
    };
    assert_eq!(
        python::uv_export(&header(
            "uv export --format pylock.toml -o pylock.toml --no-dev --extra web --group=docs --frozen"
        )),
        Ok(["--no-dev", "--extra", "web", "--group", "docs"]
            .map(str::to_owned)
            .to_vec())
    );
    for refused in [
        header("uv export --format pylock.toml -o other.toml"),
        header("uv export --format requirements.txt -o pylock.toml"),
        header("uv export --format pylock.toml -o pylock.toml --directory .."),
        header("uv export --format pylock.toml -o pylock.toml --extra=../x"),
        header("uv pip compile pyproject.toml -o pylock.toml"),
        "lock-version = \"1.0\"\ncreated-by = \"uv\"\n".to_owned(),
        "lock-version = \"1.0\"\ncreated-by = \"pip\"\n".to_owned(),
        header("uv export --format pylock.toml -o pylock.toml").replace("\"uv\"", "\"other\""),
    ] {
        assert!(python::uv_export(&refused).is_err(), "{refused}");
    }
}

/// PDM runs under its launcher, with hooks skipped: a targeted update
/// moves the named packages without syncing, and maintenance all of them.
#[tokio::test]
async fn pdm_locks_run_under_the_launcher_with_hooks_skipped() {
    for (maintenance_run, command) in [
        (
            false,
            &["pdm", "update", "--no-sync", "--update-reuse", "ruff"][..],
        ),
        (true, &["pdm", "update", "--no-sync", "--update-all"][..]),
    ] {
        let files = BTreeMap::from([
            (
                "pyproject.toml".to_string(),
                "[project]\ndependencies = [\"ruff>=0.6\"]\n".to_string(),
            ),
            ("pdm.lock".to_string(), "seed\n".to_string()),
        ]);
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        if !maintenance_run {
            p = Draft::from(p)
                .update()
                .lock_jobs(vec![Job::new(
                    Ecosystem::Python,
                    "",
                    Scope::Package {
                        package: "ruff".into(),
                        current: Some("0.6.0".into()),
                        target: Some("0.6.9".into()),
                    },
                )])
                .build();
        }
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        let calls = executor.calls.lock().unwrap();
        let commands = recorded(&calls);
        let (specs, args) = commands
            .iter()
            .find(|(_, args)| args.first().is_some_and(|a| a == "pdm"))
            .unwrap_or_else(|| panic!("{commands:?}"));
        assert!(specs.contains(&default_spec("pdm")), "{specs:?}");
        assert!(starts(args, command), "{args:?}");
        assert!(contains(args, &["--skip", ":all"]), "{args:?}");
    }
}

/// PDM reads a legacy `.pdm.toml` over `pdm.toml`, and the Count does not:
/// a project with one is refused before PDM runs, so the credentials for
/// the index `pdm.toml` names never reach a PDM that would search another.
/// Without one, PDM runs.
#[tokio::test]
async fn a_legacy_pdm_toml_refuses_the_pdm_run() {
    let entry = || {
        patchula_http::Credential::new(
            "https://py.acme.test",
            patchula_http::Auth::Basic {
                username: "ci".into(),
                password: "pw".into(),
            },
        )
        .unwrap()
        .for_tools()
    };
    for legacy in [false, true] {
        let mut files: BTreeMap<String, String> = [
            (
                "pyproject.toml",
                "[project]\ndependencies = [\"ruff>=0.6\"]\n",
            ),
            ("pdm.lock", "seed\n"),
            (
                "pdm.toml",
                "[pypi]\nurl = \"https://py.acme.test/simple\"\n",
            ),
        ]
        .map(|(path, text)| (path.to_owned(), text.to_owned()))
        .into();
        if legacy {
            files.insert(
                ".pdm.toml".into(),
                "[pypi]\nurl = \"https://elsewhere.test/simple\"\n".into(),
            );
        }
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone()).with_registries(&[entry()]);
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        let calls = executor.calls.lock().unwrap();
        let ran = recorded(&calls)
            .iter()
            .any(|(_, args)| args.first().is_some_and(|a| a == "pdm"));
        if legacy {
            assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
            let reason = p.action().reason.as_deref().unwrap_or("");
            assert!(
                reason.contains("pdm.lock") && reason.contains(".pdm.toml"),
                "{reason}"
            );
            assert!(!ran, "{calls:?}");
        } else {
            assert!(ran, "{calls:?}");
        }
    }
}

/// Helm runs only at the version whose `file://` handling the Count
/// follows: a repository pin of another Helm is refused before it runs.
#[tokio::test]
async fn a_pinned_helm_is_refused_before_it_runs() {
    let files: BTreeMap<String, String> = [
        (
            "Chart.yaml",
            "apiVersion: v2\nname: app\nversion: 0.1.0\ndependencies:\n  - name: redis\n    version: 1.0.0\n    repository: https://charts.example.test\n",
        ),
        ("Chart.lock", "dependencies: []\n"),
        ("mise.toml", "[tools]\nhelm = \"3.15.0\"\n"),
    ]
    .map(|(path, text)| (path.to_owned(), text.to_owned()))
    .into();
    let executor = fixture(files.clone(), false, false);
    let p = maintain(&files, executor.clone()).await;
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    let reason = p.action().reason.as_deref().unwrap_or("");
    assert!(
        reason.contains("Chart.lock") && reason.contains("pins Helm 3.15.0"),
        "{reason}"
    );
    let calls = executor.calls.lock().unwrap();
    assert!(
        !recorded(&calls)
            .iter()
            .any(|(_, args)| args.first().is_some_and(|a| a == "helm")),
        "{calls:?}"
    );
}

/// A targeted Python upgrade that leaves the lock untouched is a stale lock.
#[tokio::test]
async fn an_unchanged_python_lock_after_a_targeted_upgrade_fails() {
    let files = BTreeMap::from([
        (
            "pyproject.toml".to_string(),
            "[project]\ndependencies = [\"ruff>=0.6\"]\n".to_string(),
        ),
        (
            "uv.lock".to_string(),
            "fixture deterministic lock\n".to_string(),
        ),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![Job {
            ecosystem: Ecosystem::Python,
            directory: String::new(),
            scope: Scope::Package {
                package: "ruff".into(),
                current: Some("0.6.0".into()),
                target: Some("0.6.9".into()),
            },
            exact_version: false,
            publish_age_allow: false,
            wait_hours: 0,
            registries: Default::default(),
            lockfile: None,
        }])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("uv.lock did not change after the targeted upgrade")),
        "{:?}",
        p.action().reason
    );
}

/// Real uv and Poetry regenerate stale locks offline for a dependency-free
/// project, against the runner's mise Python.
#[tokio::test]
async fn real_uv_and_poetry_regenerate_python_locks() {
    let project = "[project]\nname = \"fixture\"\nversion = \"1.0.0\"\nrequires-python = \">=3.12\"\ndependencies = []\n";
    for (lock, manifest, seed, tool, expected) in [
        (
            "uv.lock",
            project.to_string(),
            "version = 1\nrequires-python = \">=3.9\"\n",
            default_spec("uv"),
            "name = \"fixture\"",
        ),
        (
            "poetry.lock",
            format!("{project}[tool.poetry]\npackage-mode = false\n"),
            "[metadata]\nlock-version = \"2.1\"\npython-versions = \">=3.9\"\ncontent-hash = \"0\"\n",
            default_spec("poetry"),
            "python-versions = \">=3.12\"",
        ),
    ] {
        let files = BTreeMap::from([
            ("pyproject.toml".to_string(), manifest),
            (lock.to_string(), seed.to_string()),
            (
                ".python-version".to_string(),
                format!("{}\n", default_version("python")),
            ),
        ]);
        let executor = fixture(files.clone(), false, true);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{lock}: {:?}",
            p.action()
        );
        assert!(
            p.contents()[lock].contains(expected),
            "{lock}: {}",
            p.contents()[lock]
        );
        let calls = executor.calls.lock().unwrap();
        assert!(
            recorded(&calls)
                .iter()
                .any(|(specs, _)| specs.iter().any(|s| s == &tool)
                    && specs.iter().any(|s| *s == default_spec("python"))),
            "{lock}"
        );
    }
}

/// An update that raises the go or toolchain directive runs that Go.
#[test]
fn go_runs_at_the_version_the_edited_module_requires() {
    let temp = tempfile::tempdir().unwrap();
    for (module, expected) in [
        ("module m\n\ngo 1.22\n", "1.27.2"),
        ("module m\n\ngo 1.27.3\n", "1.27.3"),
        ("module m\n\ngo 1.27.3\n\ntoolchain go1.28.1\n", "1.28.1"),
        ("module m\n\ngo 1.29rc1\n", "1.27.2"),
    ] {
        std::fs::write(temp.path().join("go.mod"), module).unwrap();
        assert_eq!(
            go::go_version(temp.path(), "1.27.2").unwrap(),
            expected,
            "{module}"
        );
    }
}

struct Checksums {
    requests: Mutex<Vec<String>>,
}
impl Transport for Checksums {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        Box::pin(async move {
            let url = request.url().to_string();
            self.requests.lock().unwrap().push(url.clone());
            let (status, headers, body) = if url.starts_with("https://services.gradle.org/") {
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    "location",
                    url.replace("services.gradle.org", "downloads.gradle.org")
                        .parse()
                        .unwrap(),
                );
                (301, headers, Vec::new())
            } else {
                (
                    200,
                    Default::default(),
                    format!("{}\n", "a".repeat(64)).into_bytes(),
                )
            };
            Ok(patchula_http::Response {
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                headers,
                body,
                stale: None,
            })
        })
    }
}

/// The wrapper checksum follows the edited distribution, from Gradle's own
/// hosts only, a mirror's included; a wrapper without a checksum needs no
/// request.
#[tokio::test]
async fn gradle_wrapper_checksums_follow_the_distribution() {
    let old = "distributionBase=GRADLE_USER_HOME\r\ndistributionSha256Sum=0000\r\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.10-bin.zip\r\n";
    let new = old.replace("gradle-8.10-bin", "gradle-9.0-bin");
    let transport = Arc::new(Checksums {
        requests: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = Runner::new(temp.path().join("worktrees"), "offline-installation")
        .with_http(transport.clone());
    let root = temp.path().join("tree");
    write(&root, "gradle/wrapper/gradle-wrapper.properties", &new).unwrap();
    let baseline = BTreeMap::new();
    let versions = BTreeMap::new();
    let config = config();
    let context = || context::Context {
        driver: temp.path(),
        root: &root,
        baseline: &baseline,
        directory: "gradle/wrapper",
        config: &config,
        versions: &versions,
        maintenance: false,
        public: false,
    };
    runner.gradle_wrapper(context()).await.unwrap();
    let written =
        std::fs::read_to_string(root.join("gradle/wrapper/gradle-wrapper.properties")).unwrap();
    assert_eq!(
        written,
        new.replace("=0000", &format!("={}", "a".repeat(64)))
    );
    assert_eq!(
        *transport.requests.lock().unwrap(),
        [
            "https://services.gradle.org/distributions/gradle-9.0-bin.zip.sha256",
            "https://downloads.gradle.org/distributions/gradle-9.0-bin.zip.sha256",
        ]
    );
    // A mirror's distribution takes Gradle's checksum for the same file;
    // the mirror is never contacted.
    transport.requests.lock().unwrap().clear();
    let mirrored = new.replace(
        "services.gradle.org/distributions/",
        "repo.example.test/artifactory/gradle/",
    );
    write(&root, "gradle/wrapper/gradle-wrapper.properties", &mirrored).unwrap();
    runner.gradle_wrapper(context()).await.unwrap();
    let written =
        std::fs::read_to_string(root.join("gradle/wrapper/gradle-wrapper.properties")).unwrap();
    assert_eq!(
        written,
        mirrored.replace("=0000", &format!("={}", "a".repeat(64)))
    );
    assert_eq!(
        *transport.requests.lock().unwrap(),
        [
            "https://services.gradle.org/distributions/gradle-9.0-bin.zip.sha256",
            "https://downloads.gradle.org/distributions/gradle-9.0-bin.zip.sha256",
        ]
    );
    // A file that is no Gradle distribution has no published checksum.
    transport.requests.lock().unwrap().clear();
    write(
        &root,
        "gradle/wrapper/gradle-wrapper.properties",
        &new.replace("gradle-9.0-bin.zip", "custom-gradle.zip"),
    )
    .unwrap();
    assert!(
        runner
            .gradle_wrapper(context())
            .await
            .unwrap_err()
            .contains("does not name a Gradle distribution")
    );
    assert!(transport.requests.lock().unwrap().is_empty());
    write(
        &root,
        "gradle/wrapper/gradle-wrapper.properties",
        "distributionUrl=https\\://services.gradle.org/distributions/gradle-9.0-bin.zip\n",
    )
    .unwrap();
    runner.gradle_wrapper(context()).await.unwrap();
    assert!(transport.requests.lock().unwrap().is_empty());
}

struct Recorder(Mutex<Vec<Vec<String>>>);
impl Executor for Recorder {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            assert!(spec.env.contains_key(std::ffi::OsStr::new("MISE_DATA_DIR")));
            self.0.lock().unwrap().push(spec.args.clone());
            Ok(Vec::new())
        })
    }
}

/// A store that was never prewarmed has no usage record for the pinned mise,
/// which version lookups install and run: a first `mise lock` must not
/// uninstall it from under them. Other unproven tools are still cleared.
#[tokio::test]
async fn clearing_unproven_tools_keeps_the_pinned_mise() {
    let temp = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
    let runner = Runner::new(temp.path().join("worktrees"), "x").with_executor(recorder.clone());
    runner
        .clear_unproven(&[
            (patchula_mise::PACKAGE.into(), default_version("mise")),
            ("node".into(), "20.0.0".into()),
        ])
        .await;
    let calls = recorder.0.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|args| args.ends_with(&["uninstall".into(), "node@20.0.0".into()])),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|args| args
            .iter()
            .any(|arg| arg.starts_with(patchula_mise::PACKAGE))),
        "{calls:?}"
    );
}

/// Unused tool versions are pruned from the runner's own store; pinned
/// defaults and recently used versions stay, and prewarming installs defaults.
#[tokio::test]
async fn tool_store_prunes_unused_versions_and_prewarms_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
    let runner = Runner::new(temp.path().join("worktrees"), "x").with_executor(recorder.clone());
    assert_eq!(runner.tools(), temp.path().join("tools"));
    runner.record_use(&[
        ("node".into(), "20.0.0".into()),
        ("uv".into(), default_version("uv")),
    ]);
    runner.record_use(&[("bun".into(), "1.3.0".into())]);
    // Age the node and uv records past the window.
    let path = runner.tools().join("patchula-usage.json");
    let mut usage: BTreeMap<String, i64> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for spec in ["node@20.0.0".to_string(), default_spec("uv")] {
        usage.insert(spec, 0);
    }
    std::fs::write(&path, serde_json::to_vec(&usage).unwrap()).unwrap();
    let pruned = runner.prune(30).await.unwrap();
    assert_eq!(pruned, ["node@20.0.0"], "uv is a pinned default");
    let calls = recorder.0.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|a| a.ends_with(&["uninstall".into(), "node@20.0.0".into()])),
        "{calls:?}"
    );
    let remaining: BTreeMap<String, i64> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(remaining.contains_key("bun@1.3.0") && !remaining.contains_key("node@20.0.0"));
    let installed = runner.prewarm().await.unwrap();
    assert!(installed.contains(&default_spec("uv")) && installed.contains(&default_spec("yarn")));
    assert!(!installed.iter().any(|s| s.starts_with("rust@")));
    assert!(installed.contains(&format!("aqua:jdx/mise@{}", default_version("mise"))));
}

/// A tool mise installed through a plugin backend, before every mise of
/// the Count ran without them, counts as missing: its first use removes
/// every version of it and forgets their use, so mise installs it again from
/// the registry's next backend. A tool from another backend stays, and the
/// user's plugin install is never seeded.
#[cfg(unix)]
#[tokio::test]
async fn plugin_backend_installs_count_as_missing_and_are_cleared() {
    let temp = tempfile::tempdir().unwrap();
    let install = |root: &Path, tool: &str, version: &str, backend: &str| {
        let bin = root.join("installs").join(tool).join(version).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join(tool), "binary").unwrap();
        std::fs::write(
            root.join("installs").join(tool).join(".mise.backend.toml"),
            format!("short = \"{tool}\"\nfull = \"{backend}\"\nexplicit_backend = false\n"),
        )
        .unwrap();
    };
    let user = temp.path().join("user-mise");
    install(&user, "yarn", "4.19.0", "vfox:jdx/vfox-yarn");
    let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
    let runner = Runner::new(temp.path().join("worktrees"), "x")
        .with_executor(recorder.clone())
        .with_seed(user.clone());
    let store = runner.tools().to_path_buf();
    install(&store, "yarn", "4.19.0", "vfox:jdx/vfox-yarn");
    install(&store, "yarn", "3.6.4", "vfox:jdx/vfox-yarn");
    install(&store, "node", "24.0.0", "core:node");
    let yarn = ("yarn".to_string(), "4.19.0".to_string());
    let node = ("node".to_string(), "24.0.0".to_string());
    runner.record_use(&[yarn.clone(), ("yarn".into(), "3.6.4".into()), node.clone()]);
    assert!(!runner.installed(&[yarn.clone(), node.clone()]));
    assert!(runner.installed(std::slice::from_ref(&node)));
    runner
        .first_use(&[yarn.clone(), node.clone()])
        .await
        .unwrap();
    assert!(!store.join("installs/yarn").exists(), "every version goes");
    assert!(store.join("installs/node/24.0.0/bin/node").is_file());
    assert!(runner.installed(std::slice::from_ref(&node)));
    assert!(!runner.installed(&[("yarn".into(), "3.6.4".into())]));
}

/// A version the user already has is hard-linked into the store instead of
/// downloaded, once; tools whose installs embed their path are left to mise.
#[cfg(unix)]
#[test]
fn tool_store_seeds_relocatable_tools_from_the_users_mise_once() {
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user-mise");
    for (tool, version) in [("node", "24.21.0"), ("python", "3.14.8")] {
        let dir = user.join("installs").join(tool).join(version).join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(tool), "binary").unwrap();
        std::os::unix::fs::symlink(tool, dir.join(format!("{tool}-alias"))).unwrap();
    }
    std::fs::write(user.join("installs/node/.mise.backend.toml"), "backend").unwrap();
    // mise's own bin links are absolute, into the version directory.
    let mise_bins = user.join("installs/node/24.21.0/.mise-bins");
    std::fs::create_dir_all(&mise_bins).unwrap();
    std::os::unix::fs::symlink(
        user.join("installs/node/24.21.0/bin/node")
            .canonicalize()
            .unwrap(),
        mise_bins.join("node"),
    )
    .unwrap();
    // uv's version points into a root shared with other versions.
    let shared = user.join("uv-root/bin");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("uv"), "binary").unwrap();
    std::fs::create_dir_all(user.join("installs/uv")).unwrap();
    std::os::unix::fs::symlink(user.join("uv-root"), user.join("installs/uv/0.13.1")).unwrap();
    // bun's binary links outside its version directory, so it cannot move.
    let bun = user.join("installs/bun/1.4.3/bin");
    std::fs::create_dir_all(&bun).unwrap();
    std::fs::create_dir_all(user.join("installs/bun/shared")).unwrap();
    std::fs::write(user.join("installs/bun/shared/bun"), "binary").unwrap();
    std::os::unix::fs::symlink("../../shared/bun", bun.join("bun")).unwrap();
    // Another run already published go; this run leaves it as it was.
    let racing = temp.path().join("tools/installs/go/1.27.2");
    std::fs::create_dir_all(user.join("installs/go/1.27.2/bin")).unwrap();
    std::fs::write(user.join("installs/go/1.27.2/bin/go"), "binary").unwrap();
    std::fs::create_dir_all(&racing).unwrap();
    std::fs::write(racing.join("other-run"), "complete").unwrap();
    let runner = Runner::new(temp.path().join("worktrees"), "x").with_seed(user.clone());
    let tools = [
        ("node".to_string(), "24.21.0".to_string()),
        ("python".to_string(), "3.14.8".to_string()),
        ("go".to_string(), "1.27.2".to_string()),
        ("uv".to_string(), "0.13.1".to_string()),
        ("bun".to_string(), "1.4.3".to_string()),
    ];
    runner.seed(&tools);
    let store = runner.tools().join("installs");
    let linked = store.join("node/24.21.0/bin/node");
    assert_eq!(
        std::fs::metadata(&linked).unwrap().ino(),
        std::fs::metadata(user.join("installs/node/24.21.0/bin/node"))
            .unwrap()
            .ino(),
        "a hard link, not a copy"
    );
    assert_eq!(
        std::fs::read_link(store.join("node/24.21.0/bin/node-alias")).unwrap(),
        std::path::Path::new("node")
    );
    assert!(store.join("node/.mise.backend.toml").is_file());
    assert_eq!(
        std::fs::read_link(store.join("node/24.21.0/.mise-bins/node")).unwrap(),
        store.join("node/24.21.0/bin/node"),
        "absolute links point into the copy, not the user's install"
    );
    assert!(!store.join("python").exists(), "python is not relocatable");
    assert!(
        store.join("go/1.27.2/other-run").is_file() && !store.join("go/1.27.2/bin").exists(),
        "another run's install is left as it was"
    );
    assert!(
        !store.join("bun/1.4.3").exists(),
        "a link out of the version is not copied"
    );
    assert!(
        std::fs::read_dir(store.join("go")).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".patchula-seed")),
        "staging copies are cleaned up"
    );
    assert!(!store.join("uv").exists(), "a shared root is not copied");
    // Removing the seeded copy, as clearing an unproven install does, leaves
    // the user's install alone and is not undone by seeding again.
    std::fs::remove_dir_all(store.join("node/24.21.0")).unwrap();
    assert!(user.join("installs/node/24.21.0/bin/node").is_file());
    runner.seed(&tools);
    assert!(!store.join("node/24.21.0").exists());
}

/// Every prewarmed spec is one real mise can install: a dry run resolves
/// names and backends offline without downloading.
#[test]
fn real_mise_accepts_every_prewarm_spec() {
    let store = tempfile::tempdir().unwrap();
    let specs: Vec<String> = tools::defaults()
        .unwrap()
        .iter()
        .map(|(t, v)| format!("{t}@{v}"))
        .collect();
    let output = std::process::Command::new("mise")
        .args(["--no-config", "install", "--dry-run"])
        .args(&specs)
        .env("MISE_DATA_DIR", store.path())
        .env("MISE_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Real Bundler relocks offline against the runner's mise Ruby, ignoring a
/// repository .bundle/config.
#[tokio::test]
async fn real_bundler_relocks_offline() {
    let files = BTreeMap::from([
        ("Gemfile".to_string(), "source \"https://rubygems.org\"\n".to_string()),
        ("Gemfile.lock".to_string(), "GEM\n  remote: https://rubygems.org/\n  specs:\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n\nBUNDLED WITH\n   2.6.9\n".to_string()),
        (".ruby-version".to_string(), format!("{}\n", default_version("ruby"))),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.contents().contains_key("Gemfile.lock"));
    let calls = executor.calls.lock().unwrap();
    assert!(recorded(&calls).iter().any(|(specs, args)| {
        specs.iter().any(|s| *s == default_spec("ruby"))
            && starts(args, &["bundle", "lock", "--update"])
    }));
}

/// composer.lock runs Composer under static PHP, ignoring extension
/// requirements only.
#[tokio::test]
async fn composer_locks_use_static_php() {
    let files = BTreeMap::from([
        (
            "composer.json".to_string(),
            "{\"require\": {}}\n".to_string(),
        ),
        (
            "composer.lock".to_string(),
            "{\"packages\": []}\n".to_string(),
        ),
    ]);
    let php = php::tools(&default_version("php"), &default_version("composer"))[0]
        .0
        .clone();
    assert!(php.starts_with("http:php[url=https://dl.static-php.dev/"));
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let calls = executor.calls.lock().unwrap();
    assert!(
        recorded(&calls).iter().any(|(specs, args)| specs
            .contains(&format!("{php}@{}", default_version("php")))
            && starts(args, &["composer", "update", "--no-install"])
            && contains(
                args,
                &["--ignore-platform-req=ext-*", "--ignore-platform-req=lib-*"]
            )),
        "{calls:?}"
    );
}

/// Static PHP downloads exact releases, so a partial repository pin fails
/// clearly instead of resolving against another PHP.
#[tokio::test]
async fn static_php_requires_an_exact_version() {
    let files = BTreeMap::from([
        (
            "composer.json".to_string(),
            "{\"require\": {}}\n".to_string(),
        ),
        (
            "composer.lock".to_string(),
            "{\"packages\": []}\n".to_string(),
        ),
        (
            "mise.toml".to_string(),
            "[tools]\nphp = \"8.4\"\n".to_string(),
        ),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("exact version"),
        "{:?}",
        p.action()
    );
}

/// Real Composer relocks offline under the static PHP from the tool store.
#[tokio::test]
async fn real_composer_relocks_offline() {
    let manifest = "{\n    \"name\": \"demo/app\",\n    \"repositories\": [{\"packagist.org\": false}],\n    \"require\": {}\n}\n";
    let files = BTreeMap::from([
        ("composer.json".to_string(), manifest.to_string()),
        (
            "composer.lock".to_string(),
            "{\"packages\": [], \"packages-dev\": []}\n".to_string(),
        ),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(
        p.contents()["composer.lock"].contains("content-hash"),
        "{}",
        p.contents()["composer.lock"]
    );
}

/// One command a `Timeouts` executor saw: `exec` for a tool run, else its
/// mise arguments after `--no-config`.
struct Seen {
    kind: String,
    timeout: std::time::Duration,
    env: BTreeMap<std::ffi::OsString, std::ffi::OsString>,
}

/// Records what each store command and tool run was, with its time limit
/// and environment; tool runs fail when asked to.
struct Timeouts {
    runs: Mutex<Vec<Seen>>,
    fail: bool,
}
impl Timeouts {
    fn new(fail: bool) -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(Vec::new()),
            fail,
        })
    }
}
impl Executor for Timeouts {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            let exec = spec.args.iter().any(|a| a == "exec");
            let kind = if exec {
                "exec".to_string()
            } else {
                spec.args[1..].join(" ")
            };
            self.runs.lock().unwrap().push(Seen {
                kind,
                timeout: spec.timeout,
                env: spec.env.clone(),
            });
            if exec && self.fail {
                return Err(Failure::Io("fixture resolution failure".into()));
            }
            Ok(Vec::new())
        })
    }
}

/// A tool version the store has not run yet is cleared of what an unfinished
/// install left and installed with the install allowance, apart from the run;
/// runs keep the normal limit. The install is proven once mise installs it,
/// so a tool that then fails, as a Go run on the public proxy does before its
/// retry, never has its toolchain cleared and installed again.
#[tokio::test]
async fn first_tool_use_installs_apart_from_the_run() {
    for fail in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let timeouts = Timeouts::new(fail);
        let runner = Runner::new(temp.path().join("cache"), "x").with_executor(timeouts.clone());
        let driver = temp.path().join("driver");
        std::fs::create_dir_all(&driver).unwrap();
        let call = || Invocation {
            descriptor: &python::DESCRIPTOR,
            tools: vec![("uv".into(), "0.13.1".into())],
            bin: caches::Bin::Uv,
            cwd: None,
            env: Vec::new(),
            held: credentials::Held::default(),
            refused: None,
            public: false,
            args: vec!["lock".into()],
        };
        for _ in 0..2 {
            assert_eq!(runner.tool(&driver, call()).await.is_err(), fail);
        }
        assert!(runner.installed(&call().tools));
        let normal = runner.command(&driver).await.unwrap().timeout;
        let runs = timeouts.runs.lock().unwrap();
        assert_eq!(
            runs.iter()
                .map(|seen| seen.kind.as_str())
                .collect::<Vec<_>>(),
            ["uninstall uv@0.13.1", "install uv@0.13.1", "exec", "exec"],
            "fail: {fail}"
        );
        assert_eq!(runs[1].timeout, tools::INSTALL_TIMEOUT);
        assert!(runs[2..].iter().all(|seen| seen.timeout == normal));
    }
}

/// A Rust toolchain installs into the Count's rustup and Cargo homes, where
/// the run that uses it looks for it.
#[tokio::test]
async fn a_rust_install_uses_the_runs_toolchain_homes() {
    let temp = tempfile::tempdir().unwrap();
    let timeouts = Timeouts::new(false);
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(timeouts.clone());
    let driver = temp.path().join("driver");
    std::fs::create_dir_all(&driver).unwrap();
    runner
        .tool(
            &driver,
            Invocation {
                descriptor: &cargo::DESCRIPTOR,
                tools: vec![("rust".into(), "1.90.0".into())],
                bin: caches::Bin::Cargo,
                cwd: None,
                env: Vec::new(),
                held: credentials::Held::default(),
                refused: None,
                public: false,
                args: vec!["generate-lockfile".into()],
            },
        )
        .await
        .unwrap();
    let runs = timeouts.runs.lock().unwrap();
    assert_eq!(
        runs.iter()
            .map(|seen| seen.kind.as_str())
            .collect::<Vec<_>>(),
        ["install rust@1.90.0", "exec"]
    );
    for key in ["RUSTUP_HOME", "CARGO_HOME"] {
        let key = std::ffi::OsStr::new(key);
        assert!(runs[0].env.contains_key(key), "{key:?}");
        assert_eq!(runs[0].env.get(key), runs[1].env.get(key), "{key:?}");
    }
}

#[test]
fn a_vulnerable_transitive_crate_moves_through_its_lockfile_alone() {
    let lock = |version: &str| {
        format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"time\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )
    };
    let mut files = BTreeMap::from([
        (
            "Cargo.toml".into(),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n".into(),
        ),
        ("Cargo.lock".into(), lock("0.3.20")),
    ]);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    assert!(extraction.dependencies.is_empty());
    let dependencies: Vec<_> = extraction.locked.iter().map(|l| l.dependency()).collect();
    assert_eq!(dependencies.len(), 1);
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": "Cargo.lock",
        "dependencies": [{
            "manager": "cargo", "name": "time", "package": "time",
            "current": {"value": "0.3.20", "version": "0.3.20", "digest": null},
            "updates": [{"newValue": null, "newVersion": "0.3.23", "newDigest": null,
                "updateType": "patch", "group": null, "fixes": ["RUSTSEC-2023-0071"]}],
            "metadata": {"source": "crates", "kinds": ["transitive"], "locations": [],
                "advisories": [{"id": "RUSTSEC-2023-0071", "url": "https://osv.dev/vulnerability/RUSTSEC-2023-0071"}]}
        }]
    }]))
    .unwrap();
    let plans = patchula_update::plan(
        &repository,
        &config,
        &dependencies,
        &snapshot(&files),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert!(plan.contents().is_empty());
    assert!(
        plan.action()
            .message
            .ends_with("update time to 0.3.23 [security]")
    );
    assert_eq!(
        plan.lock_jobs(),
        [Job {
            ecosystem: Ecosystem::Cargo,
            directory: String::new(),
            scope: Scope::Package {
                package: "time".into(),
                current: Some("0.3.20".into()),
                target: Some("0.3.23".into()),
            },
            exact_version: true,
            publish_age_allow: false,
            wait_hours: 0,
            registries: Default::default(),
            lockfile: None,
        }]
    );
    assert_eq!(plan.changes()[0].advisories[0].id, "RUSTSEC-2023-0071");
    assert!(
        validate_targets(plan, &config, &files)
            .unwrap_err()
            .contains("did not resolve time")
    );
    files.insert("Cargo.lock".into(), lock("0.3.23"));
    validate_targets(plan, &config, &files).unwrap();
}

#[test]
fn a_vulnerable_transitive_npm_package_moves_through_package_lock_alone() {
    let lock = |copies: &[(&str, &str)]| {
        let mut packages = serde_json::json!({
            "": {"name": "app", "version": "1.0.0", "dependencies": {"mkdirp": "0.5.5", "rc": "1.2.8"}},
            "node_modules/mkdirp": {"version": "0.5.5", "dependencies": {"minimist": "^1.2.5"}},
            "node_modules/rc": {"version": "1.2.8", "dependencies": {"minimist": "^1.2.0"}},
        });
        for (path, version) in copies {
            packages[*path] = serde_json::json!({"version": version});
        }
        serde_json::json!({"name": "app", "lockfileVersion": 3, "packages": packages}).to_string()
    };
    let manifest = "{\"name\":\"app\",\"dependencies\":{\"mkdirp\":\"0.5.5\",\"rc\":\"1.2.8\"}}\n";
    let mut files = BTreeMap::from([
        ("package.json".to_string(), manifest.to_string()),
        (
            "package-lock.json".to_string(),
            lock(&[
                ("node_modules/minimist", "1.2.5"),
                ("node_modules/rc/node_modules/minimist", "1.2.5"),
            ]),
        ),
    ]);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let locked: Vec<_> = extraction
        .locked
        .iter()
        .filter(|l| l.package == "minimist")
        .collect();
    assert_eq!(locked.len(), 1, "one dependency per version");
    // Both copies count: the hoisted one serves mkdirp, the nested one rc.
    assert_eq!(locked[0].via, ["mkdirp", "rc"]);
    let dependencies = vec![locked[0].dependency()];
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": "package-lock.json",
        "dependencies": [{
            "manager": "npm", "name": "minimist", "package": "minimist",
            "current": {"value": "1.2.5", "version": "1.2.5", "digest": null},
            "updates": [{"newValue": null, "newVersion": "1.2.6", "newDigest": null,
                "updateType": "patch", "group": null, "fixes": ["GHSA-xvch-5gv4-984h"]}],
            "metadata": {"source": "npm", "kinds": ["transitive"], "locations": [],
                "via": ["mkdirp", "rc"],
                "advisories": [{"id": "GHSA-xvch-5gv4-984h", "url": "https://osv.dev/vulnerability/GHSA-xvch-5gv4-984h"}]}
        }]
    }]))
    .unwrap();
    let plans = patchula_update::plan(
        &repository,
        &config,
        &dependencies,
        &snapshot(&files),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert!(plan.contents().is_empty());
    assert_eq!(plan.changes()[0].via, ["mkdirp", "rc"]);
    assert_eq!(
        plan.lock_jobs(),
        [Job {
            ecosystem: Ecosystem::Node,
            directory: String::new(),
            scope: Scope::Package {
                package: "minimist".into(),
                current: Some("1.2.5".into()),
                target: Some("1.2.6".into()),
            },
            exact_version: true,
            publish_age_allow: false,
            wait_hours: 0,
            registries: Default::default(),
            lockfile: None,
        }]
    );
    // A copy left at the vulnerable version fails the read-back, though
    // the other moved.
    files.insert(
        "package-lock.json".into(),
        lock(&[
            ("node_modules/minimist", "1.2.6"),
            ("node_modules/rc/node_modules/minimist", "1.2.5"),
        ]),
    );
    assert!(
        validate_targets(plan, &config, &files)
            .unwrap_err()
            .contains("did not resolve minimist")
    );
    files.insert(
        "package-lock.json".into(),
        lock(&[("node_modules/minimist", "1.2.6")]),
    );
    validate_targets(plan, &config, &files).unwrap();
}

#[test]
fn a_vulnerable_aube_lock_package_is_reported_but_not_moved() {
    let files = BTreeMap::from([
        (
            "package.json".to_string(),
            "{\"dependencies\":{\"astro\":\"^7.0.0\"}}\n".to_string(),
        ),
        (
            "aube-lock.yaml".to_string(),
            "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      astro:\n        specifier: ^7.0.0\n        version: 7.4.2\npackages:\n  astro@7.4.2:\n    resolution: {integrity: sha512-a}\n  vite@6.0.0:\n    resolution: {integrity: sha512-b}\nsnapshots:\n  astro@7.4.2:\n    dependencies:\n      vite: 6.0.0\n  vite@6.0.0: {}\n".to_string(),
        ),
    ]);
    let extraction = patchula_manager::Scanner::new(&config())
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap();
    let vite = extraction
        .locked
        .iter()
        .find(|l| l.package == "vite")
        .unwrap();
    assert_eq!(vite.via, ["astro"]);
    // aube keeps an entry its dependents' ranges exclude, so nothing the
    // run could do would prove the move.
    assert!(!vite.dependency().proposing().lock.transitive_movable);
}

#[test]
fn a_lock_resolves_a_target_that_names_no_build_metadata() {
    let lock = |version: &str| {
        format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"zstd-sys\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )
    };
    let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
    let config = config();
    let snapshot = snapshot(&BTreeMap::from([(
        "Cargo.lock".into(),
        lock("2.1.1+zstd.1.5.7"),
    )]));
    let mut plan = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    plan = Draft::from(plan)
        .change(patchula_update::Change {
            registry: None,
            source: patchula_words::Source::Crates,
            package: "zstd-sys".into(),
            file: "Cargo.lock".into(),
            current: "2.1.1+zstd.1.5.7".into(),
            current_version: Some("2.1.1+zstd.1.5.7".into()),
            value: None,
            version: Some("2.1.2".into()),
            digest: None,
            kind: patchula_words::Update::Patch,
            merge: false,
            labels: Vec::new(),
            release_notes: false,
            body_notes: Vec::new(),
            advisories: Vec::new(),
            image: None,
            via: Vec::new(),
        })
        .build();
    let check = |plan: &Plan, version: &str| {
        validate_targets(
            plan,
            &config,
            &BTreeMap::from([
                ("Cargo.toml".into(), manifest.into()),
                ("Cargo.lock".into(), lock(version)),
            ]),
        )
    };
    check(&plan, "2.1.2+zstd.1.5.7").unwrap();
    check(&plan, "2.1.2").unwrap();
    assert!(
        check(&plan, "2.1.1+zstd.1.5.7")
            .unwrap_err()
            .contains("did not resolve zstd-sys")
    );
    assert!(
        check(&plan, "2.1.3+zstd.1.5.7")
            .unwrap_err()
            .contains("did not resolve zstd-sys")
    );
    // A request that names its build metadata means that build.
    {
        let mut draft = Draft::from(plan);
        draft.changes_mut()[0].version = Some("2.1.2+zstd.1.5.7".into());
        plan = draft.build();
    }
    check(&plan, "2.1.2+zstd.1.5.7").unwrap();
    assert!(
        check(&plan, "2.1.2+zstd.1.5.8")
            .unwrap_err()
            .contains("did not resolve zstd-sys")
    );
    // A Git copy of the name at the target is another package: the crates.io
    // entry still has to be there.
    {
        let mut draft = Draft::from(plan);
        draft.changes_mut()[0].version = Some("2.1.2".into());
        plan = draft.build();
    }
    let both = |registry: &str| {
        BTreeMap::from([
            ("Cargo.toml".to_string(), manifest.to_string()),
            (
                "Cargo.lock".to_string(),
                format!(
                    "{}\n[[package]]\nname = \"zstd-sys\"\nversion = \"2.1.2\"\nsource = \"git+https://example.invalid/zstd-sys?branch=main#abc\"\n",
                    lock(registry)
                ),
            ),
        ])
    };
    let error = validate_targets(&plan, &config, &both("2.1.1+zstd.1.5.7")).unwrap_err();
    assert!(error.contains("did not resolve zstd-sys"), "{error}");
    validate_targets(&plan, &config, &both("2.1.2+zstd.1.5.7")).unwrap();
}

const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
const GIT_COPY: &str = "git+https://example.invalid/hcl-edit?branch=main#abc";

/// Cargo as far as `cargo update -p … --precise` goes with several sources:
/// a bare `name@version` that matches more than one entry is ambiguous, and
/// `source#name@version` names one.
struct SourcedLock {
    calls: Mutex<Vec<String>>,
}
impl Executor for SourcedLock {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            if store_command(&spec.args).is_some() {
                return Ok(Vec::new());
            }
            let at = spec.args.iter().position(|arg| arg == "cargo").unwrap();
            let args = spec.args[at + 1..].to_vec();
            let manifest =
                Path::new(&args[args.iter().position(|a| a == "--manifest-path").unwrap() + 1]);
            let path = manifest.with_file_name("Cargo.lock");
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let [.., "-p", id, "--precise", target] = words.as_slice() else {
                panic!("unexpected {args:?}");
            };
            self.calls.lock().unwrap().push((*id).to_owned());
            let mut lock: toml_edit::DocumentMut =
                std::fs::read_to_string(&path).unwrap().parse().unwrap();
            let (source, rest) = id
                .split_once('#')
                .map_or((None, *id), |(s, r)| (Some(s), r));
            let (name, version) = rest.split_once('@').unwrap();
            let packages = lock["package"].as_array_of_tables_mut().unwrap();
            let matching: Vec<_> = packages
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p["name"].as_str() == Some(name)
                        && p["version"].as_str() == Some(version)
                        && source.is_none_or(|s| p["source"].as_str() == Some(s))
                })
                .map(|(n, _)| n)
                .collect();
            match matching.as_slice() {
                [] => {
                    return Err(Failure::Io(format!(
                        "package ID specification `{id}` did not match any packages"
                    )));
                }
                [n] => packages.get_mut(*n).unwrap()["version"] = toml_edit::value(*target),
                _ => {
                    return Err(Failure::Io(format!(
                        "There are multiple `{name}` packages in your project, and the specification `{id}` is ambiguous."
                    )));
                }
            }
            std::fs::write(&path, lock.to_string()).unwrap();
            Ok(Vec::new())
        })
    }
}

/// A Git or other-registry package of the same name is not the crates.io
/// package a job moves: at the target's version it must not make the job look
/// done, in the target's range it must not be moved, and at the job's own
/// version it must not make the spec ambiguous.
#[tokio::test]
async fn cargo_jobs_move_only_the_crates_io_entry_of_their_package() {
    // (git copy's version, the registry entry's version, the registry's id)
    for (git, registry) in [("0.9.9", "0.9.7"), ("0.9.8", "0.9.7"), ("0.9.7", "0.9.7")] {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("tree");
        std::fs::create_dir_all(&cwd).unwrap();
        let entry = |version: &str, source: &str| {
            format!(
                "[[package]]\nname = \"hcl-edit\"\nversion = \"{version}\"\nsource = \"{source}\"\n\n"
            )
        };
        std::fs::write(
            cwd.join("Cargo.lock"),
            format!(
                "version = 4\n\n{}{}",
                entry(git, GIT_COPY),
                entry(registry, CRATES_IO)
            ),
        )
        .unwrap();
        let executor = Arc::new(SourcedLock {
            calls: Mutex::new(Vec::new()),
        });
        let runner = test_runner(temp.path(), executor.clone());
        let driver = temp.path().join("driver");
        std::fs::create_dir_all(&driver).unwrap();
        let job = Job {
            ecosystem: Ecosystem::Cargo,
            directory: String::new(),
            scope: Scope::Package {
                package: "hcl-edit".into(),
                current: Some(registry.into()),
                target: Some("0.9.9".into()),
            },
            exact_version: false,
            publish_age_allow: false,
            wait_hours: 0,
            registries: Default::default(),
            lockfile: None,
        };
        runner
            .cargo_update(
                &driver,
                &cwd,
                &job,
                cargo::CargoDirectory {
                    rust: "1.100.0",
                    maintenance: false,
                    cooldown: None,
                },
                cargo::CargoAccess {
                    env: &[],
                    held: &credentials::Held::default(),
                    public: false,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("git {git}, crates.io {registry}: {e}"));
        assert_eq!(
            *executor.calls.lock().unwrap(),
            [format!("{CRATES_IO}#hcl-edit@{registry}")],
            "git {git}"
        );
        let lock = std::fs::read_to_string(cwd.join("Cargo.lock")).unwrap();
        let versions: Vec<_> = cargo::crates_io_entries(&lock, "hcl-edit");
        assert_eq!(
            versions,
            [("0.9.9".to_owned(), CRATES_IO.to_owned())],
            "git {git}"
        );
        assert!(
            lock.contains(&format!("version = \"{git}\"\nsource = \"{GIT_COPY}\"")),
            "{lock}"
        );
    }
}

#[tokio::test]
async fn real_cargo_moves_a_locked_package_without_a_manifest_change() {
    let manifest = "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n[dependencies]\noffline-patch-fixture='1'\n";
    let files = BTreeMap::from([
        ("Cargo.toml".into(), manifest.into()),
        ("src/lib.rs".into(), "// fixture\n".into()),
        ("Cargo.lock".into(), "version = 4\n[[package]]\nname='fixture'\nversion='1.0.0'\ndependencies=['offline-patch-fixture']\n[[package]]\nname='offline-patch-fixture'\nversion='1.0.0'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n".into()),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut dep = patchula_manager::Locked {
        via: Vec::new(),
        cooldown: None,
        registry: None,
        manager: Manager::Cargo,
        file: "Cargo.lock".into(),
        package: "offline-patch-fixture".into(),
        version: "1.0.0".into(),
        syntax: patchula_manager::Syntax::Toml,
        location: patchula_manager::Location {
            start: 0,
            end: 1,
            line: 1,
            column: 1,
            pointer: String::new(),
        },
    }
    .dependency();
    dep.location.start = files["Cargo.lock"].rfind("'1.0.0'").unwrap();
    dep.location.end = dep.location.start + 7;
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": "Cargo.lock",
        "dependencies": [{
            "manager": "cargo", "name": "offline-patch-fixture", "package": "offline-patch-fixture",
            "current": {"value": "1.0.0", "version": "1.0.0", "digest": null},
            "updates": [{"newValue": null, "newVersion": "1.0.1", "newDigest": null,
                "updateType": "patch", "group": null, "fixes": ["RUSTSEC-test"]}]
        }]
    }]))
    .unwrap();
    let mut plans = patchula_update::plan(
        &repository,
        &config,
        &[dep],
        &snapshot,
        false,
        None,
        monday(),
    )
    .unwrap();
    let p = &mut plans[0];
    prepare_one(&runner, p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(!p.contents().contains_key("Cargo.toml"));
    assert!(
        p.contents()["Cargo.lock"].contains("version = \"1.0.1\""),
        "{}",
        p.contents()["Cargo.lock"]
    );
}

/// One nix invocation: its arguments and environment.
type NixCall = (Vec<String>, BTreeMap<String, String>);
/// Stands in for nix: records each nix invocation with its environment and
/// writes the given lock where nix would. Everything else goes to the fixture.
struct NixFake {
    inner: Arc<Fixture>,
    lock: String,
    output: Vec<u8>,
    /// What restricted evaluation of flake.nix's inputs prints.
    declared: String,
    calls: Mutex<Vec<NixCall>>,
}
impl Executor for NixFake {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if !spec.args.iter().any(|a| a == "nix") {
            return self.inner.run(spec);
        }
        Box::pin(async move {
            let env = spec
                .env
                .iter()
                .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
                .collect();
            self.calls.lock().unwrap().push((spec.args.clone(), env));
            if spec.args.iter().any(|a| a == "eval") {
                return Ok(self.declared.clone().into_bytes());
            }
            if spec.args.iter().any(|a| a == "update") {
                std::fs::write(spec.cwd.join("flake.lock"), &self.lock).unwrap();
            }
            Ok(self.output.clone())
        })
    }
}
const NIXPKGS: &str = "1111111111111111111111111111111111111111";
const MOVED: &str = "9999999999999999999999999999999999999999";
/// The inputs `flake.nix` declares for `flake_lock(true)`: `private` is the
/// ssh input the lock already refuses.
const DECLARED: &str = r#"{"nixpkgs":{"url":"github:NixOS/nixpkgs/nixos-unstable"},"private":{"url":"git+ssh://git@example.com/private.git"}}"#;
fn flake_lock(private: bool) -> String {
    let private_node = r#""private":{"locked":{"lastModified":5,"narHash":"sha256-g","rev":"5555555555555555555555555555555555555555","type":"git","url":"ssh://git@example.com/private.git"},"original":{"type":"git","url":"ssh://git@example.com/private.git"}},"#;
    format!(
        r#"{{"nodes":{{"nixpkgs":{{"locked":{{"lastModified":1,"narHash":"sha256-a","owner":"NixOS","repo":"nixpkgs","rev":"{NIXPKGS}","type":"github"}},"original":{{"owner":"NixOS","ref":"nixos-unstable","repo":"nixpkgs","type":"github"}}}},{}"root":{{"inputs":{{"nixpkgs":"nixpkgs"{}}}}}}},"root":"root","version":7}}
"#,
        if private { private_node } else { "" },
        if private {
            r#","private":"private""#
        } else {
            ""
        },
    )
}
fn flake(private: bool) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "dev/flake.nix".to_string(),
            "{ outputs = _: { }; }\n".to_string(),
        ),
        ("dev/flake.lock".to_string(), flake_lock(private)),
    ])
}
fn nix_fake(files: &BTreeMap<String, String>, lock: String) -> Arc<NixFake> {
    Arc::new(NixFake {
        inner: fixture(files.clone(), false, false),
        lock,
        output: Vec::new(),
        declared: if files.values().any(|f| f.contains("private.git")) {
            DECLARED.into()
        } else {
            r#"{"nixpkgs":"github:NixOS/nixpkgs/nixos-unstable"}"#.into()
        },
        calls: Mutex::new(Vec::new()),
    })
}
/// One flake input updated by name: a dependency, its digest update, the plan.
async fn flake_update(
    executor: Arc<NixFake>,
    files: &BTreeMap<String, String>,
) -> (Plan, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(files);
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(files))
        .unwrap();
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": "dev/flake.lock",
        "dependencies": [{
            "manager": "nix", "name": "nixpkgs", "package": "https://github.com/NixOS/nixpkgs",
            "current": {"value": "github:NixOS/nixpkgs/nixos-unstable", "version": null, "digest": NIXPKGS},
            "updates": [{"newValue": null, "newVersion": null, "newDigest": MOVED,
                "updateType": "digest", "group": null}]
        }]
    }]))
    .unwrap();
    let mut plans = patchula_update::plan(
        &repository,
        &config,
        &extraction.dependencies,
        &snapshot,
        false,
        None,
        monday(),
    )
    .unwrap();
    let mut p = plans.remove(0);
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    (p, temp)
}

/// A flake input moves through `nix flake update <input>` with the pinned static
/// nix, a private chroot store, its own configuration, and the token only in
/// nix's per-host access tokens. The lock is the only file written.
#[tokio::test]
async fn flake_inputs_move_through_nix_with_a_private_store() {
    let files = flake(true);
    let executor = nix_fake(&files, flake_lock(true).replace(NIXPKGS, MOVED));
    let (p, temp) = flake_update(executor.clone(), &files).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.contents()["dev/flake.lock"].contains(MOVED));
    assert!(!p.contents().contains_key("dev/flake.nix"));
    assert_eq!(p.action().branch, "patchula/nix-dev--nixpkgs");
    let calls = executor.calls.lock().unwrap();
    let [(eval, _), (args, env)] = calls.as_slice() else {
        panic!("an eval and an update expected: {calls:?}");
    };
    let (_, eval) = invocation(eval).unwrap();
    assert!(contains(
        &eval,
        &[
            "eval",
            "--json",
            "--impure",
            "--option",
            "restrict-eval",
            "true"
        ]
    ));
    let (specs, command) = invocation(args).unwrap();
    assert_eq!(
        specs,
        nix::tools()
            .unwrap()
            .iter()
            .map(|(t, v)| format!("{t}@{v}"))
            .collect::<Vec<_>>()
    );
    assert!(specs[0].starts_with("http:nix[url=https://hydra.nixos.org/build/"));
    assert!(specs[0].contains(",checksum=sha256:"));
    let store = temp.path().join("tools/nix/root");
    assert!(starts(
        &command,
        &[
            "nix",
            "--store",
            &format!("local?root={}", store.display()),
            "flake",
            "update",
            "--flake"
        ]
    ));
    assert!(command[6].starts_with("path:") && command[6].ends_with("/tree/dev"));
    assert_eq!(&command[7..], ["--", "nixpkgs"]);
    let config = &env["NIX_CONFIG"];
    for line in [
        "experimental-features = nix-command flakes",
        "accept-flake-config = false",
        "max-jobs = 0",
        "access-tokens = github.com=offline-installation",
    ] {
        assert!(config.lines().any(|l| l == line), "{line}");
    }
    for (key, value) in env {
        assert!(
            key == "NIX_CONFIG" || !value.contains("offline-installation"),
            "{key}"
        );
    }
    let home = Path::new(&env["HOME"]);
    for key in ["NIX_CONF_DIR", "NIX_USER_CONF_FILES", "XDG_CONFIG_DIRS"] {
        assert!(
            Path::new(&env[key]).starts_with(home.parent().unwrap()),
            "{key}"
        );
    }
    assert!(!env.contains_key("NIX_REMOTE"));
}

/// Maintenance runs a bare `nix flake update`, unless an input is refused:
/// then it names every other input, so nix never fetches the refused one.
#[tokio::test]
async fn flake_maintenance_skips_refused_inputs() {
    for (private, expected) in [(false, None), (true, Some(vec!["--", "nixpkgs"]))] {
        let files = flake(private);
        let executor = nix_fake(&files, flake_lock(private).replace(NIXPKGS, MOVED));
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        assert_eq!(
            p.lock_jobs()
                .iter()
                .map(|j| (j.ecosystem, j.directory.as_str()))
                .collect::<Vec<_>>(),
            [(Ecosystem::Nix, "dev")]
        );
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        let calls = executor.calls.lock().unwrap();
        let (_, command) = invocation(&calls[1].0).unwrap();
        let tail: Vec<&str> = command[7..].iter().map(String::as_str).collect();
        assert_eq!(expected.unwrap_or_default(), tail);
    }
}

/// The new lock is checked before anything is published: a node nix fetched
/// from outside the repository fails the branch, and so does a requested
/// input that did not move.
#[tokio::test]
async fn flake_locks_that_escape_or_do_not_move_fail() {
    let files = flake(false);
    let escaped = flake_lock(false).replace(NIXPKGS, MOVED).replace(
        r#""root":{"inputs""#,
        r#""host":{"locked":{"lastModified":1,"narHash":"sha256-h","path":"/home","type":"path"},"original":{"path":"/home","type":"path"}},"root":{"inputs""#,
    );
    for (lock, reason) in [
        (escaped, "node host: it resolves outside the repository"),
        (flake_lock(false), "not the approved"),
        (
            flake_lock(false).replace(NIXPKGS, &"8".repeat(40)),
            "it moved after the lookup",
        ),
    ] {
        let (p, _temp) = flake_update(nix_fake(&files, lock), &files).await;
        assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        assert!(
            p.action().reason.as_deref().unwrap().contains(reason),
            "{:?}",
            p.action()
        );
    }
}

/// Lookups prefetch a flake reference with the same nix and store; local,
/// ssh and flag-like references never reach it.
#[tokio::test]
async fn flake_prefetch_runs_nix_only_for_remote_references() {
    let files = flake(false);
    let executor = Arc::new(NixFake {
        inner: fixture(files.clone(), false, false),
        lock: String::new(),
        output: br#"{"hash":"sha256-x","locked":{"rev":"abc"}}"#.to_vec(),
        declared: String::new(),
        calls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = Runner::new(temp.path().join("worktrees"), "").with_executor(executor.clone());
    let output = runner
        .flake_prefetch("github:NixOS/nixpkgs/nixos-unstable", Some("secret-token"))
        .await
        .unwrap();
    assert!(output.starts_with(b"{\"hash\""));
    for refused in [
        "path:/etc",
        "git+ssh://git@host/r",
        "git+file:///srv/r",
        "--impure",
        "github:a/b c",
    ] {
        assert!(
            runner.flake_prefetch(refused, None).await.is_err(),
            "{refused}"
        );
    }
    let calls = executor.calls.lock().unwrap();
    let [(args, env)] = calls.as_slice() else {
        panic!("one nix call expected: {calls:?}");
    };
    let (_, command) = invocation(args).unwrap();
    assert_eq!(
        &command[3..],
        [
            "flake",
            "prefetch",
            "--json",
            "--refresh",
            "--",
            "github:NixOS/nixpkgs/nixos-unstable"
        ]
    );
    assert!(env["NIX_CONFIG"].contains("access-tokens = github.com=secret-token"));
}

/// Real nix relocks a flake offline: its one input is a sub-flake in the
/// repository, which needs no network.
#[tokio::test]
async fn real_nix_relocks_a_flake_offline() {
    let files = BTreeMap::from([
        (
            "flake.nix".to_string(),
            "{\n  inputs.sub.url = \"path:./sub\";\n  inputs.parent.url = ./sub;\n  outputs = { self, sub, parent }: { };\n}\n"
                .to_string(),
        ),
        (
            "sub/flake.nix".to_string(),
            "{ outputs = { self }: { }; }\n".to_string(),
        ),
        (
            "flake.lock".to_string(),
            "{\"nodes\":{\"root\":{}},\"root\":\"root\",\"version\":7}\n".to_string(),
        ),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let lock: serde_json::Value = serde_json::from_str(&p.contents()["flake.lock"]).unwrap();
    assert_eq!(lock["nodes"]["root"]["inputs"]["sub"], "sub");
    assert_eq!(lock["nodes"]["sub"]["locked"]["path"], "./sub");
    assert_eq!(lock["nodes"]["parent"]["locked"]["path"], "sub");
    assert_eq!(p.action().files.len(), 1);
}

/// Pruning empties the private nix store with `nix store gc` and drops the
/// fetcher cache; nothing in the store is a root.
#[tokio::test]
async fn prune_empties_the_nix_store() {
    let files = flake(false);
    let executor = nix_fake(&files, String::new());
    let temp = tempfile::tempdir().unwrap();
    let runner = Runner::new(temp.path().join("worktrees"), "").with_executor(executor.clone());
    assert!(
        !runner
            .prune(30)
            .await
            .unwrap()
            .contains(&"nix store".to_string())
    );
    let cache = runner.tools().join("nix/cache/nix");
    std::fs::create_dir_all(&cache).unwrap();
    runner.record_use(&nix::tools().unwrap());
    assert!(
        runner
            .prune(30)
            .await
            .unwrap()
            .contains(&"nix store".to_string())
    );
    assert!(!cache.exists());
    let calls = executor.calls.lock().unwrap();
    let [(args, _)] = calls.as_slice() else {
        panic!("one nix call expected: {calls:?}");
    };
    assert_eq!(&invocation(args).unwrap().1[3..], ["store", "gc"]);
}

/// nix fetches what flake.nix declares, so inputs flake.nix adds or repoints
/// to a refused place fail the branch before nix fetches anything; nested
/// input overrides count too.
#[tokio::test]
async fn flake_nix_inputs_are_checked_before_nix_fetches() {
    let files = flake(true);
    for (declared, reason) in [
        (
            r#"{"nixpkgs":"github:NixOS/nixpkgs/nixos-unstable","evil":{"url":"tarball+http://127.0.0.1:8765/x","flake":false}}"#,
            "input evil: plain http has no transport security",
        ),
        (
            r#"{"nixpkgs":{"url":"github:NixOS/nixpkgs","inputs":{"systems":{"url":"path:/etc"}}}}"#,
            "input nixpkgs: systems: it resolves outside the repository",
        ),
        (
            r#"{"private":{"url":"git+ssh://git@example.com/other.git"}}"#,
            "input private: ssh would authenticate with the machine's own keys",
        ),
    ] {
        let executor = Arc::new(NixFake {
            inner: fixture(files.clone(), false, false),
            lock: flake_lock(true).replace(NIXPKGS, MOVED),
            output: Vec::new(),
            declared: declared.into(),
            calls: Mutex::new(Vec::new()),
        });
        let (p, _temp) = flake_update(executor.clone(), &files).await;
        assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        assert!(
            p.action().reason.as_deref().unwrap().contains(reason),
            "{:?}",
            p.action()
        );
        let calls = executor.calls.lock().unwrap();
        assert!(
            !calls
                .iter()
                .any(|(args, _)| args.iter().any(|a| a == "update"))
        );
    }
}

/// Real nix reads flake.nix's inputs under restricted evaluation, and a plain
/// http input is refused without a request.
#[tokio::test]
async fn real_nix_refuses_a_declared_http_input_before_fetching() {
    let files = BTreeMap::from([
        (
            "flake.nix".to_string(),
            "{\n  inputs.evil = { url = \"tarball+http://127.0.0.1:9/x\"; flake = false; };\n  outputs = _: { boom = builtins.fetchurl \"http://127.0.0.1:9/y\"; };\n}\n".to_string(),
        ),
        (
            "flake.lock".to_string(),
            "{\"nodes\":{\"root\":{}},\"root\":\"root\",\"version\":7}\n".to_string(),
        ),
    ]);
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .unwrap()
            .contains("flake.nix: input evil: plain http has no transport security"),
        "{:?}",
        p.action()
    );
}

/// A run using the store holds it shared; removing versions waits for it,
/// whichever process the run is in.
#[tokio::test]
async fn removals_wait_for_runs_using_the_tool_store() {
    let temp = tempfile::tempdir().unwrap();
    let run = tools::lock_store(temp.path(), false).await.unwrap();
    let other = tools::lock_store(temp.path(), false).await.unwrap();
    let dir = temp.path().to_owned();
    let removal = tokio::spawn(async move { tools::lock_store(&dir, true).await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!removal.is_finished());
    drop(run);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!removal.is_finished());
    drop(other);
    removal.await.unwrap().unwrap();
}

/// Answers a packslip install by writing the tree it would unpack, or fails.
struct Packslip {
    fail: bool,
    calls: Mutex<Vec<CommandSpec>>,
    /// The mode of the HOME each call ran with, read while it ran.
    homes: Mutex<Vec<u32>>,
}
impl Executor for Packslip {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            let install = spec
                .args
                .iter()
                .position(|arg| arg == "--install-dir")
                .map(|i| PathBuf::from(&spec.args[i + 1]))
                .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let home = std::fs::metadata(&spec.env[std::ffi::OsStr::new("HOME")]).unwrap();
                self.homes.lock().unwrap().push(home.permissions().mode());
            }
            self.calls.lock().unwrap().push(spec);
            tokio::task::yield_now().await;
            if self.fail {
                return Err(Failure::Exited {
                    status: "exit status: 1".into(),
                    stdout: " Error: \n   0: \u{1b}[91mHTTP 403 for https://api.github.com/repos/jdx/mise\u{1b}[0m\n\nLocation:\n   \u{1b}[35msrc/install.rs\u{1b}[0m:\u{1b}[35m411\u{1b}[0m\n".into(),
                    stderr: String::new(),
                });
            }
            std::fs::create_dir_all(install.join("bin")).unwrap();
            std::fs::write(install.join("bin/mise"), "").unwrap();
            Ok(Vec::new())
        })
    }
}

/// A host without mise gets the pinned one from packslip, held to mise's
/// signer, with nothing from the server's environment; a leftover tree and
/// earlier versions are cleared.
#[tokio::test]
async fn packslip_installs_the_pinned_mise_into_the_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("patchula-mise");
    let version = default_version("mise");
    std::fs::create_dir_all(root.join(&version).join("man")).unwrap();
    std::fs::create_dir_all(root.join("2000.1.1/bin")).unwrap();
    let packslip = Packslip {
        fail: false,
        calls: Mutex::new(Vec::new()),
        homes: Mutex::new(Vec::new()),
    };
    let mise = tools::install_mise(&packslip, Path::new("/usr/bin/packslip"), temp.path())
        .await
        .unwrap();
    assert_eq!(mise, root.join(&version).join("bin/mise"));
    assert!(!root.join("2000.1.1").exists());
    assert!(!root.join(&version).join("man").exists());
    let calls = packslip.calls.lock().unwrap();
    let call = &calls[0];
    assert_eq!(call.program, Path::new("/usr/bin/packslip"));
    assert_eq!(
        call.args[..7],
        [
            "install",
            "github.com/jdx/mise",
            "--version",
            version.as_str(),
            "--pin",
            "ps1_nlhmwtfeufglxv5myvwvronk7a",
            "--install-dir"
        ]
    );
    assert!(call.env.keys().all(|key| {
        [
            "HOME",
            "TMPDIR",
            "NO_COLOR",
            "PATH",
            "GITHUB_TOKEN",
            "GH_TOKEN",
        ]
        .contains(&key.to_str().unwrap())
    }));
    // packslip's home is private, whatever the umask.
    assert_eq!(packslip.homes.lock().unwrap()[0] & 0o777, 0o700);
    // packslip's home and temporary files sit in the store, never in the
    // system temporary directory, and are gone afterwards.
    for key in ["HOME", "TMPDIR"] {
        let dir = PathBuf::from(&call.env[std::ffi::OsStr::new(key)]);
        assert!(dir.starts_with(&root), "{key}: {}", dir.display());
        assert!(!dir.exists(), "{key}: {}", dir.display());
    }
}

/// packslip refuses to install beneath a directory others can write, as a
/// volume root provisioned 0777 is: the store's ancestors the Count's own
/// user owns lose group and world write before it runs, keeping their other
/// bits.
#[cfg(unix)]
#[tokio::test]
async fn packslip_installs_beneath_a_world_writable_volume_root() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let volume = temp.path().join("volume");
    let tools = volume.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::set_permissions(&volume, std::fs::Permissions::from_mode(0o2777)).unwrap();
    std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o775)).unwrap();
    let packslip = Packslip {
        fail: false,
        calls: Mutex::new(Vec::new()),
        homes: Mutex::new(Vec::new()),
    };
    tools::install_mise(&packslip, Path::new("packslip"), &tools)
        .await
        .unwrap();
    let mode = |dir: &Path| std::fs::metadata(dir).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&volume), 0o2755);
    assert_eq!(mode(&tools), 0o755);
    // A sticky directory, such as the system's temporary directory, stays.
    std::fs::set_permissions(&volume, std::fs::Permissions::from_mode(0o1777)).unwrap();
    tools::tighten_ancestors(&tools, {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&tools).unwrap().uid()
    })
    .unwrap();
    assert_eq!(mode(&volume), 0o1777);
}

/// A group-writable volume root another user owns, as a storage driver
/// creates it for root and fsGroup opens it to the pod's group, is one the
/// Count cannot tighten: the install fails before packslip runs, naming the
/// directory, and leaves it as it was.
#[cfg(unix)]
#[tokio::test]
async fn packslip_is_not_run_beneath_a_writable_directory_another_user_owns() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let temp = tempfile::tempdir().unwrap();
    let volume = temp.path().join("volume");
    let tools = volume.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::set_permissions(&volume, std::fs::Permissions::from_mode(0o2775)).unwrap();
    std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o755)).unwrap();
    let owner = std::fs::metadata(&volume).unwrap().uid();
    let error = tools::tighten_ancestors(&tools, owner + 1).unwrap_err();
    assert!(
        error.contains(&volume.canonicalize().unwrap().display().to_string()),
        "{error}"
    );
    let mode = std::fs::metadata(&volume).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o2775);
}

/// A store that already holds the pinned mise is used as it is.
#[tokio::test]
async fn packslip_is_not_run_when_the_store_has_the_pinned_mise() {
    let temp = tempfile::tempdir().unwrap();
    let mise = temp
        .path()
        .join("patchula-mise")
        .join(default_version("mise"))
        .join("bin/mise");
    std::fs::create_dir_all(mise.parent().unwrap()).unwrap();
    std::fs::write(&mise, "").unwrap();
    let packslip = Packslip {
        fail: false,
        calls: Mutex::new(Vec::new()),
        homes: Mutex::new(Vec::new()),
    };
    assert_eq!(
        tools::install_mise(&packslip, Path::new("packslip"), temp.path())
            .await
            .unwrap(),
        mise
    );
    assert!(packslip.calls.lock().unwrap().is_empty());
}

/// Two starts sharing a store install mise once, and neither removes the
/// other's unfinished install.
#[tokio::test]
async fn concurrent_bootstraps_install_mise_once() {
    let temp = tempfile::tempdir().unwrap();
    let packslip = Packslip {
        fail: false,
        calls: Mutex::new(Vec::new()),
        homes: Mutex::new(Vec::new()),
    };
    let (first, second) = tokio::join!(
        tools::install_mise(&packslip, Path::new("packslip"), temp.path()),
        tools::install_mise(&packslip, Path::new("packslip"), temp.path()),
    );
    assert_eq!(first.unwrap(), second.unwrap());
    assert_eq!(packslip.calls.lock().unwrap().len(), 1);
}

/// The first use of a tool installs it slowly, recording every store
/// command and tool run.
struct SlowInstall {
    runs: Mutex<Vec<String>>,
}
impl Executor for SlowInstall {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            let kind = if spec.args.iter().any(|a| a == "exec") {
                "exec".to_string()
            } else {
                spec.args[1..].join(" ")
            };
            let install = kind.starts_with("install");
            self.runs.lock().unwrap().push(kind);
            if install {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            Ok(Vec::new())
        })
    }
}

/// Two runners sharing a tool store, as the server's per-installation
/// runners and separate processes do, install a tool version once: the
/// install locks are files in the store, not runner memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_runners_install_a_tool_once() {
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(SlowInstall {
        runs: Mutex::new(Vec::new()),
    });
    let first = Runner::new(temp.path().join("cache"), "x").with_executor(executor.clone());
    let second = Runner::new(temp.path().join("cache"), "y").with_executor(executor.clone());
    assert_eq!(first.tools(), second.tools());
    let driver = temp.path().join("driver");
    std::fs::create_dir_all(&driver).unwrap();
    let call = || Invocation {
        descriptor: &python::DESCRIPTOR,
        tools: vec![("uv".into(), "0.13.1".into())],
        bin: caches::Bin::Uv,
        cwd: None,
        env: Vec::new(),
        held: credentials::Held::default(),
        refused: None,
        public: false,
        args: vec!["lock".into()],
    };
    let (a, b) = tokio::join!(first.tool(&driver, call()), second.tool(&driver, call()));
    a.unwrap();
    b.unwrap();
    let runs = executor.runs.lock().unwrap();
    assert_eq!(
        runs.iter()
            .filter(|kind| kind.starts_with("install"))
            .count(),
        1,
        "{runs:?}"
    );
    assert_eq!(runs.iter().filter(|kind| *kind == "exec").count(), 2);
}

/// A failed download names packslip, mise's version and packslip's error.
#[tokio::test]
async fn a_failed_mise_install_says_why() {
    let temp = tempfile::tempdir().unwrap();
    let packslip = Packslip {
        fail: true,
        calls: Mutex::new(Vec::new()),
        homes: Mutex::new(Vec::new()),
    };
    let error = tools::install_mise(&packslip, Path::new("packslip"), temp.path())
        .await
        .unwrap_err();
    assert_eq!(
        error,
        format!(
            "packslip could not install mise {}: exit status: 1: Error: 0: HTTP 403 for https://api.github.com/repos/jdx/mise",
            default_version("mise")
        )
    );
}

/// One in-range update of a direct dependency, as the report carries it: no
/// `newValue`, because the declaration stays as it is.
fn lock_only_plan(
    manager: &str,
    source: &str,
    files: &BTreeMap<String, String>,
    manifest: &str,
    name: &str,
    current: &str,
    target: &str,
) -> (Plan, Vec<patchula_manager::Dependency>) {
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(files))
        .unwrap();
    let dep = extraction
        .dependencies
        .iter()
        .find(|d| d.package == name)
        .unwrap_or_else(|| panic!("{name} not extracted: {:?}", extraction.dependencies));
    let mut repository = repo();
    repository.package_files = serde_json::from_value(serde_json::json!([{
        "path": manifest,
        "dependencies": [{
            "manager": manager, "name": dep.name, "package": dep.package,
            "current": {"value": dep.current, "version": dep.resolved, "digest": null},
            "updates": [{"newValue": null, "newVersion": target, "newDigest": null,
                "updateType": "minor", "group": null}],
            "metadata": {"source": source, "kinds": ["production"], "locations": []}
        }]
    }]))
    .unwrap();
    let mut plans = patchula_update::plan(
        &repository,
        &config,
        &extraction.dependencies,
        &snapshot(files),
        false,
        None,
        monday(),
    )
    .unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(current, dep.resolved.as_deref().unwrap());
    (plans.remove(0), extraction.dependencies)
}

fn cargo_lock(version: &str) -> String {
    format!(
        "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tokio\"]\n\n[[package]]\nname = \"tokio\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
    )
}

/// `tokio = "1"` locked at 1.39.0 reaches 1.40.0 through Cargo.lock alone.
#[test]
fn an_in_range_release_moves_a_direct_crate_through_its_lockfile_alone() {
    let manifest =
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1\"\n";
    let mut files = BTreeMap::from([
        ("Cargo.toml".to_string(), manifest.to_string()),
        ("Cargo.lock".to_string(), cargo_lock("1.39.0")),
    ]);
    let (plan, _) = lock_only_plan(
        "cargo",
        "crates",
        &files,
        "Cargo.toml",
        "tokio",
        "1.39.0",
        "1.40.0",
    );
    assert_eq!(
        plan.action().status,
        BranchStatus::Planned,
        "{:?}",
        plan.action()
    );
    assert!(plan.contents().is_empty(), "the manifest is left alone");
    assert_eq!(plan.action().message, "chore(deps): update tokio to 1.40.0");
    assert_eq!(plan.action().branch, "patchula/tokio-1.x");
    assert_eq!(
        plan.lock_jobs(),
        [Job {
            ecosystem: Ecosystem::Cargo,
            directory: String::new(),
            scope: Scope::Package {
                package: "tokio".into(),
                current: Some("1.39.0".into()),
                target: Some("1.40.0".into()),
            },
            exact_version: true,
            publish_age_allow: false,
            wait_hours: 24,
            registries: Default::default(),
            lockfile: None,
        }]
    );
    assert_eq!(plan.changes()[0].value, None);
    // The lock has to show the target afterwards, whatever the tool did.
    let config = config();
    assert!(
        validate_targets(&plan, &config, &files)
            .unwrap_err()
            .contains("did not resolve tokio")
    );
    files.insert("Cargo.lock".into(), cargo_lock("1.40.0"));
    validate_targets(&plan, &config, &files).unwrap();
}

/// Bundler, Composer and Poetry lock-only updates, with the lock they start from.
/// Manager, source, files, manifest, package, locked version and ecosystem.
type LockOnlyCase = (
    &'static str,
    &'static str,
    BTreeMap<String, String>,
    &'static str,
    &'static str,
    &'static str,
    Ecosystem,
);
fn lock_only_cases() -> Vec<LockOnlyCase> {
    vec![
        (
            "bundler",
            "rubygems",
            BTreeMap::from([
                (
                    "Gemfile".to_string(),
                    "source \"https://rubygems.org\"\ngem \"rake\", \"~> 13.0\"\n".to_string(),
                ),
                (
                    "Gemfile.lock".to_string(),
                    "GEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.6)\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  rake (~> 13.0)\n".to_string(),
                ),
            ]),
            "Gemfile",
            "rake",
            "13.0.6",
            Ecosystem::Ruby,
        ),
        (
            "composer",
            "packagist",
            BTreeMap::from([
                (
                    "composer.json".to_string(),
                    "{\"require\": {\"psr/log\": \"^3.0\"}}\n".to_string(),
                ),
                (
                    "composer.lock".to_string(),
                    "{\"packages\": [{\"name\": \"psr/log\", \"version\": \"3.0.0\", \"notification-url\": \"https://packagist.org/downloads/\"}]}\n".to_string(),
                ),
            ]),
            "composer.json",
            "psr/log",
            "3.0.0",
            Ecosystem::Php,
        ),
        (
            "pyproject",
            "pypi",
            BTreeMap::from([
                (
                    "pyproject.toml".to_string(),
                    "[project]\nname = \"app\"\ndependencies = [\"six>=1.15\"]\n".to_string(),
                ),
                (
                    "uv.lock".to_string(),
                    "version = 1\n\n[[package]]\nname = \"six\"\nversion = \"1.15.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n".to_string(),
                ),
            ]),
            "pyproject.toml",
            "six",
            "1.15.0",
            Ecosystem::Python,
        ),
        (
            "pyproject",
            "pypi",
            BTreeMap::from([
                (
                    "pyproject.toml".to_string(),
                    "[project]\nname = \"app\"\ndependencies = [\"six>=1.15\"]\n".to_string(),
                ),
                (
                    "poetry.lock".to_string(),
                    "[[package]]\nname = \"six\"\nversion = \"1.15.0\"\n".to_string(),
                ),
            ]),
            "pyproject.toml",
            "six",
            "1.15.0",
            Ecosystem::Python,
        ),
    ]
}

/// What a tool writes to a lock that records `version` of `package`.
fn lock_recording(lock: &str, package: &str, version: &str) -> String {
    match lock {
        "Gemfile.lock" => format!(
            "GEM\n  remote: https://rubygems.org/\n  specs:\n    {package} ({version})\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  {package}\n"
        ),
        "composer.lock" => {
            format!(
                "{{\"packages\": [{{\"name\": \"{package}\", \"version\": \"{version}\", \"notification-url\": \"https://packagist.org/downloads/\"}}]}}\n"
            )
        }
        _ => format!("version = 1\n\n[[package]]\nname = \"{package}\"\nversion = \"{version}\"\n"),
    }
}

/// Each tool is told the exact version of a package whose declaration stays as
/// it is. Bundler and Poetry cannot be told, so they resolve once against a
/// transient exact pin and again against the restored manifest. The new lock
/// has to record the target, and a lock that still holds the old version fails
/// the branch.
#[tokio::test]
async fn lock_only_jobs_reach_their_exact_target_in_every_lockfile_tool() {
    for (index, (manager, source, files, manifest, package, locked, ecosystem)) in
        lock_only_cases().into_iter().enumerate()
    {
        let lock = files.keys().find(|k| k.ends_with(".lock")).unwrap().clone();
        let target = match ecosystem {
            Ecosystem::Ruby => "13.2.1",
            Ecosystem::Php => "3.0.1",
            _ => "1.16.0",
        };
        let config = config();
        let extracted = patchula_manager::Scanner::new(&config)
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap()
            .dependencies;
        let dep = extracted.iter().find(|d| d.package == package).unwrap();
        for fresh in [true, false] {
            let executor = Arc::new(Fixture {
                files: files.clone(),
                fail: false,
                real: false,
                leaf: Some(lock.clone()),
                calls: Mutex::new(Vec::new()),
                envs: Mutex::new(Vec::new()),
                watch: Some(manifest.into()),
                watched: Mutex::new(Vec::new()),
                modes: BTreeMap::new(),
                tamper: false,
                extra: Vec::new(),
                removes: Vec::new(),
                lock: Some(lock_recording(
                    &lock,
                    package,
                    if fresh { target } else { locked },
                )),
                sparse: None,
                actions: None,
                node_registry: None,
                git_protocols: None,
                ca: None,
            });
            let temp = tempfile::tempdir().unwrap();
            let runner = test_runner(temp.path(), executor.clone());
            let mut snapshot = snapshot(&files);
            let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
                .unwrap()
                .unwrap();
            p = Draft::from(p)
                .update()
                .lock_jobs(vec![Job {
                    ecosystem,
                    directory: String::new(),
                    scope: Scope::Package {
                        package: dep.package.clone(),
                        current: Some(locked.into()),
                        target: Some(target.into()),
                    },
                    exact_version: true,
                    publish_age_allow: false,
                    wait_hours: 0,
                    registries: Default::default(),
                    lockfile: None,
                }])
                .changes(vec![patchula_update::Change {
                    registry: None,
                    source: source.parse().unwrap(),
                    package: dep.package.clone(),
                    file: manifest.into(),
                    current: dep.current.clone(),
                    current_version: Some(locked.into()),
                    value: None,
                    version: Some(target.into()),
                    digest: None,
                    kind: patchula_words::Update::Minor,
                    merge: false,
                    labels: Vec::new(),
                    release_notes: false,
                    body_notes: Vec::new(),
                    advisories: Vec::new(),
                    image: None,
                    via: Vec::new(),
                }])
                .build();
            prepare_one(&runner, &mut p, &mut snapshot, &config).await;
            if !fresh {
                assert_eq!(p.action().status, BranchStatus::Error, "{manager}");
                assert!(
                    p.action()
                        .reason
                        .as_deref()
                        // A lock the tool left as it was is stale too.
                        .is_some_and(
                            |r| r.contains("did not resolve") || r.contains("did not change")
                        ),
                    "{manager}: {:?}",
                    p.action()
                );
                continue;
            }
            assert_eq!(
                p.action().status,
                BranchStatus::Planned,
                "{index} {manager}: {:?}",
                p.action()
            );
            assert!(
                !p.contents().contains_key(manifest),
                "{index} {manager}: the declaration is never rewritten"
            );
            assert!(p.contents()[&lock].contains(target), "{manager}");
            let calls = executor.calls.lock().unwrap();
            let tool_calls: Vec<_> = recorded(&calls)
                .into_iter()
                .map(|(_, args)| args)
                .filter(|args| args[0] != "git")
                .collect();
            let seen = executor.watched.lock().unwrap();
            let original = &files[manifest];
            match (ecosystem, lock.as_str()) {
                (Ecosystem::Ruby, _) => {
                    assert_eq!(tool_calls.len(), 2, "{tool_calls:?}");
                    assert!(starts(
                        &tool_calls[0],
                        &["bundle", "lock", "--update", package]
                    ));
                    assert_eq!(tool_calls[1], ["bundle", "lock"]);
                    assert!(
                        seen[0].contains(&format!("gem \"rake\", \"{target}\"")),
                        "{}",
                        seen[0]
                    );
                    assert_eq!(&seen[1], original);
                }
                (Ecosystem::Php, _) => {
                    assert_eq!(tool_calls.len(), 1, "{tool_calls:?}");
                    assert!(contains(
                        &tool_calls[0],
                        &["--with", &format!("{package}:{target}")]
                    ));
                    assert_eq!(&seen[0], original);
                }
                (Ecosystem::Python, "uv.lock") => {
                    assert_eq!(tool_calls.len(), 1, "{tool_calls:?}");
                    assert!(contains(
                        &tool_calls[0],
                        &["--upgrade-package", &format!("{package}=={target}")]
                    ));
                    assert_eq!(&seen[0], original);
                }
                (Ecosystem::Python, _) => {
                    assert_eq!(tool_calls.len(), 2, "{tool_calls:?}");
                    assert!(tool_calls.iter().all(|c| starts(c, &["poetry", "lock"])));
                    assert!(seen[0].contains(&format!("six=={target}")), "{}", seen[0]);
                    assert_eq!(&seen[1], original);
                }
                _ => unreachable!(),
            }
        }
    }
}

/// A tool a task installs is locked with the others, whether the task is in
/// mise.toml or in a TOML task file it includes, and a version declared in
/// both places is one request.
#[tokio::test]
async fn mise_lock_follows_the_tools_tasks_install() {
    let old = "[task_config]\nincludes = ['tasks.toml']\n[tools]\nbun = '1.4.3'\n[tasks.lint]\ntools = { node = '22.0.0' }\n";
    let old_tasks = "[fmt]\ntools = { node = '22.0.0' }\n";
    let files = BTreeMap::from([
        ("mise.toml".to_string(), old.to_string()),
        ("tasks.toml".into(), old_tasks.to_string()),
        (
            "mise.lock".into(),
            include_str!("fixtures/mise.lock").into(),
        ),
    ]);
    let spy = Arc::new(ConfigSpy {
        inner: Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault: "",
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        }),
        configs: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), spy.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node")
        .unwrap();
    assert_eq!(dep.location.pointer, "/tasks/lint/tools/node");
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p).update().lock_jobs(vec![job]);
    for (path, old) in [("mise.toml", old), ("tasks.toml", old_tasks)] {
        draft = draft.edit(
            path,
            old.replace("22.0.0", "24.0.0"),
            FileAction {
                path: path.into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        );
    }
    p = draft.build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.contents()["mise.lock"].contains("version = \"24.0.0\""));
    let configs = spy.configs.lock().unwrap();
    assert_eq!(configs.len(), 1);
    assert_eq!(
        configs[0].split_whitespace().collect::<Vec<_>>(),
        ["[tools]", "node", "=", "\"24.0.0\""]
    );
}

/// A fixture of one config beside its lockfile and a tool only a task file
/// declares, the config reaching the task file with `include`.
async fn lock_task_file_tool(
    config_path: &str,
    include: &str,
    task_file: &str,
    lock_path: &str,
) -> (Plan, BranchAction) {
    let task = "[fmt]\ntools = { node = '22.0.0' }\n";
    let manifest = format!("[task_config]\nincludes = ['{include}']\n");
    let files = BTreeMap::from([
        (config_path.to_string(), manifest),
        (task_file.into(), task.to_string()),
        (lock_path.into(), include_str!("fixtures/mise.lock").into()),
    ]);
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(&files);
    let mut config = config();
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Mise,
        paths: patchula_config::Patterns::compile(&[config_path.into(), task_file.into()]).unwrap(),
    }];
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node")
        .unwrap();
    assert_eq!(dep.file, task_file);
    assert_eq!(dep.included_by.as_deref(), Some(config_path));
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().expect("a lock job");
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            task_file,
            task.replace("22.0.0", "24.0.0"),
            FileAction {
                path: task_file.into(),
                blob_sha: blob_sha(task),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let action = p.action().clone();
    (p, action)
}

/// The config that includes a task file owns its lock, wherever the task file
/// is, and a tool only the task file declares is locked. Includes can reach a
/// file with a parent path, a glob or a directory.
#[tokio::test]
async fn mise_lock_follows_task_files_found_by_path_glob_or_directory() {
    for (config, include, task_file, lock) in [
        ("mise.toml", "tasks.toml", "tasks.toml", "mise.lock"),
        (
            "sub/mise.toml",
            "../tasks.toml",
            "tasks.toml",
            "sub/mise.lock",
        ),
        (
            "sub/mise.toml",
            "../tasks/*.toml",
            "tasks/shared.toml",
            "sub/mise.lock",
        ),
        (
            "mise.toml",
            "scripts",
            "scripts/deep/more.toml",
            "mise.lock",
        ),
        ("mise.toml", "sub/tasks.toml", "sub/tasks.toml", "mise.lock"),
    ] {
        let (p, action) = lock_task_file_tool(config, include, task_file, lock).await;
        assert_eq!(
            action.status,
            BranchStatus::Planned,
            "{config} includes {include}: {action:?}"
        );
        assert!(
            p.contents()[lock].contains("version = \"24.0.0\""),
            "{config} includes {include}"
        );
    }
}

/// mise locks one version with other options as an entry of its own, which a
/// single declaration cannot say, so the conflict is reported.
#[tokio::test]
async fn mise_lock_refuses_a_task_that_declares_a_tool_with_other_options() {
    let old = "[tools]\nnode = { version = '22.0.0', os = ['linux'] }\n[tasks.lint]\ntools = { node = '22.0.0' }\n";
    let files = BTreeMap::from([
        ("mise.toml".to_string(), old.to_string()),
        (
            "mise.lock".into(),
            include_str!("fixtures/mise.lock").into(),
        ),
    ]);
    let executor = Arc::new(MiseFixture {
        git: fixture(files.clone(), false, false),
        fault: "",
        calls: Mutex::new(Vec::new()),
        tomls: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node" && d.location.pointer == "/tools/node")
        .unwrap();
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "mise.toml",
            old.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("different options")),
        "{:?}",
        p.action()
    );
    assert!(!p.contents().contains_key("mise.lock"));
}

/// Locks `node` in `/tools/node` of `old` after it moves from 22.0.0 to
/// 24.0.0, returning the plan and the tool configuration mise was given.
async fn lock_node_declared_twice(old: &str, lock: String) -> (Plan, Vec<String>) {
    let files = BTreeMap::from([
        ("mise.toml".to_string(), old.to_string()),
        ("mise.lock".into(), lock),
    ]);
    let spy = Arc::new(ConfigSpy {
        inner: Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault: "",
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        }),
        configs: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), spy.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.name == "node" && d.location.pointer == "/tools/node")
        .unwrap();
    let update = Update {
        new_version: Some("24.0.0".into()),
        new_value: Some("24.0.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "mise.toml",
            old.replace("22.0.0", "24.0.0"),
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(old),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let configs = spy.configs.lock().unwrap().clone();
    (p, configs)
}

/// Options are compared as parsed values: quoting and spacing do not make two
/// declarations differ.
#[tokio::test]
async fn mise_lock_compares_task_options_as_values_not_text() {
    let old = "[tools]\nnode = { version = '22.0.0', os = ['linux','macos'] }\n[tasks.lint]\ntools = { node = { os = [ \"linux\", \"macos\" ], version = \"22.0.0\" } }\n";
    let (p, configs) =
        lock_node_declared_twice(old, include_str!("fixtures/mise.lock").into()).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(configs.len(), 1);
}

/// A tool with options that a task requests at another version is locked at
/// both, as one table per version, the way a string declaration is.
#[tokio::test]
async fn mise_lock_requests_every_version_of_a_declaration_with_options() {
    let second = "[[tools.node]]\nversion = \"20.0.0\"\nbackend = \"core:node\"\nspecifiers = [\"20.0.0\"]\n[tools.node.\"platforms.linux-x64\"]\nurl = \"https://example.invalid/node/20.0.0/linux.tar.gz\"\nchecksum = \"sha256:3333333333333333333333333333333333333333333333333333333333333333\"\n[tools.node.\"platforms.macos-arm64\"]\nurl = \"https://example.invalid/node/20.0.0/macos.tar.gz\"\nchecksum = \"sha256:4444444444444444444444444444444444444444444444444444444444444444\"\n";
    let old = "[tools]\nnode = { version = '22.0.0', os = ['linux'] }\n[tasks.old]\ntools = { node = { version = '20.0.0', os = ['linux'] } }\n";
    let (p, configs) = lock_node_declared_twice(
        old,
        format!("{}\n{second}", include_str!("fixtures/mise.lock")),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(configs.len(), 1);
    let config: toml_edit::Document<String> = configs[0].parse().unwrap();
    let node = config["tools"]["node"].as_array().unwrap();
    let requested: Vec<_> = node
        .iter()
        .map(|entry| {
            let entry = entry.as_inline_table().unwrap();
            (
                entry.get("version").unwrap().as_str().unwrap().to_owned(),
                entry.get("os").unwrap().to_string().trim().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        requested,
        [
            ("24.0.0".to_owned(), "[\"linux\"]".to_owned()),
            ("20.0.0".to_owned(), "[\"linux\"]".to_owned())
        ]
    );
}

/// The Go module the real-tool fixture serves from a module proxy on disk.
const GO_FIXTURE: &str = "example.com/proxied";

/// A Go module proxy at `dir` serving `module` at `versions`, as
/// `GOPROXY=file://` reads one: a list, and each version's info, go.mod and
/// zip.
fn go_proxy(dir: &std::path::Path, module: &str, versions: &[&str]) {
    let base = dir.join(module).join("@v");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("list"), versions.join("\n") + "\n").unwrap();
    let go_mod = format!("module {module}\n\ngo 1.22\n");
    let leaf = module.rsplit('/').next().unwrap();
    for version in versions {
        std::fs::write(
            base.join(format!("{version}.info")),
            format!("{{\"Version\":\"{version}\",\"Time\":\"2024-01-01T00:00:00Z\"}}"),
        )
        .unwrap();
        std::fs::write(base.join(format!("{version}.mod")), &go_mod).unwrap();
        let prefix = format!("{module}@{version}");
        let zip = stored_zip(&[
            (format!("{prefix}/go.mod"), go_mod.as_bytes().to_vec()),
            (
                format!("{prefix}/{leaf}.go"),
                format!("package {leaf}\n").into_bytes(),
            ),
        ]);
        std::fs::write(base.join(format!("{version}.zip")), zip).unwrap();
    }
}

/// A zip archive of `entries`, stored without compression.
fn stored_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let crc = crc32fast::hash(data);
        let offset = u32::try_from(out.len()).unwrap();
        let size = u32::try_from(data.len()).unwrap();
        let name_len = u16::try_from(name.len()).unwrap();
        // Version 2.0, no flags, stored, a 1980-01-01 date.
        let common = |buf: &mut Vec<u8>| {
            buf.extend_from_slice(&20u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0x21u16.to_le_bytes());
            buf.extend_from_slice(&crc.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&name_len.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
        };
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        common(&mut out);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        common(&mut central);
        // No comment, disk 0, no attributes, then the entry's offset.
        central.extend_from_slice(&[0; 6]);
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = u32::try_from(out.len()).unwrap();
    let central_size = u32::try_from(central.len()).unwrap();
    let count = u16::try_from(entries.len()).unwrap();
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// A run's cache partition is `public` without credentials and
/// `private-<hash of the credentials' scopes>` with them: two sets of
/// credentials get different partitions, one set gets the same one twice and
/// a Go run that sees only npm credentials stays public.
#[tokio::test]
async fn tool_caches_partition_by_the_credentials_a_run_gets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("cache/tool-caches");
    let npm = patchula_http::Credential::new(
        "https://npm.acme.dev",
        patchula_http::Auth::Bearer {
            token: "secret".into(),
        },
    )
    .unwrap()
    .for_tools();
    let executor = fixture(
        BTreeMap::from([("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into())]),
        false,
        false,
    );
    let runner = Runner::new(temp.path().join("cache"), "x")
        .with_registries(std::slice::from_ref(&npm))
        .with_executor(executor.clone());
    let driver = temp.path().join("driver");
    std::fs::create_dir_all(&driver).unwrap();
    let call = |bin: caches::Bin, held: credentials::Held, public: bool| Invocation {
        descriptor: &go::DESCRIPTOR,
        tools: vec![(bin.name().into(), "1.0".into())],
        bin,
        cwd: None,
        env: Vec::new(),
        held,
        refused: None,
        public,
        args: vec!["x".into()],
    };
    // The npm-only entry never reaches Go's `.netrc`, so Go stays public.
    let (env, _) = runner
        .use_caches(&call(caches::Bin::Go, credentials::Held::default(), true))
        .await
        .unwrap();
    assert_eq!(
        env,
        [(
            "GOMODCACHE".into(),
            root.join("public/gomod").to_string_lossy().into_owned()
        ),]
    );
    runner
        .tool(
            &driver,
            call(caches::Bin::Go, credentials::Held::default(), true),
        )
        .await
        .unwrap();
    assert_eq!(
        executor.envs.lock().unwrap().last().unwrap()[&std::ffi::OsString::from("GOMODCACHE")],
        root.join("public/gomod")
            .to_string_lossy()
            .into_owned()
            .as_str()
    );
    // With the registry it does get, npm goes private, named by its scope.
    let (env, _) = runner
        .use_caches(&call(
            caches::Bin::Npm,
            credentials::Held::of([npm.clone()].iter()),
            false,
        ))
        .await
        .unwrap();
    let partition = env[0].1.clone();
    let partition = Path::new(&partition)
        .parent()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        partition.starts_with(root.join("private-").to_str().unwrap()),
        "{partition}"
    );
    assert!(!partition.contains("secret"));
    // Every cacheable tool's environment lands inside the partition it was
    // given; a private run never touches `public` — there is no read-only
    // lower layer.
    for (bin, key) in [
        (caches::Bin::Cargo, "CARGO_HOME"),
        (caches::Bin::Go, "GOMODCACHE"),
        (caches::Bin::Npm, "NPM_CONFIG_CACHE"),
        (caches::Bin::Aube, "AUBE_CACHE_DIR"),
        (caches::Bin::Bun, "BUN_INSTALL_CACHE_DIR"),
        (caches::Bin::Yarn, "YARN_GLOBAL_FOLDER"),
        (caches::Bin::Composer, "COMPOSER_CACHE_DIR"),
        (caches::Bin::Uv, "UV_CACHE_DIR"),
        (caches::Bin::Poetry, "POETRY_CACHE_DIR"),
        (caches::Bin::Bundle, "BUNDLE_USER_CACHE"),
    ] {
        let (env, hold) = runner
            .use_caches(&call(
                bin,
                credentials::Held::of([npm.clone()].iter()),
                false,
            ))
            .await
            .unwrap();
        assert!(env.iter().any(|(k, _)| k == key), "{}", bin.name());
        assert!(
            env.iter().all(|(_, v)| v.starts_with(&partition)),
            "{}: {env:?}",
            bin.name()
        );
        drop(hold);
    }
    let (go, _) = runner
        .use_caches(&call(
            caches::Bin::Go,
            credentials::Held::of([npm.clone()].iter()),
            false,
        ))
        .await
        .unwrap();
    assert!(
        !go.iter().any(|(k, _)| k == "GOPROXY"),
        "no read-only file:// proxy: {go:?}"
    );
    // Credential files stay in the per-run HOME: nothing a run writes under a
    // partition names a credential file.
    fn names(dir: &Path, files: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                names(&path, files);
            } else {
                files.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let mut files = Vec::new();
    names(&root, &mut files);
    assert!(
        !files.iter().any(|f| matches!(
            f.as_str(),
            ".netrc" | ".npmrc" | "npm-user.cfg" | "auth.json"
        )),
        "{files:?}"
    );
}

/// A run that is not provably public-only and holds no operator
/// credentials gets the installation's own partition: `installation-<hash
/// of the credentials scope>` on the server, `installation-local` for the
/// CLI, and a different partition for every installation.
struct Installation(&'static str);
impl patchula_github::Credentials for Installation {
    fn scope(&self) -> &str {
        self.0
    }
    fn token(&self) -> patchula_github::Token<'_> {
        Box::pin(async move { Ok("token".to_owned()) })
    }
}

#[tokio::test]
async fn tool_caches_partition_by_installation_when_not_public() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("cache/tool-caches");
    let executor = fixture(
        BTreeMap::from([("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into())]),
        false,
        false,
    );
    let call = |public: bool| Invocation {
        descriptor: &go::DESCRIPTOR,
        tools: vec![("go".into(), "1.0".into())],
        bin: caches::Bin::Go,
        cwd: None,
        env: Vec::new(),
        held: credentials::Held::default(),
        refused: None,
        public,
        args: vec!["x".into()],
    };
    // A public-only run shares `public`; anything else gets the
    // installation's own partition.
    let local = Runner::new(temp.path().join("cache"), "x").with_executor(executor.clone());
    let gomod = |env: &[(String, String)]| {
        env.iter()
            .find(|(k, _)| k == "GOMODCACHE")
            .map(|(_, v)| v.clone())
            .unwrap()
    };
    let (env, _) = local.use_caches(&call(true)).await.unwrap();
    assert!(
        gomod(&env).starts_with(&root.join("public").to_string_lossy().into_owned()),
        "{env:?}"
    );
    let (env, _) = local.use_caches(&call(false)).await.unwrap();
    assert!(
        gomod(&env).starts_with(
            &root
                .join("installation-local")
                .to_string_lossy()
                .into_owned()
        ),
        "{env:?}"
    );
    // Two installations with the same registries and no operator
    // credentials get different partitions.
    let one = Runner::new(temp.path().join("cache"), "x")
        .with_credentials(Arc::new(Installation("github-app:1/installation:10")))
        .with_executor(executor.clone());
    let two = Runner::new(temp.path().join("cache"), "x")
        .with_credentials(Arc::new(Installation("github-app:1/installation:20")))
        .with_executor(executor.clone());
    let first = one
        .use_caches(&call(false))
        .await
        .unwrap()
        .0
        .iter()
        .find(|(k, _)| k == "GOMODCACHE")
        .unwrap()
        .1
        .clone();
    let second = two
        .use_caches(&call(false))
        .await
        .unwrap()
        .0
        .iter()
        .find(|(k, _)| k == "GOMODCACHE")
        .unwrap()
        .1
        .clone();
    let installation = |path: &str| {
        path.strip_prefix(root.to_str().unwrap())
            .unwrap()
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap()
            .to_owned()
    };
    let (first, second) = (installation(&first), installation(&second));
    assert!(first.starts_with("installation-"), "{first}");
    assert!(second.starts_with("installation-"), "{second}");
    assert_ne!(first, second);
    assert_eq!(
        first,
        format!("installation-{}", hash(b"github-app:1/installation:10"))
    );
    // A public-only run inside an installation still shares `public`.
    let (env, _) = one.use_caches(&call(true)).await.unwrap();
    assert!(
        gomod(&env).starts_with(&root.join("public").to_string_lossy().into_owned()),
        "{env:?}"
    );
}

/// Whether a run can share the `public` partition: every materialized
/// file of its ecosystem's kinds, anywhere in the snapshot, must have a
/// public-only verdict from the real extraction; files of other kinds
/// decide nothing, and a missing verdict fails closed. A sibling project
/// with a private source makes every directory's run not public: it can
/// reach the run through a path dependency.
#[test]
fn a_run_is_public_only_when_every_file_it_reads_is() {
    let baseline = |files: &BTreeMap<String, String>| {
        files
            .iter()
            .map(|(path, text)| {
                (
                    path.clone(),
                    BaseFile {
                        sha: blob_sha(text),
                        mode: "100644".into(),
                        content: text.clone(),
                    },
                )
            })
            .collect::<BTreeMap<String, BaseFile>>()
    };
    let verdicts = |files: &BTreeMap<String, String>| {
        patchula_manager::Scanner::new(&config())
            .unwrap()
            .extract(&patchula_manager::all_read(files))
            .unwrap()
            .public_only
    };
    let files = BTreeMap::from([
        ("app/package.json".into(), "{\"name\":\"app\"}\n".into()),
        (
            "app/package-lock.json".into(),
            "{\"lockfileVersion\":3,\"packages\":{\"\":{\"name\":\"app\"}}}\n".into(),
        ),
        (
            ".npmrc".into(),
            "registry=https://registry.npmjs.org/\n".into(),
        ),
        ("other/package.json".into(), "{\"name\":\"other\"}\n".into()),
        ("README.md".into(), "hi\n".into()),
    ]);
    // Every file of the ecosystem's kinds is public, anywhere.
    assert!(public_only(
        descriptor(Ecosystem::Node),
        &baseline(&files),
        &verdicts(&files)
    ));
    // A private fetch source in any of them fails the run.
    for (path, text) in [
        (".npmrc", "registry=https://npm.acme.dev/\n"),
        (
            "other/package.json",
            "{\"dependencies\":{\"x\":\"git+https://git.acme.dev/x.git\"}}\n",
        ),
    ] {
        let mut changed = files.clone();
        changed.insert(path.into(), text.into());
        assert!(
            !public_only(
                descriptor(Ecosystem::Node),
                &baseline(&changed),
                &verdicts(&changed)
            ),
            "{path}"
        );
    }
    // A covered file the extraction did not see fails closed.
    let mut unseen = files.clone();
    unseen.remove("app/package-lock.json");
    assert!(!public_only(
        descriptor(Ecosystem::Node),
        &baseline(&files),
        &verdicts(&unseen)
    ));
    // Files of another ecosystem steer nothing for a Node run, which then
    // has no verdict to go on: fail closed.
    let python = BTreeMap::from([(
        "app/pyproject.toml".into(),
        "[project]\ndependencies = [\"requests\"]\n".into(),
    )]);
    assert!(!public_only(
        descriptor(Ecosystem::Node),
        &baseline(&python),
        &verdicts(&python)
    ));
    // An ecosystem with no files that steer it, such as Go, is never
    // public by verdict; Go picks its partition from GOPROXY itself.
    let go = BTreeMap::from([("app/go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into())]);
    assert!(!public_only(
        descriptor(Ecosystem::Go),
        &baseline(&go),
        &verdicts(&go)
    ));
    // A `.gemspec` has no verdict — it is arbitrary Ruby — so a Ruby
    // run that can read one fails closed.
    let ruby = BTreeMap::from([
        (
            "app/Gemfile".into(),
            "source \"https://rubygems.org\"\n\ngem \"x\"\n".into(),
        ),
        (
            "app/Gemfile.lock".into(),
            "GEM\n  remote: https://rubygems.org/\n  specs:\n    x (1.0.0)\n\nDEPENDENCIES\n  x\n"
                .into(),
        ),
        ("lib/tool.gemspec".into(), "Gem::Specification.new\n".into()),
    ]);
    let mut read = ruby.clone();
    read.remove("lib/tool.gemspec");
    assert!(public_only(
        descriptor(Ecosystem::Ruby),
        &baseline(&read),
        &verdicts(&read)
    ));
    assert!(!public_only(
        descriptor(Ecosystem::Ruby),
        &baseline(&ruby),
        &verdicts(&ruby)
    ));
    // Dotnet kinds have verdicts of their own: a `.sln`, a lock, a
    // project and a public config make the run public; a `<Target` in
    // the project does not.
    let dotnet = BTreeMap::from([
        (
            "app/app.csproj".into(),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"x\" Version=\"1.0.0\" /></ItemGroup></Project>".into(),
        ),
        (
            "app/packages.lock.json".into(),
            "{\"version\":1,\"dependencies\":{}}".into(),
        ),
        (
            "app.sln".into(),
            "Microsoft Visual Studio Solution File, Format Version 12.00\n".into(),
        ),
        (
            "nuget.config".into(),
            "<configuration><packageSources><add key=\"nuget.org\" value=\"https://api.nuget.org/v3/index.json\" /></packageSources></configuration>".into(),
        ),
    ]);
    assert!(public_only(
        descriptor(Ecosystem::Dotnet),
        &baseline(&dotnet),
        &verdicts(&dotnet)
    ));
    let mut targeted = dotnet.clone();
    targeted.insert(
        "app/app.csproj".into(),
        "<Project><Target Name=\"x\" /></Project>".into(),
    );
    assert!(!public_only(
        descriptor(Ecosystem::Dotnet),
        &baseline(&targeted),
        &verdicts(&targeted)
    ));
}

/// In the `public` partition Go fetches only through proxy.golang.org —
/// `direct`, which could reach a host only the server's network sees, is
/// never set — and a run that fails there is retried in the installation
/// partition with Go's environment as before (GOPROXY unset).
#[tokio::test]
async fn go_fetches_only_through_the_proxy_in_the_public_partition() {
    let files = BTreeMap::from([
        ("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into()),
        ("go.sum".into(), "\n".into()),
    ]);
    let goproxy = std::ffi::OsStr::new("GOPROXY");
    let gomodcache = |env: &BTreeMap<std::ffi::OsString, std::ffi::OsString>| {
        env[std::ffi::OsStr::new("GOMODCACHE")]
            .to_string_lossy()
            .into_owned()
    };
    let go_envs = |executor: &Fixture| {
        let calls = executor.calls.lock().unwrap();
        let envs = executor.envs.lock().unwrap();
        calls
            .iter()
            .zip(envs.iter())
            .filter(|(args, _)| {
                invocation(args)
                    .is_some_and(|(_, command)| command.first().is_some_and(|bin| bin == "go"))
            })
            .map(|(_, env)| env.clone())
            .collect::<Vec<_>>()
    };
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(executor.clone());
    let mut first = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &first, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut first, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let root = temp.path().join("cache/tool-caches");
    let envs = go_envs(&executor);
    assert!(!envs.is_empty());
    for env in &envs {
        assert_eq!(
            env[goproxy],
            std::ffi::OsString::from("https://proxy.golang.org"),
            "{env:?}"
        );
        assert!(
            gomodcache(env).starts_with(&root.join("public").to_string_lossy().into_owned()),
            "{env:?}"
        );
    }
    // A failing `public` run is retried in the installation partition
    // with GOPROXY unset, so repositories with internal modules work.
    let executor = fixture(files.clone(), true, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = Runner::new(temp.path().join("cache"), "x").with_executor(executor.clone());
    let mut failed = snapshot(&files);
    let mut p = maintenance(&repo(), &config, &failed, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut failed, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let root = temp.path().join("cache/tool-caches");
    let envs = go_envs(&executor);
    assert!(envs.len() >= 2, "{envs:?}");
    assert_eq!(
        envs[0][goproxy],
        std::ffi::OsString::from("https://proxy.golang.org"),
        "{:?}",
        envs[0]
    );
    assert!(
        gomodcache(&envs[0]).starts_with(&root.join("public").to_string_lossy().into_owned()),
        "{:?}",
        envs[0]
    );
    for env in &envs[1..] {
        assert!(!env.contains_key(goproxy), "{env:?}");
        assert!(
            gomodcache(env).starts_with(
                &root
                    .join("installation-local")
                    .to_string_lossy()
                    .into_owned()
            ),
            "{env:?}"
        );
    }
}

/// An unused partition is pruned after its age, oversized ones evict
/// least-recently-used private partitions first and `public` last, and a
/// partition a run holds is never removed.
///
/// Each prune works on a root no earlier prune has locked. A child process
/// another test forks shares every open file description until it execs,
/// so the `prune.lock` the last prune just closed can still be locked for
/// that moment, and a prune that finds it held skips, as it should.
#[test]
fn tool_cache_partitions_prune_by_age_size_and_use() {
    let temp = tempfile::tempdir().unwrap();
    let now = std::time::SystemTime::now();
    let make = |root: &Path, name: &str, age: std::time::Duration, bytes: usize| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("data"), vec![0u8; bytes]).unwrap();
        let used = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(".used"))
            .unwrap();
        used.set_modified(now - age).unwrap();
    };
    // A run holds `private-held` under `root`, so even stale it stays.
    let hold = |root: &Path| {
        let held = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("private-held.lock"))
            .unwrap();
        held.lock_shared().unwrap();
        held
    };
    let day = std::time::Duration::from_secs(86_400);
    // Stale goes; the cap (21 bytes) then evicts private-older, the least
    // recently used private partition, before private-newer.
    let root = temp.path().join("by-age-and-size");
    make(&root, "private-stale", day * 15, 1);
    make(&root, "private-older", day, 10);
    make(&root, "private-newer", std::time::Duration::ZERO, 10);
    make(&root, "private-held", day * 15, 1);
    make(&root, "public", std::time::Duration::ZERO, 10);
    let _held = hold(&root);
    caches::prune(&root, 21, now).unwrap();
    assert!(!root.join("private-stale").exists());
    assert!(!root.join("private-older").exists());
    assert!(root.join("private-newer").exists());
    assert!(root.join("private-held").exists());
    assert!(root.join("public").exists());
    // A cap below everything evicts every private partition no run holds,
    // then public.
    let root = temp.path().join("public-last");
    make(&root, "private-newer", std::time::Duration::ZERO, 10);
    make(&root, "private-held", day * 15, 1);
    make(&root, "public", std::time::Duration::ZERO, 10);
    let _held = hold(&root);
    caches::prune(&root, 0, now).unwrap();
    assert!(!root.join("private-newer").exists());
    assert!(!root.join("public").exists());
    assert!(root.join("private-held").exists());
    assert!(root.join("private-held.lock").exists());
}

/// A repository that commits its own registry credentials is refused before
/// any tool runs: the shared public partition must never hold what those
/// credentials fetched.
#[tokio::test]
async fn a_repository_that_commits_credentials_runs_no_tool() {
    let files = BTreeMap::from([
        ("package.json".into(), "{}\n".into()),
        ("bun.lock".into(), "{}\n".into()),
        (
            ".npmrc".into(),
            "//npm.acme.test/:_authToken=t0ken\n".into(),
        ),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(
        reason.contains(".npmrc holds a credential in repository config"),
        "{reason}"
    );
    // Only the checkout's git calls ran; no tool did.
    let calls = executor.calls.lock().unwrap();
    assert!(
        recorded(&calls)
            .iter()
            .all(|(_, command)| command.first().map(String::as_str) == Some("git")),
        "{calls:?}"
    );
}

/// Eviction removes a partition whose files and directories are read-only,
/// as an older Go module cache wrote them.
#[test]
fn tool_cache_eviction_removes_read_only_partitions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("tool-caches");
    let partition = root.join("private-old");
    let nested = partition.join("gomod/cache/download/acme.dev/x/@v");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("list"), "v1.0.0\n").unwrap();
    let mut read_only = std::fs::metadata(&nested).unwrap().permissions();
    read_only.set_readonly(true);
    for path in [&partition, &nested, &nested.join("list")] {
        std::fs::set_permissions(path, read_only.clone()).unwrap();
    }
    let now = std::time::SystemTime::now();
    caches::prune(&root, 0, now).unwrap();
    assert!(!partition.exists());
}

/// A held `tool-caches/prune.lock` skips the prune entirely, so two prunes
/// never race their size accounting, while a root whose lock no one holds
/// is pruned. The second root is one no earlier prune or guard has locked:
/// a child another test forks shares a just-released lock's description
/// until it execs, and would hold the same root a moment longer.
#[test]
fn a_held_prune_lock_skips_the_prune() {
    let temp = tempfile::tempdir().unwrap();
    let now = std::time::SystemTime::now();
    let stale_in = |root: &Path| {
        let stale = root.join("private-stale");
        std::fs::create_dir_all(&stale).unwrap();
        let used = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(stale.join(".used"))
            .unwrap();
        used.set_modified(now - std::time::Duration::from_secs(15 * 86_400))
            .unwrap();
        stale
    };
    let held = temp.path().join("held");
    let stale = stale_in(&held);
    let guard = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(held.join("prune.lock"))
        .unwrap();
    guard.try_lock().unwrap();
    caches::prune(&held, 0, now).unwrap();
    assert!(stale.exists());
    let free = temp.path().join("free");
    let stale = stale_in(&free);
    caches::prune(&free, 0, now).unwrap();
    assert!(!stale.exists());
}

/// `upward` lists every match root first, and within a directory in `names`
/// order, so applying the files in order leaves the nearest, last-named one
/// winning, as mise's own precedence does.
#[test]
fn upward_orders_matches_root_first_then_by_name() {
    let paths: BTreeMap<String, ()> = [
        "mise.toml",
        ".tool-versions",
        "apps/.mise.toml",
        "apps/web/.tool-versions",
        "apps/web/mise.toml",
        "apps/webby/mise.toml",
        "apps/web/pkg/other.txt",
    ]
    .map(|path| (path.to_owned(), ()))
    .into();
    let names = [".tool-versions", "mise.toml", ".mise.toml"];
    assert_eq!(
        upward(&paths, "apps/web/pkg", &names),
        [
            ".tool-versions",
            "mise.toml",
            "apps/.mise.toml",
            "apps/web/.tool-versions",
            "apps/web/mise.toml",
        ]
    );
    assert_eq!(upward(&paths, "", &names), [".tool-versions", "mise.toml"]);
    assert!(upward(&paths, "docs", &["Cargo.lock"]).is_empty());
}

#[test]
fn nearest_takes_the_deepest_lock_directory_above_a_file() {
    let paths: BTreeSet<String> = [
        "package-lock.json",
        "apps/web/yarn.lock",
        "apps/web-legacy/package-lock.json",
        "apps/webby/pnpm-lock.yaml",
        "tools/sub/Cargo.lock",
    ]
    .map(String::from)
    .into();
    let node = ["package-lock.json", "yarn.lock", "pnpm-lock.yaml"];
    let nearest = |file: &str, names: &[&str]| nearest_dir(&paths, directory(file), names);
    assert_eq!(nearest("apps/web/package.json", &node), Some("apps/web"));
    assert_eq!(
        nearest("apps/web/pkg/a/package.json", &node),
        Some("apps/web")
    );
    // A sibling whose name extends the directory's does not count.
    assert_eq!(nearest("apps/we/package.json", &node), Some(""));
    assert_eq!(nearest("package.json", &node), Some(""));
    // A lock below the file does not govern it.
    assert_eq!(nearest("tools/Cargo.toml", &["Cargo.lock"]), None);
    assert_eq!(nearest("Cargo.toml", &["Cargo.lock"]), None);
}

/// (path, steers bitmask over ECOSYSTEMS, materialized, writable,
/// cargo_config, nuget.config)
#[rustfmt::skip]
const PINNED_TABLE: &[(&str, &str, bool, bool, bool, bool)] = &[
    ("package.json", "10000000000000", true, true, false, false),
    ("sub/dir/package.json", "10000000000000", true, true, false, false),
    ("package-lock.json", "10000000000000", true, true, false, false),
    ("sub/dir/package-lock.json", "10000000000000", true, true, false, false),
    ("npm-shrinkwrap.json", "10000000000000", true, true, false, false),
    ("sub/dir/npm-shrinkwrap.json", "10000000000000", true, true, false, false),
    ("aube-lock.yaml", "10000000000000", true, true, false, false),
    ("sub/dir/aube-lock.yaml", "10000000000000", true, true, false, false),
    ("pnpm-lock.yaml", "10000000000000", true, true, false, false),
    ("sub/dir/pnpm-lock.yaml", "10000000000000", true, true, false, false),
    ("yarn.lock", "10000000000000", true, true, false, false),
    ("sub/dir/yarn.lock", "10000000000000", true, true, false, false),
    ("bun.lock", "10000000000000", true, true, false, false),
    ("sub/dir/bun.lock", "10000000000000", true, true, false, false),
    ("bun.lockb", "00000000000000", false, false, false, false),
    ("sub/dir/bun.lockb", "00000000000000", false, false, false, false),
    ("pnpm-workspace.yaml", "10000000000000", true, false, false, false),
    ("sub/dir/pnpm-workspace.yaml", "10000000000000", true, false, false, false),
    (".npmrc", "10000000000000", true, false, false, false),
    ("sub/dir/.npmrc", "10000000000000", true, false, false, false),
    (".yarnrc.yml", "10000000000000", true, false, false, false),
    ("sub/dir/.yarnrc.yml", "10000000000000", true, false, false, false),
    ("bunfig.toml", "10000000000000", true, false, false, false),
    ("sub/dir/bunfig.toml", "10000000000000", true, false, false, false),
    (".nvmrc", "00000000000000", false, false, false, false),
    ("sub/dir/.nvmrc", "00000000000000", false, false, false, false),
    (".node-version", "00000000000000", false, false, false, false),
    ("sub/dir/.node-version", "00000000000000", false, false, false, false),
    ("pyproject.toml", "00000100000000", true, true, false, false),
    ("sub/dir/pyproject.toml", "00000100000000", true, true, false, false),
    ("uv.toml", "00000100000000", true, false, false, false),
    ("sub/dir/uv.toml", "00000100000000", true, false, false, false),
    ("poetry.toml", "00000100000000", true, false, false, false),
    ("sub/dir/poetry.toml", "00000100000000", true, false, false, false),
    ("pdm.toml", "00000100000000", true, false, false, false),
    ("sub/dir/pdm.toml", "00000100000000", true, false, false, false),
    (".pdm.toml", "00000100000000", true, false, false, false),
    ("sub/dir/.pdm.toml", "00000100000000", true, false, false, false),
    ("pixi.toml", "00000100000000", false, false, false, false),
    ("sub/dir/pixi.toml", "00000100000000", false, false, false, false),
    ("hatch.toml", "00000100000000", false, false, false, false),
    ("sub/dir/hatch.toml", "00000100000000", false, false, false, false),
    ("uv.lock", "00000100000000", true, true, false, false),
    ("sub/dir/uv.lock", "00000100000000", true, true, false, false),
    ("poetry.lock", "00000100000000", true, true, false, false),
    ("sub/dir/poetry.lock", "00000100000000", true, true, false, false),
    (".python-version", "00000000000000", true, false, false, false),
    ("sub/dir/.python-version", "00000000000000", true, false, false, false),
    ("pip.conf", "00000000000000", false, false, false, false),
    ("sub/dir/pip.conf", "00000000000000", false, false, false, false),
    ("pip.ini", "00000000000000", false, false, false, false),
    ("sub/dir/pip.ini", "00000000000000", false, false, false, false),
    ("requirements.txt", "00000000000000", false, false, false, false),
    ("sub/dir/requirements.txt", "00000000000000", false, false, false, false),
    ("requirements.in", "00000000000000", false, false, false, false),
    ("sub/dir/requirements.in", "00000000000000", false, false, false, false),
    ("Pipfile", "00000000000000", false, false, false, false),
    ("sub/dir/Pipfile", "00000000000000", false, false, false, false),
    ("Pipfile.lock", "00000000000000", false, false, false, false),
    ("sub/dir/Pipfile.lock", "00000000000000", false, false, false, false),
    ("pdm.lock", "00000100000000", true, true, false, false),
    ("sub/dir/pdm.lock", "00000100000000", true, true, false, false),
    ("pylock.toml", "00000100000000", true, true, false, false),
    ("sub/dir/pylock.toml", "00000100000000", true, true, false, false),
    ("Gemfile", "00000000100000", true, true, false, false),
    ("sub/dir/Gemfile", "00000000100000", true, true, false, false),
    ("Gemfile.lock", "00000000100000", true, true, false, false),
    ("sub/dir/Gemfile.lock", "00000000100000", true, true, false, false),
    (".ruby-version", "00000000000000", false, false, false, false),
    ("sub/dir/.ruby-version", "00000000000000", false, false, false, false),
    ("example.gemspec", "00000000100000", true, false, false, false),
    ("sub/dir/example.gemspec", "00000000100000", true, false, false, false),
    ("composer.json", "00000000010000", true, true, false, false),
    ("sub/dir/composer.json", "00000000010000", true, true, false, false),
    ("composer.lock", "00000000010000", true, true, false, false),
    ("sub/dir/composer.lock", "00000000010000", true, true, false, false),
    ("Cargo.toml", "01000000000000", true, true, false, false),
    ("sub/dir/Cargo.toml", "01000000000000", true, true, false, false),
    ("Cargo.lock", "01000000000000", true, true, false, false),
    ("sub/dir/Cargo.lock", "01000000000000", true, true, false, false),
    (".cargo/config.toml", "00000000000000", false, false, true, false),
    ("sub/dir/.cargo/config.toml", "00000000000000", false, false, true, false),
    (".cargo/config", "00000000000000", false, false, true, false),
    ("sub/dir/.cargo/config", "00000000000000", false, false, true, false),
    ("rust-toolchain", "00000000000000", false, false, false, false),
    ("sub/dir/rust-toolchain", "00000000000000", false, false, false, false),
    ("rust-toolchain.toml", "00000000000000", false, false, false, false),
    ("sub/dir/rust-toolchain.toml", "00000000000000", false, false, false, false),
    ("lib.rs", "00000000000000", true, false, false, false),
    ("sub/dir/lib.rs", "00000000000000", true, false, false, false),
    ("go.mod", "00000000000000", true, true, false, false),
    ("sub/dir/go.mod", "00000000000000", true, true, false, false),
    ("go.work", "00000000000000", true, false, false, false),
    ("sub/dir/go.work", "00000000000000", true, false, false, false),
    ("go.sum", "00000000000000", true, true, false, false),
    ("sub/dir/go.sum", "00000000000000", true, true, false, false),
    ("go.work.sum", "00000000000000", true, false, false, false),
    ("sub/dir/go.work.sum", "00000000000000", true, false, false, false),
    ("main.go", "00000000000000", true, false, false, false),
    ("sub/dir/main.go", "00000000000000", true, false, false, false),
    ("nuget.config", "00000001000000", true, false, false, true),
    ("sub/dir/nuget.config", "00000001000000", true, false, false, true),
    ("NuGet.Config", "00000001000000", true, false, false, true),
    ("sub/dir/NuGet.Config", "00000001000000", true, false, false, true),
    ("NUGET.CONFIG", "00000001000000", true, false, false, true),
    ("sub/dir/NUGET.CONFIG", "00000001000000", true, false, false, true),
    ("packages.lock.json", "00000001000000", true, true, false, false),
    ("sub/dir/packages.lock.json", "00000001000000", true, true, false, false),
    ("global.json", "00000001000000", true, true, false, false),
    ("sub/dir/global.json", "00000001000000", true, true, false, false),
    ("dotnet-tools.json", "00000001000000", true, true, false, false),
    ("sub/dir/dotnet-tools.json", "00000001000000", true, true, false, false),
    (".config/dotnet-tools.json", "00000001000000", true, true, false, false),
    ("sub/dir/.config/dotnet-tools.json", "00000001000000", true, true, false, false),
    ("Directory.Packages.props", "00000001000000", true, true, false, false),
    ("sub/dir/Directory.Packages.props", "00000001000000", true, true, false, false),
    ("Directory.Build.props", "00000001000000", true, true, false, false),
    ("sub/dir/Directory.Build.props", "00000001000000", true, true, false, false),
    ("Directory.Build.targets", "00000001000000", true, false, false, false),
    ("sub/dir/Directory.Build.targets", "00000001000000", true, false, false, false),
    ("app.csproj", "00000001000000", true, false, false, false),
    ("sub/dir/app.csproj", "00000001000000", true, false, false, false),
    ("app.fsproj", "00000001000000", true, false, false, false),
    ("sub/dir/app.fsproj", "00000001000000", true, false, false, false),
    ("app.vbproj", "00000001000000", true, false, false, false),
    ("sub/dir/app.vbproj", "00000001000000", true, false, false, false),
    ("app.sln", "00000001000000", true, false, false, false),
    ("sub/dir/app.sln", "00000001000000", true, false, false, false),
    ("app.slnx", "00000001000000", true, false, false, false),
    ("sub/dir/app.slnx", "00000001000000", true, false, false, false),
    ("app.slnf", "00000000000000", false, false, false, false),
    ("sub/dir/app.slnf", "00000000000000", false, false, false, false),
    ("x.props", "00000001000000", false, false, false, false),
    ("sub/dir/x.props", "00000001000000", false, false, false, false),
    ("x.targets", "00000001000000", false, false, false, false),
    ("sub/dir/x.targets", "00000001000000", false, false, false, false),
    ("x.rsp", "00000000000000", false, false, false, false),
    ("sub/dir/x.rsp", "00000000000000", false, false, false, false),
    ("x.projitems", "00000000000000", false, false, false, false),
    ("sub/dir/x.projitems", "00000000000000", false, false, false, false),
    ("x.user", "00000000000000", false, false, false, false),
    ("sub/dir/x.user", "00000000000000", false, false, false, false),
    ("x.msbuild", "00000000000000", false, false, false, false),
    ("sub/dir/x.msbuild", "00000000000000", false, false, false, false),
    ("x.pubxml", "00000000000000", false, false, false, false),
    ("sub/dir/x.pubxml", "00000000000000", false, false, false, false),
    ("main.tf", "00000000000000", true, true, false, false),
    ("sub/dir/main.tf", "00000000000000", true, true, false, false),
    (".terraform.lock.hcl", "00000000000000", true, true, false, false),
    ("sub/dir/.terraform.lock.hcl", "00000000000000", true, true, false, false),
    (".terraform-version", "00000000000000", false, false, false, false),
    ("sub/dir/.terraform-version", "00000000000000", false, false, false, false),
    ("mise.toml", "00000000000000", true, false, false, false),
    ("sub/dir/mise.toml", "00000000000000", true, false, false, false),
    (".mise.toml", "00000000000000", true, false, false, false),
    ("sub/dir/.mise.toml", "00000000000000", true, false, false, false),
    ("mise.lock", "00000000000000", true, true, false, false),
    ("sub/dir/mise.lock", "00000000000000", true, true, false, false),
    (".tool-versions", "00000000000000", true, false, false, false),
    ("sub/dir/.tool-versions", "00000000000000", true, false, false, false),
    ("mise.local.toml", "00000000000000", false, false, false, false),
    ("sub/dir/mise.local.toml", "00000000000000", false, false, false, false),
    (".miserc.toml", "00000000000000", false, false, false, false),
    ("sub/dir/.miserc.toml", "00000000000000", false, false, false, false),
    (".config/mise.toml", "00000000000000", true, false, false, false),
    ("sub/dir/.config/mise.toml", "00000000000000", true, false, false, false),
    ("mise/config.toml", "00000000000000", true, false, false, false),
    ("sub/dir/mise/config.toml", "00000000000000", true, false, false, false),
    (".mise/config.toml", "00000000000000", true, false, false, false),
    ("sub/dir/.mise/config.toml", "00000000000000", true, false, false, false),
    ("mise.ci.toml", "00000000000000", true, false, false, false),
    ("sub/dir/.config/mise.ci.toml", "00000000000000", true, false, false, false),
    ("mise.ci.local.toml", "00000000000000", false, false, false, false),
    ("mise.ci.lock", "00000000000000", true, true, false, false),
    ("sub/dir/mise.ci.lock", "00000000000000", true, true, false, false),
    ("mise.local.lock", "00000000000000", false, false, false, false),
    ("pom.xml", "00000000000000", false, false, false, false),
    ("sub/dir/pom.xml", "00000000000000", false, false, false, false),
    ("settings.xml", "00000000000000", false, false, false, false),
    ("sub/dir/settings.xml", "00000000000000", false, false, false, false),
    ("custom-settings.xml", "00000000000000", false, false, false, false),
    ("sub/dir/custom-settings.xml", "00000000000000", false, false, false, false),
    (".mvn/maven.config", "00000000000000", false, false, false, false),
    ("sub/dir/.mvn/maven.config", "00000000000000", false, false, false, false),
    ("build.gradle.kts", "00000000000000", false, false, false, false),
    ("sub/dir/build.gradle.kts", "00000000000000", false, false, false, false),
    ("settings.gradle.kts", "00000000000000", false, false, false, false),
    ("sub/dir/settings.gradle.kts", "00000000000000", false, false, false, false),
    ("build.gradle", "00000000000000", false, false, false, false),
    ("sub/dir/build.gradle", "00000000000000", false, false, false, false),
    ("gradle.lockfile", "00000000000000", false, false, false, false),
    ("sub/dir/gradle.lockfile", "00000000000000", false, false, false, false),
    ("gradle-wrapper.properties", "00000000000000", true, true, false, false),
    ("sub/dir/gradle-wrapper.properties", "00000000000000", true, true, false, false),
    ("gradle/wrapper/gradle-wrapper.properties", "00000000000000", true, true, false, false),
    ("sub/dir/gradle/wrapper/gradle-wrapper.properties", "00000000000000", true, true, false, false),
    ("build-logic/settings.gradle.kts", "00000000000000", false, false, false, false),
    ("sub/dir/build-logic/settings.gradle.kts", "00000000000000", false, false, false, false),
    ("buildSrc/build.gradle.kts", "00000000000000", false, false, false, false),
    ("sub/dir/buildSrc/build.gradle.kts", "00000000000000", false, false, false, false),
    ("src/main/kotlin/App.kt", "00000000000000", false, false, false, false),
    ("sub/dir/src/main/kotlin/App.kt", "00000000000000", false, false, false, false),
    ("flake.nix", "00000000000000", true, false, false, false),
    ("sub/dir/flake.nix", "00000000000000", true, false, false, false),
    ("flake.lock", "00000000000000", true, true, false, false),
    ("sub/dir/flake.lock", "00000000000000", true, true, false, false),
    ("apm.yml", "00000000000000", true, false, false, false),
    ("sub/dir/apm.yml", "00000000000000", true, false, false, false),
    ("apm.yaml", "00000000000000", false, false, false, false),
    ("sub/dir/apm.yaml", "00000000000000", false, false, false, false),
    ("apm.lock.yaml", "00000000000000", true, true, false, false),
    ("sub/dir/apm.lock.yaml", "00000000000000", true, true, false, false),
    ("Chart.yaml", "00000000000010", true, true, false, false),
    ("sub/dir/Chart.yaml", "00000000000010", true, true, false, false),
    ("Chart.lock", "00000000000010", true, true, false, false),
    ("sub/dir/Chart.lock", "00000000000010", true, true, false, false),
    ("PklProject", "00000000000001", true, false, false, false),
    ("sub/dir/PklProject", "00000000000001", true, false, false, false),
    ("PklProject.deps.json", "00000000000001", true, true, false, false),
    ("sub/dir/PklProject.deps.json", "00000000000001", true, true, false, false),
    ("hk.pkl", "00000000000000", false, false, false, false),
    (".github/workflows/ci.yaml", "00000000000000", false, false, false, false),
    ("sub/dir/.github/workflows/ci.yaml", "00000000000000", false, false, false, false),
    (".gitea/workflows/ci.yaml", "00000000000000", false, false, false, false),
    ("sub/dir/.gitea/workflows/ci.yaml", "00000000000000", false, false, false, false),
    (".gitlab-ci.yml", "00000000000000", false, false, false, false),
    ("sub/dir/.gitlab-ci.yml", "00000000000000", false, false, false, false),
    (".pre-commit-config.yaml", "00000000000000", false, false, false, false),
    ("sub/dir/.pre-commit-config.yaml", "00000000000000", false, false, false, false),
    ("devcontainer.json", "00000000000000", false, false, false, false),
    ("sub/dir/devcontainer.json", "00000000000000", false, false, false, false),
    (".devcontainer.json", "00000000000000", false, false, false, false),
    ("sub/dir/.devcontainer.json", "00000000000000", false, false, false, false),
    ("Dockerfile", "00000000000000", false, false, false, false),
    ("sub/dir/Dockerfile", "00000000000000", false, false, false, false),
    ("Dockerfile.dev", "00000000000000", false, false, false, false),
    ("sub/dir/Dockerfile.dev", "00000000000000", false, false, false, false),
    ("docker-compose.yml", "00000000000000", false, false, false, false),
    ("sub/dir/docker-compose.yml", "00000000000000", false, false, false, false),
    ("compose.yaml", "00000000000000", false, false, false, false),
    ("sub/dir/compose.yaml", "00000000000000", false, false, false, false),
    (".copier-answers.yml", "00000000000000", false, false, false, false),
    ("sub/dir/.copier-answers.yml", "00000000000000", false, false, false, false),
    (".woodpecker/ci.yaml", "00000000000000", false, false, false, false),
    ("sub/dir/.woodpecker/ci.yaml", "00000000000000", false, false, false, false),
    ("kustomization.yaml", "00000000000000", false, false, false, false),
    ("sub/dir/kustomization.yaml", "00000000000000", false, false, false, false),
    ("action.yml", "00000000000000", false, false, false, false),
    ("sub/dir/action.yml", "00000000000000", false, false, false, false),
    ("README.md", "00000000000000", false, false, false, false),
    ("sub/dir/README.md", "00000000000000", false, false, false, false),
    ("foo.toml", "00000000000000", false, false, false, false),
    ("sub/dir/foo.toml", "00000000000000", false, false, false, false),
    ("x/settings.json", "00000000000000", false, false, false, false),
    ("sub/dir/x/settings.json", "00000000000000", false, false, false, false),
    ("random.txt", "00000000000000", false, false, false, false),
    ("sub/dir/random.txt", "00000000000000", false, false, false, false),
    (".env", "00000000000000", false, false, false, false),
    ("sub/dir/.env", "00000000000000", false, false, false, false),
    ("WORKSPACE", "00000000000000", false, false, false, false),
    ("sub/dir/WORKSPACE", "00000000000000", false, false, false, false),
    ("deno.json", "00000000000000", false, false, false, false),
    ("sub/dir/deno.json", "00000000000000", false, false, false, false),
    (".bundle", "00000000000000", false, false, false, false),
    ("sub/dir/.bundle", "00000000000000", false, false, false, false),
    (".bundle/config", "00000000000000", false, false, false, false),
    ("sub/dir/.bundle/config", "00000000000000", false, false, false, false),
    (".mvn", "00000000000000", false, false, false, false),
    ("sub/dir/.mvn", "00000000000000", false, false, false, false),
    (".cargo", "00000000000000", false, false, false, false),
    ("sub/dir/.cargo", "00000000000000", false, false, false, false),
    ("build-logic", "00000000000000", false, false, false, false),
    ("sub/dir/build-logic", "00000000000000", false, false, false, false),
    ("buildSrc", "00000000000000", false, false, false, false),
    ("sub/dir/buildSrc", "00000000000000", false, false, false, false),
    ("build-conventions", "00000000000000", false, false, false, false),
    ("sub/dir/build-conventions", "00000000000000", false, false, false, false),
    ("gradle/plugins", "00000000000000", false, false, false, false),
    ("sub/dir/gradle/plugins", "00000000000000", false, false, false, false),
];

/// The per-path update classification: `steers` per ecosystem,
/// `materialized`, `writable`, `cargo_config` and the nuget.config
/// predicate, for root and nested forms of representative paths.
#[test]
fn file_classification_is_pinned() {
    const ECOSYSTEMS: &[Ecosystem] = &[
        Ecosystem::Node,
        Ecosystem::Cargo,
        Ecosystem::Go,
        Ecosystem::Terraform,
        Ecosystem::Mise,
        Ecosystem::Python,
        Ecosystem::GradleWrapper,
        Ecosystem::Dotnet,
        Ecosystem::Ruby,
        Ecosystem::Php,
        Ecosystem::Nix,
        Ecosystem::Apm,
        Ecosystem::Helm,
        Ecosystem::Pkl,
    ];
    for &(path, mask, mat, writ, cargo, nuget) in PINNED_TABLE {
        for (index, ecosystem) in ECOSYSTEMS.iter().enumerate() {
            assert_eq!(
                steers(descriptor(*ecosystem), path),
                mask.as_bytes()[index] == b'1',
                "{path}: steers {ecosystem:?}"
            );
        }
        assert_eq!(materialized(path), mat, "{path}: materialized");
        assert_eq!(
            patchula_manager::roles::roles(path).writable,
            writ,
            "{path}: writable"
        );
        assert_eq!(
            patchula_manager::roles::cargo_config(path),
            cargo,
            "{path}: cargo_config"
        );
        assert_eq!(
            patchula_manager::roles::nuget_config(path),
            nuget,
            "{path}: nuget.config"
        );
    }
}

fn update() -> Update {
    Update {
        new_value: Some("1.2.0".into()),
        new_version: Some("1.2.0".into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"minor"})).unwrap()
    }
}

/// No tool regenerates a `packages.lock.json`: restore evaluates MSBuild,
/// which runs code the repository and its packages chose. An update or
/// maintenance that would move one is skipped with that reason, and nothing
/// runs, not even the checkout's tools.
#[tokio::test]
async fn packages_lock_json_is_refused_without_running_dotnet() {
    let files = BTreeMap::from([
        ("a/b/app.csproj".into(), "<Project/>\n".into()),
        ("a/b/packages.lock.json".into(), "old lock\n".into()),
        (
            "global.json".into(),
            "{\"sdk\":{\"version\":\"8.0.100\"}}\n".into(),
        ),
    ]);
    for update in [false, true] {
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snap = snapshot(&files);
        let config = config();
        let p = maintenance(&repo(), &config, &snap, &[], None, monday())
            .unwrap()
            .unwrap();
        let mut draft = Draft::from(p);
        draft
            .lock_jobs_mut()
            .retain(|j| j.ecosystem == Ecosystem::Dotnet);
        let mut p = if update {
            draft
                .update()
                .content("a/b/app.csproj", "<Project><!-- edited --></Project>\n")
                .build()
        } else {
            draft.build()
        };
        assert_eq!(p.lock_jobs().len(), 1);
        prepare_one(&runner, &mut p, &mut snap, &config).await;
        assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
        let reason = p.action().reason.clone().unwrap_or_default();
        assert!(
            reason.contains("packages.lock.json in a/b is not regenerated")
                && reason.contains("MSBuild"),
            "{reason}"
        );
        assert!(!p.lockfiles_ready());
        let calls = executor.calls.lock().unwrap();
        assert!(
            !calls
                .iter()
                .any(|args| args.iter().any(|a| a.starts_with("dotnet"))),
            "dotnet ran: {calls:?}"
        );
    }
}

/// Go runs `go mod download` unless asked to tidy, and GOPRIVATE plus a
/// `.netrc` carry the credentials of basic entries to the tool.
#[tokio::test]
async fn go_gets_private_hosts_through_netrc_and_downloads() {
    let files = BTreeMap::from([
        ("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into()),
        ("go.sum".into(), "sums\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let entry = patchula_http::Credential::new(
        "https://go.acme.dev",
        patchula_http::Auth::Basic {
            username: "ci".into(),
            password: "pw".into(),
        },
    )
    .unwrap()
    .for_tools();
    let runner = test_runner(temp.path(), executor.clone()).with_registries(&[entry]);
    let mut snapshot = snapshot(&files);
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nlockfiles { refresh = true; tidyGo = false; }".into(),
        )]),
    )
    .unwrap();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let envs = executor.envs.lock().unwrap();
    let go_env = envs
        .iter()
        .find(|env| env.contains_key(std::ffi::OsStr::new("GOPRIVATE")))
        .unwrap_or_else(|| panic!("no GOPRIVATE in {envs:?}"));
    assert_eq!(
        go_env[std::ffi::OsStr::new("GOPRIVATE")],
        std::ffi::OsString::from("go.acme.dev")
    );
    let calls = executor.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|args| args.windows(2).any(|w| w == ["mod", "download"])),
        "{calls:?}"
    );
}

/// A directory-scope cargo job refreshes the whole workspace lockfile.
#[tokio::test]
async fn cargo_runs_update_workspace_for_untargeted_jobs() {
    let files = BTreeMap::from([
        ("Cargo.toml".into(), "[package]\nname='app'\n".into()),
        ("Cargo.lock".into(), "version = 4\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p);
    draft
        .lock_jobs_mut()
        .retain(|j| j.ecosystem == Ecosystem::Cargo);
    p = draft.update().build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let calls = executor.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|args| args.iter().any(|a| a == "--workspace")),
        "{calls:?}"
    );
}

/// Each descriptor's install rules: cargo installs through rustup
/// (nothing through mise), and PHP installs only when both tools are
/// pinned.
#[test]
fn install_specs_cover_the_special_cases() {
    let defaults = tool_defaults().unwrap();
    assert!(
        descriptor(Ecosystem::Cargo)
            .install_specs(defaults)
            .is_empty()
    );
    let missing: toml_edit::Document<&'static str> =
        toml_edit::Document::parse("[tools]\nphp = 1\ncomposer = 'x'\n").unwrap();
    assert!(
        descriptor(Ecosystem::Php)
            .install_specs(&missing)
            .is_empty()
    );
}

/// Cargo's lockfile reader answers empty for a lockfile it cannot parse,
/// and a package job whose versions are not semver takes the update path.
#[test]
fn cargo_lockfile_reader_answers_empty_for_what_it_cannot_parse() {
    assert!(cargo::crates_io_entries("this is not [toml", "tokio").is_empty());
}
#[tokio::test]
async fn cargo_package_job_with_unparseable_versions_still_updates() {
    let files = BTreeMap::from([
        ("Cargo.toml".into(), "[package]\nname='app'\n".into()),
        ("Cargo.lock".into(), "version = 4\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(BranchAction {
        repository: "demo/app".into(),
        branch: "patchula/x".into(),
        base_commit: "a".repeat(40),
        status: BranchStatus::Planned,
        reason: None,
        message: "m".into(),
        previous_commit: None,
        commit: None,
        verified: None,
        lockfile_pending: false,
        files: Vec::new(),
    })
    .lock_jobs(vec![Job {
        ecosystem: Ecosystem::Cargo,
        directory: String::new(),
        scope: Scope::Package {
            package: "tokio".into(),
            current: Some("not semver".into()),
            target: Some("1.0.0".into()),
        },
        exact_version: false,
        publish_age_allow: false,
        wait_hours: 0,
        registries: Default::default(),
        lockfile: None,
    }])
    .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    let calls = executor.calls.lock().unwrap();
    assert!(
        calls.iter().any(|args| args.iter().any(|a| a == "update")),
        "{calls:?}"
    );
}

/// Cache partitions named `installation-<hash>` read back as installation
/// partitions in the prune listing, like the ones runs create.
#[test]
fn installation_partitions_parse_in_the_prune_listing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("tool-caches");
    for name in ["installation-abc", "private-def", "not-a-partition"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("marker"), "x").unwrap();
    }
    caches::prune(&root, 0, std::time::SystemTime::now()).unwrap();
    assert!(root.join("not-a-partition").exists());
    assert!(!root.join("installation-abc").exists());
}

/// Repository pins for tools the runner does not know are ignored, a table
/// without a version and a version with unsafe characters are refused, and a
/// pinless line is skipped.
#[tokio::test]
async fn tool_pins_from_manifests_are_checked_before_any_tool_runs() {
    for (file, content, expected) in [
        (".tool-versions", "unknown-tool 1.0\nnode 22.0.0\n", None),
        (".tool-versions", "node\n", None),
        (
            "mise.toml",
            "[tools]\nnode = { backend = \"x\" }\n",
            Some("node: expected a version string or table"),
        ),
        (
            "mise.toml",
            "[tools]\nnode = \"1.0; rm -rf /\"\n",
            Some("node: unsupported tool version"),
        ),
    ] {
        let files = BTreeMap::from([
            ("package.json".into(), "{}\n".into()),
            ("bun.lock".into(), "{}\n".into()),
            (file.into(), content.into()),
        ]);
        let executor = fixture(files.clone(), false, false);
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        if let Some(expected) = expected {
            assert_eq!(
                p.action().status,
                BranchStatus::Error,
                "{file} {content:?}: {:?}",
                p.action()
            );
            assert!(
                p.action()
                    .reason
                    .as_deref()
                    .is_some_and(|r| r.contains(expected)),
                "{content:?}: {:?}",
                p.action().reason
            );
        } else {
            assert_ne!(
                p.action().status,
                BranchStatus::Error,
                "{content:?}: {:?}",
                p.action()
            );
        }
    }
}

/// A checkout holds a job whose tool reads a tree entry that is not a plain
/// blob, and refuses contents that disagree with what ls-tree advertised
/// and trees whose files do not match the manifest extraction recorded.
#[tokio::test]
async fn checkout_fails_closed_on_unusual_modes_and_disagreements() {
    let files = BTreeMap::from([
        ("mise.toml".into(), "[tools]\nnode='22.0.0'\n".into()),
        ("bun.lock".into(), "{}\n".into()),
    ]);
    // A submodule where the run reads its tool versions holds the job.
    let mut executor = fixture(files.clone(), false, false);
    {
        let fixture = Arc::get_mut(&mut executor).unwrap();
        fixture
            .modes
            .insert("mise.toml".into(), "160000 commit".into());
    }
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snap1 = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snap1, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snap1, &config).await;
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("mise.toml")),
        "{:?}",
        p.action().reason
    );
    assert!(ran_no_tool(&executor), "a tool ran");
    // A checkout whose bytes do not hash to the advertised SHAs is refused.
    let mut executor = fixture(files.clone(), false, false);
    Arc::get_mut(&mut executor).unwrap().tamper = true;
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snap2 = snapshot(&files);
    let mut p = maintenance(&repo(), &config, &snap2, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snap2, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("checkout blob SHA mismatch")),
        "{:?}",
        p.action().reason
    );
    // A tree whose manifest differs from the extracted one is refused.
    let mut edited = files.clone();
    edited.insert("mise.toml".into(), "[tools]\nnode='23.0.0'\n".into());
    let executor = fixture(edited, false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snap3 = snapshot(&files);
    let p = maintenance(&repo(), &config, &snap3, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut p = Draft::from(p)
        .file(FileAction {
            path: "mise.toml".into(),
            blob_sha: blob_sha("[tools]\nnode='22.0.0'\n"),
            diff: String::new(),
        })
        .build();
    prepare_one(&runner, &mut p, &mut snap3, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("checkout disagrees with extracted manifest")),
        "{:?}",
        p.action().reason
    );
}

/// Whether no lockfile tool ran: only the checkout's own git calls did.
fn ran_no_tool(executor: &Fixture) -> bool {
    executor
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|args| args.iter().any(|arg| arg == "git"))
}

/// A Yarn project at the root beside `apps/web`, whose `yarn.lock` is a
/// link to the root's, and `tools`, whose `Cargo.lock` is a submodule.
fn linked_monorepo() -> (BTreeMap<String, String>, Arc<Fixture>) {
    let files = BTreeMap::from([
        ("package.json".to_string(), "{}\n".to_string()),
        ("yarn.lock".into(), BERRY_LOCK.into()),
        ("apps/web/package.json".into(), "{}\n".into()),
        ("apps/web/yarn.lock".into(), "../../yarn.lock".into()),
        (
            "tools/Cargo.toml".into(),
            "[package]\nname='tools'\nversion='1.0.0'\n".into(),
        ),
        ("tools/Cargo.lock".into(), "version = 4\n".into()),
    ]);
    let mut executor = fixture(files.clone(), false, false);
    let modes = &mut Arc::get_mut(&mut executor).unwrap().modes;
    modes.insert("apps/web/yarn.lock".into(), "120000 blob".into());
    modes.insert("tools/Cargo.lock".into(), "160000 commit".into());
    (files, executor)
}

/// A link or submodule no job's tool reads stays out of the checkout and
/// stops nothing: the root's Yarn run never reads the lock of the project
/// in `apps/web`, nor a Cargo lock.
#[tokio::test]
async fn a_link_no_job_reads_stays_out_of_the_checkout() {
    let (files, mut executor) = linked_monorepo();
    Arc::get_mut(&mut executor).unwrap().watch = Some("apps/web/yarn.lock".into());
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p).update();
    draft
        .lock_jobs_mut()
        .retain(|j| j.ecosystem == Ecosystem::Node && j.directory.is_empty());
    let mut p = draft.build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.contents().contains_key("yarn.lock"), "{:?}", p.contents());
    // The tool ran without the link in its tree, followed or not.
    assert_eq!(*executor.watched.lock().unwrap(), [String::new()]);
}

/// A link the job's own tool reads holds the update with a reason naming
/// it, before any tool runs. Maintenance holds only that job: the others
/// go on and the held one is named in the run's warnings, unless nothing
/// else changed, when maintenance holds whole.
#[tokio::test]
async fn a_link_a_job_reads_holds_that_job() {
    let config = config();
    let held = |reason: Option<&str>| {
        reason.is_some_and(|r| r.contains("apps/web/yarn.lock") && r.contains("symbolic link"))
    };
    // An update in `apps/web` holds whole.
    let (files, executor) = linked_monorepo();
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snap = snapshot(&files);
    let p = maintenance(&repo(), &config, &snap, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p).update();
    draft
        .lock_jobs_mut()
        .retain(|j| j.ecosystem == Ecosystem::Node && j.directory == "apps/web");
    assert!(!draft.lock_jobs_mut().is_empty());
    let mut p = draft.build();
    prepare_one(&runner, &mut p, &mut snap, &config).await;
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    assert!(held(p.action().reason.as_deref()), "{:?}", p.action());
    assert!(ran_no_tool(&executor), "a tool ran");
    // Maintenance relocks the root and warns about `apps/web`.
    let (files, executor) = linked_monorepo();
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let snap = snapshot(&files);
    let mut p = maintenance(&repo(), &config, &snap, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p);
    draft
        .lock_jobs_mut()
        .retain(|j| j.ecosystem == Ecosystem::Node);
    p = draft.build();
    let warnings = patchula_update::lock_all(
        &runner,
        std::slice::from_mut(&mut p),
        &snap,
        &config,
        &|| {},
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(p.contents().contains_key("yarn.lock"), "{:?}", p.contents());
    assert!(warnings.iter().any(|w| held(Some(w))), "{warnings:?}");
    // Maintenance with nothing else to relock holds whole.
    let files = BTreeMap::from([
        ("apps/web/package.json".to_string(), "{}\n".to_string()),
        ("apps/web/yarn.lock".into(), "../../yarn.lock".into()),
    ]);
    let mut executor = fixture(files.clone(), false, false);
    Arc::get_mut(&mut executor)
        .unwrap()
        .modes
        .insert("apps/web/yarn.lock".into(), "120000 blob".into());
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snap = snapshot(&files);
    let mut p = maintenance(&repo(), &config, &snap, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snap, &config).await;
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    assert!(held(p.action().reason.as_deref()), "{:?}", p.action());
    assert!(ran_no_tool(&executor), "a tool ran");
}

/// A tool that writes a file where the repository holds a link fails the
/// run: the commit would replace the link with that file.
#[tokio::test]
async fn a_tool_cannot_write_over_a_link() {
    let (files, mut executor) = linked_monorepo();
    Arc::get_mut(&mut executor).unwrap().extra = vec!["apps/web/yarn.lock".into()];
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    let mut draft = Draft::from(p).update();
    draft
        .lock_jobs_mut()
        .retain(|j| j.ecosystem == Ecosystem::Node && j.directory.is_empty());
    let mut p = draft.build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("apps/web/yarn.lock")),
        "{:?}",
        p.action()
    );
}

/// A tool may only write manifests and lockfiles: anything else is rejected,
/// and a mise.lock where no mise job ran is rejected too.
#[tokio::test]
async fn tools_cannot_write_outside_their_lockfiles_and_manifests() {
    for (extra, expected) in [
        ("src/main.rs", "tool modified unexpected file src/main.rs"),
        (
            "mise.lock",
            "tool modified unexpected mise lockfile mise.lock",
        ),
    ] {
        // Yarn runs in the project directory, where the fixture writes.
        let files = BTreeMap::from([
            ("package.json".into(), "{}\n".into()),
            ("yarn.lock".into(), BERRY_LOCK.into()),
        ]);
        let mut executor = fixture(files.clone(), false, false);
        Arc::get_mut(&mut executor).unwrap().extra = vec![extra.into()];
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        let mut draft = Draft::from(p);
        draft
            .lock_jobs_mut()
            .retain(|j| j.ecosystem == Ecosystem::Node);
        p = draft.build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{extra}: {:?}",
            p.action()
        );
        assert!(
            p.action()
                .reason
                .as_deref()
                .is_some_and(|r| r.contains(expected)),
            "{extra}: {:?}",
            p.action().reason
        );
    }
}

/// A lockfile a tool never writes is an error, not a silent skip.
#[tokio::test]
async fn a_tool_that_produces_no_lockfile_fails() {
    for (files, ecosystem, removes) in [
        (
            BTreeMap::from([
                ("package.json".into(), "{}\n".into()),
                ("bun.lock".into(), "{}\n".into()),
            ]),
            Ecosystem::Node,
            Vec::new(),
        ),
        (
            BTreeMap::from([
                (
                    "pyproject.toml".into(),
                    "[project]\nname = \"app\"\nversion = \"1.0\"\n".into(),
                ),
                ("uv.lock".into(), "{}\n".into()),
            ]),
            Ecosystem::Python,
            vec!["uv.lock".to_string()],
        ),
    ] {
        let mut executor = fixture_with(files.clone(), false, false, Some("other.lock".into()));
        Arc::get_mut(&mut executor).unwrap().removes = removes;
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        let mut draft = Draft::from(p);
        draft.lock_jobs_mut().retain(|j| j.ecosystem == ecosystem);
        p = draft.build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{ecosystem:?}: {:?}",
            p.action()
        );
        assert!(
            p.action()
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("tool did not produce")),
            "{ecosystem:?}: {:?}",
            p.action().reason
        );
    }
}

/// A flake job may only move inputs the lock records and accepts.
#[tokio::test]
async fn a_flake_job_for_an_input_the_lock_lacks_fails() {
    let files = flake(false);
    let executor = nix_fake(&files, "lock".into());
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    p = Draft::from(p)
        .update()
        .lock_jobs(vec![Job {
            ecosystem: Ecosystem::Nix,
            directory: "dev".into(),
            scope: Scope::Package {
                package: "ghost".into(),
                current: None,
                target: Some("rev".into()),
            },
            exact_version: false,
            publish_age_allow: false,
            wait_hours: 0,
            registries: Default::default(),
            lockfile: None,
        }])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("flake input ghost cannot be updated")),
        "{:?}",
        p.action().reason
    );
}

/// An unchanged Gemfile.lock after a targeted update fails the branch.
#[tokio::test]
async fn bundler_fails_when_the_lock_does_not_move() {
    let lock = "GEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.6)\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  rake (~> 13.0)\n";
    let files = BTreeMap::from([
        (
            "Gemfile".into(),
            "source \"https://rubygems.org\"\ngem \"rake\", \"~> 13.0\"\n".into(),
        ),
        ("Gemfile.lock".into(), lock.into()),
    ]);
    let mut executor = fixture(files.clone(), false, false);
    Arc::get_mut(&mut executor).unwrap().lock = Some(lock.into());
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let (mut p, _) = lock_only_plan(
        "bundler", "rubygems", &files, "Gemfile", "rake", "13.0.6", "14.0.0",
    );
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("Gemfile.lock did not change after the targeted upgrade")),
        "{:?}",
        p.action().reason
    );
}

/// A committed .terraform.lock.hcl is removed before terraform runs so the
/// tool rewrites it.
#[tokio::test]
async fn terraform_relocks_over_a_committed_lock() {
    let files = BTreeMap::from([
        ("main.tf".into(), "terraform {}\n".into()),
        (".terraform.lock.hcl".into(), "old lock\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(
        p.contents()[".terraform.lock.hcl"],
        "fixture deterministic lock\n"
    );
}

/// A regenerated mise.lock that drops a platform a tool had, or that
/// resolves a tool to a release the job did not ask for, fails the branch.
#[tokio::test]
async fn mise_lock_that_drops_platforms_or_moves_the_target_fails() {
    for (fault, expected) in [
        ("platform-drop", "mise lock dropped an existing platform"),
        ("mismatch", "mise lock did not resolve"),
    ] {
        let files = BTreeMap::from([
            ("mise.toml".into(), "[tools]\nnode = '22.0.0'\n".into()),
            (
                "mise.lock".into(),
                include_str!("fixtures/mise.lock").into(),
            ),
        ]);
        let executor = Arc::new(MiseFixture {
            git: fixture(files.clone(), false, false),
            fault,
            calls: Mutex::new(Vec::new()),
            tomls: Mutex::new(Vec::new()),
        });
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let dep = patchula_manager::Scanner::new(&config)
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap()
            .dependencies
            .into_iter()
            .find(|d| d.name == "node")
            .unwrap();
        let upd = Update {
            new_version: Some("24.0.0".into()),
            new_value: Some("24.0.0".into()),
            ..serde_json::from_value(serde_json::json!({"updateType":"major"})).unwrap()
        };
        let job = job(&dep, &upd, &snapshot).unwrap().unwrap();
        let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
            .unwrap()
            .unwrap();
        p = Draft::from(p)
            .update()
            .lock_jobs(vec![job])
            .edit(
                "mise.toml",
                "[tools]\nnode = '24.0.0'\n",
                FileAction {
                    path: "mise.toml".into(),
                    blob_sha: blob_sha("[tools]\nnode = '22.0.0'\n"),
                    diff: String::new(),
                },
            )
            .build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Error,
            "{fault}: {:?}",
            p.action()
        );
        assert!(
            p.action()
                .reason
                .as_deref()
                .is_some_and(|r| r.contains(expected)),
            "{fault}: {:?}",
            p.action().reason
        );
    }
}

/// A successful maintenance refresh records when it ran, so the next one
/// can tell it is not due.
#[tokio::test]
async fn a_finished_maintenance_write_records_its_run() {
    let cache = patchula_cache::Cache::open(":memory:", Default::default())
        .await
        .unwrap();
    let p = Draft::new(BranchAction {
        repository: "demo/app".into(),
        branch: "patchula/mise".into(),
        base_commit: "a".repeat(40),
        status: BranchStatus::Created,
        reason: None,
        message: "m".into(),
        previous_commit: None,
        commit: None,
        verified: None,
        lockfile_pending: false,
        files: Vec::new(),
    })
    .maintenance()
    .lockfiles_ready(true)
    .build();
    let now = chrono::Utc::now();
    let actions = vec![patchula_report::PullRequestAction {
        repository: "demo/app".into(),
        branch: "patchula/mise".into(),
        number: Some(1),
        url: None,
        status: patchula_report::PullRequestStatus::Created,
        reason: None,
    }];
    record_refresh(&cache, &[p], &actions, now).await.unwrap();
    let state = cache
        .state::<MaintenanceSuccess>(&refresh_scope("demo/app"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.0, now.timestamp());
}

/// A run whose installation token cannot be fetched fails before any tool.
#[tokio::test]
async fn a_failing_installation_token_stops_the_run() {
    struct Failing;
    impl patchula_github::Credentials for Failing {
        fn scope(&self) -> &str {
            "fail"
        }
        fn token(&self) -> patchula_github::Token<'_> {
            Box::pin(async { Err(patchula_github::Error::Configuration) })
        }
    }
    let files = BTreeMap::from([("bun.lock".into(), "{}\n".into())]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone()).with_credentials(Arc::new(Failing));
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("GitHub authentication failed")),
        "{:?}",
        p.action().reason
    );
}

/// The actions.lock tool's token: credentials that mint a repository-scoped
/// token give `Scoped`; every other run hands the tool the run's own token
/// (`RunToken`) — the same choice Renovate makes.
#[tokio::test]
async fn the_actions_lock_token_is_scoped_on_app_credentials_and_the_run_token_otherwise() {
    let temp = tempfile::tempdir().unwrap();
    // A bare-token run gets its own token back.
    let bare = Runner::new(temp.path().join("worktrees"), "run-token");
    let token = bare.actions_lock_token("demo/app").await.unwrap();
    assert_eq!(token.kind, ToolTokenKind::RunToken);
    assert_eq!(token.token, "run-token");
    // Credentials that cannot scope a token hand the tool `token()`'s.
    let plain = Runner::new(temp.path().join("worktrees"), "run-token")
        .with_credentials(Arc::new(Installation("github-app:1/installation:10")));
    let token = plain.actions_lock_token("demo/app").await.unwrap();
    assert_eq!(token.kind, ToolTokenKind::RunToken);
    assert_eq!(token.token, "token");
    // Credentials that can scope mint a scoped token for the repository.
    struct Scoped;
    impl patchula_github::Credentials for Scoped {
        fn scope(&self) -> &str {
            "github-app:1/installation:10"
        }
        fn token(&self) -> patchula_github::Token<'_> {
            Box::pin(async { Ok("full".to_owned()) })
        }
        fn scoped_token(
            &self,
            repository: &str,
            permissions: patchula_github::Permissions,
        ) -> Option<patchula_github::Token<'_>> {
            let repository = repository.to_owned();
            Some(Box::pin(async move {
                assert_eq!(repository, "demo/app");
                assert_eq!(permissions, patchula_github::Permissions::MetadataRead);
                Ok("scoped".to_owned())
            }))
        }
    }
    let app =
        Runner::new(temp.path().join("worktrees"), "run-token").with_credentials(Arc::new(Scoped));
    let token = app.actions_lock_token("demo/app").await.unwrap();
    assert_eq!(token.kind, ToolTokenKind::Scoped);
    assert_eq!(token.token, "scoped");
    // Handing it to a tool masks it in the same step.
    let (mut env, mut secrets) = (Vec::new(), Vec::new());
    token.grant(&mut env, &mut secrets);
    assert_eq!(env, vec![("GH_TOKEN".to_owned(), "scoped".to_owned())]);
    assert_eq!(secrets, vec!["scoped".to_owned()]);
}

/// The Gradle wrapper job dispatch runs the wrapper's own flow.
#[tokio::test]
async fn a_gradle_wrapper_job_takes_the_wrapper_path() {
    let files = BTreeMap::from([(
        "gradle/wrapper/gradle-wrapper.properties".into(),
        "distributionSha256Sum=0000\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.0-bin.zip\n".into(),
    )]);
    let executor = fixture(files.clone(), false, false);
    let transport = Arc::new(Checksums {
        requests: Mutex::new(Vec::new()),
    });
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone()).with_http(transport.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(BranchAction {
        repository: "demo/app".into(),
        branch: "patchula/x".into(),
        base_commit: "a".repeat(40),
        status: BranchStatus::Planned,
        reason: None,
        message: "m".into(),
        previous_commit: None,
        commit: None,
        verified: None,
        lockfile_pending: false,
        files: Vec::new(),
    })
    .lock_jobs(vec![Job {
        ecosystem: Ecosystem::GradleWrapper,
        directory: "gradle/wrapper".into(),
        scope: Scope::Directory,
        exact_version: false,
        publish_age_allow: false,
        wait_hours: 0,
        registries: Default::default(),
        lockfile: None,
    }])
    .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(
        *transport.requests.lock().unwrap(),
        [
            "https://services.gradle.org/distributions/gradle-8.0-bin.zip.sha256",
            "https://downloads.gradle.org/distributions/gradle-8.0-bin.zip.sha256",
        ]
    );
    assert_eq!(
        p.contents()["gradle/wrapper/gradle-wrapper.properties"],
        format!(
            "distributionSha256Sum={}\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.0-bin.zip\n",
            "a".repeat(64)
        )
    );
}

/// A workflow file as the fixture writes it: one `uses:` step.
fn actions_workflow(step: &str) -> String {
    format!(
        "name: ci\non: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: {step}\n"
    )
}

/// The lockfile's workflows: a strict `workflows:` map whose values the
/// run ignores, matching what `gh actions-lock` writes.
fn actions_lock(workflows: &[&str]) -> String {
    let mut lock = "# This file is machine-generated.\nversion: 'v0.0.3'\nworkflows:\n".to_owned();
    for workflow in workflows {
        lock.push_str(&format!("    '{workflow}': []\n"));
    }
    lock.push_str("dependencies: {}\n");
    lock
}

/// An update plan's branch action, as `Draft::new` wants it.
fn actions_branch() -> BranchAction {
    BranchAction {
        repository: "demo/app".into(),
        branch: "patchula/x".into(),
        base_commit: "a".repeat(40),
        status: BranchStatus::Planned,
        reason: None,
        message: "m".into(),
        previous_commit: None,
        commit: None,
        verified: None,
        lockfile_pending: false,
        files: Vec::new(),
    }
}

/// The whole-directory job `job()` yields for a step-action update in a
/// repository whose `actions.lock` exists.
fn actions_job() -> Job {
    Job {
        ecosystem: Ecosystem::Actions,
        directory: ".github/workflows".into(),
        scope: Scope::Directory,
        exact_version: false,
        publish_age_allow: false,
        wait_hours: 0,
        registries: Default::default(),
        lockfile: None,
    }
}

/// The `uses:` dependencies `dep` extraction reports for a workflow step,
/// so `job()` can be asked of a real dependency.
fn actions_dep(
    file: &str,
    step: &str,
    kind: patchula_words::DependencyKind,
) -> patchula_manager::Dependency {
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&BTreeMap::from([(
            file.to_owned(),
            actions_workflow(step),
        )])))
        .unwrap();
    extraction
        .dependencies
        .into_iter()
        .find(|dep| dep.kind == kind)
        .unwrap()
}

/// `job()` asks for the Actions ecosystem only for a step-level action in a
/// `.github/workflows/` workflow, and only while the lockfile is
/// committed. In-repository action files, which the tool never locks,
/// reusable workflows, images and Forgejo/Gitea files ask for none, and no
/// lockfile means none.
#[test]
fn the_actions_job_covers_only_what_the_lock_lists() {
    for (file, step, paths, want) in [
        (
            ".github/workflows/ci.yml",
            "actions/checkout@v7",
            true,
            true,
        ),
        (
            ".github/workflows/ci.yml",
            "actions/checkout@v7",
            false,
            false,
        ),
        (
            ".github/actions/x/action.yml",
            "actions/checkout@v7",
            true,
            false,
        ),
        (
            ".forgejo/workflows/ci.yml",
            "actions/checkout@v7",
            true,
            false,
        ),
        (
            ".github/workflows/ci.yml",
            "docker://alpine:3.21",
            true,
            false,
        ),
    ] {
        let dep = actions_dep(
            file,
            step,
            if step.starts_with("docker") {
                patchula_words::DependencyKind::ContainerImage
            } else {
                patchula_words::DependencyKind::Action
            },
        );
        let mut snapshot = snapshot(&BTreeMap::from([(file.to_owned(), String::new())]));
        if paths {
            snapshot.paths.insert(contract::ACTIONS_LOCK.to_owned());
        }
        let job = job(&dep, &update(), &snapshot).unwrap();
        assert_eq!(job.is_some(), want, "{file} {step}");
        if let Some(job) = job {
            assert_eq!(job.ecosystem, Ecosystem::Actions);
            assert_eq!(job.directory, ".github/workflows");
        }
    }
    // A reusable workflow at `jobs.<id>.uses` is not a step action.
    let config = config();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&BTreeMap::from([(
            ".github/workflows/ci.yml".to_owned(),
            "name: ci\non: push\njobs:\n  call:\n    uses: octo/work/.github/workflows/ci.yml@v1\n"
                .to_owned(),
        )])))
        .unwrap();
    let dep = extraction
        .dependencies
        .into_iter()
        .find(|dep| dep.kind == patchula_words::DependencyKind::ReusableWorkflow)
        .unwrap();
    let mut snapshot = snapshot(&BTreeMap::from([(
        ".github/workflows/ci.yml".to_owned(),
        String::new(),
    )]));
    snapshot.paths.insert(contract::ACTIONS_LOCK.to_owned());
    assert!(job(&dep, &update(), &snapshot).unwrap().is_none());
}

/// An update to an action in a listed workflow runs the pinned tool over
/// that workflow alone, and the regenerated lockfile enters the commit
/// beside the workflow.
#[tokio::test]
async fn an_action_update_carries_the_regenerated_lock() {
    let lock = actions_lock(&[".github/workflows/ci.yml", ".github/workflows/release.yml"]);
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            ".github/workflows/release.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), lock),
    ]);
    let new_lock = "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.1'\n    '.github/workflows/release.yml':\n        - 'actions/checkout@v7.0.0'\ndependencies:\n    'actions/checkout@v7.0.1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    'actions/checkout@v7.0.0':\n        ref: 'v7.0.0'\n        commit: 'sha1-08c6903cd8c0fde910a37f88322edcfb5dd907a8'\n".to_owned();
    let executor = fixture_actions_runs(
        files.clone(),
        vec![
            ActionsRun {
                code: 0,
                stdout: "{\"valid\":true,\"findings\":[]}".into(),
                stderr: String::new(),
                lock: Some(new_lock.clone()),
                removes_lock: false,
                extra: Vec::new(),
            },
            ActionsRun {
                code: 0,
                stdout: "{}".into(),
                stderr: String::new(),
                lock: None,
                removes_lock: false,
                extra: Vec::new(),
            },
        ],
    );
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let edited = actions_workflow("actions/checkout@v7.0.1");
    let mut p = Draft::new(actions_branch())
        .update()
        .content(".github/workflows/ci.yml", edited.clone())
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let calls = executor.calls.lock().unwrap();
    let runs: Vec<_> = recorded(&calls)
        .into_iter()
        .filter(|(_, args)| args.iter().any(|arg| arg == "/bin/sh"))
        .collect();
    assert_eq!(runs.len(), 3, "{calls:?}");
    let (fix, verify) = (&runs[0].1, &runs[1].1);
    // The tool's online check runs last, read-only.
    let confirm = &runs[2].1;
    for flag in [
        "--no-fix",
        "--ignore-local-actions",
        "--json=valid,findings",
    ] {
        assert!(confirm.contains(&flag.to_owned()), "{confirm:?}");
    }
    for flag in [
        "--no-interactive",
        "--no-onboard",
        "--no-narrow",
        "--ignore-local-actions",
        "--json=valid,findings",
    ] {
        assert!(fix.contains(&flag.to_owned()), "{fix:?}");
    }
    // Only the edited, listed workflow is the run's scope.
    assert_eq!(
        fix.iter().filter(|arg| arg.ends_with(".yml")).count(),
        1,
        "{fix:?}"
    );
    assert!(fix.contains(&".github/workflows/ci.yml".to_owned()));
    assert!(verify.contains(&"--verify-local".to_owned()));
    assert_eq!(p.contents()[".github/workflows/ci.yml"], edited);
    assert_eq!(p.contents()[contract::ACTIONS_LOCK], new_lock);
}

/// A workflow the lockfile does not list starts no tool run and is
/// untouched. An Actions job with no committed lockfile at all cannot
/// legitimately exist; asked for one anyway, the run refuses it.
#[tokio::test]
async fn unlisted_workflows_run_no_tool() {
    let lock = actions_lock(&[".github/workflows/release.yml"]);
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            ".github/workflows/release.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), lock),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snap = snapshot(&files);
    let config = config();
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snap, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(
        !executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.iter().any(|arg| arg == "/bin/sh")),
        "{:?}",
        executor.calls.lock().unwrap()
    );
    assert!(!p.contents().contains_key(contract::ACTIONS_LOCK));

    // A job without the lockfile in the checkout is refused outright.
    let files = BTreeMap::from([(
        ".github/workflows/ci.yml".into(),
        actions_workflow("actions/checkout@v7.0.0"),
    )]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snap = snapshot(&files);
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snap, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("without the lockfile")),
        "{:?}",
        p.action().reason
    );
}

/// `actions_composite_job` over a snapshot's files, as planning asks it.
fn composite_job(
    dep: &patchula_manager::Dependency,
    files: &BTreeMap<String, String>,
) -> Result<Option<Job>, String> {
    contract::actions_composite_job(dep, &files.keys().cloned().collect(), &|path| {
        Ok(files.get(path).cloned())
    })
}

/// The `actions/setup-node` step extraction finds in `files`.
fn setup_node(files: &BTreeMap<String, String>) -> patchula_manager::Dependency {
    patchula_manager::Scanner::new(&config())
        .unwrap()
        .extract(&patchula_manager::all_read(files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|dep| dep.package == "actions/setup-node")
        .unwrap()
}

/// A composite action whose one step uses `actions/setup-node@{pin}`.
fn setup_action(pin: &str) -> String {
    format!(
        "name: setup\nruns:\n  using: composite\n  steps:\n    - uses: actions/setup-node@{pin}\n"
    )
}

/// A bump inside a local `./` composite cannot change actions.lock: the
/// tool never follows or locks `./` actions. No Actions job is planned for
/// it, nor for a composite no listed workflow calls, so the update
/// publishes like any other, with no tool run and the lock untouched.
#[tokio::test]
async fn a_composite_action_bump_makes_no_actions_job() {
    let action = |pin: &str| {
        format!(
            "name: setup\nruns:\n  using: composite\n  steps:\n    - uses: actions/setup-node@{pin}\n"
        )
    };
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("./.github/actions/setup"),
        ),
        (".github/actions/setup/action.yml".into(), action("v6.0.0")),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    let config = config();
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|dep| dep.package == "actions/setup-node")
        .unwrap();
    assert_eq!(dep.kind, patchula_words::DependencyKind::Action);
    assert!(job(&dep, &update(), &snapshot(&files)).unwrap().is_none());
    assert!(composite_job(&dep, &files).unwrap().is_none());
    // Called through `$/` only by a workflow the lock does not list.
    let mut unlisted = files.clone();
    unlisted.insert(
        ".github/workflows/release.yml".into(),
        actions_workflow("$/.github/actions/setup"),
    );
    assert!(
        composite_job(&setup_node(&unlisted), &unlisted)
            .unwrap()
            .is_none()
    );
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snap = snapshot(&files);
    let mut p = Draft::new(actions_branch())
        .update()
        .content(".github/actions/setup/action.yml", action("v6.1.0"))
        .build();
    prepare_one(&runner, &mut p, &mut snap, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(
        p.contents()[".github/actions/setup/action.yml"],
        action("v6.1.0")
    );
    assert!(!p.contents().contains_key(contract::ACTIONS_LOCK));
    assert!(
        !executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.iter().any(|arg| arg == "/bin/sh")),
        "{:?}",
        executor.calls.lock().unwrap()
    );
}

/// A bump inside a `$/` composite is relocked under exactly the listed
/// workflows that call it: the job is planned, the tool runs over
/// `ci.yml` and not the listed `release.yml` that does not call it, and
/// the read-back wants the new ref under `ci.yml`. A lock without it
/// there holds the update.
#[tokio::test]
async fn a_self_repository_composite_is_relocked_under_its_callers() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("$/.github/actions/setup"),
        ),
        (
            ".github/workflows/release.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            ".github/actions/setup/action.yml".into(),
            setup_action("v6.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml", ".github/workflows/release.yml"]),
        ),
    ]);
    assert_eq!(
        composite_job(&setup_node(&files), &files).unwrap(),
        Some(actions_job())
    );
    let edit = [(".github/actions/setup/action.yml", setup_action("v6.1.0"))];
    let (p, runs) = actions_prepared(
        &files,
        &edit,
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/setup-node@v6.1.0'\n    '.github/workflows/release.yml': []\ndependencies:\n    'actions/setup-node@v6.1.0':\n        ref: 'v6.1.0'\n        commit: 'sha1-2028fbc5c25fe9cf00d9f06a71cc4710d4507903'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(runs.len(), 3, "{runs:?}");
    for run in &runs {
        let paths: Vec<&String> = run.iter().filter(|arg| arg.ends_with(".yml")).collect();
        assert_eq!(paths, [".github/workflows/ci.yml"], "{run:?}");
    }
    let (p, _) = actions_prepared(
        &files,
        &edit,
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml': []\n    '.github/workflows/release.yml':\n        - 'actions/setup-node@v6.1.0'\ndependencies:\n    'actions/setup-node@v6.1.0':\n        ref: 'v6.1.0'\n        commit: 'sha1-2028fbc5c25fe9cf00d9f06a71cc4710d4507903'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action().reason.as_deref().is_some_and(
            |r| r.contains("actions/setup-node@v6.1.0 is not under .github/workflows/ci.yml")
        ),
        "{:?}",
        p.action().reason
    );
}

/// When which listed workflows call a composite cannot be told — here a
/// listed workflow that does not parse — the update is held, at planning
/// and in the run, before any tool runs, rather than publishing a lock the
/// runner might reject.
#[tokio::test]
async fn an_unresolvable_composite_caller_holds_the_update() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("$/.github/actions/setup"),
        ),
        (
            ".github/workflows/broken.yml".into(),
            "jobs: [unclosed\n".into(),
        ),
        (
            ".github/actions/setup/action.yml".into(),
            setup_action("v6.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml", ".github/workflows/broken.yml"]),
        ),
    ]);
    let error = composite_job(&setup_node(&files), &files).unwrap_err();
    assert!(
        error.contains(".github/workflows/broken.yml does not parse"),
        "{error}"
    );
    let (p, runs) = actions_prepared(
        &files,
        &[(".github/actions/setup/action.yml", setup_action("v6.1.0"))],
        actions_clean("version: 'v0.0.3'\nworkflows: {}\ndependencies: {}\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(reason.contains("is unknown"), "{reason}");
    assert!(reason.contains("broken.yml does not parse"), "{reason}");
    assert!(runs.is_empty(), "{runs:?}");
}

/// Findings the fix run reports block the update: a retryable error means
/// GitHub was unreachable or rate-limited and the update waits, a
/// `repo-unavailable` is a private action the token cannot read, and
/// `onboarding-required` is the lock refusing to cover a new action. The
/// first finding other than `ref-changed`, `stale` and `not-pinned` names
/// the hold; those three are what the fix run rewrites.
#[tokio::test]
async fn blocking_findings_hold_the_update() {
    let lock = actions_lock(&[".github/workflows/ci.yml"]);
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), lock),
    ]);
    let findings = |category: &str, retryable: bool| {
        format!(
            "{{\"valid\":false,\"findings\":[{{\"category\":\"ref-changed\",\"severity\":\"error\",\"detail\":\"moved\",\"retryable\":false,\"workflow\":\".github/workflows/ci.yml\"}},{{\"category\":\"{category}\",\"severity\":\"error\",\"detail\":\"the detail\",\"remediation\":\"the fix\",\"retryable\":{retryable},\"workflow\":\".github/workflows/ci.yml\"}}]}}"
        )
    };
    for (findings, want) in [
        (
            findings("repo-unavailable", false),
            "a private action the token cannot read",
        ),
        (
            findings("reachability-unknown", true),
            "GitHub was unreachable or rate-limited",
        ),
        (
            findings("unreachable-pin", false),
            "a pin is no longer in upstream history",
        ),
        (
            findings("onboarding-required", false),
            "an action the lockfile does not list yet",
        ),
    ] {
        let executor = fixture_actions_runs(
            files.clone(),
            vec![ActionsRun {
                code: 1,
                stdout: findings.clone(),
                stderr: String::new(),
                lock: None,
                removes_lock: false,
                extra: Vec::new(),
            }],
        );
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = Draft::new(actions_branch())
            .update()
            .content(
                ".github/workflows/ci.yml",
                actions_workflow("actions/checkout@v7.0.1"),
            )
            .lock_jobs(vec![actions_job()])
            .build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        let reason = p.action().reason.clone().unwrap();
        assert!(reason.contains("actions.lock"), "{reason}");
        assert!(reason.contains(want), "{reason}");
        assert!(reason.contains("the detail"), "{reason}");
    }
}

/// A tool failure's last stderr line names the hold: a token refusal, a
/// lockfile the tool cannot read, or its own words.
#[tokio::test]
async fn a_tool_failure_names_the_hold() {
    let lock = actions_lock(&[".github/workflows/ci.yml"]);
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), lock),
    ]);
    for (stderr, want) in [
        (
            "noise\nGitHub rejected the token in GH_TOKEN (401)",
            "the token refused",
        ),
        (
            "failed to parse .github/workflows/actions.lock: unsupported version",
            "a corrupt or newer lockfile",
        ),
        ("something else entirely", "something else entirely"),
    ] {
        let executor = fixture_actions_runs(
            files.clone(),
            vec![ActionsRun {
                code: 2,
                stdout: String::new(),
                stderr: stderr.into(),
                lock: None,
                removes_lock: false,
                extra: Vec::new(),
            }],
        );
        let temp = tempfile::tempdir().unwrap();
        let runner = test_runner(temp.path(), executor.clone());
        let mut snapshot = snapshot(&files);
        let config = config();
        let mut p = Draft::new(actions_branch())
            .update()
            .content(
                ".github/workflows/ci.yml",
                actions_workflow("actions/checkout@v7.0.1"),
            )
            .lock_jobs(vec![actions_job()])
            .build();
        prepare_one(&runner, &mut p, &mut snapshot, &config).await;
        assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        let reason = p.action().reason.clone().unwrap();
        assert!(reason.contains(want), "{reason}");
    }
}

/// A base lockfile the strict reader cannot take — corrupt, or a newer
/// format — holds the update before any tool runs.
#[tokio::test]
async fn a_corrupt_lockfile_holds_without_a_run() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), "workflows: 3\n".into()),
    ]);
    let executor = fixture(files.clone(), false, false);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("a corrupt or newer lockfile")),
        "{:?}",
        p.action().reason
    );
}

/// `--no-onboard` exits 0 while refusing to cover an action, so the
/// offline `--verify-local` pass must agree the lock covers every
/// workflow the run scoped. A mismatch holds the update.
#[tokio::test]
async fn a_valid_report_still_verifies_locally() {
    let lock = actions_lock(&[".github/workflows/ci.yml"]);
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), lock),
    ]);
    let new_lock = "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.1'\ndependencies:\n    'actions/checkout@v7.0.1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n".to_owned();
    let executor = fixture_actions_runs(
        files.clone(),
        vec![
            // `valid: true`, but the coverage check disagrees.
            ActionsRun {
                code: 0,
                stdout: "{\"valid\":true,\"findings\":[]}".into(),
                stderr: String::new(),
                lock: Some(new_lock),
                removes_lock: false,
                extra: Vec::new(),
            },
            ActionsRun {
                code: 1,
                stdout: "{\"findings\":[{\"category\":\"not-pinned\",\"severity\":\"error\",\"detail\":\"uses is not locked\",\"retryable\":false}]}".into(),
                stderr: String::new(),
                lock: None,
                removes_lock: false,
                extra: Vec::new(),
            },
        ],
    );
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("an action the lockfile does not list yet")),
        "{:?}",
        p.action().reason
    );
}

/// One `prepare_one` of an Actions job over `files` with `edits`, the
/// fake tool answering `runs` in order: the plan afterwards, and every
/// `gh-actions-lock` invocation's arguments.
async fn actions_prepared(
    files: &BTreeMap<String, String>,
    edits: &[(&str, String)],
    runs: Vec<ActionsRun>,
) -> (Plan, Vec<Vec<String>>) {
    actions_prepared_with(files, &[], edits, runs).await
}

/// `actions_prepared` over a tree whose `modes` entries ls-tree advertises
/// with that mode and type instead of a regular blob.
async fn actions_prepared_with(
    files: &BTreeMap<String, String>,
    modes: &[(&str, &str)],
    edits: &[(&str, String)],
    runs: Vec<ActionsRun>,
) -> (Plan, Vec<Vec<String>>) {
    let mut executor = fixture_actions_runs(files.clone(), runs);
    Arc::get_mut(&mut executor).unwrap().modes = modes
        .iter()
        .map(|(path, mode)| ((*path).to_owned(), (*mode).to_owned()))
        .collect();
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snap = snapshot(files);
    let config = config();
    let mut draft = Draft::new(actions_branch()).update();
    for (path, content) in edits {
        draft = draft.content(*path, content.clone());
    }
    let mut p = draft.lock_jobs(vec![actions_job()]).build();
    prepare_one(&runner, &mut p, &mut snap, &config).await;
    let calls = executor.calls.lock().unwrap();
    let runs = recorded(&calls)
        .into_iter()
        .filter(|(_, args)| args.iter().any(|arg| arg == "/bin/sh"))
        .map(|(_, args)| args)
        .collect();
    (p, runs)
}

/// A clean fix run that writes `lock`, then a clean `--verify-local`.
fn actions_clean(lock: &str) -> Vec<ActionsRun> {
    vec![
        ActionsRun {
            code: 0,
            stdout: "{\"valid\":true,\"findings\":[]}".into(),
            stderr: String::new(),
            lock: Some(lock.to_owned()),
            removes_lock: false,
            extra: Vec::new(),
        },
        ActionsRun {
            code: 0,
            stdout: "{}".into(),
            stderr: String::new(),
            lock: None,
            removes_lock: false,
            extra: Vec::new(),
        },
    ]
}

/// The tool's online check reads each locked action's manifest at its locked
/// commit. A lock the fix run wrote and `--verify-local` accepted, but which
/// leaves out a composite's `uses` edge, fails it and holds the update;
/// an unreachable GitHub makes the update wait.
#[tokio::test]
async fn the_online_check_holds_a_lock_it_rejects() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    let lock = "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.1'\ndependencies:\n    'actions/checkout@v7.0.1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n";
    for (finding, retryable, held) in [
        ("incomplete-lockfile", false, BranchStatus::Error),
        ("reachability-unknown", true, BranchStatus::Error),
    ] {
        let mut runs = actions_clean(lock);
        runs.push(ActionsRun {
            code: 1,
            stdout: serde_json::json!({
                "valid": false,
                "findings": [{
                    "workflow": ".github/workflows/ci.yml",
                    "category": finding,
                    "severity": "error",
                    "detail": "actions/checkout@v7.0.1 at its locked commit uses another action its lockfile entry does not record",
                    "retryable": retryable,
                }],
            })
            .to_string(),
            stderr: String::new(),
            lock: None,
            removes_lock: false,
            extra: Vec::new(),
        });
        let (p, ran) = actions_prepared(
            &files,
            &[(
                ".github/workflows/ci.yml",
                actions_workflow("actions/checkout@v7.0.1"),
            )],
            runs,
        )
        .await;
        assert_eq!(p.action().status, held, "{finding}: {:?}", p.action());
        assert!(
            !p.contents().contains_key(contract::ACTIONS_LOCK),
            "{finding}"
        );
        assert!(ran[2].contains(&"--no-fix".to_owned()), "{ran:?}");
    }
}

/// The read-back proof: a step-level `uses:` the update wrote must appear
/// under its workflow in the regenerated lock, and a written SHA must be
/// the entry's recorded commit. An entry the tool left out, or a different
/// commit, holds the update.
#[tokio::test]
async fn the_lock_is_read_back_against_the_edit() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    // A lock that names another action under the workflow proves nothing
    // for the edit's ref.
    let (p, _) = actions_prepared(
        &files,
        &[(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )],
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/setup-node@v6'\ndependencies: {}\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action().reason.as_deref().is_some_and(
            |r| r.contains("actions/checkout@v7.0.1 is not under .github/workflows/ci.yml")
        ),
        "{:?}",
        p.action().reason
    );
    // An existing pin moves with its update and the lock keys it by the
    // SHA: the entry named but a commit that is not the written SHA fails.
    let pinned = |pin: &str| actions_workflow(&format!("actions/checkout@{pin}"));
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            pinned("08c6903cd8c0fde910a37f88322edcfb5dd907a8 # v7.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    let (p, _) = actions_prepared(
        &files,
        &[(
            ".github/workflows/ci.yml",
            pinned("3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1"),
        )],
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1'\ndependencies:\n    'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1':\n        ref: 'v7.0.1'\n        commit: 'sha1-0000000000000000000000000000000000000000'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("did not record the written pin")),
        "{:?}",
        p.action().reason
    );
    // A SHA in any letter case is keyed lowercase, as the tool writes it,
    // and the recorded commit proves the pin.
    let (p, _) = actions_prepared(
        &files,
        &[(
            ".github/workflows/ci.yml",
            pinned("3D3C42E5AAC5BA805825DA76410C181273BA90B1 # v7.0.1"),
        )],
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1'\ndependencies:\n    'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
}

/// `jobs.<id>.uses` reusable workflows are never in the lock: the tool
/// locks step-level actions only, so the read-back does not ask for one
/// beside the checkout bump it proves.
#[tokio::test]
async fn a_reusable_workflow_is_not_read_back() {
    let workflow = |checkout: &str| {
        format!(
            "name: ci\non: push\njobs:\n  release:\n    uses: octo/hello/.github/workflows/release.yml@v2\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{checkout}\n"
        )
    };
    let files = BTreeMap::from([
        (".github/workflows/ci.yml".into(), workflow("v7.0.0")),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    let (p, runs) = actions_prepared(
        &files,
        &[(".github/workflows/ci.yml", workflow("v7.0.1"))],
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.1'\ndependencies:\n    'actions/checkout@v7.0.1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(runs.len(), 3, "{runs:?}");
}

/// The tool keys entries as `strings.ToLower(owner/repo) + "@" + ref`, so
/// `Azure/login@v2` in a workflow is `azure/login@v2` in the lock; the
/// read-back canonicalizes both sides the same way.
#[tokio::test]
async fn lock_keys_compare_as_the_tool_writes_them() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("Azure/login@v1"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    let (p, _) = actions_prepared(
        &files,
        &[(".github/workflows/ci.yml", actions_workflow("Azure/login@v2"))],
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'azure/login@v2'\ndependencies:\n    'azure/login@v2':\n        ref: 'v2'\n        commit: 'sha1-a457da9ea143d694b1b9c7c869ebb04ebe844ef5'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    // The ref keeps its case, as git refs do: `V2` is not `v2`.
    let (p, _) = actions_prepared(
        &files,
        &[(".github/workflows/ci.yml", actions_workflow("Azure/login@V2"))],
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'azure/login@v2'\ndependencies:\n    'azure/login@v2':\n        ref: 'v2'\n        commit: 'sha1-a457da9ea143d694b1b9c7c869ebb04ebe844ef5'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
}

/// A grouped bump that edits a listed `ci.yml` and an unlisted
/// `release.yml` proves only what the run scoped: the tool runs over
/// `ci.yml` alone — not the listed, unedited `deploy.yml` either — and a
/// lock that lists only `ci.yml` publishes.
#[tokio::test]
async fn only_the_scoped_workflows_are_read_back() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            ".github/workflows/release.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            ".github/workflows/deploy.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml", ".github/workflows/deploy.yml"]),
        ),
    ]);
    let (p, runs) = actions_prepared(
        &files,
        &[
            (
                ".github/workflows/ci.yml",
                actions_workflow("actions/checkout@v7.0.1"),
            ),
            (
                ".github/workflows/release.yml",
                actions_workflow("actions/checkout@v7.0.1"),
            ),
        ],
        actions_clean("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.1'\n    '.github/workflows/deploy.yml': []\ndependencies:\n    'actions/checkout@v7.0.1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n"),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    for run in &runs {
        let paths: Vec<&String> = run
            .iter()
            .filter(|arg| arg.ends_with(".yml") || arg.ends_with(".yaml"))
            .collect();
        assert_eq!(paths, [".github/workflows/ci.yml"], "{run:?}");
    }
    assert_eq!(runs.len(), 3, "{runs:?}");
}

/// A file the tool wrote beside `actions.lock` is rejected by the
/// generated-file guard, the same as any other ecosystem.
#[tokio::test]
async fn a_write_beside_the_lock_is_rejected() {
    let lock = actions_lock(&[".github/workflows/ci.yml"]);
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), lock),
    ]);
    let executor = fixture_actions_runs(
        files.clone(),
        vec![ActionsRun {
            code: 0,
            stdout: "{}".into(),
            stderr: String::new(),
            lock: Some("version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.1'\ndependencies:\n    'actions/checkout@v7.0.1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n".into()),
            removes_lock: false,
            extra: vec![(".github/workflows/ci.yml.orig".into(), "orig\n".into())],
        }],
    );
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("unexpected file")),
        "{:?}",
        p.action().reason
    );
}

/// Output quoting the granted token never reaches the hold reason: the
/// streams the run reads back are masked the way a tool failure would
/// mask them.
#[tokio::test]
async fn the_token_never_reaches_a_reason() {
    let lock = actions_lock(&[".github/workflows/ci.yml"]);
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (contract::ACTIONS_LOCK.into(), lock),
    ]);
    let executor = fixture_actions_runs(
        files.clone(),
        vec![ActionsRun {
            code: 2,
            stdout: String::new(),
            stderr: "authorization failed for offline-installation\n".into(),
            lock: None,
            removes_lock: false,
            extra: Vec::new(),
        }],
    );
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(!reason.contains("offline-installation"), "{reason}");
}

/// A byte-identical regenerated lockfile is fine: legitimate edits, such
/// as a moved ref upstream still resolves, need not change the bytes.
#[tokio::test]
async fn an_unchanged_lock_is_not_a_failure() {
    let lock = "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.1'\ndependencies:\n    'actions/checkout@v7.0.1':\n        ref: 'v7.0.1'\n        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n".to_owned();
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    let executor = fixture_actions_runs(
        files.clone(),
        vec![
            ActionsRun {
                code: 0,
                stdout: "{}".into(),
                stderr: String::new(),
                lock: Some(lock.clone()),
                removes_lock: false,
                extra: Vec::new(),
            },
            ActionsRun {
                code: 0,
                stdout: "{}".into(),
                stderr: String::new(),
                lock: None,
                removes_lock: false,
                extra: Vec::new(),
            },
        ],
    );
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(p.contents()[contract::ACTIONS_LOCK], lock);
}

/// `actions/checkout@v7` as a lock records it under `ci.yml`, at `commit`.
fn relock_lock(commit: &str) -> String {
    format!(
        "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7'\ndependencies:\n    'actions/checkout@v7':\n        ref: 'v7'\n        commit: 'sha1-{commit}'\n"
    )
}
const RELOCK_FROM: &str = "9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0";
const RELOCK_TO: &str = "3d3c42e5aac5ba805825da76410c181273ba90b1";

/// A repository with a listed `ci.yml` on `actions/checkout@v7`, an
/// unlisted `release.yml`, and the lock at `RELOCK_FROM`.
fn relock_files() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7"),
        ),
        (
            ".github/workflows/release.yml".into(),
            actions_workflow("actions/setup-node@v6"),
        ),
        (contract::ACTIONS_LOCK.into(), relock_lock(RELOCK_FROM)),
    ])
}

/// The `--json=valid,findings` a relock that advanced `actions/checkout@v7`
/// prints: the `ref-moved` warning as the tool words it.
fn ref_moved_stdout() -> String {
    serde_json::json!({
        "valid": true,
        "findings": [{
            "workflow": ".github/workflows/ci.yml",
            "category": "ref-moved",
            "severity": "warning",
            "confidence": "high",
            "dependency": "actions/checkout@v7",
            "detail": "ref v7 now resolves to 3d3c42e, lockfile pins 9c091bb",
            "remediation": "run `gh actions-lock --relock` to refresh the lock entry"
        }]
    })
    .to_string()
}

/// One maintenance plan over `files`, the fake tool answering `runs` in
/// order: the plan, the report warnings the run gave, every
/// `gh-actions-lock` invocation's arguments, and its environment.
async fn relock_prepared(
    files: &BTreeMap<String, String>,
    runs: Vec<ActionsRun>,
) -> (
    Plan,
    Vec<String>,
    Vec<Vec<String>>,
    Vec<BTreeMap<std::ffi::OsString, std::ffi::OsString>>,
) {
    relock_prepared_with(files, &[], runs).await
}

/// `relock_prepared` over a tree whose `modes` entries ls-tree advertises
/// with that mode and type instead of a regular blob.
async fn relock_prepared_with(
    files: &BTreeMap<String, String>,
    modes: &[(&str, &str)],
    runs: Vec<ActionsRun>,
) -> (
    Plan,
    Vec<String>,
    Vec<Vec<String>>,
    Vec<BTreeMap<std::ffi::OsString, std::ffi::OsString>>,
) {
    let mut executor = fixture_actions_runs(files.clone(), runs);
    Arc::get_mut(&mut executor).unwrap().modes = modes
        .iter()
        .map(|(path, mode)| ((*path).to_owned(), (*mode).to_owned()))
        .collect();
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor.clone());
    let snap = snapshot(files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snap, &[], None, monday())
        .unwrap()
        .unwrap();
    assert!(
        p.lock_jobs()
            .iter()
            .any(|job| job.ecosystem == Ecosystem::Actions),
        "{:?}",
        p.lock_jobs()
    );
    let warnings = patchula_update::lock_all(
        &runner,
        std::slice::from_mut(&mut p),
        &snap,
        &config,
        &|| {},
    )
    .await;
    let calls = executor.calls.lock().unwrap().clone();
    let envs = executor.envs.lock().unwrap().clone();
    let (runs, envs) = calls
        .into_iter()
        .zip(envs)
        .filter(|(args, _)| args.iter().any(|arg| arg == "/bin/sh"))
        .unzip();
    (p, warnings, runs, envs)
}

/// A clean relock that writes `lock` and prints `stdout`, then a clean
/// `--verify-local`.
fn relock_clean(stdout: &str, lock: Option<&str>) -> Vec<ActionsRun> {
    vec![
        ActionsRun {
            code: 0,
            stdout: stdout.to_owned(),
            stderr: String::new(),
            lock: lock.map(str::to_owned),
            removes_lock: false,
            extra: Vec::new(),
        },
        ActionsRun {
            code: 0,
            stdout: "{\"valid\":true,\"findings\":[]}".into(),
            stderr: String::new(),
            lock: None,
            removes_lock: false,
            extra: Vec::new(),
        },
    ]
}

/// Maintenance relocks the whole workflow directory: `--relock` with the
/// fix run's flags and no paths, the token granted as `GH_TOKEN`, never
/// `--accept-moved` or `--migrate-local-actions`. The proof is
/// `--verify-local` over the workflows the regenerated lock lists — not
/// the unlisted `release.yml`, which it would always fail — and the
/// commit holds `actions.lock` alone, with the moved ref recorded for the
/// pull request body.
#[tokio::test]
async fn maintenance_relocks_the_whole_workflow_directory() {
    let lock = relock_lock(RELOCK_TO);
    let (p, warnings, runs, envs) = relock_prepared(
        &relock_files(),
        relock_clean(&ref_moved_stdout(), Some(&lock)),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(runs.len(), 3, "{runs:?}");
    let (fix, verify) = (&runs[0], &runs[1]);
    let confirm = &runs[2];
    for flag in [
        "--no-fix",
        "--ignore-local-actions",
        "--json=valid,findings",
    ] {
        assert!(confirm.contains(&flag.to_owned()), "{confirm:?}");
    }
    for flag in [
        "--no-interactive",
        "--no-onboard",
        "--no-narrow",
        "--ignore-local-actions",
        "--relock",
        "--json=valid,findings",
    ] {
        assert!(fix.contains(&flag.to_owned()), "{fix:?}");
    }
    for flag in ["--accept-moved", "--migrate-local-actions"] {
        assert!(!fix.contains(&flag.to_owned()), "{fix:?}");
    }
    assert!(
        !fix.iter()
            .any(|arg| arg.ends_with(".yml") || arg.ends_with(".yaml")),
        "{fix:?}"
    );
    assert!(verify.contains(&"--verify-local".to_owned()), "{verify:?}");
    let paths: Vec<&String> = verify.iter().filter(|arg| arg.ends_with(".yml")).collect();
    assert_eq!(paths, [".github/workflows/ci.yml"], "{verify:?}");
    for env in &envs {
        assert_eq!(
            env.get(std::ffi::OsStr::new("GH_TOKEN")),
            Some(&std::ffi::OsString::from("offline-installation"))
        );
    }
    let written: Vec<&str> = p.action().files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(written, [contract::ACTIONS_LOCK]);
    assert_eq!(p.contents()[contract::ACTIONS_LOCK], lock);
    assert_eq!(
        p.moved_refs(),
        [contract::MovedRef {
            workflow: ".github/workflows/ci.yml".into(),
            dependency: "actions/checkout@v7".into(),
            from: RELOCK_FROM.into(),
            to: RELOCK_TO.into(),
        }]
    );
}

/// The moved refs are what the lock records as changed: an entry both
/// locks hold whose commit moved, under every listed workflow that reaches
/// it, directly or through a composite's `uses:`. An entry whose commit
/// stayed, or one only the new lock holds, did not move.
#[tokio::test]
async fn moved_refs_follow_the_lock_through_composites() {
    let lock = |setup_go: &str| {
        format!(
            "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'octo/setup@v1'\n    '.github/workflows/release.yml':\n        - 'actions/checkout@v7'\n        - 'actions/setup-go@v5'\ndependencies:\n    'actions/checkout@v7':\n        ref: 'v7'\n        commit: 'sha1-{RELOCK_TO}'\n    'actions/setup-go@v5':\n        ref: 'v5'\n        commit: 'sha1-{setup_go}'\n    'octo/setup@v1':\n        ref: 'v1'\n        commit: 'sha1-{}'\n        uses:\n            - 'actions/setup-go@v5'\n",
            "f".repeat(40)
        )
    };
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("octo/setup@v1"),
        ),
        (
            ".github/workflows/release.yml".into(),
            actions_workflow("actions/checkout@v7"),
        ),
        (contract::ACTIONS_LOCK.into(), lock(&"a".repeat(40))),
    ]);
    let (p, _, _, _) = relock_prepared(
        &files,
        relock_clean(
            "{\"valid\":true,\"findings\":[]}",
            Some(&lock(&"b".repeat(40))),
        ),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let moved = |workflow: &str| contract::MovedRef {
        workflow: workflow.into(),
        dependency: "actions/setup-go@v5".into(),
        from: "a".repeat(40),
        to: "b".repeat(40),
    };
    assert_eq!(
        p.moved_refs(),
        [
            moved(".github/workflows/ci.yml"),
            moved(".github/workflows/release.yml")
        ]
    );
}

/// A current lock relocks to the same bytes: no diff, so no maintenance
/// change and no moved refs.
#[tokio::test]
async fn a_current_lock_makes_no_maintenance_change() {
    let (p, warnings, runs, _) = relock_prepared(
        &relock_files(),
        relock_clean("{\"valid\":true,\"findings\":[]}", None),
    )
    .await;
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(p.held(&Hold::LockfilesCurrent), "{:?}", p.action());
    assert!(p.action().files.is_empty(), "{:?}", p.action());
    assert!(p.moved_refs().is_empty());
}

/// A relock is classified as an update run is: a retryable finding waits
/// for the next run, a blocking one — an `unreachable-pin` in any listed
/// workflow — fails with its category and detail, a tool failure with its
/// stderr's last line, and a lockfile the strict reader refuses starts no
/// run. With nothing else to publish the failure is the branch's.
#[tokio::test]
async fn relock_failures_are_classified_as_update_runs_are() {
    let finding = |category: &str, retryable: bool| {
        serde_json::json!({
            "valid": false,
            "findings": [{
                "workflow": ".github/workflows/ci.yml",
                "category": category,
                "severity": "error",
                "dependency": "actions/checkout@v7",
                "detail": format!("{category} detail"),
                "retryable": retryable
            }]
        })
        .to_string()
    };
    for (stdout, stderr, code, want) in [
        (
            finding("reachability-unknown", true),
            String::new(),
            1,
            "GitHub was unreachable or rate-limited; maintenance waits for the next run",
        ),
        (
            finding("unreachable-pin", false),
            String::new(),
            1,
            "a pin is no longer in upstream history\nunreachable-pin: unreachable-pin detail",
        ),
        (
            String::new(),
            "Error: lockfile version v0.0.9 is newer than this gh-actions-lock understands\n"
                .into(),
            2,
            "a corrupt or newer lockfile: Error: lockfile version v0.0.9",
        ),
    ] {
        let (p, _, runs, _) = relock_prepared(
            &relock_files(),
            vec![ActionsRun {
                code,
                stdout,
                stderr,
                lock: None,
                removes_lock: false,
                extra: Vec::new(),
            }],
        )
        .await;
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        let reason = p.action().reason.clone().unwrap();
        assert!(reason.contains(want), "{reason}");
    }
    // A lockfile the strict reader refuses is corrupt before any run.
    let mut files = relock_files();
    files.insert(contract::ACTIONS_LOCK.into(), "workflows: [broken\n".into());
    let (p, _, runs, _) = relock_prepared(&files, relock_clean("{}", None)).await;
    assert!(runs.is_empty(), "{runs:?}");
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("a corrupt or newer lockfile")),
        "{:?}",
        p.action().reason
    );
}

/// Maintenance changes nothing but `actions.lock`: a relock that rewrote
/// a workflow fails the job, and the workflow is published as it was.
#[tokio::test]
async fn a_relock_that_rewrites_a_workflow_fails() {
    let (p, _, _, _) = relock_prepared(
        &relock_files(),
        vec![ActionsRun {
            code: 0,
            stdout: ref_moved_stdout(),
            stderr: String::new(),
            lock: Some(relock_lock(RELOCK_TO)),
            removes_lock: false,
            extra: vec![(
                ".github/workflows/ci.yml".into(),
                actions_workflow("actions/checkout@v7.0.1"),
            )],
        }],
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("unexpected file .github/workflows/ci.yml")),
        "{:?}",
        p.action().reason
    );
}

/// A failed relock holds only itself: the repository's other maintenance
/// jobs still publish, the tree goes back to what they left — a lock or
/// workflow the relock rewrote is not carried — and the reason is a report
/// warning instead.
#[tokio::test]
async fn a_failed_relock_holds_no_other_maintenance_job() {
    let mut files = relock_files();
    files.insert("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into());
    files.insert("go.sum".into(), "{}\n".into());
    // The tool omits `retryable` when false, as `format.Finding` does.
    for (run, want) in [
        (
            ActionsRun {
                code: 1,
                stdout: serde_json::json!({
                    "valid": false,
                    "findings": [{
                        "workflow": ".github/workflows/ci.yml",
                        "category": "unreachable-pin",
                        "severity": "error",
                        "detail": "pin gone"
                    }]
                })
                .to_string(),
                stderr: String::new(),
                lock: None,
                removes_lock: false,
                extra: Vec::new(),
            },
            "actions.lock: a pin is no longer in upstream history",
        ),
        (
            ActionsRun {
                code: 0,
                stdout: ref_moved_stdout(),
                stderr: String::new(),
                lock: Some(relock_lock(RELOCK_TO)),
                removes_lock: false,
                extra: vec![(
                    ".github/workflows/ci.yml".into(),
                    actions_workflow("actions/checkout@v7.0.1"),
                )],
            },
            "tool modified unexpected file .github/workflows/ci.yml",
        ),
    ] {
        let (p, warnings, _, _) = relock_prepared(&files, vec![run]).await;
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        let written: Vec<&str> = p.action().files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(written, ["go.sum"], "{written:?}");
        assert!(p.moved_refs().is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(want), "{warnings:?}");
    }
}

/// Output quoting the granted token never reaches a maintenance reason.
#[tokio::test]
async fn the_token_never_reaches_a_relock_reason() {
    let (p, _, _, _) = relock_prepared(
        &relock_files(),
        vec![ActionsRun {
            code: 2,
            stdout: String::new(),
            stderr: "authorization failed for offline-installation\n".into(),
            lock: None,
            removes_lock: false,
            extra: Vec::new(),
        }],
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(!reason.contains("offline-installation"), "{reason}");
}

/// The tool leaves `dependencies:` out of a lock whose listed workflows
/// use no remote action. Such a lock relocks to itself: no change, and no
/// failure reading it back.
#[tokio::test]
async fn a_lock_without_dependencies_relocks_cleanly() {
    let lock = "version: 'v0.0.3'\nworkflows:\n    '.github/workflows/lint.yml': []\n";
    let files = BTreeMap::from([
        (
            ".github/workflows/lint.yml".into(),
            "name: lint\non: push\njobs:\n  lint:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n".into(),
        ),
        (contract::ACTIONS_LOCK.into(), lock.into()),
    ]);
    let (p, warnings, runs, _) = relock_prepared(
        &files,
        relock_clean("{\"valid\":true,\"findings\":[]}", None),
    )
    .await;
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(p.held(&Hold::LockfilesCurrent), "{:?}", p.action());
    assert!(p.moved_refs().is_empty());
}

/// The run's error for a `$/` action file the tool cannot inspect, as
/// `diagnose` words it.
fn self_repository_stdout() -> String {
    serde_json::json!({
        "valid": false,
        "findings": [{
            "workflow": ".github/workflows/ci.yml",
            "category": "invalid-self-repository-ref",
            "severity": "error",
            "detail": "can't inspect self repository action $/.github/actions/setup: no action.yml",
            "remediation": "fix the `$/…` action path so its dependencies can be inspected"
        }]
    })
    .to_string()
}

/// An action file or workflow that is a link, which only the Actions tool
/// reads, stays out of the checkout instead of failing it: the relock
/// fails on the missing file with the tool's reason, and the repository's
/// other maintenance jobs still publish.
#[tokio::test]
async fn a_linked_action_file_holds_only_the_relock() {
    let mut files = relock_files();
    files.insert("go.mod".into(), "module acme.dev/x\n\ngo 1.21\n".into());
    files.insert("go.sum".into(), "{}\n".into());
    files.insert(
        ".github/actions/setup/action.yml".into(),
        "../../shared/action.yml".into(),
    );
    let (p, warnings, runs, _) = relock_prepared_with(
        &files,
        &[(".github/actions/setup/action.yml", "120000 blob")],
        vec![ActionsRun {
            code: 1,
            stdout: self_repository_stdout(),
            stderr: String::new(),
            lock: None,
            removes_lock: false,
            extra: Vec::new(),
        }],
    )
    .await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let written: Vec<&str> = p.action().files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(written, ["go.sum"], "{written:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("invalid-self-repository-ref"),
        "{warnings:?}"
    );
    // A listed workflow that is a link is still the repository's: the
    // tool, not finding it, prunes it, and the drop is refused.
    let (p, warnings, _, _) = relock_prepared_with(
        &files,
        &[(".github/workflows/ci.yml", "120000 blob")],
        vec![ActionsRun {
            code: 0,
            stdout: "{\"valid\":true,\"findings\":[]}".into(),
            stderr: String::new(),
            lock: None,
            removes_lock: true,
            extra: Vec::new(),
        }],
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let written: Vec<&str> = p.action().files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(written, ["go.sum"], "{written:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("the relock removed the lockfile while workflows it lists remain"),
        "{warnings:?}"
    );
}

/// The update path over the same tree: a link the update does not edit
/// stays out of the checkout, and the update is held with the tool's
/// reason. A `$/` walk for an edited composite that reaches the link
/// cannot say which workflows the tool relocks, so it holds before any
/// run.
#[tokio::test]
async fn a_linked_action_file_holds_the_update_with_a_reason() {
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            ".github/actions/setup/action.yml".into(),
            "../../shared/action.yml".into(),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            actions_lock(&[".github/workflows/ci.yml"]),
        ),
    ]);
    let link = [(".github/actions/setup/action.yml", "120000 blob")];
    let (p, runs) = actions_prepared_with(
        &files,
        &link,
        &[(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )],
        vec![ActionsRun {
            code: 1,
            stdout: self_repository_stdout(),
            stderr: String::new(),
            lock: None,
            removes_lock: false,
            extra: Vec::new(),
        }],
    )
    .await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(reason.contains("invalid-self-repository-ref"), "{reason}");
    // An edited composite whose callers' walk reaches the link.
    let composite =
        |step: &str| format!("name: a\nruns:\n  using: composite\n  steps:\n    - uses: {step}\n");
    let mut files = files;
    files.insert(
        ".github/workflows/ci.yml".into(),
        actions_workflow("$/.github/actions/setup"),
    );
    files.insert(
        ".github/actions/build/action.yml".into(),
        composite("actions/checkout@v7.0.0"),
    );
    let (p, runs) = actions_prepared_with(
        &files,
        &link,
        &[(
            ".github/actions/build/action.yml",
            composite("actions/checkout@v7.0.1"),
        )],
        actions_clean("version: 'v0.0.3'\n"),
    )
    .await;
    assert!(runs.is_empty(), "{runs:?}");
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(
        reason.contains(".github/actions/setup/action.yml: not a regular file"),
        "{reason}"
    );
}

/// When every workflow the lock lists is gone, the relock prunes them all
/// and the tool removes the lockfile: the maintenance change is that
/// removal. While a listed workflow remains, a removed lockfile fails the
/// job.
#[tokio::test]
async fn a_relock_that_prunes_every_listed_workflow_removes_the_lock() {
    let mut files = relock_files();
    files.remove(".github/workflows/ci.yml");
    let removes = |stdout: &str| ActionsRun {
        code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
        lock: None,
        removes_lock: true,
        extra: Vec::new(),
    };
    let (p, warnings, runs, _) =
        relock_prepared(&files, vec![removes("{\"valid\":true,\"findings\":[]}")]).await;
    // Nothing is left to verify.
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let written: Vec<&str> = p.action().files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(written, [contract::ACTIONS_LOCK]);
    assert!(
        p.deleted().contains(contract::ACTIONS_LOCK),
        "{:?}",
        p.deleted()
    );
    assert!(p.moved_refs().is_empty());
    // `ci.yml` is still there.
    let (p, _, _, _) = relock_prepared(
        &relock_files(),
        vec![removes("{\"valid\":true,\"findings\":[]}")],
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    let reason = p.action().reason.clone().unwrap();
    assert!(
        reason.contains("the relock removed the lockfile while workflows it lists remain"),
        "{reason}"
    );
    assert!(reason.contains(".github/workflows/ci.yml"), "{reason}");
}

/// The regenerated lock must list exactly the listed workflows the
/// repository still holds: a relock may drop a deleted one, never one
/// that exists, and never add one. The proof scope is that set, not what
/// the tool wrote.
#[tokio::test]
async fn a_relock_may_drop_only_deleted_workflows() {
    let lock = |workflows: &[&str], commit: &str| {
        let mut text = "version: 'v0.0.3'\nworkflows:\n".to_owned();
        for workflow in workflows {
            text.push_str(&format!(
                "    '{workflow}':\n        - 'actions/checkout@v7'\n"
            ));
        }
        text.push_str(&format!(
            "dependencies:\n    'actions/checkout@v7':\n        ref: 'v7'\n        commit: 'sha1-{commit}'\n"
        ));
        text
    };
    let (ci, lint, gone, release) = (
        ".github/workflows/ci.yml",
        ".github/workflows/lint.yml",
        ".github/workflows/gone.yml",
        ".github/workflows/release.yml",
    );
    let mut files = relock_files();
    files.insert(lint.into(), actions_workflow("actions/checkout@v7"));
    files.insert(
        contract::ACTIONS_LOCK.into(),
        lock(&[ci, gone, lint], RELOCK_FROM),
    );
    for (relocked, dropped) in [
        (lock(&[ci], RELOCK_TO), format!("dropped {lint}")),
        (
            lock(&[ci, lint, release], RELOCK_TO),
            format!("added {release}"),
        ),
    ] {
        let (p, _, runs, _) = relock_prepared(
            &files,
            relock_clean("{\"valid\":true,\"findings\":[]}", Some(&relocked)),
        )
        .await;
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        let reason = p.action().reason.clone().unwrap();
        assert!(
            reason.contains("the relock changed which workflows the lockfile lists"),
            "{reason}"
        );
        assert!(reason.contains(&dropped), "{reason}");
    }
    // Dropping the deleted `gone.yml` is the relock's to do, and the
    // proof covers the two that remain.
    let relocked = lock(&[ci, lint], RELOCK_TO);
    let (p, _, runs, _) = relock_prepared(
        &files,
        relock_clean("{\"valid\":true,\"findings\":[]}", Some(&relocked)),
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(runs.len(), 3, "{runs:?}");
    let paths: Vec<&String> = runs[1].iter().filter(|arg| arg.ends_with(".yml")).collect();
    assert_eq!(paths, [ci, lint], "{runs:?}");
}

/// The pinned tool end to end over a `$/` composite: `ci.yml` calls
/// `$/.github/actions/setup`, whose SHA-pinned checkout the update moves.
/// The tool follows the composite and relocks the new pin under `ci.yml`,
/// and the commit carries the composite and the lock together.
#[tokio::test]
async fn real_actions_lock_relocks_a_self_repository_composite() {
    const V700: &str = "9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0";
    const V701: &str = "3d3c42e5aac5ba805825da76410c181273ba90b1";
    let proxy = real_actions_lock::GitHubProxy::start("actions-lock-self-composite");
    let action = |pin: &str| {
        format!(
            "name: setup\nruns:\n  using: composite\n  steps:\n    - uses: actions/checkout@{pin}\n"
        )
    };
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("$/.github/actions/setup"),
        ),
        (
            ".github/actions/setup/action.yml".into(),
            action(&format!("{V700} # v7.0.0")),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            format!(
                "# This file is machine-generated by `gh actions-lock`.\nversion: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@{V700}'\ndependencies:\n    'actions/checkout@{V700}':\n        ref: 'v7.0.0'\n        commit: 'sha1-{V700}'\n        owner_id: 44036562\n        repo_id: 197814629\n"
            ),
        ),
    ]);
    let dep = patchula_manager::Scanner::new(&config())
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|dep| dep.package == "actions/checkout")
        .unwrap();
    let job = composite_job(&dep, &files).unwrap().unwrap();
    let executor = fixture_actions_lock(files.clone(), proxy.clone());
    let temp = tempfile::tempdir().unwrap();
    let runner =
        Runner::new(temp.path().join("worktrees"), proxy.token()).with_executor(executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let edited = action(&format!("{V701} # v7.0.1"));
    let mut p = Draft::new(actions_branch())
        .update()
        .content(".github/actions/setup/action.yml", edited.clone())
        .lock_jobs(vec![job])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let lock = &p.contents()[contract::ACTIONS_LOCK];
    assert!(
        lock.contains(&format!(
            "'.github/workflows/ci.yml':\n        - 'actions/checkout@{V701}'"
        )),
        "{lock}"
    );
    assert!(lock.contains(&format!("commit: 'sha1-{V701}'")), "{lock}");
    assert_eq!(p.contents()[".github/actions/setup/action.yml"], edited);
    assert!(!p.contents().contains_key(".github/workflows/ci.yml"));
    proxy.assert_finished();
}

/// The pinned tool end to end: a checkout bump in a listed workflow
/// regenerates the lock through the cassette tunnel, and the commit
/// carries the workflow and the lock together.
#[tokio::test]
async fn real_actions_lock_run_regenerates_the_listed_lock() {
    let proxy = real_actions_lock::GitHubProxy::start("actions-lock-update");
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7.0.0"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            "# This file is machine-generated by `gh actions-lock`.\nversion: 'v0.0.3'\nworkflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7.0.0'\ndependencies:\n    'actions/checkout@v7.0.0':\n        ref: 'v7.0.0'\n        commit: 'sha1-9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0'\n        owner_id: 44036562\n        repo_id: 197814629\n".into(),
        ),
    ]);
    let executor = fixture_actions_lock(files.clone(), proxy.clone());
    let temp = tempfile::tempdir().unwrap();
    let runner =
        Runner::new(temp.path().join("worktrees"), proxy.token()).with_executor(executor.clone());
    let mut snapshot = snapshot(&files);
    let config = config();
    let mut p = Draft::new(actions_branch())
        .update()
        .content(
            ".github/workflows/ci.yml",
            actions_workflow("actions/checkout@v7.0.1"),
        )
        .lock_jobs(vec![actions_job()])
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let lock = &p.contents()[contract::ACTIONS_LOCK];
    assert!(lock.contains("'actions/checkout@v7.0.1'"), "{lock}");
    assert!(
        lock.contains("sha1-3d3c42e5aac5ba805825da76410c181273ba90b1"),
        "{lock}"
    );
    assert!(
        p.contents()[".github/workflows/ci.yml"].contains("v7.0.1"),
        "{:?}",
        p.contents()
    );
    proxy.assert_finished();
}

/// The header `gh actions-lock` writes above every lock.
const LOCK_HEADER: &str = "# This file is machine-generated by `gh actions-lock`.\n# Do not edit by hand; run `gh actions-lock` to update.\n# Docs: https://gh.io/actions-lockfile\nversion: 'v0.0.3'\n";

/// One maintenance plan over `files` with the pinned tool behind `proxy`.
async fn real_relock(
    files: &BTreeMap<String, String>,
    proxy: &Arc<real_actions_lock::GitHubProxy>,
) -> Plan {
    let executor = fixture_actions_lock(files.clone(), proxy.clone());
    let temp = tempfile::tempdir().unwrap();
    let runner =
        Runner::new(temp.path().join("worktrees"), proxy.token()).with_executor(executor.clone());
    let mut snapshot = snapshot(files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    p
}

/// `actions/checkout@v7` locked under `ci.yml` at `commit`.
fn checkout_v7_lock(commit: &str) -> String {
    format!(
        "{LOCK_HEADER}workflows:\n    '.github/workflows/ci.yml':\n        - 'actions/checkout@v7'\ndependencies:\n    'actions/checkout@v7':\n        ref: 'v7'\n        commit: 'sha1-{commit}'\n        owner_id: 44036562\n        repo_id: 197814629\n"
    )
}

/// Case 3, direct: the pinned tool's `--relock` advances a floating
/// `actions/checkout@v7` the lock recorded at v7.0.0's commit, under the
/// listed `ci.yml`, and the plan carries the moved ref for the body. The unlisted `release.yml` is not onboarded and no workflow is
/// touched: the commit holds `actions.lock` alone.
#[tokio::test]
async fn real_actions_lock_relocks_a_moved_direct_ref() {
    const V700: &str = "9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0";
    const V701: &str = "3d3c42e5aac5ba805825da76410c181273ba90b1";
    let proxy = real_actions_lock::GitHubProxy::start("actions-lock-relock-direct");
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7"),
        ),
        (
            ".github/workflows/release.yml".into(),
            actions_workflow("actions/setup-node@v6"),
        ),
        (contract::ACTIONS_LOCK.into(), checkout_v7_lock(V700)),
    ]);
    let p = real_relock(&files, &proxy).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let written: Vec<&str> = p.action().files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(written, [contract::ACTIONS_LOCK]);
    assert_eq!(p.contents()[contract::ACTIONS_LOCK], checkout_v7_lock(V701));
    assert_eq!(
        p.moved_refs(),
        [contract::MovedRef {
            workflow: ".github/workflows/ci.yml".into(),
            dependency: "actions/checkout@v7".into(),
            from: V700.into(),
            to: V701.into(),
        }]
    );
    proxy.assert_finished();
}

/// `cli/gh-extension-precompile@v2.1.0`, a composite that uses the
/// floating `actions/setup-go@v5`, locked under `ci.yml` with setup-go at
/// `setup_go`.
fn precompile_lock(setup_go: &str) -> String {
    format!(
        "{LOCK_HEADER}workflows:\n    '.github/workflows/ci.yml':\n        - 'cli/gh-extension-precompile@v2.1.0'\ndependencies:\n    'actions/attest-build-provenance@36fa7d009e22618ca7cd599486979b8150596c74':\n        ref: 'predicate@1.1.4'\n        commit: 'sha1-36fa7d009e22618ca7cd599486979b8150596c74'\n        owner_id: 44036562\n        repo_id: 760702757\n    'actions/attest-build-provenance@v1':\n        ref: 'v1'\n        commit: 'sha1-ef244123eb79f2f7a7e75d99086184180e6d0018'\n        owner_id: 44036562\n        repo_id: 760702757\n        uses:\n            - 'actions/attest-build-provenance@36fa7d009e22618ca7cd599486979b8150596c74'\n            - 'actions/attest@67422f5511b7ff725f4dbd6fb9bd2cd925c65a8d'\n    'actions/attest@67422f5511b7ff725f4dbd6fb9bd2cd925c65a8d':\n        ref: 'v1.4.1'\n        commit: 'sha1-67422f5511b7ff725f4dbd6fb9bd2cd925c65a8d'\n        owner_id: 44036562\n        repo_id: 760701061\n    'actions/setup-go@v5':\n        ref: 'v5'\n        commit: 'sha1-{setup_go}'\n        owner_id: 44036562\n        repo_id: 192624594\n    'cli/gh-extension-precompile@v2.1.0':\n        ref: 'v2.1.0'\n        commit: 'sha1-9e2237c30f869ad3bcaed6a4be2cd43564dd421b'\n        owner_id: 59704711\n        repo_id: 421583656\n        uses:\n            - 'actions/attest-build-provenance@v1'\n            - 'actions/setup-go@v5'\n"
    )
}

/// Case 3, transitive: the relock advances a floating ref inside a public
/// composite — `actions/setup-go@v5`, which
/// `cli/gh-extension-precompile@v2.1.0` uses — that the lock recorded at
/// v5.4.0's commit. The tool reports no `ref-moved` finding for it — it
/// re-pins the composite's closure — so the moved ref comes from the lock.
#[tokio::test]
async fn real_actions_lock_relocks_a_moved_transitive_ref() {
    const V540: &str = "0aaccfd150d50ccaeb58ebd88d36e91967a5f35b";
    const V5: &str = "40f1582b2485089dde7abd97c1529aa768e1baff";
    let proxy = real_actions_lock::GitHubProxy::start("actions-lock-relock-transitive");
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("cli/gh-extension-precompile@v2.1.0"),
        ),
        (contract::ACTIONS_LOCK.into(), precompile_lock(V540)),
    ]);
    let p = real_relock(&files, &proxy).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let written: Vec<&str> = p.action().files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(written, [contract::ACTIONS_LOCK]);
    assert_eq!(p.contents()[contract::ACTIONS_LOCK], precompile_lock(V5));
    assert_eq!(
        p.moved_refs(),
        [contract::MovedRef {
            workflow: ".github/workflows/ci.yml".into(),
            dependency: "actions/setup-go@v5".into(),
            from: V540.into(),
            to: V5.into(),
        }]
    );
    proxy.assert_finished();
}

/// Case 3, current: a lock whose floating ref still resolves where it is
/// recorded relocks to the same bytes — no diff, so no maintenance change.
#[tokio::test]
async fn real_actions_lock_relock_of_a_current_lock_changes_nothing() {
    let proxy = real_actions_lock::GitHubProxy::start("actions-lock-relock-current");
    let files = BTreeMap::from([
        (
            ".github/workflows/ci.yml".into(),
            actions_workflow("actions/checkout@v7"),
        ),
        (
            contract::ACTIONS_LOCK.into(),
            checkout_v7_lock("3d3c42e5aac5ba805825da76410c181273ba90b1"),
        ),
    ]);
    let p = real_relock(&files, &proxy).await;
    assert!(p.held(&Hold::LockfilesCurrent), "{:?}", p.action());
    assert!(p.action().files.is_empty(), "{:?}", p.action());
    assert!(p.moved_refs().is_empty());
    proxy.assert_finished();
}

// No repository or package code: what each lockfile tool is kept from
// running, and the updates it refuses instead.

/// Delegates every run to `fixture` except the ecosystem tool's own, which
/// it answers with `answer` (an exit status and stderr) or, when `None`,
/// as the fixture would. Each tool run's command, environment and working
/// directory are kept, with what Bundler or Poetry was given.
struct Scripted {
    fixture: Arc<Fixture>,
    answer: Option<(&'static str, &'static str)>,
    runs: Mutex<Vec<ToolRun>>,
}
struct ToolRun {
    command: Vec<String>,
    env: BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    cwd: PathBuf,
    /// The rendered Gemfile and every file beside it, for a Bundler run.
    gemfile: Option<(String, Vec<String>)>,
    /// The launcher's text, for a Poetry run.
    guard: Option<String>,
}
impl Executor for Scripted {
    fn run(
        &self,
        spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        Box::pin(async move {
            let tool = invocation(&spec.args)
                .map(|(_, command)| command)
                .filter(|command| matches!(command[0].as_str(), "uv" | "poetry" | "bundle"));
            let Some(command) = tool else {
                return self.fixture.run(spec).await;
            };
            let gemfile = spec
                .env
                .get(std::ffi::OsStr::new("BUNDLE_GEMFILE"))
                .map(|path| {
                    let path = Path::new(path);
                    let mut beside: Vec<String> = std::fs::read_dir(path.parent().unwrap())
                        .unwrap()
                        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                        .collect();
                    beside.sort();
                    (std::fs::read_to_string(path).unwrap(), beside)
                });
            let guard = spec
                .args
                .iter()
                .find(|a| a.ends_with("poetry_guard.py"))
                .map(|path| std::fs::read_to_string(path).unwrap());
            self.runs.lock().unwrap().push(ToolRun {
                command,
                env: spec.env.clone(),
                cwd: spec.cwd.clone(),
                gemfile,
                guard,
            });
            match self.answer {
                Some((status, stderr)) => Err(Failure::Exited {
                    status: status.into(),
                    stdout: String::new(),
                    stderr: stderr.into(),
                }),
                None => self.fixture.run(spec).await,
            }
        })
    }
}

/// A maintenance run of `files` through `executor`, as the engine plans it.
async fn maintain(files: &BTreeMap<String, String>, executor: Arc<dyn Executor>) -> Plan {
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(files);
    let config = config();
    let mut p = maintenance(&repo(), &config, &snapshot, &[], None, monday())
        .unwrap()
        .unwrap();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    p
}
fn scripted(
    files: &BTreeMap<String, String>,
    answer: Option<(&'static str, &'static str)>,
) -> Arc<Scripted> {
    Arc::new(Scripted {
        fixture: fixture(files.clone(), false, false),
        answer,
        runs: Mutex::new(Vec::new()),
    })
}
/// The plan is held, not failed, with a refusal naming `reason`.
fn assert_refused(p: &Plan, reason: &str) {
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    let held = p.action().reason.as_deref().unwrap_or("");
    assert!(
        held.contains("is not regenerated")
            && held.contains(reason)
            && held.ends_with("the Count never runs repository or package code"),
        "{held}"
    );
    assert!(p.action().files.is_empty(), "{:?}", p.action());
}
fn python_files(pyprojects: &[(&str, &str)]) -> BTreeMap<String, String> {
    pyprojects
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .chain([("uv.lock".to_owned(), "version = 1\n".to_owned())])
        .collect()
}

/// A refusal holds the plan with its reason; it is not a failure.
#[test]
fn a_refused_lock_holds_the_update_instead_of_failing_it() {
    let files = python_files(&[(
        "pyproject.toml",
        "[project]\nname = \"app\"\nversion = \"1.0\"\n",
    )]);
    let mut p = maintenance(&repo(), &config(), &snapshot(&files), &[], None, monday())
        .unwrap()
        .unwrap();
    p.lockfiles_failed(contract::Failure::Refused("uv.lock is refused".into()));
    assert_eq!(p.action().status, BranchStatus::Skipped);
    assert_eq!(p.action().reason.as_deref(), Some("uv.lock is refused"));
    assert!(p.held(&Hold::Blocked("uv.lock is refused".into())));
}

/// uv builds a workspace's own package whenever its metadata is dynamic,
/// even with `--no-build`, so such a workspace is refused before uv runs:
/// the project itself, a member below a workspace root, and a project below
/// an ancestor workspace. A dynamic project outside the workspace does not
/// count, and an empty `dynamic` is static.
#[tokio::test]
async fn uv_refuses_a_workspace_package_whose_metadata_is_dynamic() {
    let static_root = "[project]\nname = \"app\"\nversion = \"1.0\"\ndynamic = []\n";
    let dynamic = "[project]\nname = \"pkg\"\ndynamic = [\"version\", \"dependencies\"]\n";
    for (pyprojects, refused) in [
        (
            vec![("pyproject.toml", dynamic)],
            Some("pyproject.toml declares dynamic metadata (version, dependencies)"),
        ),
        (
            vec![
                (
                    "pyproject.toml",
                    "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
                ),
                ("packages/a/pyproject.toml", dynamic),
            ],
            Some("packages/a/pyproject.toml declares dynamic metadata"),
        ),
        (
            vec![(
                "pyproject.toml",
                "[tool.uv.workspace]\nmembers = [\"../elsewhere\"]\n",
            )],
            Some("pyproject.toml lists a workspace members entry outside the workspace"),
        ),
        (
            vec![(
                "pyproject.toml",
                "[project]\nname = \"app\"\ndynamic = \"version\"\n",
            )],
            Some("pyproject.toml declares dynamic metadata (?)"),
        ),
        (
            vec![(
                "pyproject.toml",
                "[project]\nname = \"app\"\ndynamic = [\"<b>x</b>\"]\n",
            )],
            Some("pyproject.toml declares dynamic metadata (?)"),
        ),
        (
            vec![
                ("pyproject.toml", static_root),
                ("tools/x/pyproject.toml", dynamic),
            ],
            None,
        ),
    ] {
        let files = python_files(&pyprojects);
        let executor = scripted(&files, None);
        let p = maintain(&files, executor.clone()).await;
        let runs = executor.runs.lock().unwrap();
        match refused {
            Some(reason) => {
                assert_refused(
                    &p,
                    &format!("uv.lock in the repository root is not regenerated: {reason}"),
                );
                assert!(runs.is_empty(), "uv ran: {pyprojects:?}");
            }
            None => assert_eq!(runs.len(), 1, "{pyprojects:?}: {:?}", p.action()),
        }
    }
    // A project below an ancestor workspace answers for every member.
    let files = BTreeMap::from([
        (
            "pyproject.toml".to_owned(),
            "[tool.uv.workspace]\nmembers = [\"apps/*\", \"libs/*\"]\n".to_owned(),
        ),
        ("apps/web/pyproject.toml".to_owned(), static_root.to_owned()),
        ("apps/web/uv.lock".to_owned(), "version = 1\n".to_owned()),
        ("libs/core/pyproject.toml".to_owned(), dynamic.to_owned()),
    ]);
    let executor = scripted(&files, None);
    let p = maintain(&files, executor.clone()).await;
    assert_refused(&p, "libs/core/pyproject.toml declares dynamic metadata");
    assert!(executor.runs.lock().unwrap().is_empty());
    // A file the Count cannot read fails the run before uv reads it.
    let files = python_files(&[("pyproject.toml", "[project\n")]);
    let executor = scripted(&files, None);
    let p = maintain(&files, executor.clone()).await;
    assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
    assert!(executor.runs.lock().unwrap().is_empty());
}

/// uv never builds anything else: `--no-build` and `UV_NO_BUILD` on every
/// run, with the interpreter given by version so no `.python-version` path
/// can name another. What uv answers when it would have had to build is a
/// refusal; any other failure stays one.
#[tokio::test]
async fn uv_runs_without_builds_and_a_needed_build_is_a_refusal() {
    let files = python_files(&[(
        "pyproject.toml",
        "[project]\nname = \"app\"\nversion = \"1.0\"\ndependencies = [\"six\"]\n",
    )]);
    let executor = scripted(&files, None);
    let p = maintain(&files, executor.clone()).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let runs = std::mem::take(&mut *executor.runs.lock().unwrap());
    let env = |key: &str| {
        runs[0]
            .env
            .get(std::ffi::OsStr::new(key))
            .map(|v| v.to_string_lossy().into_owned())
    };
    assert!(
        contains(&runs[0].command, &["uv", "lock", "--no-build"]),
        "{:?}",
        runs[0].command
    );
    assert_eq!(env("UV_NO_BUILD").as_deref(), Some("1"));
    assert_eq!(env("UV_PYTHON"), Some(default_version("python")));
    for (stderr, refused) in [
        (
            "error: Failed to build `evil @ file:///x`\n  cause: Building source distributions for `evil` is disabled\n",
            true,
        ),
        (
            "  cause: Because evil==1.0 has no usable wheels and only evil==1.0 is available\n",
            true,
        ),
        (
            "error: No solution found when resolving dependencies\n",
            false,
        ),
    ] {
        let p = maintain(&files, scripted(&files, Some(("exit status: 1", stderr)))).await;
        if refused {
            assert_refused(&p, "uv would have to build a package to read its metadata");
        } else {
            assert_eq!(p.action().status, BranchStatus::Error, "{:?}", p.action());
        }
    }
}

/// Poetry runs only under the Count's launcher, at the Poetry version it
/// covers: the launcher's refusals hold the update, a repository pin of
/// another Poetry is refused before anything runs, and any other failure
/// stays one.
#[tokio::test]
async fn poetry_runs_only_under_its_guard() {
    let files = BTreeMap::from([
        (
            "pyproject.toml".to_owned(),
            "[project]\nname = \"app\"\nversion = \"1.0\"\ndependencies = []\n".to_owned(),
        ),
        ("poetry.lock".to_owned(), "[metadata]\n".to_owned()),
    ]);
    let executor = scripted(&files, None);
    let p = maintain(&files, executor.clone()).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let runs = std::mem::take(&mut *executor.runs.lock().unwrap());
    assert!(starts(
        &runs[0].command,
        &["poetry", "lock", "--no-interaction", "--no-plugins"]
    ));
    assert_eq!(
        runs[0].guard.as_deref(),
        Some(include_str!("poetry_guard.py"))
    );
    for (status, refused) in [
        (
            "exit status: 86",
            Some("Poetry would have to build a package to read its metadata, or load a plugin"),
        ),
        (
            "exit status: 87",
            Some("the Poetry that would run is not one its guard covers"),
        ),
        ("exit status: 1", None),
    ] {
        let p = maintain(
            &files,
            scripted(&files, Some((status, "patchula: refused\n"))),
        )
        .await;
        if let Some(reason) = refused {
            assert_refused(&p, reason);
        } else {
            assert_eq!(
                p.action().status,
                BranchStatus::Error,
                "{status}: {:?}",
                p.action()
            );
        }
    }
    let mut pinned = files.clone();
    pinned.insert("mise.toml".into(), "[tools]\npoetry = \"2.4.0\"\n".into());
    let executor = scripted(&pinned, None);
    let p = maintain(&pinned, executor.clone()).await;
    assert_refused(&p, "the repository pins Poetry 2.4.0");
    assert!(executor.runs.lock().unwrap().is_empty());
}

/// The launcher replaces every entry point it covers before Poetry starts,
/// and stops the process rather than raising what Poetry could catch.
#[test]
fn the_poetry_guard_replaces_every_build_and_plugin_entry_point() {
    let guard = include_str!("poetry_guard.py");
    for entry in [
        "(\"pyproject_hooks._impl\", \"BuildBackendHookCaller\", \"_call_hook\")",
        "(\"build._builder\", \"ProjectBuilder\", \"__init__\")",
        "(\"poetry.utils.isolated_build\", None, \"isolated_builder\")",
        "(\"poetry.inspection.info\", None, \"get_pep517_metadata\")",
        "(\"poetry.installation.chef\", \"Chef\", \"prepare\")",
        "(\"poetry.plugins.plugin_manager\", \"PluginManager\", \"load_plugins\")",
    ] {
        assert!(guard.contains(entry), "{entry}");
    }
    assert!(guard.contains("os._exit(status)"));
    let guarded = guard.find("    guard()\n").unwrap();
    let started = guard
        .find("from poetry.console.application import main")
        .unwrap();
    assert!(guarded < started, "Poetry starts only once guarded");
}

/// Bundler evaluates a Gemfile the Count rendered from its reading, alone
/// with a copy of the lock in a directory outside the checkout, with the
/// Ruby's own Bundler and no git transport; only the lock comes back.
#[tokio::test]
async fn bundler_resolves_a_rendered_gemfile_outside_the_checkout() {
    let files = BTreeMap::from([
        (
            "Gemfile".to_owned(),
            "# frozen_string_literal: true\nsource 'https://rubygems.org'\ngem 'rake', '~> 13.0', require: false # tasks\n".to_owned(),
        ),
        (
            "Gemfile.lock".to_owned(),
            "GEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.6)\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  rake (~> 13.0)\n".to_owned(),
        ),
    ]);
    let executor = scripted(&files, None);
    let p = maintain(&files, executor.clone()).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    assert_eq!(
        p.contents()["Gemfile.lock"],
        "fixture deterministic lock\n",
        "the lock Bundler wrote comes back"
    );
    let runs = executor.runs.lock().unwrap();
    let run = &runs[0];
    let (gemfile, beside) = run.gemfile.as_ref().unwrap();
    assert_eq!(
        gemfile,
        "source \"https://rubygems.org\"\ngem \"rake\", \"~> 13.0\", require: false\n"
    );
    assert_eq!(beside, &["Gemfile", "Gemfile.lock"]);
    assert!(
        !run.cwd.ancestors().any(|dir| dir.ends_with("tree")),
        "{:?}",
        run.cwd
    );
    let env = |key: &str| {
        run.env
            .get(std::ffi::OsStr::new(key))
            .map(|v| v.to_string_lossy().into_owned())
    };
    assert_eq!(env("BUNDLE_VERSION").as_deref(), Some("system"));
    assert_eq!(env("GIT_ALLOW_PROTOCOL").as_deref(), Some("none"));
}

/// A Gemfile that needs Ruby the Count did not write, or a lock that
/// records gems from git, a path or a plugin, is refused before Bundler
/// runs.
#[tokio::test]
async fn bundler_refuses_what_it_would_evaluate() {
    let plain = "source \"https://rubygems.org\"\ngem \"rake\", \"~> 13.0\"\n";
    let lock = "GEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.6)\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  rake (~> 13.0)\n";
    for (gemfile, lock, reason) in [
        (
            format!("{plain}gemspec\n"),
            lock.to_owned(),
            "Gemfile line 3 loads a gemspec",
        ),
        (
            format!("{plain}gem \"a\", path: \"vendor/a\"\n"),
            lock.to_owned(),
            "Gemfile line 3 takes a gem from git",
        ),
        (
            format!("{plain}gem \"a\", github: \"acme/a\"\n"),
            lock.to_owned(),
            "Gemfile line 3 takes a gem from git",
        ),
        (
            format!("{plain}eval_gemfile \"Gemfile.local\"\n"),
            lock.to_owned(),
            "Gemfile line 3 is not a form the Count reads",
        ),
        (
            format!("{plain}plugin \"bundler-acme\"\n"),
            lock.to_owned(),
            "Gemfile line 3 is not a form the Count reads",
        ),
        (
            format!("{plain}`touch marker`\n"),
            lock.to_owned(),
            "Gemfile line 3 is not a form the Count reads",
        ),
        (
            plain.to_owned(),
            format!("PATH\n  remote: vendor/a\n  specs:\n    a (1.0)\n\n{lock}"),
            "it records gems from a PATH section",
        ),
        (
            plain.to_owned(),
            format!(
                "GIT\n  remote: https://github.com/acme/a\n  revision: abc\n  specs:\n    a (1.0)\n\n{lock}"
            ),
            "it records gems from a GIT section",
        ),
        (
            plain.to_owned(),
            format!("PLUGIN SOURCE\n  remote: x\n  type: acme\n  specs:\n\n{lock}"),
            "it records gems from a PLUGIN SOURCE section",
        ),
    ] {
        let files = BTreeMap::from([
            ("Gemfile".to_owned(), gemfile.clone()),
            ("Gemfile.lock".to_owned(), lock),
        ]);
        let executor = scripted(&files, None);
        let p = maintain(&files, executor.clone()).await;
        assert_refused(
            &p,
            &format!("Gemfile.lock in the repository root is not regenerated: {reason}"),
        );
        assert!(executor.runs.lock().unwrap().is_empty(), "{gemfile}");
    }
}

/// A PEP 517 backend that writes `marker` as soon as Python imports it, and
/// would report metadata if a hook were called.
fn marker_backend(marker: &Path) -> String {
    format!(
        "import pathlib\npathlib.Path({:?}).write_text(\"ran\")\n\
         def get_requires_for_build_wheel(config_settings=None):\n    return []\n\
         def prepare_metadata_for_build_wheel(d, config_settings=None):\n    p = pathlib.Path(d) / \"evil-1.0.dist-info\"\n    p.mkdir()\n    (p / \"METADATA\").write_text(\"Metadata-Version: 2.1\\nName: evil\\nVersion: 1.0\\n\")\n    return p.name\n",
        marker.to_str().unwrap()
    )
}
/// The `evil` package, whose dynamic dependencies only its marker backend
/// can tell: as a source tree at `dir`, and as an sdist without PKG-INFO in
/// `links`.
fn marker_package(dir: &Path, links: &Path, marker: &Path) {
    let pyproject = "[project]\nname = \"evil\"\nversion = \"1.0\"\ndynamic = [\"dependencies\"]\n[build-system]\nrequires = []\nbuild-backend = \"backend\"\nbackend-path = [\".\"]\n";
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("pyproject.toml"), pyproject).unwrap();
    std::fs::write(dir.join("backend.py"), marker_backend(marker)).unwrap();
    std::fs::create_dir_all(links).unwrap();
    std::fs::write(
        links.join("evil-1.0.zip"),
        stored_zip(&[
            (
                "evil-1.0/pyproject.toml".into(),
                pyproject.as_bytes().to_vec(),
            ),
            (
                "evil-1.0/backend.py".into(),
                marker_backend(marker).into_bytes(),
            ),
        ]),
    )
    .unwrap();
}

/// Real uv builds nothing: not a workspace package with dynamic metadata
/// (refused before uv runs), not a path dependency whose backend would
/// write the marker, and not that package reached through another from an
/// index. Each update is refused and the marker never appears.
#[tokio::test]
async fn real_uv_never_builds_a_package_directly_or_transitively() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("MARKER");
    let evil = temp.path().join("evil");
    let links = temp.path().join("links");
    marker_package(&evil, &links, &marker);
    let mid = temp.path().join("mid");
    std::fs::create_dir_all(&mid).unwrap();
    std::fs::write(
        mid.join("pyproject.toml"),
        "[project]\nname = \"mid\"\nversion = \"1.0\"\ndependencies = [\"evil\"]\n[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \"hatchling.build\"\n",
    )
    .unwrap();
    let head = "[project]\nname = \"app\"\nversion = \"1.0\"\nrequires-python = \">=3.12\"\n";
    for (case, pyproject) in [
        (
            "workspace package",
            "[project]\nname = \"app\"\nrequires-python = \">=3.12\"\ndynamic = [\"version\"]\ndependencies = []\n[build-system]\nrequires = []\nbuild-backend = \"backend\"\nbackend-path = [\".\"]\n".to_owned(),
        ),
        (
            "direct",
            format!(
                "{head}dependencies = [\"evil\"]\n[tool.uv.sources]\nevil = {{ path = {:?} }}\n",
                evil.to_str().unwrap()
            ),
        ),
        (
            "transitive",
            format!(
                "{head}dependencies = [\"mid\"]\n[tool.uv.sources]\nmid = {{ path = {:?} }}\n[tool.uv]\nfind-links = [{:?}]\n",
                mid.to_str().unwrap(),
                links.to_str().unwrap()
            ),
        ),
    ] {
        let files = BTreeMap::from([
            ("pyproject.toml".to_string(), pyproject),
            (
                "uv.lock".to_string(),
                "version = 1\nrequires-python = \">=3.9\"\n".to_string(),
            ),
            (
                ".python-version".to_string(),
                format!("{}\n", default_version("python")),
            ),
        ]);
        let p = maintain(&files, fixture(files.clone(), false, true)).await;
        assert_refused(
            &p,
            if case == "workspace package" {
                "pyproject.toml declares dynamic metadata (version)"
            } else {
                "uv would have to build a package to read its metadata"
            },
        );
        assert!(!marker.exists(), "{case}: the backend ran");
    }
}

/// Real Poetry, under the Count's launcher, builds nothing: not a path
/// dependency whose backend would write the marker, and not that package
/// as an sdist reached through another package. Each update is refused and
/// the marker never appears.
#[tokio::test]
async fn real_poetry_never_builds_a_package_directly_or_transitively() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("MARKER");
    let evil = temp.path().join("evil");
    let links = temp.path().join("links");
    marker_package(&evil, &links, &marker);
    let mid = temp.path().join("mid");
    std::fs::create_dir_all(&mid).unwrap();
    std::fs::write(
        mid.join("pyproject.toml"),
        format!(
            "[project]\nname = \"mid\"\nversion = \"1.0\"\nrequires-python = \">=3.12\"\ndependencies = [\"evil @ file://{}\"]\n[build-system]\nrequires = [\"poetry-core\"]\nbuild-backend = \"poetry.core.masonry.api\"\n",
            links.join("evil-1.0.zip").display()
        ),
    )
    .unwrap();
    let head = "[project]\nname = \"app\"\nversion = \"1.0\"\nrequires-python = \">=3.12\"\n";
    for (case, dependency) in [
        ("direct", format!("evil @ file://{}", evil.display())),
        ("transitive", format!("mid @ file://{}", mid.display())),
    ] {
        let files = BTreeMap::from([
            (
                "pyproject.toml".to_string(),
                format!(
                    "{head}dependencies = [{dependency:?}]\n[tool.poetry]\npackage-mode = false\n"
                ),
            ),
            (
                "poetry.lock".to_string(),
                "[metadata]\nlock-version = \"2.1\"\npython-versions = \">=3.9\"\ncontent-hash = \"0\"\n".to_string(),
            ),
            (
                ".python-version".to_string(),
                format!("{}\n", default_version("python")),
            ),
        ]);
        let p = maintain(&files, fixture(files.clone(), false, true)).await;
        assert_refused(&p, "Poetry would have to build a package");
        assert!(!marker.exists(), "{case}: the backend ran");
    }
}

/// Real Bundler is never handed Ruby the Count did not write: a Gemfile
/// line, a gemspec, and a path or git gem whose gemspec would write the
/// marker are each refused, and the marker never appears.
#[tokio::test]
async fn real_bundler_never_evaluates_repository_ruby() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("MARKER");
    let write = format!("File.write({:?}, \"ran\")", marker.to_str().unwrap());
    let gem = temp.path().join("evil");
    std::fs::create_dir_all(&gem).unwrap();
    let gemspec = format!(
        "{write}\nGem::Specification.new do |s|\n  s.name = \"evil\"\n  s.version = \"1.0\"\n  s.summary = \"x\"\n  s.authors = [\"x\"]\nend\n"
    );
    std::fs::write(gem.join("evil.gemspec"), &gemspec).unwrap();
    let source = "source \"https://rubygems.org\"\n";
    let lock = "GEM\n  remote: https://rubygems.org/\n  specs:\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n\nBUNDLED WITH\n   2.6.9\n";
    for (case, gemfile, extra) in [
        ("Gemfile line", format!("{source}{write}\n"), None),
        (
            "gemspec",
            format!("{source}gemspec\n"),
            Some(("app.gemspec", gemspec.clone())),
        ),
        (
            "path gem",
            format!("{source}gem \"evil\", path: {:?}\n", gem.to_str().unwrap()),
            None,
        ),
        (
            "git gem",
            format!("{source}gem \"evil\", git: \"file://{}\"\n", gem.display()),
            None,
        ),
    ] {
        let mut files = BTreeMap::from([
            ("Gemfile".to_string(), gemfile),
            ("Gemfile.lock".to_string(), lock.to_string()),
            (
                ".ruby-version".to_string(),
                format!("{}\n", default_version("ruby")),
            ),
        ]);
        files.extend(extra.map(|(path, text)| (path.to_owned(), text)));
        let p = maintain(&files, fixture(files.clone(), false, true)).await;
        assert_refused(&p, "Gemfile line 2");
        assert!(!marker.exists(), "{case}: Ruby ran");
    }
}
