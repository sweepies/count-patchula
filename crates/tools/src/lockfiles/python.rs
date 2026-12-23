//! Python lockfiles: `uv lock` for `uv.lock` and the `uv export` that wrote
//! a `pylock.toml`, neither of which may build a package. `poetry.lock` is
//! refused.
//!
//! A tool reads a package's metadata by building it whenever the metadata
//! is not static, which runs the package's build backend: code the
//! repository or the package chose. uv runs with `--no-build`, which stops
//! every build except the workspace's own packages, so a workspace package
//! whose metadata is not static is refused before uv starts. Poetry has no
//! such setting for locking, and loads plugins, so it never runs: an update
//! that needs `poetry.lock` moved is skipped with that reason instead.
use super::*;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[Manager::Pyproject],
    tools: &["python", "uv"],
    install: Install::Plain,
    proof: Proof::DeclaredAndResolved,
    run: Run::Direct,
    output: Output::Default,
};

/// Why the `poetry.lock` in `directory` is not regenerated.
fn refused(directory: &str) -> Failure {
    Failure::Refused(format!(
        "poetry.lock in {} is not regenerated: Poetry can build packages and load plugins while it locks, and the Count never runs repository or package code; uv locks without building, so a uv.lock is kept up to date",
        context::describe_dir(directory)
    ))
}

/// The `uv export` options a `pylock.toml` header may record that the run
/// repeats: they choose what the export includes, never where packages come
/// from or what runs. `--frozen` and `--locked` are left out: the run's
/// export reads the `uv.lock` it just regenerated.
const UV_EXPORT_FLAGS: &[&str] = &[
    "--all-extras",
    "--no-dev",
    "--dev",
    "--only-dev",
    "--all-groups",
    "--no-default-groups",
    "--no-hashes",
    "--no-emit-project",
    "--no-emit-workspace",
    "--all-packages",
    "--no-annotate",
    "--no-editable",
    "--no-build",
];
/// `uv export` options with a value, a plain name.
const UV_EXPORT_OPTIONS: &[&str] = &[
    "--extra",
    "--no-extra",
    "--group",
    "--no-group",
    "--only-group",
    "--package",
    "--prune",
    "--no-emit-package",
];

/// The interpreter uv resolves against: the nearest `.python-version`,
/// otherwise the repository mise pin or the runner default.
fn python(
    baseline: &BTreeMap<String, BaseFile>,
    directory: &str,
    versions: &BTreeMap<String, String>,
) -> Result<String, String> {
    let pinned = upward(baseline, directory, &[".python-version"])
        .last()
        .copied()
        .and_then(|path| {
            baseline[path]
                .content
                .split_whitespace()
                .next()
                .map(str::to_owned)
        })
        .filter(|v| context::numeric(v, None));
    pinned
        .or_else(|| versions.get("python").cloned())
        .ok_or_else(|| "missing python version".into())
}

/// The `uv.lock` files at `directory` and above it in the tree at `root`,
/// where a uv run may create one.
fn python_lock_paths(root: &Path, directory: &str) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    let mut dir = Some(directory);
    while let Some(current) = dir {
        let path = root.join(join(current, "uv.lock"));
        if path.is_file() {
            paths.insert(path);
        }
        dir = (!current.is_empty()).then(|| contract::directory(current));
    }
    paths
}

/// The refusal for `leaf` in `directory`, saying why.
fn refusal(leaf: &str, directory: &str, why: &str) -> Failure {
    Failure::Refused(format!(
        "{leaf} in {} is not regenerated: {why}, and the Count never runs repository or package code",
        context::describe_dir(directory)
    ))
}

