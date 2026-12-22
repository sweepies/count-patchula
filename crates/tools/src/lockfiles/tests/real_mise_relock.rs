//! The Count's update of one mise tool, from a committed v1 lock to v2,
//! with the pinned real mise, for each backend the Count locks. The other
//! tests in `tests.rs` drive a fake mise that writes what a release of mise
//! was seen to write; this one runs the real thing, so a release that
//! writes something else (an old entry kept beside the new one, a sidecar
//! left behind) fails here.
//!
//! Each repository declares tools at v1, and its committed `mise.lock` is
//! what the pinned mise writes for that configuration (`REPOSITORIES`):
//! one tool of each backend on linux-x64, at lockfile revision 1, which
//! mise keeps when it relocks, and at a new lock's revision; and aube
//! locked for macOS on Intel too, which it has no build for, so its entry
//! records that platform as unsupported. Relocking such an entry for the
//! platforms it has builds on, as the Count does, mise 2026.12.15 keeps the
//! old version's entry beside the new one. Each case updates one tool to
//! v2 through the update path the engine takes, with every plan run at once
//! on runners that share one download store.
//!
//! These cases reach the tools' registries, so `mise run test:tools
//! --relock` runs them; the default run leaves them out.
use super::*;

/// One tool's update: the name the manifest declares it under and the
/// versions it moves between. Every pair is published and small.
struct Case {
    tool: &'static str,
    /// The key the lock records the tool under.
    key: &'static str,
    /// The backend the lock records the tool under.
    backend: &'static str,
    v1: &'static str,
    v2: &'static str,
}

const CASES: &[Case] = &[
    Case {
        tool: "node",
        key: "node",
        backend: "core:node",
        v1: "20.10.0",
        v2: "20.11.0",
    },
    Case {
        tool: "aqua:BurntSushi/ripgrep",
        key: "aqua:BurntSushi/ripgrep",
        backend: "aqua:BurntSushi/ripgrep",
        v1: "14.0.0",
        v2: "14.1.0",
    },
    Case {
        tool: "github:junegunn/fzf",
        key: "github:junegunn/fzf",
        backend: "github:junegunn/fzf",
        v1: "0.50.0",
        v2: "0.60.0",
    },
    Case {
        tool: "pipx:cowsay",
        key: "pipx:cowsay",
        backend: "pipx:cowsay",
        v1: "6.0",
        v2: "6.1",
    },
    Case {
        tool: "npm:cowsay",
        key: "npm:cowsay",
        backend: "npm:cowsay",
        v1: "1.5.0",
        v2: "1.6.0",
    },
    Case {
        tool: "cargo:hyperfine",
        key: "cargo:hyperfine",
        backend: "cargo:hyperfine",
        v1: "1.17.0",
        v2: "1.18.0",
    },
    Case {
        tool: "go:github.com/rakyll/hey",
        key: "go:github.com/rakyll/hey",
        backend: "go:github.com/rakyll/hey",
        v1: "0.1.3",
        v2: "0.1.4",
    },
    // By its registry name, as the Count's own aube is declared.
    Case {
        tool: "aube",
        key: "aube",
        backend: "packslip:github.com/aubepkg/aube",
        v1: "2.11.2",
        v2: "2.11.3",
    },
];

/// Git from the fixture; mise and the tools it runs from the developer's
/// store, as the other real tests take them; everything else is the real
/// command. A GitHub token in the test's environment goes to mise as
/// `MISE_GITHUB_TOKEN`, so CI's shared address does not run out of
/// anonymous API requests; the Count runs `mise lock` without one.
pub(super) struct Pinned {
    pub(super) git: Option<Arc<Fixture>>,
}
impl Executor for Pinned {
    fn run(
        &self,
        mut spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if let Some(git) = &self.git
            && is_git(&spec)
        {
            return git.run(spec);
        }
        if store_command(&spec.args).is_some() {
            return Box::pin(async { Ok(Vec::new()) });
        }
        spec.env
            .insert("MISE_DATA_DIR".into(), mise_store().into_os_string());
        for key in ["MISE_AUTO_INSTALL", "MISE_EXEC_AUTO_INSTALL"] {
            spec.env.insert(key.into(), "false".into());
        }
        if let Some(token) = ["GITHUB_TOKEN", "GH_TOKEN"]
            .into_iter()
            .find_map(|key| std::env::var(key).ok().filter(|token| !token.is_empty()))
        {
            spec.env
                .insert("MISE_GITHUB_TOKEN".into(), token.clone().into());
            spec.secrets.push(token);
        }
        Box::pin(async move { SystemExecutor.run(spec).await })
    }
}

