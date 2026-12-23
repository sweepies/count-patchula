//! Node lockfile engines: aube for pnpm, npm and Yarn Classic locks, Yarn for
//! Berry `yarn.lock`, Bun for `bun.lock`.
use super::*;

mod sources;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[Manager::Npm, Manager::Bun],
    tools: &["node", "bun", "aube", "yarn"],
    install: Install::Plain,
    proof: Proof::DeclaredAndResolved,
    run: Run::Direct,
    output: Output::Default,
};

/// Workspace files whose `catalog`/`catalogs` feed `catalog:` specifiers.
pub(super) const CATALOGS: [&str; 2] = ["pnpm-workspace.yaml", ".yarnrc.yml"];

/// The tool that owns a Node lockfile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Engine {
    /// aube reads and writes `aube-lock.yaml`, pnpm, npm and Yarn Classic
    /// lockfiles in place.
    Aube,
    /// Bun keeps `bun.lock` in Bun's own format.
    Bun,
    /// Native npm keeps `package-lock.json` in npm's own format.
    Npm,
    /// Yarn Berry keeps its `yarn.lock` in Berry's own format.
    Yarn,
}

impl Engine {
    /// aube, pnpm and Yarn locks have a single owner; npm locks follow the
    /// repository setting. A Classic `yarn.lock` goes to aube, any other to Yarn.
    fn for_lock(cwd: &Path, leaf: &str, config: &Config) -> Engine {
        match leaf {
            "bun.lock" => Engine::Bun,
            "aube-lock.yaml" | "pnpm-lock.yaml" => Engine::Aube,
            "yarn.lock" => match std::fs::read_to_string(cwd.join(leaf))
                .ok()
                .as_deref()
                .and_then(family)
            {
                Some(Family::Classic) => Engine::Aube,
                _ => Engine::Yarn,
            },
            _ => match config.lockfiles.npm_engine {
                NpmEngine::Aube => Engine::Aube,
                NpmEngine::Npm => Engine::Npm,
            },
        }
    }
}

/// Yarn's release families: Classic 1 and Berry 2 or newer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Family {
    Classic,
    Berry,
}

pub(super) fn family(lock: &str) -> Option<Family> {
    if lock.contains("__metadata:") {
        return Some(Family::Berry);
    }
    if lock.contains("# yarn lockfile v1") {
        return Some(Family::Classic);
    }
    None
}

fn major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

/// Accept only exact release versions; ranges and dist-tags are not versions.
fn exact(version: &str) -> Option<&str> {
    let core = version.split('+').next().unwrap_or(version);
    if core.is_empty()
        || !core.starts_with(|c: char| c.is_ascii_digit())
        || !core
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return None;
    }
    Some(core)
}

/// The dependency declarations a lockfile records. Manifest edits outside this
/// projection, such as a description or a script, cannot affect a lockfile.
/// JSON values compare without regard to key order.
pub(super) fn dependencies(text: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let mut projection = serde_json::Map::new();
    for field in [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
        "peerDependenciesMeta",
        "bundleDependencies",
        "bundledDependencies",
        "overrides",
        "resolutions",
        "workspaces",
    ] {
        if let Some(value) = object.get(field) {
            projection.insert(field.to_string(), value.clone());
        }
    }
    // pnpm and aube keep their overrides in a namespaced object.
    for namespace in ["pnpm", "aube"] {
        if let Some(inner) = object.get(namespace).and_then(|v| v.as_object()) {
            for field in ["overrides", "packageExtensions"] {
                if let Some(value) = inner.get(field) {
                    projection.insert(format!("{namespace}.{field}"), value.clone());
                }
            }
        }
    }
    Some(serde_json::Value::Object(projection))
}