/// Refuse `uv lock` in `directory` when uv would build one of its
/// workspace's own packages, which `--no-build` does not stop.
///
/// uv builds a workspace package to read metadata its `pyproject.toml`
/// declares `dynamic`, even a dynamic version alone. The packages checked
/// are every `pyproject.toml` at `directory` or below any ancestor that
/// declares a uv workspace (the workspace's members are below its root),
/// which covers every member however the workspace lists them. A member
/// glob that leaves the workspace root cannot be bounded and is refused
/// too; a file that does not parse fails the run before uv reads it.
pub(super) fn uv_builds(
    root: &Path,
    baseline: &BTreeMap<String, BaseFile>,
    directory: &str,
) -> Result<(), Failure> {
    let refused = |why: String| Err(refusal("uv.lock", directory, &why));
    let unparsed = |path: &str| Err(format!("uv.lock: {path} does not parse").into());
    let read = |path: &str| {
        std::fs::read_to_string(root.join(path))
            .ok()
            .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
    };
    let workspace = |document: &toml_edit::DocumentMut| {
        document
            .get("tool")
            .and_then(|tool| tool.get("uv"))
            .and_then(|uv| uv.get("workspace"))
            .cloned()
    };
    let mut roots = Vec::new();
    for path in upward(baseline, directory, &["pyproject.toml"]) {
        let Some(document) = read(path) else {
            return unparsed(path);
        };
        if let Some(workspace) = workspace(&document) {
            for key in ["members", "exclude"] {
                let globs = workspace.get(key).and_then(toml_edit::Item::as_array);
                for glob in globs.into_iter().flatten() {
                    let bounded = glob.as_str().is_some_and(|glob| {
                        !glob.starts_with('/')
                            && !glob.contains('\\')
                            && glob.split('/').all(|part| part != "..")
                    });
                    if !bounded {
                        return refused(format!(
                            "{path} lists a workspace {key} entry outside the workspace"
                        ));
                    }
                }
            }
            roots.push(contract::directory(path).to_owned());
        }
    }
    let candidates = baseline.keys().filter(|path| {
        path.rsplit('/').next() == Some("pyproject.toml") && {
            let dir = contract::directory(path);
            dir == directory || roots.iter().any(|root| within(dir, root))
        }
    });
    for path in candidates {
        let Some(document) = read(path) else {
            return unparsed(path);
        };
        let dynamic = document
            .get("project")
            .and_then(|project| project.get("dynamic"));
        let fields = match dynamic.map(toml_edit::Item::as_array) {
            None => continue,
            Some(Some(fields)) if fields.is_empty() => continue,
            Some(Some(fields)) => fields
                .iter()
                // Field names as PEP 621 spells them; anything else is not
                // repeated into the reason.
                .map(|field| {
                    field
                        .as_str()
                        .filter(|name| {
                            name.len() <= 32
                                && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                        })
                        .unwrap_or("?")
                })
                .collect::<Vec<_>>()
                .join(", "),
            Some(None) => "?".to_owned(),
        };
        return refused(format!(
            "{path} declares dynamic metadata ({fields}), which uv reads by building the package"
        ));
    }
    Ok(())
}

/// Why uv stopped, when its failure says it would have had to build a
/// package that `--no-build` keeps it from building.
fn uv_refused(failure: &patchula_process::Failure) -> Option<&'static str> {
    let patchula_process::Failure::Exited { stdout, stderr, .. } = failure else {
        return None;
    };
    let needs_build = [stdout, stderr].iter().any(|text| {
        [
            "Building source distributions",
            "building from source is disabled",
            "has no usable wheels",
        ]
        .iter()
        .any(|needle| text.contains(needle))
    });
    needs_build.then_some("uv would have to build a package to read its metadata")
}