/// The manifest with each of `cases` at the version `version` picks.
fn manifest(cases: &[&Case], version: impl Fn(&Case) -> &'static str) -> String {
    let mut text = String::from("[tools]\n");
    for case in cases {
        text.push_str(&format!("\"{}\" = \"{}\"\n", case.tool, version(case)));
    }
    text
}

/// A committed repository: the tools it declares, by their names in
/// `CASES`, the lockfile revision it starts at (a new lock's when `None`),
/// and the platforms it is locked for.
struct Repository {
    label: &'static str,
    tools: &'static [&'static str],
    revision: Option<u32>,
    platforms: &'static str,
}

const EVERY_BACKEND: &[&str] = &[
    "node",
    "aqua:BurntSushi/ripgrep",
    "github:junegunn/fzf",
    "pipx:cowsay",
    "npm:cowsay",
    "cargo:hyperfine",
    "go:github.com/rakyll/hey",
    "aube",
];

const REPOSITORIES: &[Repository] = &[
    Repository {
        label: "revision 1",
        tools: EVERY_BACKEND,
        revision: Some(1),
        platforms: "linux-x64",
    },
    Repository {
        label: "a new lock",
        tools: EVERY_BACKEND,
        revision: None,
        platforms: "linux-x64",
    },
    Repository {
        label: "an unsupported platform",
        tools: &["aube", "node"],
        revision: None,
        platforms: "linux-x64,macos-x64",
    },
];

impl Repository {
    fn cases(&self) -> Vec<&'static Case> {
        self.tools
            .iter()
            .map(|tool| CASES.iter().find(|case| case.tool == *tool).unwrap())
            .collect()
    }
}

/// The committed repository: the v1 manifest, and the lockfile and
/// sidecars the pinned mise writes for it, through the runner as the Count
/// runs it.
async fn committed(
    runner: &Runner,
    temp: &Path,
    repository: &Repository,
) -> BTreeMap<String, String> {
    let name = repository.label.replace(' ', "-");
    let project = temp.join(format!("committed-{name}"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("mise.toml"),
        manifest(&repository.cases(), |case| case.v1),
    )
    .unwrap();
    let revision = repository.revision;
    let start = revision.map_or_else(String::new, |n| format!("lockfile_version = {n}\n"));
    std::fs::write(project.join("mise.lock"), start).unwrap();
    let driver = temp.join(format!("committed-driver-{name}"));
    std::fs::create_dir_all(&driver).unwrap();
    runner
        .tool(
            &driver,
            Invocation {
                descriptor: &mise::DESCRIPTOR,
                tools: Vec::new(),
                bin: caches::Bin::Mise,
                cwd: None,
                env: Vec::new(),
                held: credentials::Held::default(),
                refused: None,
                public: false,
                args: vec![
                    "--cd".into(),
                    project.to_string_lossy().into_owned(),
                    "lock".into(),
                    "--platform".into(),
                    repository.platforms.into(),
                ],
            },
        )
        .await
        .unwrap();
    let mut files = BTreeMap::new();
    let mut pending = vec![project.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path.strip_prefix(&project).unwrap();
                files.insert(
                    relative.to_string_lossy().into_owned(),
                    std::fs::read_to_string(&path).unwrap(),
                );
            }
        }
    }
    files
}

/// A lockfile's tool sections by lock key: each `[[tools.<key>]]` entry
/// with the tables below it, as text, in order.
fn sections(lock: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in lock.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if let Some(header) = trimmed
            .strip_prefix("[[tools.")
            .and_then(|rest| rest.strip_suffix("]]"))
        {
            let key = header.trim_matches('"').to_owned();
            out.entry(key.clone()).or_default().push(String::new());
            current = Some(key);
        } else if trimmed.starts_with('[') && !trimmed.starts_with("[tools.") {
            current = None;
        }
        if let Some(key) = &current {
            out.get_mut(key).unwrap().last_mut().unwrap().push_str(line);
        }
    }
    out
}

/// The repository's tree once `plan` is written over `committed`: a path
/// the plan deletes stays in its contents, empty, and the write drops it.
fn written(committed: &BTreeMap<String, String>, plan: &Plan) -> BTreeMap<String, String> {
    let mut tree = committed.clone();
    for (path, text) in plan.contents() {
        tree.insert(path.clone(), text.clone());
    }
    for path in plan.deleted() {
        tree.remove(path);
    }
    tree
}

/// The sidecar directories a lock section points at.
fn sidecar_dirs(section: &str) -> Vec<String> {
    section
        .lines()
        .filter_map(|line| line.split_once("path = \"").map(|(_, rest)| rest))
        .filter_map(|rest| rest.split_once('"').map(|(path, _)| path.to_owned()))
        .collect()
}

