//! `apm.lock.yaml` and the files APM deploys, through `apm install`, as
//! APM asks of an update bot: `--no-frozen` for an update and `--update`
//! for maintenance, with `APM_NO_SCRIPTS=1` and never `--force`. A lock
//! records the hash of every file APM deployed, so a lock that moved
//! without them fails `apm install --frozen` and `apm audit --ci`.
//!
//! The run happens in a work tree of its own (`Tree::Own`): APM deploys
//! into harness folders, MCP configurations and Git's own files, which no
//! role names, and reads what Git tracks to decide which harnesses the
//! team shares. `apm_modules/` and `.apm-local/` never enter a commit.
//! `apm compile` runs after it only when `apm compile --check` says a
//! compiled file APM owns is out of date.
//!
//! `apm.yml` may name a package by a path on the machine, and `apm install`
//! copies what it finds there into the files it deploys. Every such path,
//! from the project's manifest and from each local package's own, must
//! name a place inside the checkout, lexically and through no link, or
//! nothing runs.
use super::*;
use worktree::Listing;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[],
    tools: &["apm"],
    install: Install::Plain,
    proof: Proof::None,
    run: Run::Direct,
    output: Output::Default,
    tree: Tree::Own {
        scratch: &["apm_modules", ".apm-local"],
    },
};

/// The manifest's leaf name, from the manager's row.
fn manifest() -> &'static str {
    roles::files(Manager::Apm).manifests[0]
}
/// The lock's leaf name, from the manager's row.
fn lock() -> &'static str {
    roles::files(Manager::Apm).locks.supported[0]
}