impl Runner {
    /// Regenerate every Node lockfile committed in one directory, moving
    /// the lockfile-only packages `jobs` target.
    pub(super) async fn node(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
    ) -> Result<(), Failure> {
        // Operator registry credentials the entries allow tools to use, in
        // the run's own user configuration, gone when the tools finish.
        let _credentials = registry_credentials(context.driver, &self.registries)?;
        // Tools read registries from the repository's `.npmrc`, and Bun from
        // its `bunfig.toml` too, so a private scope never resolves to the
        // public package of its name. They get only those registries, never
        // tokens or settings that change how they run, and the committed
        // files come back afterwards.
        let mut settings = context::Replaced::default();
        for (path, blob) in context.baseline {
            let sanitized = match path.rsplit('/').next() {
                Some(".npmrc") => npmrc(&blob.content),
                Some("bunfig.toml") => bunfig(path, &blob.content)?,
                _ => continue,
            };
            settings.replace(
                &context.root.join(path),
                blob.content.to_string(),
                &sanitized,
            )?;
        }
        let result = self.node_locks(context, jobs).await;
        settings.restore()?;
        result
    }
    async fn node_locks(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
    ) -> Result<(), Failure> {
        let context::Context {
            driver,
            root,
            baseline,
            directory,
            config,
            versions,
            public,
            ..
        } = context;
        let refresh = context.refresh(jobs);
        let cwd = root.join(directory);
        for leaf in ["package-lock.json", "npm-shrinkwrap.json"] {
            if cwd.join(leaf).is_file() && legacy_npm_lock(&cwd, leaf)? {
                return Err(Failure::Refused(format!(
                    "{leaf} in {} is npm lockfile format v1, the legacy npm 6 format the Count does not regenerate; upgrade it to lockfileVersion 2 or 3 with `npm install --package-lock-only`",
                    context::describe_dir(directory)
                )));
            }
        }
        let leaves: Vec<&str> = node_locks()
            .into_iter()
            .filter(|leaf| cwd.join(leaf).is_file())
            .collect();
        // No Node tool moves a direct dependency to a version it is told
        // and keeps its range, so the declaration is pinned for one run of
        // each lock's engine and restored for the runs below.
        let mut pinned = pin::apply(&context, DESCRIPTOR.steers, jobs)?;
        let undeclared = pinned.undeclared(jobs);
        if !pinned.is_empty() {
            for leaf in &leaves {
                let engine = Engine::for_lock(&cwd, leaf, config);
                refuse_code_sources(engine, root, baseline, directory, leaf)?;
                self.engine(engine, &context, leaf, None).await?;
                if engine == Engine::Yarn {
                    let path = cwd.join(leaf);
                    let lock = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    std::fs::write(&path, berry_repoint(&lock, &pinned.declarations))
                        .map_err(|e| e.to_string())?;
                }
            }
            pinned.restore()?;
        }
        for leaf in leaves {
            let mut engine = Engine::for_lock(&cwd, leaf, config);
            // The planner targets only `package-lock.json` entries among the
            // packages no manifest declares, so a sibling lock in the
            // directory regenerates as it would without them.
            // npm moves the entry, whatever engine keeps the lock otherwise:
            // aube keeps an entry its dependents' ranges exclude, npm
            // re-resolves it.
            let moves: &[&Job] = if leaf == "package-lock.json" {
                &undeclared
            } else {
                &[]
            };
            if !moves.is_empty() {
                engine = Engine::Npm;
            }
            refuse_code_sources(engine, root, baseline, directory, leaf)?;
            if moves.is_empty() {
                self.engine(engine, &context, leaf, refresh).await?;
            } else {
                let read = || std::fs::read_to_string(cwd.join(leaf)).unwrap_or_default();
                let before = read();
                self.npm_moves(driver, &cwd, versions, public, moves)
                    .await?;
                // With the manifest as planned, npm keeps each moved entry
                // only where every dependent's range allows it.
                self.engine(engine, &context, leaf, refresh).await?;
                moved_exactly(&before, &read(), moves)?;
            }
            if !cwd.join(leaf).is_file() {
                return Err(format!("tool did not produce {leaf}").into());
            }
            // A registry package can bring in a source the files above did
            // not name; a lock that records one is thrown away. One the
            // Count cannot read is left to the checks that follow.
            if let sources::Lock::Refused(reason) = lock_sources(
                engine,
                &format!("the regenerated {}", context::join(directory, leaf)),
                &std::fs::read_to_string(cwd.join(leaf)).unwrap_or_default(),
            ) {
                return Err(Failure::Refused(reason));
            }
            // aube writes its own lockfile when it is not told which one to keep.
            if engine == Engine::Aube
                && leaf != "aube-lock.yaml"
                && cwd.join("aube-lock.yaml").exists()
                && !baseline.contains_key(&context::join(directory, "aube-lock.yaml"))
            {
                return Err("aube wrote aube-lock.yaml instead of the existing lockfile".into());
            }
            if !moves.is_empty() {
                context.ensure_lock_changed(leaf, context::Trigger::TargetedUpgrade)?;
            }
            if self.lock_unchanged(&context, leaf) {
                return Err(context::unchanged(
                    leaf,
                    context.directory,
                    context::Trigger::ManifestEdit,
                ));
            }
        }
        Ok(())
    }
    /// Regenerate the lock `leaf` with the engine that keeps it.
    async fn engine(
        &self,
        engine: Engine,
        context: &context::Context<'_>,
        leaf: &str,
        refresh: Option<context::Wait>,
    ) -> Result<(), Failure> {
        let context::Context {
            driver,
            root,
            versions,
            public,
            ..
        } = *context;
        let cwd = context.cwd();
        match engine {
            Engine::Bun => self.bun(driver, &cwd, versions, refresh, public).await,
            Engine::Npm => self.npm(driver, &cwd, versions, refresh, public).await,
            Engine::Aube => {
                self.aube(driver, &cwd, leaf, versions, refresh, public)
                    .await
            }
            Engine::Yarn => {
                self.yarn(driver, root, &cwd, versions, refresh, public)
                    .await
            }
        }
    }
    /// A manifest edit that changes recorded dependencies must change the lock.
    fn lock_unchanged(&self, context: &context::Context<'_>, leaf: &str) -> bool {
        if context.maintenance {
            return false;
        }
        let manifest = context::join(context.directory, "package.json");
        let before = context.baseline.get(&manifest).map(|b| b.content.as_ref());
        let after = std::fs::read_to_string(context.root.join(&manifest)).ok();
        let changed = match (before, after) {
            (Some(before), Some(after)) => dependencies(before) != dependencies(&after),
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        } || CATALOGS.iter().any(|leaf| context.file_changed(leaf));
        changed && !context.file_changed(leaf)
    }
    /// Run an npm-family tool, which holds every tools entry's credentials.
    async fn node_tool(&self, driver: &Path, mut call: Invocation) -> Result<Vec<u8>, Failure> {
        call.held = credentials::Held::of(self.registries.iter());
        self.tool(driver, call).await
    }
    async fn bun(
        &self,
        driver: &Path,
        cwd: &Path,
        versions: &BTreeMap<String, String>,
        refresh: Option<context::Wait>,
        public: bool,
    ) -> Result<(), Failure> {
        let version = context::version(versions, "bun")?;
        if bun_too_old(&version) {
            return Err(format!(
                "bun.lock requires Bun >=1.2; repository pins {version}; update its mise.toml first"
            )
            .into());
        }
        let mut args = vec![
            "install".into(),
            "--cwd".into(),
            cwd.to_string_lossy().into_owned(),
            "--lockfile-only".into(),
            "--ignore-scripts".into(),
        ];
        // Bun before 1.3 ignores the flag.
        if let Some(hours) = refresh.and_then(context::Wait::hours) {
            args.push(format!("--minimum-release-age={}", u64::from(hours) * 3600));
        }
        if refresh.is_some() {
            std::fs::remove_file(cwd.join("bun.lock")).map_err(|e| e.to_string())?;
        }
        self.node_tool(
            driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![("bun".into(), version)],
                bin: caches::Bin::Bun,
                cwd: None,
                env: Vec::new(),
                held: credentials::Held::default(),
                refused: None,
                public,
                args,
            },
        )
        .await
        .map(drop)
    }
    async fn npm(
        &self,
        driver: &Path,
        cwd: &Path,
        versions: &BTreeMap<String, String>,
        refresh: Option<context::Wait>,
        public: bool,
    ) -> Result<(), Failure> {
        let args = vec![
            if refresh.is_some() {
                "update"
            } else {
                "install"
            }
            .to_string(),
            "--prefix".into(),
            cwd.to_string_lossy().into_owned(),
            "--package-lock-only".into(),
            "--ignore-scripts".into(),
            "--no-audit".into(),
            "--no-fund".into(),
        ];
        let mut env = Vec::new();
        if let Some(cutoff) = refresh.and_then(context::Wait::cutoff) {
            env.push(("NPM_CONFIG_BEFORE".into(), cutoff));
        }
        let guard = driver.join("npm-prepare-guard.cjs");
        std::fs::write(&guard, NPM_PREPARE_GUARD).map_err(|e| e.to_string())?;
        env.extend([
            ("GIT_ALLOW_PROTOCOL".into(), NO_GIT_TRANSPORT.into()),
            (
                "NODE_OPTIONS".into(),
                format!("--require={}", guard.to_string_lossy()),
            ),
        ]);
        // npm rewrites a `yarn.lock` beside its lock in Yarn Classic's
        // format. The directory's own Yarn run keeps that file, from the
        // text it had before npm ran.
        let mut yarn = context::Replaced::default();
        let yarn_lock = cwd.join("yarn.lock");
        if let Ok(committed) = std::fs::read_to_string(&yarn_lock) {
            yarn.hide(&yarn_lock, committed)?;
        }
        let result = self
            .node_tool(
                driver,
                Invocation {
                    descriptor: &DESCRIPTOR,
                    tools: vec![("node".into(), context::version(versions, "node")?)],
                    bin: caches::Bin::Npm,
                    cwd: None,
                    env,
                    held: credentials::Held::default(),
                    refused: None,
                    public,
                    args,
                },
            )
            .await;
        yarn.restore()?;
        result.map(drop)
    }
    /// The first of two npm runs that move each lockfile-only package
    /// `moves` names to its exact target: the root manifest overrides
    /// `<package>@<current>` with the target for one run, then is put back.
    /// The run that follows, with the manifest as planned, keeps a moved
    /// entry only where every dependent's range allows it. A package whose
    /// copies already left `current` needs nothing.
    async fn npm_moves(
        &self,
        driver: &Path,
        cwd: &Path,
        versions: &BTreeMap<String, String>,
        public: bool,
        moves: &[&Job],
    ) -> Result<(), Failure> {
        if moves.is_empty() {
            return Ok(());
        }
        let lock =
            std::fs::read_to_string(cwd.join("package-lock.json")).map_err(|e| e.to_string())?;
        let manifest_path = cwd.join("package.json");
        let planned = std::fs::read_to_string(&manifest_path).map_err(|e| e.to_string())?;
        let mut manifest: serde_json::Value =
            serde_json::from_str(&planned).map_err(|e| format!("package.json: {e}"))?;
        let Some(object) = manifest.as_object_mut() else {
            return Err("package.json is not an object".into());
        };
        let mut overrides = serde_json::Map::new();
        for job in moves {
            let (package, current, target) = move_of(job)?;
            // The repository's own override of the package is its choice.
            if object
                .get("overrides")
                .is_some_and(|existing| overrides_name(existing, package))
            {
                return Err(Failure::Refused(format!(
                    "package.json overrides {package}, so the Count leaves it where the repository put it"
                )));
            }
            if npm_locked_versions(&lock, package).contains(current) {
                overrides.insert(format!("{package}@{current}"), target.into());
            }
        }
        if overrides.is_empty() {
            return Ok(());
        }
        let entry = object
            .entry("overrides")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let Some(existing) = entry.as_object_mut() else {
            return Err("package.json: overrides is not an object".into());
        };
        existing.extend(overrides);
        let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        let mut replaced = context::Replaced::default();
        replaced.replace(&manifest_path, planned, &text)?;
        let result = self.npm(driver, cwd, versions, None, public).await;
        replaced.restore()?;
        result
    }
    async fn aube(
        &self,
        driver: &Path,
        cwd: &Path,
        leaf: &str,
        versions: &BTreeMap<String, String>,
        refresh: Option<context::Wait>,
        public: bool,
    ) -> Result<(), Failure> {
        // aube picks the lockfile it writes from the files it finds. Name the
        // committed lockfile explicitly so a second lockfile cannot redirect it.
        // It may hold registry credentials, which no later tool reads.
        let config = driver.join(format!("aube-{}.npmrc", hash(leaf.as_bytes())));
        let mut written = context::Private::default();
        // aube counts the wait in minutes and has one of its own, 24 hours.
        let wait = refresh.map_or_else(String::new, |context::Wait(hours)| {
            format!("minimum-release-age={}\n", u64::from(hours) * 60)
        });
        written.write(
            &config,
            &format!(
                "default-lockfile={leaf}\n{wait}{}",
                npm_auth(&self.registries)
            ),
        )?;
        let mut args = vec!["-C".into(), cwd.to_string_lossy().into_owned()];
        if refresh.is_some() {
            args.extend([
                "update".into(),
                "--lockfile-only".into(),
                "--no-save".into(),
                "--ignore-scripts".into(),
            ]);
        } else {
            // In CI, which every run is, aube resolves the whole graph again
            // when a manifest drifts from its lock, moving packages the
            // update does not name. The flag has it resolve only what
            // drifted, as it does elsewhere.
            args.extend([
                "install".into(),
                "--lockfile-only".into(),
                "--ignore-scripts".into(),
                "--fix-lockfile".into(),
            ]);
        }
        self.node_tool(
            driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![("aube".into(), context::version(versions, "aube")?)],
                bin: caches::Bin::Aube,
                cwd: None,
                env: vec![(
                    "NPM_CONFIG_USERCONFIG".into(),
                    config.to_string_lossy().into_owned(),
                )],
                held: credentials::Held::default(),
                refused: None,
                public,
                args,
            },
        )
        .await
        .map(drop)
    }
    pub(super) async fn yarn(
        &self,
        driver: &Path,
        root: &Path,
        cwd: &Path,
        versions: &BTreeMap<String, String>,
        refresh: Option<context::Wait>,
        public: bool,
    ) -> Result<(), Failure> {
        let manifest = std::fs::read_to_string(cwd.join("package.json")).ok();
        let lock = std::fs::read_to_string(cwd.join("yarn.lock")).unwrap_or_default();
        if family(&lock) != Some(Family::Berry) {
            return Err("cannot determine the Yarn lockfile format".into());
        }
        let yarn = yarn_version(manifest.as_deref(), versions, default_version("yarn")?)?;
        // An install keeps every locked version. `up --recursive`, new in
        // Yarn 3, resolves each package again within the ranges that ask
        // for it and leaves the manifests alone. Yarn 2 has no such command.
        let mut args: Vec<String> = match refresh {
            Some(_) if context::at_least(&yarn, 3, 0) => {
                vec!["up".into(), "--recursive".into(), "**".into()]
            }
            _ => vec!["install".into()],
        };
        args.push("--mode=update-lockfile".into());
        // The manifest as planned, before Yarn may rewrite it in its own layout.
        let planned = manifest;
        let gated = context::at_least(&yarn, 4, 10);
        let mut call = Invocation {
            descriptor: &DESCRIPTOR,
            tools: vec![
                ("node".into(), context::version(versions, "node")?),
                ("yarn".into(), yarn),
            ],
            bin: caches::Bin::Yarn,
            cwd: Some(cwd.to_path_buf()),
            env: vec![
                ("YARN_ENABLE_IMMUTABLE_INSTALLS".into(), "0".into()),
                ("YARN_IGNORE_PATH".into(), "1".into()),
                ("YARN_ENABLE_TELEMETRY".into(), "0".into()),
                ("YARN_ENABLE_PROGRESS_BARS".into(), "0".into()),
                ("YARN_ENABLE_SCRIPTS".into(), "0".into()),
                ("GIT_ALLOW_PROTOCOL".into(), NO_GIT_TRANSPORT.into()),
            ],
            held: credentials::Held::default(),
            refused: None,
            public,
            args,
        };
        // Yarn reads registries, cache keys and catalogs from every
        // `.yarnrc.yml` from its working directory up to the filesystem root,
        // but the scratch tree holds no `.yarn/` for a `yarnPath` release or
        // `plugins`, `${VAR}` references name variables the run never has,
        // and `networkSettings` could reopen the hosts the run's user
        // configuration closes.
        // Run Yarn on copies without them, each one from the project up to
        // the tree root, and restore the committed files afterwards. Above
        // the tree root are the Count's own directories.
        let mut rcs = context::Replaced::default();
        let mut own_wait = false;
        for dir in cwd.ancestors().take_while(|dir| dir.starts_with(root)) {
            let rc = dir.join(".yarnrc.yml");
            if let Ok(committed) = std::fs::read_to_string(&rc) {
                let sanitized = yarnrc(&committed)?;
                own_wait |= sanitized
                    .lines()
                    .any(|line| line.starts_with("npmMinimalAgeGate:"));
                rcs.replace(&rc, committed, &sanitized)?;
            }
        }
        // Yarn 4.10 reads the wait, in minutes, and older ones stop on a
        // setting they do not know. The environment would override the
        // repository's own setting.
        if let Some(hours) = refresh.and_then(context::Wait::hours)
            && gated
            && !own_wait
        {
            call.env.push((
                "YARN_NPM_MINIMAL_AGE_GATE".into(),
                (u64::from(hours) * 60).to_string(),
            ));
        }
        let result = self.node_tool(driver, call).await;
        rcs.restore()?;
        result?;
        // Berry rewrites the manifest in its own layout. Keep the planned text
        // when only the formatting changed, and refuse a real manifest edit.
        if let Some(planned) = planned
            && let Ok(after) = std::fs::read_to_string(cwd.join("package.json"))
            && after != planned
        {
            if dependencies(&after) != dependencies(&planned) {
                return Err("yarn changed the manifest dependency declarations".into());
            }
            std::fs::write(cwd.join("package.json"), &planned).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// A Berry `yarn.lock` resolved with `pins` in the manifests, so that the
/// range each one declares names the release it was pinned to. Yarn locks a
/// version per range rather than per dependency, so a range that comes back
/// to the manifest would otherwise resolve afresh, to its newest release.
/// The install that follows drops the pin and any entry nothing asks for.
fn berry_repoint(lock: &str, pins: &[(patchula_manager::Dependency, String)]) -> String {
    let mut out = lock.to_owned();
    for (dep, target) in pins {
        let [pin, range] = [target.as_str(), dep.current.as_str()].map(|version| {
            if dep.name == dep.package {
                format!("{}@npm:{version}", dep.name)
            } else {
                format!("{}@npm:{}@{version}", dep.name, dep.package)
            }
        });
        if pin == range {
            continue;
        }
        out = out
            .split("\n\n")
            .filter_map(|entry| {
                let Some((key, rest)) = entry.split_once(":\n") else {
                    return Some(entry.to_owned());
                };
                let names: Vec<&str> = key.trim_matches('"').split(", ").collect();
                let has_pin = names.contains(&pin.as_str());
                if !has_pin && !names.contains(&range.as_str()) {
                    return Some(entry.to_owned());
                }
                let mut names: Vec<&str> = names.into_iter().filter(|n| *n != range).collect();
                if has_pin {
                    names.push(&range);
                }
                (!names.is_empty()).then(|| format!("\"{}\":\n{rest}", names.join(", ")))
            })
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    out
}

/// The tool name a refusal gives for `engine`, or `None` for an engine that
/// locks git dependencies without running their scripts (aube, Bun).
fn refusing(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::Npm => Some("npm"),
        Engine::Yarn => Some("Yarn"),
        Engine::Aube | Engine::Bun => None,
    }
}

/// What the lock text `text`, labelled `path`, says about its sources to
/// `engine`.
fn lock_sources(engine: Engine, path: &str, text: &str) -> sources::Lock {
    match engine {
        Engine::Npm => sources::npm_lock(path, text),
        Engine::Yarn => sources::berry_lock(path, text),
        Engine::Aube | Engine::Bun => sources::Lock::Clean,
    }
}

/// Refuse a run of npm or Yarn whose files name a source the tool can only
/// lock by running code the dependency chose (see `sources`): every
/// `package.json` in the tree, since a workspace or a local path can reach
/// any of them, the lock itself, and for Yarn every `.yarnrc.yml` it reads,
/// from the project up to the tree root, for catalogs and package
/// extensions.
fn refuse_code_sources(
    engine: Engine,
    root: &Path,
    baseline: &BTreeMap<String, BaseFile>,
    directory: &str,
    leaf: &str,
) -> Result<(), Failure> {
    let Some(tool) = refusing(engine) else {
        return Ok(());
    };
    for path in baseline
        .keys()
        .filter(|path| path.rsplit('/').next() == Some("package.json"))
    {
        if let Ok(text) = std::fs::read_to_string(root.join(path))
            && let Some(reason) = sources::manifest(tool, path, &text)
        {
            return Err(Failure::Refused(reason));
        }
    }
    let lock = context::join(directory, leaf);
    match lock_sources(
        engine,
        &lock,
        &std::fs::read_to_string(root.join(&lock)).unwrap_or_default(),
    ) {
        sources::Lock::Clean => {}
        sources::Lock::Refused(reason) => return Err(Failure::Refused(reason)),
        sources::Lock::Unreadable => {
            return Err(Failure::Refused(format!(
                "{lock} is not a lock the Count can read, so nothing proves {tool} would regenerate it without running code"
            )));
        }
    }
    if engine == Engine::Yarn {
        for dir in root
            .join(directory)
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
        {
            let rc = dir.join(".yarnrc.yml");
            if let Ok(text) = std::fs::read_to_string(&rc) {
                let path = rc.strip_prefix(root).unwrap_or(&rc).to_string_lossy();
                if let Some(reason) = sources::yarnrc(&path, &text) {
                    return Err(Failure::Refused(reason));
                }
            }
        }
    }
    Ok(())
}

/// A `GIT_ALLOW_PROTOCOL` naming no transport Git has, so every clone,
/// fetch and ls-remote a run starts fails before it connects. npm and Yarn
/// get it: a git dependency the Count's checks did not see, such as one a
/// registry package declares, never reaches the packing that would run its
/// scripts.
pub(super) const NO_GIT_TRANSPORT: &str = "none";

/// Loaded into every Node process of an npm run (`NODE_OPTIONS=--require`).
/// pacote prepares a git dependency by starting `npm install` in its
/// checkout with `_PACOTE_NO_PREPARE_` set, and before pacote 22 it does so
/// whatever `--ignore-scripts` says. A GitHub dependency pinned to a commit
/// arrives as a codeload tarball over HTTPS, so Git's transport setting does
/// not stop it. The guard stops that process before it reads anything the
/// dependency holds.
pub(super) const NPM_PREPARE_GUARD: &str = "if (process.env._PACOTE_NO_PREPARE_ !== undefined) {\n  process.stderr.write('patchula: git dependency preparation refused\\n');\n  process.exit(97);\n}\n";

/// Yarn's user configuration for every run: its GitHub fetcher downloads a
/// repository archive over HTTPS and packs it, running its scripts, so the
/// hosts it downloads from are closed. Project `networkSettings` are dropped
/// from the run's copies of `.yarnrc.yml`, so none can reopen them.
const YARN_CLOSED_HOSTS: &[&str] = &["github.com", "codeload.github.com"];

/// Whether an npm lock is format v1 (`lockfileVersion` below 2), which
/// neither aube nor the Count's npm keeps.
pub(super) fn legacy_npm_lock(cwd: &Path, leaf: &str) -> Result<bool, String> {
    let lock = std::fs::read_to_string(cwd.join(leaf)).map_err(|e| e.to_string())?;
    Ok(serde_json::from_str::<serde_json::Value>(&lock)
        .ok()
        .and_then(|value| value.get("lockfileVersion")?.as_u64())
        .is_some_and(|version| version < 2))
}

fn bun_too_old(version: &str) -> bool {
    let mut parts = version
        .split('.')
        .filter_map(|part| part.parse::<u32>().ok());
    matches!(
        (parts.next(), parts.next()),
        (Some(0), _) | (Some(1), Some(0 | 1))
    )
}

/// Yarn Berry's version comes from `packageManager`, then a Berry repository
/// pin, then the pinned default.
pub(super) fn yarn_version(
    manifest: Option<&str>,
    versions: &BTreeMap<String, String>,
    default: &str,
) -> Result<String, String> {
    let pinned = manifest
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|value| {
            value
                .get("packageManager")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .and_then(|field| field.strip_prefix("yarn@").map(str::to_owned))
        .and_then(|version| exact(&version).map(str::to_owned));
    if let Some(version) = pinned {
        return Ok(version);
    }
    let candidate = versions.get("yarn").map(String::as_str).unwrap_or("");
    if major(candidate).is_some_and(|major| major >= 2) {
        return Ok(candidate.to_string());
    }
    if default.is_empty() {
        return Err("missing pinned Yarn version".into());
    }
    Ok(default.to_string())
}

/// `.npmrc` lines giving each registry entry its credentials, keyed by its
/// prefix as npm, aube and Bun match them: `//host/path/:_authToken=` for a
/// bearer token, which registry entries hold only in the plain characters
/// bearer tokens use, and `//host/path/:_auth=` for a user and password.
pub(super) fn npm_auth(registries: &[patchula_http::Credential]) -> String {
    use base64::Engine;
    let mut out = String::new();
    for entry in registries {
        let Some(rest) = entry.prefix().strip_prefix("https:") else {
            continue;
        };
        let key = format!("{}/", rest.trim_end_matches('/'));
        match &entry.auth {
            patchula_http::Auth::Bearer { token } => {
                out.push_str(&format!("{key}:_authToken={token}\n"));
            }
            patchula_http::Auth::Basic { username, password } => {
                let encoded = base64::engine::general_purpose::STANDARD
                    .encode(format!("{username}:{password}"));
                out.push_str(&format!("{key}:_auth={encoded}\n"));
            }
            _ => {}
        }
    }
    out
}

/// Yarn's user configuration: each registry entry's credentials, and the
/// GitHub hosts closed (`YARN_CLOSED_HOSTS`).
pub(super) fn yarn_auth(registries: &[patchula_http::Credential]) -> Result<String, String> {
    let mut entries = serde_yaml_ng::Mapping::new();
    for entry in registries {
        let mut auth = serde_yaml_ng::Mapping::new();
        match &entry.auth {
            patchula_http::Auth::Bearer { token } => {
                auth.insert("npmAuthToken".into(), token.clone().into());
            }
            patchula_http::Auth::Basic { username, password } => {
                auth.insert(
                    "npmAuthIdent".into(),
                    format!("{username}:{password}").into(),
                );
            }
            _ => continue,
        }
        auth.insert("npmAlwaysAuth".into(), true.into());
        entries.insert(entry.prefix().trim_end_matches('/').into(), auth.into());
    }
    let mut root = serde_yaml_ng::Mapping::new();
    if !entries.is_empty() {
        root.insert("npmRegistries".into(), entries.into());
    }
    let mut closed = serde_yaml_ng::Mapping::new();
    for host in YARN_CLOSED_HOSTS {
        let mut settings = serde_yaml_ng::Mapping::new();
        settings.insert("enableNetwork".into(), false.into());
        closed.insert((*host).into(), settings.into());
    }
    root.insert("networkSettings".into(), closed.into());
    serde_yaml_ng::to_string(&root).map_err(|e| e.to_string())
}

/// The run's npm, Bun and Yarn user configuration, holding registry
/// credentials when there are any, gone when dropped. Yarn's is written
/// for every run: it also closes the hosts `YARN_CLOSED_HOSTS` names.
fn registry_credentials(
    driver: &Path,
    registries: &[patchula_http::Credential],
) -> Result<context::Private, String> {
    let mut written = context::Private::default();
    let home = driver.join("home");
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    written.write(&home.join(".yarnrc.yml"), &yarn_auth(registries)?)?;
    if registries.is_empty() {
        return Ok(written);
    }
    let npm = npm_auth(registries);
    // npm reads the sandbox's user configuration, Bun `~/.npmrc`.
    for name in ["npm-user.cfg", ".npmrc"] {
        written.write(&home.join(name), &npm)?;
    }
    Ok(written)
}

/// `.npmrc` with only the registries it names: `registry=` and
/// `@scope:registry=` lines, as written. Tokens, and settings that change how
/// a tool runs, are left out. A `${VAR}` registry stays, so npm stops on it
/// rather than reading the public registry instead.
pub(super) fn npmrc(text: &str) -> String {
    text.lines()
        .filter(|line| {
            line.split_once('=').is_some_and(|(key, _)| {
                let key = key.trim();
                key == "registry"
                    || (key.starts_with('@')
                        && key.len() > "@:registry".len()
                        && key.ends_with(":registry"))
            })
        })
        .map(|line| format!("{}\n", line.trim()))
        .collect()
}

/// `bunfig.toml` at `path` with only the registries it names: the URLs of
/// `install.registry` and `install.scopes`. Credentials are left out, as
/// every other setting is, a security scanner (which runs a package's code)
/// among them; for a registry with no token of its own Bun takes the
/// operator credentials in the run's `~/.npmrc`. A file the Count cannot
/// read, or a registry URL naming an environment variable, which the run
/// does not have, stops the run: Bun could fall back to the public registry
/// where the repository's own installs would not.
pub(super) fn bunfig(path: &str, text: &str) -> Result<String, String> {
    let registries = patchula_manager::bunfig::registries(text)
        .map_err(|why| format!("{path}: the Count cannot read its registries: {why}"))?;
    let url = |registry: &patchula_manager::bunfig::Registry| -> Result<Option<String>, String> {
        match registry.url.as_deref() {
            Some(url) if url.contains('$') => Err(format!(
                "{path}: a registry URL names an environment variable the run does not have"
            )),
            url => Ok(url.map(str::to_owned)),
        }
    };
    let mut install = toml_edit::Table::new();
    if let Some(registry) = &registries.default
        && let Some(url) = url(registry)?
    {
        install.insert("registry", toml_edit::value(url));
    }
    let mut scopes = toml_edit::Table::new();
    for (scope, registry) in &registries.scopes {
        if let Some(url) = url(registry)? {
            scopes.insert(scope, toml_edit::value(url));
        }
    }
    if !scopes.is_empty() {
        install.insert("scopes", toml_edit::Item::Table(scopes));
    }
    let mut document = toml_edit::DocumentMut::new();
    if !install.is_empty() {
        document.insert("install", toml_edit::Item::Table(install));
    }
    Ok(document.to_string())
}

/// `.yarnrc.yml` without what the scratch tree lacks: a `yarnPath` release,
/// `plugins`, and the variables `${VAR}` interpolations name; and without
/// `networkSettings`, which could reopen a host the run closes.
pub(super) fn yarnrc(text: &str) -> Result<String, String> {
    fn clean(value: &mut serde_yaml_ng::Value) {
        if let Some(map) = value.as_mapping_mut() {
            map.retain(|key, value| {
                // A `${VAR}` registry stays, so Yarn stops on it rather than
                // reading the public registry instead.
                !matches!(
                    key.as_str(),
                    Some("yarnPath" | "plugins" | "networkSettings")
                ) && (key.as_str() == Some("npmRegistryServer")
                    || !value.as_str().is_some_and(|s| s.contains("${")))
            });
            for (_, value) in map.iter_mut() {
                clean(value);
            }
        }
    }
    let mut value: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(text).map_err(|e| e.to_string())?;
    clean(&mut value);
    serde_yaml_ng::to_string(&value).map_err(|e| e.to_string())
}

/// A lockfile-only move's package, current version and target, each
/// checked: an npm package name, and exact versions, so nothing else
/// reaches the manifest override.
fn move_of(job: &Job) -> Result<(&str, &str, &str), Failure> {
    let package = job.package().unwrap_or("");
    let valid = !package.is_empty()
        && package.len() <= 214
        && !package.starts_with(['.', '_', '-'])
        && match package.strip_prefix('@') {
            Some(scoped) => scoped
                .split_once('/')
                .is_some_and(|(scope, name)| npm_name_part(scope) && npm_name_part(name)),
            None => npm_name_part(package),
        };
    // A version, prerelease and build included, and nothing npm could read
    // as a range, tag, alias, path or URL.
    let version = |v: &&str| {
        v.starts_with(|c: char| c.is_ascii_digit())
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
    };
    let (Some(current), Some(target)) =
        (job.current().filter(version), job.target().filter(version))
    else {
        return Err(format!("{package}: a lockfile-only move needs exact versions").into());
    };
    if !valid {
        return Err(format!("{package}: not an npm package name").into());
    }
    Ok((package, current, target))
}

/// One part of an npm package name: lowercase letters, digits and `-._~`.
fn npm_name_part(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._~".contains(&b))
}

/// Whether an `overrides` value names `package` anywhere: as a key, with
/// or without a version selector, at any depth.
fn overrides_name(overrides: &serde_json::Value, package: &str) -> bool {
    overrides.as_object().is_some_and(|object| {
        object.iter().any(|(key, value)| {
            let name = match key.char_indices().skip(1).find(|(_, c)| *c == '@') {
                Some((n, _)) => &key[..n],
                None => key.as_str(),
            };
            name == package || overrides_name(value, package)
        })
    })
}

/// The versions a `package-lock.json` installs `package` at, in every
/// copy under `node_modules`. A workspace link is not an install.
pub(super) fn npm_locked_versions(lock: &str, package: &str) -> BTreeSet<String> {
    let Ok(lock) = serde_json::from_str::<serde_json::Value>(lock) else {
        return BTreeSet::new();
    };
    lock.get("packages")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.rsplit_once("node_modules/").map(|(_, name)| name) == Some(package))
        .filter(|(_, entry)| entry.get("link").and_then(serde_json::Value::as_bool) != Some(true))
        .filter_map(|(_, entry)| entry.get("version")?.as_str().map(str::to_owned))
        .collect()
}

/// Proof that npm moved each lockfile-only package and nothing else of
/// it: no copy is left at the current version, the target is installed,
/// and every other version of the package stays as `before` had it.
/// Anything else is a refusal, which holds the update with its reason.
fn moved_exactly(before: &str, after: &str, moves: &[&Job]) -> Result<(), Failure> {
    let mut wanted = BTreeMap::<&str, (BTreeSet<String>, BTreeSet<String>)>::new();
    for job in moves {
        let (package, current, target) = move_of(job)?;
        let (gone, added) = wanted.entry(package).or_default();
        gone.insert(current.to_owned());
        added.insert(target.to_owned());
    }
    for (package, (gone, added)) in wanted {
        let mut expected = npm_locked_versions(before, package);
        expected.retain(|version| !gone.contains(version));
        expected.extend(added);
        let found = npm_locked_versions(after, package);
        // A dependent whose range excludes the target holds the package
        // back until the repository moves that dependent.
        if found != expected {
            let list = |versions: &BTreeSet<String>| {
                versions.iter().cloned().collect::<Vec<_>>().join(", ")
            };
            return Err(Failure::Refused(format!(
                "package-lock.json: npm keeps {package} at {} rather than {}: a package that depends on it does not allow the fix, so that package has to move first",
                if found.is_empty() {
                    "no version".to_owned()
                } else {
                    list(&found)
                },
                list(&expected)
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod registry_credentials {
    use super::*;

    fn entries() -> Vec<patchula_http::Credential> {
        let token = patchula_http::Credential::new(
            "https://npm.acme.dev/repo",
            patchula_http::Auth::Bearer {
                token: "t0ken".into(),
            },
        )
        .unwrap()
        .for_tools();
        let basic = patchula_http::Credential::new(
            "https://npm.other.dev",
            patchula_http::Auth::Basic {
                username: "ci".into(),
                password: "pw".into(),
            },
        )
        .unwrap()
        .for_tools();
        vec![token, basic]
    }

    #[test]
    fn npm_and_yarn_get_each_registrys_credentials_by_its_prefix() {
        let npm = npm_auth(&entries());
        assert_eq!(
            npm,
            "//npm.acme.dev/repo/:_authToken=t0ken\n//npm.other.dev/:_auth=Y2k6cHc=\n"
        );
        let yarn: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&yarn_auth(&entries()).unwrap()).unwrap();
        assert_eq!(
            yarn["npmRegistries"]["https://npm.acme.dev/repo"]["npmAuthToken"],
            "t0ken"
        );
        assert_eq!(
            yarn["npmRegistries"]["https://npm.other.dev"]["npmAuthIdent"],
            "ci:pw"
        );
    }

    #[test]
    fn credential_files_are_private_and_gone_when_the_tools_finish() {
        let driver = tempfile::tempdir().unwrap();
        let home = driver.path().join("home");
        {
            let _written = registry_credentials(driver.path(), &entries()).unwrap();
            for name in ["npm-user.cfg", ".npmrc", ".yarnrc.yml"] {
                let path = home.join(name);
                assert!(path.is_file(), "{name}");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                    assert_eq!(mode & 0o077, 0, "{name}");
                }
            }
        }
        for name in ["npm-user.cfg", ".npmrc", ".yarnrc.yml"] {
            assert!(!home.join(name).exists(), "{name}");
        }
        // With no entries, no npm credentials are written, and Yarn's
        // configuration only closes the GitHub hosts.
        let _none = registry_credentials(driver.path(), &[]).unwrap();
        assert!(!home.join(".npmrc").exists());
        assert!(!home.join("npm-user.cfg").exists());
        let yarn: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(home.join(".yarnrc.yml")).unwrap())
                .unwrap();
        assert!(yarn.get("npmRegistries").is_none(), "{yarn:?}");
        for host in YARN_CLOSED_HOSTS {
            assert_eq!(
                yarn["networkSettings"][*host]["enableNetwork"],
                serde_yaml_ng::Value::Bool(false),
                "{host}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_file_replaces_a_link_instead_of_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, "kept").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        {
            let mut written = context::Private::default();
            written.write(&link, "secret").unwrap();
            assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
        assert!(!link.exists());
    }
}

#[cfg(test)]
mod moves {
    use super::*;

    /// A repository override names the package at any depth, with or
    /// without a version selector; another package's name never counts.
    #[test]
    fn an_override_of_the_package_is_found_wherever_it_sits() {
        for overrides in [
            serde_json::json!({"leaf": "1.0.1"}),
            serde_json::json!({"leaf@1": "1.0.1"}),
            serde_json::json!({"parent": {"leaf": "1.0.1"}}),
            serde_json::json!({"parent@2": {".": "2.0.0", "leaf@^1.0.0": "1.0.1"}}),
        ] {
            assert!(overrides_name(&overrides, "leaf"), "{overrides}");
        }
        for overrides in [
            serde_json::json!({"leaf-two": "1.0.1"}),
            serde_json::json!({"parent": {"other": "leaf"}}),
        ] {
            assert!(!overrides_name(&overrides, "leaf"), "{overrides}");
        }
        let scoped = serde_json::json!({"@acme/leaf@1.0.0": "1.0.1"});
        assert!(overrides_name(&scoped, "@acme/leaf"));
    }

    /// Only an npm package name and two exact versions reach the
    /// temporary override.
    #[test]
    fn a_move_takes_only_a_package_name_and_exact_versions() {
        let job = |package: &str, current: &str, target: &str| {
            Job::new(
                Ecosystem::Node,
                "",
                Scope::Package {
                    package: package.into(),
                    current: Some(current.into()),
                    target: Some(target.into()),
                },
            )
        };
        for (package, current, target) in [
            ("leaf", "1.0.0", "1.0.1"),
            ("@acme/leaf.js", "1.0.0-rc.1", "1.0.0"),
        ] {
            let job = job(package, current, target);
            assert_eq!(
                move_of(&job).ok(),
                Some((package, current, target)),
                "{package}"
            );
        }
        for (package, current, target) in [
            ("leaf", "^1.0.0", "1.0.1"),
            ("leaf", "1.0.0", "npm:evil@1.0.0"),
            ("leaf", "1.0.0", "github:evil/leaf"),
            ("Leaf", "1.0.0", "1.0.1"),
            ("-leaf", "1.0.0", "1.0.1"),
            ("@acme", "1.0.0", "1.0.1"),
            ("../leaf", "1.0.0", "1.0.1"),
        ] {
            assert!(
                move_of(&job(package, current, target)).is_err(),
                "{package} {current} {target}"
            );
        }
    }
}