/// The loose request of `version`'s major line.
fn line(version: &str) -> &str {
    version.split('.').next().unwrap()
}

/// `files` with every tool requested by its major line and still locked at
/// v1, as a project that has not relocked since v1 holds it.
fn loosened(files: &BTreeMap<String, String>, cases: &[&Case]) -> BTreeMap<String, String> {
    let mut files = files.clone();
    for case in cases {
        let request = line(case.v1);
        let manifest = files["mise.toml"].replace(
            &format!("\"{}\" = \"{}\"\n", case.tool, case.v1),
            &format!("\"{}\" = \"{request}\"\n", case.tool),
        );
        files.insert("mise.toml".into(), manifest);
        let old = sections(&files["mise.lock"])[case.key].concat();
        let new = old.replace(
            &format!("specifiers = [\"{}\"]", case.v1),
            &format!("specifiers = [\"{request}\"]"),
        );
        let lock = files["mise.lock"].replace(&old, &new);
        files.insert("mise.lock".into(), lock);
    }
    files
}

/// The lock-only update of one loosely requested case, on `runner`.
async fn move_lock(runner: Runner, files: BTreeMap<String, String>, case: &'static Case) -> Plan {
    let config = config();
    let mut snapshot = snapshot(&files);
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|dep| dep.name == case.tool)
        .unwrap();
    assert_eq!(dep.resolved.as_deref(), Some(case.v1), "{}", case.tool);
    let update = Update {
        new_version: Some(case.v2.into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"minor"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    plan = Draft::from(plan).update().lock_jobs(vec![job]).build();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    plan
}

/// The update of one case through the engine's lockfile path: the lock job
/// the dependency's update makes, beside the manifest edit, on `runner`.
async fn update(runner: Runner, files: BTreeMap<String, String>, case: &'static Case) -> Plan {
    let config = config();
    let mut snapshot = snapshot(&files);
    let dep = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(&patchula_manager::all_read(&files))
        .unwrap()
        .dependencies
        .into_iter()
        .find(|dep| dep.name == case.tool)
        .unwrap_or_else(|| panic!("the Count extracts no {}", case.tool));
    let update = Update {
        new_version: Some(case.v2.into()),
        new_value: Some(case.v2.into()),
        ..serde_json::from_value(serde_json::json!({"updateType":"minor"})).unwrap()
    };
    let job = job(&dep, &update, &snapshot).unwrap().unwrap();
    let before = &files["mise.toml"];
    let after = before.replace(
        &format!("\"{}\" = \"{}\"\n", case.tool, case.v1),
        &format!("\"{}\" = \"{}\"\n", case.tool, case.v2),
    );
    assert_ne!(&after, before);
    let mut plan = refresh(&config, &snapshot).unwrap().unwrap();
    plan = Draft::from(plan)
        .update()
        .lock_jobs(vec![job])
        .edit(
            "mise.toml",
            after,
            FileAction {
                path: "mise.toml".into(),
                blob_sha: blob_sha(before),
                diff: String::new(),
            },
        )
        .build();
    prepare_one(&runner, &mut plan, &mut snapshot, &config).await;
    plan
}

/// Each backend's update, from each committed lock, leaves exactly the v2
/// entry for its tool, with no v1 entry or sidecar left behind, every
/// other tool's entry byte for byte as committed, and the plan neither held
/// nor refused.
#[tokio::test(flavor = "multi_thread")]
async fn real_mise_relock_moves_one_tool_per_backend() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path().join("cache");
    let locker = Runner::new(cache.clone(), "x").with_executor(Arc::new(Pinned { git: None }));
    let mut committed_locks = Vec::new();
    for repository in REPOSITORIES {
        let files = committed(&locker, temp.path(), repository).await;
        let lock = &files["mise.lock"];
        let sections = sections(lock);
        // The committed lock records each tool once, at v1, under its
        // backend, at the revision asked for.
        if let Some(n) = repository.revision {
            assert!(
                lock.contains(&format!("lockfile_version = {n}\n")),
                "{lock}"
            );
        }
        for case in repository.cases() {
            let entries = sections
                .get(case.key)
                .unwrap_or_else(|| panic!("no {} in\n{lock}", case.key));
            assert_eq!(entries.len(), 1, "{lock}");
            assert!(
                entries[0].contains(&format!("version = \"{}\"\n", case.v1))
                    && entries[0].contains(&format!("backend = \"{}\"\n", case.backend)),
                "{lock}"
            );
        }
        committed_locks.push((files, sections));
    }
    // aube has no macOS build for Intel, which its entry records.
    assert!(
        committed_locks[2].1["aube"][0].contains("unsupported_platforms"),
        "{}",
        committed_locks[2].0["mise.lock"]
    );
    let mut runs = tokio::task::JoinSet::new();
    let mut loose_locks = Vec::new();
    for (at, (repository, (files, _))) in REPOSITORIES.iter().zip(&committed_locks).enumerate() {
        let loose = loosened(files, &repository.cases());
        let loose_runner = Runner::new(cache.clone(), "x").with_executor(Arc::new(Pinned {
            git: Some(fixture(loose.clone(), false, false)),
        }));
        for case in repository.cases() {
            let (runner, files) = (loose_runner.clone(), loose.clone());
            runs.spawn(
                async move { ((at, case.tool, true), move_lock(runner, files, case).await) },
            );
        }
        let recorded = sections(&loose["mise.lock"]);
        loose_locks.push((loose, recorded));
        let runner = Runner::new(cache.clone(), "x").with_executor(Arc::new(Pinned {
            git: Some(fixture(files.clone(), false, false)),
        }));
        for case in repository.cases() {
            let runner = runner.clone();
            let files = files.clone();
            runs.spawn(async move { ((at, case.tool, false), update(runner, files, case).await) });
        }
    }
    let mut plans = BTreeMap::new();
    while let Some(done) = runs.join_next().await {
        let (key, plan) = done.unwrap();
        plans.insert(key, plan);
    }
    let mut failures = Vec::new();
    for (at, (repository, (files, sections))) in
        REPOSITORIES.iter().zip(&committed_locks).enumerate()
    {
        for case in repository.cases() {
            let exact = &plans[&(at, case.tool, false)];
            if let Err(why) = check(case, case.v2, files, sections, exact) {
                failures.push(format!("{} ({}): {why}", case.tool, repository.label));
            }
            let (files, sections) = &loose_locks[at];
            let moved = &plans[&(at, case.tool, true)];
            if let Err(why) = check(case, line(case.v1), files, sections, moved) {
                failures.push(format!(
                    "{} ({}, loose): {why}",
                    case.tool, repository.label
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// What one case's plan must show, with `request` what the manifest then
/// asks of the tool; the first thing it lacks.
fn check(
    case: &Case,
    request: &str,
    files: &BTreeMap<String, String>,
    committed: &BTreeMap<String, Vec<String>>,
    plan: &Plan,
) -> Result<(), String> {
    if plan.action().status != BranchStatus::Planned || plan.action().reason.is_some() {
        return Err(format!("held or refused: {:?}", plan.action()));
    }
    let Some(lock) = plan.contents().get("mise.lock") else {
        return Err(format!("no mise.lock written: {:?}", plan.action()));
    };
    let fresh = sections(lock);
    let key = case.key;
    let entries = fresh.get(key).cloned().unwrap_or_default();
    if entries.len() != 1
        || !entries[0].contains(&format!("version = \"{}\"\n", case.v2))
        || !entries[0].contains(&format!("specifiers = [\"{request}\"]\n"))
        || entries[0].contains(&format!("\"{}\"", case.v1))
    {
        return Err(format!("not exactly the v2 entry for {key}:\n{lock}"));
    }
    if fresh.keys().collect::<Vec<_>>() != committed.keys().collect::<Vec<_>>() {
        return Err(format!("the lock's tools changed:\n{lock}"));
    }
    for (other, sections) in committed.iter().filter(|(other, _)| other.as_str() != key) {
        if fresh[other] != *sections {
            return Err(format!("{other}'s entry changed:\n{lock}"));
        }
    }
    let tree = written(files, plan);
    let old_dirs = sidecar_dirs(&committed[key].concat());
    for dir in &old_dirs {
        let prefix = format!("{dir}/");
        if tree.keys().any(|path| path.starts_with(&prefix)) {
            return Err(format!("the v1 sidecar {dir} is left: {:?}", tree.keys()));
        }
    }
    for dir in sidecar_dirs(&entries[0]) {
        let prefix = format!("{dir}/");
        if !tree.keys().any(|path| path.starts_with(&prefix)) {
            return Err(format!(
                "the v2 sidecar {dir} is missing: {:?}",
                tree.keys()
            ));
        }
    }
    // Only the lock, the manifest and this tool's sidecars change.
    let own = |path: &str| {
        path == "mise.lock"
            || path == "mise.toml"
            || old_dirs
                .iter()
                .chain(&sidecar_dirs(&entries[0]))
                .any(|dir| path.starts_with(&format!("{dir}/")))
    };
    if let Some(path) = plan
        .contents()
        .keys()
        .chain(plan.deleted())
        .find(|path| !own(path))
    {
        return Err(format!("the plan also changes {path}"));
    }
    Ok(())
}