/// The selection options of the `uv export` command a `pylock.toml`'s
/// header records, to run again: `Err` with why it cannot be when the lock
/// was not written by uv, records no command, or records one with anything
/// but `--format pylock.toml`, `-o pylock.toml` and the options in
/// `UV_EXPORT_FLAGS` and `UV_EXPORT_OPTIONS`.
pub(super) fn uv_export(text: &str) -> Result<Vec<String>, String> {
    let created_by = text
        .parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|doc| doc.get("created-by")?.as_str().map(str::to_owned));
    match created_by.as_deref() {
        Some("uv") => {}
        Some("pip") => {
            return Err("pip wrote it, and pip records neither the requirements nor the options it locked, and builds a project directory to lock it".into());
        }
        _ => return Err("it does not say it was written by uv".into()),
    }
    let mut lines = text.lines();
    let command = lines
        .by_ref()
        .take_while(|line| line.starts_with('#'))
        .skip_while(|line| !line.contains("autogenerated by uv via the following command"))
        .nth(1)
        .and_then(|line| line.strip_prefix('#'))
        .map(str::trim)
        .ok_or("its header records no `uv export` command to run again")?;
    let mut words = command.split_whitespace();
    if (words.next(), words.next()) != (Some("uv"), Some("export")) {
        return Err("its header records a command other than `uv export`".into());
    }
    let unrepeatable =
        || Err("its header records `uv export` options the Count does not repeat".to_owned());
    let plain = |value: &str| {
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    let (mut format, mut output) = (false, false);
    let mut args = Vec::new();
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (word, None),
        };
        let mut value = || inline.or_else(|| words.next());
        match flag {
            "--format" if value() == Some("pylock.toml") => format = true,
            "-o" | "--output-file" if value() == Some("pylock.toml") => output = true,
            "--frozen" | "--locked" => {}
            flag if UV_EXPORT_FLAGS.contains(&flag) && inline.is_none() => {
                args.push(flag.to_owned())
            }
            flag if UV_EXPORT_OPTIONS.contains(&flag) => match value() {
                Some(value) if plain(value) => args.extend([flag.to_owned(), value.to_owned()]),
                _ => return unrepeatable(),
            },
            _ => return unrepeatable(),
        }
    }
    if !(format && output) {
        return unrepeatable();
    }
    Ok(args)
}

/// Whether a `pyproject.toml` or `uv.toml` uv reads for `directory` sets a
/// publish-date cutoff of its own.
fn own_cutoff(baseline: &BTreeMap<String, BaseFile>, directory: &str) -> bool {
    upward(baseline, directory, &["pyproject.toml", "uv.toml"])
        .into_iter()
        .any(|path| {
            let Ok(document) = toml_edit::Document::parse(baseline[path].content.as_ref()) else {
                return false;
            };
            let uv = if path.ends_with("uv.toml") {
                Some(document.as_item())
            } else {
                document.get("tool").and_then(|tool| tool.get("uv"))
            };
            uv.is_some_and(|uv| uv.get("exclude-newer").is_some())
        })
}

/// `uv.lock` without the publish-date cutoff the run gave uv, which the
/// repository's own uv would take for a changed setting.
pub(super) fn without_cutoff(text: &str) -> Result<String, String> {
    if !text.contains("exclude-newer") {
        return Ok(text.to_owned());
    }
    let mut lock = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("uv.lock: {e}"))?;
    if let Some(options) = lock.get_mut("options").and_then(|o| o.as_table_mut()) {
        options.remove("exclude-newer");
        if options.is_empty() {
            lock.remove("options");
        }
    }
    Ok(lock.to_string())
}