/// The repository path that `path`, written in the manifest of
/// `directory`, names: joined to the directory and cleaned lexically, with
/// either slash. `None` when it is absolute, a home path or a URL, or
/// climbs above the repository root.
fn resolve(directory: &str, path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if path.starts_with(['/', '~']) || path.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// A local path as two spellings of it compare: either slash, and no
/// trailing one.
fn spelled(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_owned()
}

/// The local packages the project in `directory` installs.
#[derive(Default)]
struct Locals {
    /// Each package's repository path.
    packages: BTreeSet<String>,
    /// Each path as a manifest wrote it.
    written: BTreeSet<String>,
}

/// Why a project's local packages cannot be vouched for, in the words that
/// follow the manifest's path.
fn unvouched(path: Option<&str>) -> String {
    match path {
        Some(path) => format!(
            "names {}, which is not a path inside the repository",
            path.escape_debug()
        ),
        None => "is not YAML the Count can read its local packages from".to_owned(),
    }
}

/// Every local package the project in `directory` installs: its manifest's
/// and, through each local package's own manifest, theirs. `text` reads a
/// repository file. The error is a manifest and why its packages cannot be
/// vouched for.
fn locals(
    directory: &str,
    text: impl Fn(&str) -> Option<String>,
) -> Result<Locals, (String, String)> {
    let mut locals = Locals::default();
    let mut read = BTreeSet::new();
    let mut queue = vec![directory.to_owned()];
    while let Some(package) = queue.pop() {
        if !read.insert(package.clone()) {
            continue;
        }
        let manifest = join(&package, manifest());
        let Some(text) = text(&manifest) else {
            continue;
        };
        let paths = patchula_manager::apm::local_paths(&text)
            .map_err(|_| (manifest.clone(), unvouched(None)))?;
        for path in paths {
            let Some(resolved) = resolve(&package, &path) else {
                return Err((manifest, unvouched(Some(&path))));
            };
            locals.written.insert(spelled(&path));
            locals.packages.insert(resolved.clone());
            queue.push(resolved);
        }
    }
    Ok(locals)
}

/// The repository paths of the local packages the project in `directory`
/// installs, for its work tree to hold. Refused unless each is inside the
/// checkout: named by a path that stays below the repository root and
/// passes through no link or submodule of the base commit. A manifest the
/// repository holds as a link is not read, so its packages cannot be
/// vouched for.
pub(super) fn local_packages(
    work: &Work<'_>,
    baseline: &BTreeMap<String, BaseFile>,
    listing: &Listing,
    directory: &str,
) -> Result<BTreeSet<String>, Failure> {
    let refused = |manifest: &str, why: String| {
        Failure::Refused(format!(
            "{} in {} is not regenerated: {manifest} {why}",
            lock(),
            context::describe_dir(directory)
        ))
    };
    let linked = |path: &str| {
        listing
            .get(path)
            .is_some_and(|entry| Mode::of(&entry.mode).is_none())
    };
    let unread = std::cell::RefCell::new(None);
    let locals = locals(directory, |manifest| {
        if linked(manifest) {
            unread.borrow_mut().get_or_insert(manifest.to_owned());
        }
        work.edits
            .get(manifest)
            .cloned()
            .or_else(|| Some(baseline.get(manifest)?.content.to_string()))
    })
    .map_err(|(manifest, why)| refused(&manifest, why))?;
    if let Some(manifest) = unread.into_inner() {
        return Err(refused(
            &manifest,
            "is a link, which the Count does not follow".into(),
        ));
    }
    for package in &locals.packages {
        let mut prefix = String::new();
        for part in package.split('/').filter(|p| !p.is_empty()) {
            prefix = join(&prefix, part);
            if linked(&prefix) {
                return Err(refused(
                    manifest(),
                    format!(
                        "installs the local package {package}, which is reached through \
                         {prefix}, a link or submodule"
                    ),
                ));
            }
        }
    }
    Ok(locals.packages)
}

/// The lines of a failed run's output that name a file APM would not
/// replace: one edited since APM deployed it, or one APM cannot prove it
/// deployed.
fn kept(failure: &patchula_process::Failure) -> Option<String> {
    let patchula_process::Failure::Exited { stdout, stderr, .. } = failure else {
        return None;
    };
    let lines: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .filter(|line| {
            line.contains("edited since APM deployed it")
                || line.contains("no trustworthy local deployment baseline")
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("; "))
}

impl Runner {
    async fn apm(&self, context: context::Context<'_>, args: &[&str]) -> Result<Vec<u8>, Failure> {
        self.tool(
            context.driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![("apm".into(), context.version("apm")?)],
                bin: caches::Bin::Apm,
                cwd: Some(context.cwd()),
                env: vec![
                    // APM clones each package from its own local bare cache.
                    ("GIT_ALLOW_PROTOCOL".into(), "https:file".into()),
                    // No lifecycle script of the project or a package runs.
                    ("APM_NO_SCRIPTS".into(), "1".into()),
                ],
                held: credentials::Held::default(),
                refused: None,
                public: context.public,
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            },
        )
        .await
    }

    pub(super) async fn apm_install(&self, context: context::Context<'_>) -> Result<(), Failure> {
        // The sandbox sets `CI`, where a plain install is frozen.
        let mode = if context.maintenance {
            "--update"
        } else {
            "--no-frozen"
        };
        if let Err(failure) = self.apm(context, &["install", mode]).await {
            // A file edited since APM deployed it stays until the
            // repository changes: a hold, in APM's own words.
            if let Failure::Tool { failure: run, .. } = &failure
                && let Some(kept) = kept(run)
            {
                return Err(Failure::Refused(format!(
                    "apm install in {} would not replace files it deployed: {kept}",
                    context::describe_dir(context.directory)
                )));
            }
            return Err(failure);
        }
        self.apm_recorded(&context)?;
        // The compiled root files are APM's too, and committed with the
        // rest: recompile only what the check says is out of date.
        if let Err(failure) = self.apm(context, &["compile", "--check"]).await {
            let stale = matches!(
                &failure,
                Failure::Tool {
                    failure: patchula_process::Failure::Exited { status, .. },
                    ..
                } if status == "exit status: 1"
            );
            if !stale {
                return Err(failure);
            }
            self.apm(context, &["compile"]).await?;
        }
        context.ensure_lock_changed(lock(), context::Trigger::ManifestEdit)
    }

    /// Discard a run whose lock records a local package the check before
    /// it did not vouch for. APM has read that package by then:
    /// `local_packages` is what keeps it from reading, and this keeps any
    /// read the Count's reading of the manifests missed out of a commit.
    fn apm_recorded(&self, context: &context::Context<'_>) -> Result<(), Failure> {
        let directory = context.directory;
        let refused = |why: String| {
            Failure::Refused(format!(
                "{} in {} is not published: {why}",
                lock(),
                context::describe_dir(directory)
            ))
        };
        let Ok(text) = std::fs::read_to_string(context.cwd().join(lock())) else {
            return Ok(());
        };
        let recorded = patchula_manager::apm::locked_local_paths(&text)
            .map_err(|e| refused(format!("the Count could not read it ({e})")))?;
        let locals = locals(directory, |manifest| {
            std::fs::read_to_string(context.root.join(manifest)).ok()
        })
        .map_err(|(manifest, why)| refused(format!("{manifest} {why}")))?;
        // A path is recorded as a manifest wrote it, or anchored to the
        // project's directory.
        match recorded.iter().find(|path| {
            !locals.written.contains(&spelled(path))
                && !resolve(directory, path)
                    .is_some_and(|package| locals.packages.contains(&package))
        }) {
            None => Ok(()),
            Some(path) => Err(refused(format!(
                "it records the local package {}, which no manifest the Count read names",
                path.escape_debug()
            ))),
        }
    }
}