impl Runner {
    pub(super) async fn python_locks(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
    ) -> Result<(), Failure> {
        let cwd = context.cwd();
        if cwd.join("poetry.lock").is_file() {
            return Err(refused(context.directory));
        }
        let python = python(context.baseline, context.directory, context.versions)?;
        // uv reads basic credentials by host from `~/.netrc`, gone when the
        // locks are done.
        let (netrc, hosts, netrc_entries) = self.netrc();
        let _netrc = context.write_netrc(&netrc, &hosts)?;
        // uv records a cutoff it was given in `uv.lock`, so it is taken out
        // again. The variable would override the repository's own cutoff.
        let cutoff = context
            .refresh(jobs)
            .and_then(context::Wait::cutoff)
            .filter(|_| !own_cutoff(context.baseline, context.directory));
        let exclude_newer = || {
            cutoff
                .iter()
                .map(|cutoff| ("UV_EXCLUDE_NEWER".to_owned(), cutoff.clone()))
        };
        let targeted = jobs.iter().any(|j| j.package().is_some());
        for leaf in ["uv.lock", "pylock.toml"] {
            let creates = context.creates && leaf == "uv.lock";
            if !cwd.join(leaf).is_file() && !creates {
                continue;
            }
            let invocation = if leaf == "uv.lock" {
                uv_builds(context.root, context.baseline, context.directory)?;
                let mut args = vec![
                    "lock".to_string(),
                    "--directory".into(),
                    cwd.to_string_lossy().into_owned(),
                    // Every other package comes as a wheel or not at all.
                    "--no-build".into(),
                ];
                if context.maintenance {
                    args.push("--upgrade".into());
                }
                // A declaration left as it is gets the exact version, so the
                // lock cannot move past it.
                for (job, package) in jobs.iter().filter_map(|j| Some((j, j.package()?))) {
                    args.extend([
                        "--upgrade-package".into(),
                        match (job.exact_version, job.target()) {
                            (true, Some(target)) => format!("{package}=={target}"),
                            _ => package.into(),
                        },
                    ]);
                }
                Invocation {
                    descriptor: &DESCRIPTOR,
                    tools: vec![
                        ("uv".into(), context.version("uv")?),
                        ("python".into(), python.clone()),
                    ],
                    bin: caches::Bin::Uv,
                    cwd: None,
                    env: vec![
                        // Resolve with the mise interpreter; never
                        // download another, and never one a
                        // `.python-version` names by path.
                        ("UV_PYTHON_DOWNLOADS".into(), "never".into()),
                        ("UV_PYTHON".into(), python.clone()),
                        ("UV_NO_BUILD".into(), "1".into()),
                        ("UV_NO_PROGRESS".into(), "1".into()),
                    ]
                    .into_iter()
                    .chain(exclude_newer())
                    .collect(),
                    held: credentials::Held::of(netrc_entries.iter().copied()),
                    refused: Some(uv_refused),
                    public: context.public,
                    args,
                }
            } else {
                let text = std::fs::read_to_string(cwd.join(leaf)).map_err(|e| e.to_string())?;
                let selection =
                    uv_export(&text).map_err(|why| refusal(leaf, context.directory, &why))?;
                uv_builds(context.root, context.baseline, context.directory)?;
                let mut args = vec![
                    "export".to_string(),
                    "--directory".into(),
                    cwd.to_string_lossy().into_owned(),
                    "--format".into(),
                    "pylock.toml".into(),
                    "--output-file".into(),
                    cwd.join(leaf).to_string_lossy().into_owned(),
                    "--no-build".into(),
                ];
                args.extend(selection.into_iter().filter(|arg| arg != "--no-build"));
                if context.maintenance {
                    args.push("--upgrade".into());
                }
                for (job, package) in jobs.iter().filter_map(|j| Some((j, j.package()?))) {
                    args.extend([
                        "--upgrade-package".into(),
                        match (job.exact_version, job.target()) {
                            (true, Some(target)) => format!("{package}=={target}"),
                            _ => package.into(),
                        },
                    ]);
                }
                Invocation {
                    descriptor: &DESCRIPTOR,
                    tools: vec![
                        ("uv".into(), context.version("uv")?),
                        ("python".into(), python.clone()),
                    ],
                    bin: caches::Bin::Uv,
                    cwd: None,
                    env: vec![
                        ("UV_PYTHON_DOWNLOADS".into(), "never".into()),
                        ("UV_PYTHON".into(), python.clone()),
                        ("UV_NO_BUILD".into(), "1".into()),
                        ("UV_NO_PROGRESS".into(), "1".into()),
                    ]
                    .into_iter()
                    .chain(exclude_newer())
                    .collect(),
                    held: credentials::Held::of(netrc_entries.iter().copied()),
                    refused: Some(uv_refused),
                    public: context.public,
                    args,
                }
            };
            // The run's refusal, in the Count's own words, names the lock.
            let refuse = |failure: Failure| match failure {
                Failure::Refused(why) => refusal(leaf, context.directory, &why),
                failure => failure,
            };
            let locks_before = python_lock_paths(context.root, context.directory);
            self.tool(context.driver, invocation)
                .await
                .map_err(refuse)?;
            if !cwd.join(leaf).is_file() {
                return Err(format!("tool did not produce {leaf}").into());
            }
            if cutoff.is_some() {
                for path in python_lock_paths(context.root, context.directory) {
                    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    std::fs::write(&path, without_cutoff(&text)?).map_err(|e| e.to_string())?;
                }
            }
            // Only the lock moves: a `uv export` with no committed `uv.lock`
            // locks one first, which the repository never had.
            for path in python_lock_paths(context.root, context.directory) {
                if !locks_before.contains(&path) && path != cwd.join(leaf) {
                    std::fs::remove_file(&path).map_err(|e| e.to_string())?;
                }
            }
            // A targeted upgrade must move the lock just like a manifest edit.
            context.ensure_lock_moved(leaf, "pyproject.toml", targeted)?;
        }
        Ok(())
    }
}
