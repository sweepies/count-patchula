//! Real ecosystem tools run before any Git Data mutation, in disposable trees.
mod actions;
mod apm;
mod caches;
mod cargo;
mod checkout;
mod context;
mod credentials;
mod dotnet;
mod flux;
mod go;
mod helm;
mod mise;
mod nix;
mod node;
mod php;
mod pin;
mod pkl;
mod process;
mod python;
mod ruby;
mod terraform;
mod tool;
mod tools;
pub use patchula_lockfiles::{self as contract, *};
pub use patchula_mise_run::on_path as mise_on_path;
use tool::{Install, Output, Proof, Run, Tool, Tree, descriptor, descriptors};
pub use tools::tools_dir;
mod worktree;
mod wrapper;
use patchula_config::{Config, NpmEngine};
use patchula_manager::hash;
use patchula_manager::roles;
use patchula_process::{Executor, SystemExecutor};
use patchula_words::{Manager, Source};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

/// Whether `path`, materialized for a run of `descriptor`'s ecosystem, could
/// steer what its tools fetch: a manifest, lockfile or settings file of the
/// ecosystem, anywhere in the snapshot. A sibling project reached through a
/// `ProjectReference`, a `.sln`, a `file:../x`, a uv path
/// dependency or a Composer path repository can steer the run as much as one
/// inside its directory, so the directory does not bound it.
fn steers(descriptor: &Tool, path: &str) -> bool {
    descriptor
        .steers
        .iter()
        .any(|manager| patchula_manager::roles::eco_roles(*manager, path).steers)
}

/// Whether a run for `descriptor`'s ecosystem can fetch only from the
/// ecosystem's well-known public registries: every materialized file of its
/// kinds, anywhere in the snapshot, decided public-only. A file with no
/// verdict is not public, and a run with no file that steers it has no
/// verdict to go on, so it is never public: neither one whose ecosystem
/// names no such files nor one whose snapshot holds none. Fail closed.
fn public_only(
    descriptor: &Tool,
    baseline: &BTreeMap<String, BaseFile>,
    verdicts: &BTreeMap<String, bool>,
) -> bool {
    let mut steering = baseline
        .keys()
        .filter(|path| steers(descriptor, path))
        .peekable();
    steering.peek().is_some() && steering.all(|path| verdicts.get(path) == Some(&true))
}

/// Whether a run left `path` as the plan has it: holding the plan's edit
/// of it, or absent where the plan edits nothing.
fn as_planned(work: &Work<'_>, path: &str, after: Option<&Blob>) -> bool {
    match (work.edits.get(path), after) {
        (Some(edit), Some(after)) => after.as_text() == Some(edit),
        (None, None) => true,
        _ => false,
    }
}

fn under(path: &str, root: &str) -> bool {
    root.is_empty() || path.strip_prefix(root).is_some_and(|p| p.starts_with('/'))
}
/// Whether `path` is `root` or below it: the reach a `.cargo` configuration
/// has over the projects in its directory and under it.
fn within(path: &str, root: &str) -> bool {
    path == root || under(path, root)
}
/// The Node ecosystem's supported lockfile names, from the managers' roles.
fn node_locks() -> Vec<&'static str> {
    [Manager::Npm, Manager::Bun]
        .iter()
        .flat_map(|manager| roles::files(*manager).locks.supported.iter().copied())
        .collect()
}

#[derive(Clone)]
pub struct Runner {
    credentials: Option<Arc<dyn patchula_github::Credentials>>,
    /// Operator registry entries whose credentials lockfile tools may use.
    registries: Vec<patchula_http::Credential>,
    /// Every operator registry entry, which decides which of `registries`
    /// a URL or host falls under.
    entries: Vec<patchula_http::Credential>,
    cache: PathBuf,
    token: String,
    executor: Arc<dyn Executor>,
    mise_data: PathBuf,
    /// The mise every tool runs through: the one on `PATH`, or the plain
    /// name, whose spawn then fails.
    mise: PathBuf,
    rustup: PathBuf,
    rustup_home: PathBuf,
    /// Fetches the Gradle wrapper checksum; injectable for offline tests.
    http: Arc<dyn patchula_http::Transport>,
    /// The user's mise data directory, whose installs seed the tool store.
    seed: Option<PathBuf>,
    /// The persistent tool caches' size cap in GiB; 0 turns them off.
    cache_gib: u64,
    /// The `installation-<id>` partition's id for runs that hold no
    /// operator credentials but are not provably public-only: the hash of
    /// the GitHub credentials scope on the server, `local` for the CLI.
    installation: String,
    /// Bounds the lockfile generations running at once across every
    /// repository a run writes: one per core, up to four, as the tools are
    /// CPU-bound and each batch of another installation runs its own.
    runs: Arc<tokio::sync::Semaphore>,
}

/// How the token a lockfile tool authenticates to GitHub with was
/// produced — reported by the tool's run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolTokenKind {
    /// A GitHub App installation token minted for one repository, with
    /// `metadata: read` only.
    Scoped,
    /// The run's own GitHub token, reused as Renovate hands its token to
    /// tools.
    RunToken,
}
/// The GitHub token a lockfile tool runs with. Deliberately not Debug, and
/// the token itself is private: the only way to hand it to a tool is
/// [`grant`](Self::grant), which also puts it on the run's `secrets`, so a
/// failure can never repeat it.
struct ToolToken {
    token: String,
    kind: ToolTokenKind,
}
impl ToolToken {
    /// Give the tool the token as `GH_TOKEN`, and mask it in the run's
    /// output.
    fn grant(self, env: &mut Vec<(String, String)>, secrets: &mut Vec<String>) {
        secrets.push(self.token.clone());
        env.push(("GH_TOKEN".to_owned(), self.token));
    }
}

/// How many lockfile generations the runner works at once, wherever they
/// come from in the batch.
fn lockfile_concurrency() -> usize {
    std::thread::available_parallelism().map_or(1, |cores| cores.get().min(4))
}

/// The output a tool whose answer is JSON may write.
const JSON_LIMIT: usize = 1 << 20;
/// The largest file a tool may generate.
const GENERATED_LIMIT: u64 = 16 << 20;

/// The persistent tool caches' default size cap in GiB.
pub const DEFAULT_CACHE_GIB: u64 = 20;
impl Runner {
    pub fn new(cache: PathBuf, token: &str) -> Self {
        let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, PathBuf::from);
        let mise_data = tools::tools_dir(&cache);
        let mise = patchula_mise_run::on_path().unwrap_or_else(|| "mise".into());
        let rustup = std::env::var_os("CARGO_HOME")
            .map_or_else(|| home.join(".cargo"), PathBuf::from)
            .join("bin/rustup");
        let rustup = if rustup.is_file() {
            rustup
        } else {
            "rustup".into()
        };
        let rustup_home =
            std::env::var_os("RUSTUP_HOME").map_or_else(|| home.join(".rustup"), PathBuf::from);
        Self {
            credentials: None,
            registries: Vec::new(),
            entries: Vec::new(),
            cache,
            token: token.into(),
            executor: Arc::new(SystemExecutor),
            mise_data,
            mise,
            rustup,
            rustup_home,
            http: Arc::new(NetworkTransport),
            seed: None,
            cache_gib: DEFAULT_CACHE_GIB,
            installation: "local".into(),
            runs: Arc::new(tokio::sync::Semaphore::new(lockfile_concurrency())),
        }
    }
    /// Borrow tool versions from this mise data directory, usually the user's
    /// own, instead of downloading them. Local runs only: the server keeps a
    /// store of its own.
    pub fn with_seed(mut self, mise_data: PathBuf) -> Self {
        self.seed = Some(mise_data);
        self
    }
    pub fn with_http(mut self, http: Arc<dyn patchula_http::Transport>) -> Self {
        self.http = http;
        self
    }
    pub fn with_executor(mut self, executor: Arc<dyn Executor>) -> Self {
        self.executor = executor;
        self
    }
    /// Version lookups through the mise on `PATH`, with this runner's tool store and
    /// through its executor.
    pub fn mise_lookup(&self) -> Arc<patchula_mise_run::Lookup> {
        let version = default_version("mise").expect("embedded defaults pin mise");
        Arc::new(patchula_mise_run::Lookup::new(
            self.executor.clone(),
            self.mise.clone(),
            self.mise_data.clone(),
            version.into(),
        ))
    }
    pub fn with_credentials(mut self, credentials: Arc<dyn patchula_github::Credentials>) -> Self {
        // The installation's own partition, for runs that are not provably
        // public-only but hold no operator credentials.
        self.installation = hash(credentials.scope().as_bytes());
        self.credentials = Some(credentials);
        self
    }
    /// The GitHub token this run fetches with: the installation's
    /// credentials when it has them, else the runner's own.
    async fn github_token(&self) -> Result<String, String> {
        match &self.credentials {
            Some(credentials) => credentials
                .token()
                .await
                .map_err(|e| format!("GitHub authentication failed: {e}")),
            None => Ok(self.token.clone()),
        }
    }
    /// The GitHub token the actions.lock tool authenticates to GitHub with
    /// for `repository` (`owner/name`), and how it was produced: a
    /// repository-scoped `metadata: read` token where the run's credentials
    /// can mint one — a GitHub App installation — else the run's own token,
    /// as Renovate hands its token to tools.
    async fn actions_lock_token(&self, repository: &str) -> Result<ToolToken, String> {
        if let Some(credentials) = &self.credentials
            && let Some(token) =
                credentials.scoped_token(repository, patchula_github::Permissions::MetadataRead)
        {
            return Ok(ToolToken {
                token: token
                    .await
                    .map_err(|e| format!("GitHub authentication failed: {e}"))?,
                kind: ToolTokenKind::Scoped,
            });
        }
        Ok(ToolToken {
            token: self.github_token().await?,
            kind: ToolTokenKind::RunToken,
        })
    }
    /// Set the persistent tool caches' size cap in GiB; 0 turns them off.
    pub fn with_cache_limit(mut self, cache_gib: u64) -> Self {
        self.cache_gib = cache_gib;
        self
    }
    /// Give lockfile tools the credentials of the entries that allow it
    /// (`tools = true`), among all of `registries`.
    pub fn with_registries(mut self, registries: &[patchula_http::Credential]) -> Self {
        self.entries = registries.to_vec();
        self.registries = registries
            .iter()
            .filter(|entry| entry.tools() && entry.auth.sends() && entry.mirror_of().is_none())
            .cloned()
            .collect();
        self
    }
    /// One branch's lockfile work: check `work`'s tree out, run its jobs'
    /// tools in it and answer the files that differ from base.
    async fn generate(&self, work: &Work<'_>, config: &Config) -> Result<Generated, Failure> {
        // Repositories write side by side, and their plans too: the permit
        // is the batch-wide cap on concurrent tool runs.
        let _run = self
            .runs
            .clone()
            .acquire_owned()
            .await
            .expect("the run semaphore is never closed");
        std::fs::create_dir_all(&self.cache).map_err(|e| e.to_string())?;
        self.prune_caches();
        let run = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&self.cache)
            .map_err(|e| e.to_string())?;
        let root = run.path().join("tree");
        let driver = run.path().join("driver");
        std::fs::create_dir_all(&driver).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let checkout::Checkout {
            baseline,
            cargo_configs,
            unread,
            linked,
        } = self.checkout(work, config, &root, &driver).await?;
        let groups: BTreeSet<_> = work
            .jobs
            .iter()
            .map(|j| (j.ecosystem, j.directory.clone()))
            .collect();
        // A job whose tool reads a file the checkout left out cannot be
        // run faithfully: an update holds whole, since its manifest edit
        // would go out with a stale lock, while maintenance holds that
        // job alone and the others go on.
        let mut held = Vec::new();
        let mut skipped = BTreeSet::new();
        let scanner = patchula_manager::Scanner::new(config)?;
        for (ecosystem, directory) in &groups {
            // A linked tool list or task file would leave the mise run
            // locking declarations other than the ones it records.
            let Some((path, mode)) = linked.iter().find(|(path, _)| {
                reads(work, *ecosystem, directory, path)
                    || (*ecosystem == Ecosystem::Mise && mise::listed(&scanner, path))
            }) else {
                continue;
            };
            let reason = format!(
                "{}, so the lockfiles in {} are not regenerated",
                checkout::unfollowed(path, mode),
                context::describe_dir(directory)
            );
            if !work.maintenance {
                return Err(Failure::Refused(reason));
            }
            held.push(reason);
            skipped.insert((*ecosystem, directory.clone()));
        }
        // Backstop for the engine's refusal: every file the tools can
        // read and the engine would check was checked before any of them
        // runs, so a committed credential can never fetch into the shared
        // public cache partition. Paths the repository excludes are not
        // checked, as the engine's are not.
        for (path, text) in baseline
            .iter()
            .map(|(path, blob)| (path, blob.content.as_ref()))
            .chain(
                work.edits
                    .iter()
                    .chain(
                        cargo_configs
                            .iter()
                            .filter_map(|(path, text)| Some((path, text.as_ref().ok()?))),
                    )
                    .map(|(path, text)| (path, text.as_str())),
            )
            // Source files are checked out so tools can build, but no tool
            // reads registry credentials from them; a test's connection
            // string is not a registry credential.
            .filter(|(path, _)| scanner.credential_checked(path))
        {
            if let Some(kind) = patchula_manager::committed_credentials(path, text) {
                return Err(patchula_manager::credential_reason(path, &kind).into());
            }
        }
        for (path, content) in work.edits {
            write(&root, path, content)?;
        }
        // The ecosystems whose runs happen in a work tree of their own,
        // built once for every directory they run in.
        let own: BTreeSet<String> = groups
            .iter()
            .filter(|group| {
                matches!(descriptor(group.0).tree, Tree::Own { .. }) && !skipped.contains(*group)
            })
            .map(|(_, directory)| directory.clone())
            .collect();
        let own = if own.is_empty() {
            None
        } else {
            let listing = self.listing(work, &driver).await?;
            let mut roots = own.clone();
            for directory in &own {
                roots.extend(apm::local_packages(work, &baseline, &listing, directory)?);
            }
            Some(
                self.worktree(work, &driver, run.path().join("own"), listing, &roots)
                    .await?,
            )
        };
        let mut warnings = Vec::new();
        let mut moved = Vec::new();
        // A maintenance relock of actions.lock that fails holds only
        // itself: the tree goes back to what the other jobs left, and the
        // failure fails the branch only when nothing else changed.
        let mut relock_failure = None;
        // The paths a run claims beyond the files its ecosystem's roles
        // let it write: the mise sidecar files a mise lock update wrote or
        // removed, and the bundle each Flux job regenerates.
        let mut claimed = BTreeSet::new();
        for (ecosystem, directory) in groups {
            if skipped.contains(&(ecosystem, directory.clone())) {
                continue;
            }
            let tool = descriptor(ecosystem);
            let versions = versions(tool, &baseline, &directory)?;
            let jobs: Vec<_> = work
                .jobs
                .iter()
                .filter(|j| j.ecosystem == ecosystem && j.directory == directory)
                .collect();
            // Whether every file the run can read decided public-only, so
            // its tools may share the `public` cache partition. Fail
            // closed: any file without a verdict makes it not public.
            let public = public_only(tool, &baseline, work.public_only);
            let context = context::Context {
                driver: &driver,
                root: match (&tool.tree, &own) {
                    (Tree::Own { .. }, Some(own)) => own.root(),
                    _ => &root,
                },
                baseline: &baseline,
                directory: &directory,
                config,
                versions: &versions,
                maintenance: work.maintenance,
                public,
            };
            match ecosystem {
                Ecosystem::Node => self.node(context, &jobs).await?,
                Ecosystem::Cargo => {
                    self.cargo_locks(
                        context,
                        &jobs,
                        &cargo_configs,
                        work.cargo_cooldowns,
                        &mut warnings,
                    )
                    .await?;
                }
                Ecosystem::Go => self.go_locks(context, &jobs, &mut warnings).await?,
                Ecosystem::Terraform => self.terraform_lock(context).await?,
                Ecosystem::Mise => claimed.extend(self.mise_lock(context, &jobs).await?),
                Ecosystem::Python => self.python_locks(context, &jobs).await?,
                Ecosystem::GradleWrapper => self.gradle_wrapper(context).await?,
                Ecosystem::Dotnet => return Err(dotnet::refused(context.directory)),
                Ecosystem::Ruby => self.bundle_lock(context, &jobs).await?,
                Ecosystem::Php => self.composer_lock(context, &jobs).await?,
                Ecosystem::Nix => self.flake_lock(context, &jobs).await?,
                Ecosystem::Apm => self.apm_install(context).await?,
                Ecosystem::Actions if work.maintenance => {
                    let before = collect_off_thread(&root).await?;
                    match self.actions_relock(context, work, &before, &unread).await {
                        Ok(refs) => moved = refs,
                        Err(failure) => {
                            restore(&root, &before)?;
                            relock_failure = Some(failure);
                        }
                    }
                }
                Ecosystem::Actions => self.actions_lock(context, work, &unread).await?,
                Ecosystem::FluxBundle => {
                    self.flux_bundles(context, &jobs).await?;
                    claimed.extend(
                        jobs.iter()
                            .filter_map(|job| job.package().map(str::to_owned)),
                    );
                }
                Ecosystem::Helm => self.helm_lock(context).await?,
                Ecosystem::Pkl => self.pkl_lock(context).await?,
            }
        }
        // Only manifests, lockfiles and the paths a run claims can enter the
        // API commit. Reject links and unexpected writes rather than
        // silently publishing them.
        let generated = collect_off_thread(&root).await?;
        // A file written where the repository holds a link would replace
        // the link in the commit.
        if let Some(path) = linked.keys().find(|path| generated.contains_key(*path)) {
            return Err(format!(
                "tool wrote {path}, which the repository holds as a link or submodule"
            )
            .into());
        }
        validate_targets(work, config, &texts(&generated))?;
        let mut files = BTreeMap::new();
        let all: BTreeSet<_> = baseline.keys().chain(generated.keys()).cloned().collect();
        for path in all {
            let before = baseline.get(&path);
            let after = generated.get(&path);
            if let (Some(before), Some(after)) = (before, after)
                && after.as_text() == Some(&*before.content)
                && before.mode == after.mode.as_str()
            {
                continue;
            }
            if !patchula_manager::roles::roles(&path).writable
                && !as_planned(work, &path, after)
                && !claimed.contains(&path)
            {
                return Err(format!("tool modified unexpected file {path}").into());
            }
            if patchula_mise::paths::lockfile(&path)
                && !work
                    .jobs
                    .iter()
                    .any(|j| j.ecosystem == Ecosystem::Mise && j.mise_lock() == path)
            {
                return Err(format!("tool modified unexpected mise lockfile {path}").into());
            }
            if patchula_mise::paths::sidecar(&path) && !claimed.contains(&path) {
                return Err(format!("tool modified unexpected mise sidecar {path}").into());
            }
            files.insert(
                path,
                GeneratedFile {
                    base: before.cloned().map(Into::into),
                    written: after.cloned(),
                },
            );
        }
        // An own tree's run claims every change Git reports there. A plan's
        // own edit that the run left as written is the shared tree's to
        // report, and one the run rewrote is the run's.
        if let Some(own) = own {
            for (path, file) in self.worktree_changes(work, &driver, own).await? {
                if files.contains_key(&path) && as_planned(work, &path, file.written.as_ref()) {
                    continue;
                }
                // A file another manager reads is that manager's, never
                // what an own tree's tool deploys: published, it would
                // steer the next run's updates, fetches or workflows.
                if let Some(manager) = roles::owners(&path).find(|manager| {
                    !contract::ecosystem(*manager)
                        .is_some_and(|e| matches!(descriptor(e).tree, Tree::Own { .. }))
                }) {
                    return Err(Failure::Refused(format!(
                        "the lockfile run changed {path}, a file the {} manager reads, \
                         which it may not write",
                        manager.as_str()
                    )));
                }
                files.insert(path, file);
            }
        }
        if let Some(failure) = relock_failure {
            if files.is_empty() {
                return Err(failure);
            }
            warnings.push(failure.to_string());
        }
        if !held.is_empty() {
            if files.is_empty() {
                return Err(Failure::Refused(held.join("; ")));
            }
            warnings.extend(held);
        }
        Ok(Generated {
            files,
            warnings,
            moved,
        })
    }
    /// Evict aged and oversized tool-cache partitions, at most once an hour
    /// per cache root per process, without holding the generation up. Lock
    /// files outlive the partitions they guard.
    fn prune_caches(&self) {
        let root = self.cache.join(caches::ROOT);
        if !caches::due(&root) {
            return;
        }
        let cap = self.cache_gib.saturating_mul(1 << 30);
        tokio::task::spawn_blocking(move || {
            if let Err(error) = caches::prune(&root, cap, std::time::SystemTime::now()) {
                tracing::warn!(%error, "tool cache pruning failed");
            }
        });
    }
    /// The tool's persistent cache partition and its environment, held for the
    /// run. A run's partition is `public` unless it receives registry
    /// credentials, in which case their scopes name it.
    async fn use_caches(
        &self,
        call: &Invocation,
    ) -> Result<(Vec<(String, String)>, Option<caches::Hold>), String> {
        if self.cache_gib == 0 {
            return Ok((Vec::new(), None));
        }
        let Some(cache) = call.bin.cache() else {
            return Ok((Vec::new(), None));
        };
        let scopes = call.held.scopes();
        // Credentialed runs partition on their credential set.
        // Uncredentialed runs share `public` only when every file they can
        // read decided public-only; anything else gets the installation's
        // own partition, so a run that might fetch private content never
        // leaves it where other installations could pick it up.
        let partition = if !scopes.is_empty() {
            caches::Partition::private(scopes)
        } else if call.public {
            caches::Partition::Public
        } else {
            caches::Partition::Installation(self.installation.clone())
        };
        let root = self.cache.join(caches::ROOT);
        let bin = call.bin;
        let (env, hold) =
            tokio::task::spawn_blocking(move || caches::acquire(&root, &partition, bin, cache))
                .await
                .map_err(|e| e.to_string())??;
        Ok((env, Some(hold)))
    }
    /// mise's toolchain environment for a rustup-run tool: the Count's
    /// rustup home, and the Cargo home rustup installs into, apart from the
    /// run's own.
    fn rustup_env(&self, spec: &mut patchula_process::CommandSpec) -> Result<(), String> {
        spec.env
            .insert("RUSTUP_HOME".into(), self.rustup_home.as_os_str().into());
        let install_home = self.cache.join("tool-cargo");
        std::fs::create_dir_all(&install_home).map_err(|e| e.to_string())?;
        spec.env
            .insert("CARGO_HOME".into(), install_home.into_os_string());
        Ok(())
    }
    /// Install a call's tools with `mise install`, apart from running them,
    /// and record them as proven once mise has installed them: how the tool
    /// then exits says nothing about the install, so a failing run never
    /// leaves its toolchain to be cleared and installed again.
    async fn install(&self, driver: &Path, call: &Invocation) -> Result<(), Failure> {
        let mut spec = self.command(driver).await?;
        spec.timeout = tools::INSTALL_TIMEOUT;
        if let Run::Rustup(_) = call.descriptor.run {
            self.rustup_env(&mut spec)?;
        }
        spec.args.push("install".into());
        spec.args.extend(
            call.tools
                .iter()
                .map(|(tool, version)| format!("{tool}@{version}")),
        );
        self.executor
            .run(spec)
            .await
            .map_err(|failure| Failure::Tool {
                context: "mise install".into(),
                failure,
            })?;
        let tools = call.tools.clone();
        self.off_runtime(move |runner| runner.record_use(&tools))
            .await?;
        Ok(())
    }
    /// Run a tool. A failure the call's `refused` reads as a refusal
    /// becomes `Failure::Refused`, decided before any output is withheld.
    /// A run that held registry credentials otherwise fails showing none
    /// of its output, which may quote what a private registry answered:
    /// failure reasons reach reports, dashboards and public pages.
    async fn tool(&self, driver: &Path, call: Invocation) -> Result<Vec<u8>, Failure> {
        let bin = call.bin.name();
        let held = !call.held.scopes().is_empty();
        let refused = call.refused;
        let failure = match self.run_tool(driver, call).await {
            Ok(output) => return Ok(output),
            Err(failure) => failure,
        };
        if let (Some(refused), Failure::Tool { failure: run, .. }) = (refused, &failure)
            && let Some(why) = refused(run)
        {
            return Err(Failure::Refused(why.to_owned()));
        }
        Err(if held {
            held_failure(bin, &failure)
        } else {
            failure
        })
    }
    /// Hold the store shared with every one of the call's tools installed.
    /// Installing takes each tool's install lock first, then the store
    /// exclusively for a first use and shared for `mise install`, so it
    /// never runs unguarded, even after a `prune` between the checks.
    async fn hold_installed(
        &self,
        driver: &Path,
        call: &Invocation,
    ) -> Result<std::fs::File, Failure> {
        let store = tools::lock_store(&self.mise_data, false).await?;
        if self.installed(&call.tools) {
            return Ok(store);
        }
        drop(store);
        let _installing = tools::lock_installs(&self.mise_data, &call.tools).await?;
        if !self.installed(&call.tools) {
            let _store = tools::lock_store(&self.mise_data, true).await?;
            if !self.installed(&call.tools) {
                self.first_use(&call.tools).await?;
            }
        }
        let store = tools::lock_store(&self.mise_data, false).await?;
        if !self.installed(&call.tools) {
            self.install(driver, call).await?;
        }
        Ok(store)
    }
    async fn run_tool(&self, driver: &Path, call: Invocation) -> Result<Vec<u8>, Failure> {
        let _store = self.hold_installed(driver, &call).await?;
        let mut spec = self.command(driver).await?;
        if let Some(cwd) = &call.cwd {
            spec.cwd.clone_from(cwd);
        }
        // A tool whose answer is JSON is read whole.
        if call.descriptor.output == Output::Complete {
            spec.output_limit = JSON_LIMIT;
            spec.complete_output = true;
        }
        for (key, value) in &call.env {
            spec.env.insert(key.into(), value.into());
        }
        let (cache_env, mut caches) = self.use_caches(&call).await?;
        if let Some(hold) = &mut caches {
            hold.link(&driver.join("home"))?;
        }
        for (key, value) in cache_env {
            spec.env.insert(key.into(), value.into());
        }
        spec.args.push("exec".into());
        for (tool, version) in &call.tools {
            spec.args.push(format!("{tool}@{version}"));
        }
        spec.args.push("--".into());
        match call.descriptor.run {
            Run::Rustup(toolchain) => {
                let version = call
                    .tools
                    .iter()
                    .find(|(tool, _)| tool.as_str() == toolchain)
                    .map(|(_, version)| version.clone())
                    .ok_or("missing tool version")?;
                let cargo_home = spec
                    .env
                    .get(std::ffi::OsStr::new("CARGO_HOME"))
                    .ok_or("missing isolated Cargo home")?
                    .clone();
                self.rustup_env(&mut spec)?;
                let rustc = self.rustup.with_file_name("rustc");
                if rustc.is_file() {
                    spec.env.insert("RUSTC".into(), rustc.into_os_string());
                }
                spec.args.extend([
                    "env".into(),
                    format!("CARGO_HOME={}", cargo_home.to_string_lossy()),
                    self.rustup.to_string_lossy().into_owned(),
                    "run".into(),
                    version,
                    call.bin.name().to_owned(),
                ]);
            }
            Run::Direct => spec.args.push(call.bin.name().into()),
            Run::Mise => {
                // By its path: `mise exec` starts it with the sandbox's PATH.
                let mise = self.mise.to_string_lossy().into_owned();
                spec.args
                    .extend(["env".into(), "-u".into(), "MISE_NO_CONFIG".into(), mise]);
            }
            Run::Shell => spec.args.push("/bin/sh".into()),
        }
        spec.args.extend(call.args);
        spec.secrets = call.held.secrets().to_vec();
        let context = call.bin.name().to_owned();
        let output = self
            .executor
            .run(spec)
            .await
            .map_err(|failure| Failure::Tool { context, failure })?;
        // A successful run refreshes when its tools were last used.
        let tools = call.tools;
        self.off_runtime(move |runner| runner.record_use(&tools))
            .await?;
        Ok(output)
    }
}

/// The failure a tool that held registry credentials reports: how it
/// failed (a timeout or its exit status), never what it printed.
fn held_failure(bin: &str, failure: &Failure) -> Failure {
    use patchula_process::Failure as Run;
    let how = match failure {
        Failure::Tool { failure, .. } => match failure {
            Run::TimedOut { limit } => format!("it exceeded its {}s time limit", limit.as_secs()),
            Run::Exited { status, .. } => format!("it exited with {status}"),
            Run::Spawn { .. } => "it could not start".to_owned(),
            Run::OutputTooLarge => "its output exceeded the size limit".to_owned(),
            Run::Io(_) => "an I/O error".to_owned(),
        },
        // The runner's own failures, before the tool ran or around it,
        // hold nothing the tool printed.
        Failure::Text(text) => text.clone(),
        // A refusal is the runner's own finding and stays one.
        Failure::Refused(text) => return Failure::Refused(text.clone()),
    };
    Failure::Text(format!(
        "{bin} failed while it held registry credentials ({how}), so its output is not shown"
    ))
}

impl Generate for Runner {
    fn generate<'a>(
        &'a self,
        work: &'a Work<'a>,
        config: &'a Config,
    ) -> Pin<Box<dyn Future<Output = Result<Generated, Failure>> + Send + 'a>> {
        Box::pin(self.generate(work, config))
    }
}

/// Reads a refusal out of a failed run; see [`Invocation::refused`].
type Refused = fn(&patchula_process::Failure) -> Option<&'static str>;

/// One ecosystem tool invocation: the ecosystem's descriptor, the mise
/// tools it needs, the binary to run and the arguments to pass.
#[derive(Clone)]
struct Invocation {
    /// The ecosystem the call belongs to: its output and toolchain
    /// behavior, not the binary's name, decide how it runs.
    descriptor: &'static Tool,
    tools: Vec<(String, String)>,
    bin: caches::Bin,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
    /// The registry credentials the run receives and every secret it must
    /// never repeat. They decide its cache partition and whether a failure
    /// shows its output.
    held: credentials::Held,
    /// Whether a failure says the run stopped short of running code the
    /// repository or a package chose, and why, in the Count's own words.
    /// [`Runner::tool`] answers such a failure as `Failure::Refused(why)`.
    refused: Option<Refused>,
    /// Whether the run can fetch only from its ecosystem's well-known
    /// public registry, which lets it share the `public` cache partition
    /// when it holds no operator credentials.
    public: bool,
    args: Vec<String>,
}

fn validate_targets(
    work: &Work<'_>,
    config: &Config,
    files: &BTreeMap<String, String>,
) -> Result<(), String> {
    if work.targets.is_empty() {
        return Ok(());
    }
    let extraction =
        patchula_manager::Scanner::new(config)?.extract(&patchula_manager::all_read(files))?;
    let paths: BTreeSet<String> = files.keys().cloned().collect();
    for target in &work.targets {
        let leaf = target.file.rsplit('/').next().unwrap_or("");
        // A lockfile-only change must have moved the lock to its exact target.
        if roles::files(Manager::Cargo).locks.supported.contains(&leaf) {
            let moved =
                files
                    .get(target.file)
                    .zip(target.version)
                    .is_some_and(|(lock, requested)| {
                        cargo::crates_io_entries(lock, target.package)
                            .iter()
                            .any(|(locked, _)| same_release(locked, requested))
                    });
            if !moved {
                return Err(format!(
                    "lockfile did not resolve {} to requested version {}",
                    target.package,
                    target.version.unwrap_or("?")
                ));
            }
            continue;
        }
        // A lockfile-only npm package: no copy is left at the version it
        // moved from, and the target is installed.
        if leaf == "package-lock.json" {
            let versions = files
                .get(target.file)
                .map(|lock| node::npm_locked_versions(lock, target.package))
                .unwrap_or_default();
            let moved = target.version.is_some_and(|requested| {
                versions
                    .iter()
                    .any(|locked| same_release(locked, requested))
                    && !versions.contains(target.current)
            });
            if !moved {
                return Err(format!(
                    "lockfile did not resolve {} to requested version {}",
                    target.package,
                    target.version.unwrap_or("?")
                ));
            }
            continue;
        }
        // Any other Node lockfile has no reader to prove a move with.
        if node_locks().contains(&leaf) {
            return Err(format!(
                "the Count cannot read {} back to prove {} moved",
                target.file, target.package
            ));
        }
        // A chart's lock must record the version the update asked for.
        let chart_locks = if roles::files(Manager::Helm).manifests.contains(&leaf) {
            roles::files(Manager::Helm).locks.supported
        } else {
            &[]
        };
        for lock in chart_locks
            .iter()
            .filter_map(|lock| files.get(&context::join(directory(target.file), lock)))
        {
            let requested = target.version.or(target.value);
            let locked = patchula_manager::helm::locked(lock).unwrap_or_default();
            if let Some(requested) = requested
                && !locked.iter().any(|(package, version)| {
                    package == target.package
                        && (version == requested
                            || version.strip_prefix('v') == Some(requested)
                            || requested.strip_prefix('v') == Some(version.as_str()))
                })
            {
                return Err(format!(
                    "lockfile did not resolve {} to requested version {requested}",
                    target.package
                ));
            }
        }
        // A project's lock must resolve the version the update asked for,
        // or a newer one of its major version that another package in the
        // graph asks for.
        if leaf == patchula_manager::pkl::PKL_PROJECT
            && let Some(lock) = files.get(&context::join(
                directory(target.file),
                patchula_manager::pkl::PKL_PROJECT_LOCK,
            ))
            && let Some(requested) = target.version.or(target.value)
            && !pkl::locked(lock, target.package, requested)
        {
            return Err(format!(
                "lockfile did not resolve {} to requested version {requested}",
                target.package
            ));
        }
        // A manifest proves its declared target only for managers whose
        // ecosystem's descriptor says `validate_targets` reads declarations
        // back — the same mapping `job()` dispatches through.
        let manifest = Manager::ALL.iter().any(|manager| {
            ecosystem(*manager).is_some_and(|e| {
                matches!(
                    descriptor(e).proof,
                    Proof::Declared | Proof::DeclaredAndResolved
                )
            }) && roles::files(*manager).manifests.contains(&leaf)
        });
        if !manifest && !target.file.ends_with(".tf") {
            continue;
        }
        // A lockfile-only change leaves the declaration as it was, so the lock
        // alone has to show the target.
        let declared = match (target.value, target.version) {
            (Some(value), _) => value,
            (None, Some(_)) => target.current,
            (None, None) => continue,
        };
        // The registry is left out: it records where the lock says the package
        // came from, which the tool's own rewrite may state differently.
        let Some(dep) = extraction.dependencies.iter().find(|d| {
            d.file == target.file && d.package == target.package && d.current == *declared
        }) else {
            return Err(format!(
                "tool did not retain requested target {} in {}",
                target.package, target.file
            ));
        };
        // pnpm and Yarn locks are not read back (aube-lock.yaml is), so the unchanged-lockfile rule
        // checks them instead. Every lock this runner reads must prove the target.
        let unread = matches!(dep.manager, Manager::Npm | Manager::Bun)
            && nearest_dir(&paths, directory(target.file), &node_locks()).is_some_and(|dir| {
                ![Manager::Npm, Manager::Bun]
                    .iter()
                    .flat_map(|manager| roles::files(*manager).locks.readable.iter().copied())
                    .any(|leaf| paths.contains(&context::join(dir, leaf)))
            });
        if !unread
            && (ecosystem(dep.manager)
                .is_some_and(|e| descriptor(e).proof == Proof::DeclaredAndResolved)
                || (dep.source == Source::Terraform
                    && dep.kind == patchula_words::DependencyKind::Provider))
            && let Some(version) = target.version
            && !dep
                .resolved
                .as_deref()
                .is_some_and(|resolved| same_release(resolved, version))
        {
            return Err(format!(
                "lockfile did not resolve {} to requested version {version}",
                target.package
            ));
        }
    }
    Ok(())
}

/// The versions of `descriptor`'s tools for a run in `directory`: the
/// repository's pins over `defaults.toml`. Only the pins of those tools are
/// read and checked, so a bad pin for a tool the run does not use holds
/// nothing back.
fn versions(
    descriptor: &Tool,
    baseline: &BTreeMap<String, BaseFile>,
    directory: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut versions: BTreeMap<String, String> = BTreeMap::new();
    for tool in descriptor.tools {
        versions.insert((*tool).into(), default_version(tool)?.into());
    }
    if versions.is_empty() {
        return Ok(versions);
    }
    // mise reads `.tool-versions` below `mise.toml` and `.mise.toml` in the
    // same directory, and a deeper file over a shallower one; `upward`
    // orders the same way, so applying in order leaves the winner last.
    for path in upward(baseline, directory, &VERSION_FILES) {
        let blob = &baseline[path];
        for (name, pin) in mise::pins(path, &blob.content)? {
            let Some(slot) = versions.get_mut(name.as_str()) else {
                continue;
            };
            let version = match &pin {
                // A `.tool-versions` pin is its first word.
                mise::Pin::Words(words) => words.first().map(String::as_str),
                mise::Pin::Spec(spec) => spec
                    .as_str()
                    .or_else(|| spec.get("version").and_then(toml_edit::Item::as_str)),
            };
            let Some(version) = version else {
                if matches!(pin, mise::Pin::Spec(_)) {
                    return Err(format!("{name}: expected a version string or table"));
                }
                continue;
            };
            check_tool_version(&name, version)?;
            *slot = version.into();
        }
    }
    Ok(versions)
}
/// A repository's pin for a tool the runner knows, accepted only as a plain
/// version spec.
fn check_tool_version(tool: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
    {
        return Err(format!("{tool}: unsupported tool version"));
    }
    Ok(())
}
/// The pinned tool versions used when a repository does not pin its own,
/// parsed once: the file is embedded, so it cannot change between calls.
fn tool_defaults() -> Result<&'static toml_edit::Document<&'static str>, String> {
    static DEFAULTS: std::sync::OnceLock<Result<toml_edit::Document<&'static str>, String>> =
        std::sync::OnceLock::new();
    DEFAULTS
        .get_or_init(|| {
            toml_edit::Document::parse(include_str!("lockfiles/defaults.toml"))
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}
/// What `defaults.toml` pins for `tool`, which a repository without its own
/// pin gets.
fn default_version(tool: &str) -> Result<&'static str, String> {
    tool_defaults()?["tools"][tool]
        .as_str()
        .ok_or_else(|| format!("defaults.toml pins no {tool}"))
}
/// The mise configurations every tool's version is read from, at and
/// above its directory ([`versions`]).
const VERSION_FILES: [&str; 3] = [".tool-versions", "mise.toml", ".mise.toml"];

/// Whether the run of `ecosystem`'s jobs in `directory` may read `path`,
/// a file the checkout would materialize.
///
/// A tool's version comes from the mise configurations at and above its
/// directory. Beyond those, a tool reads only its own ecosystem's files,
/// but anywhere in the snapshot, as [`steers`] says: a workspace member, a
/// `file:../x` or a path dependency reaches a sibling project's manifest.
/// A lockfile of a tool that reads only its own project's lock, found at
/// or above the directory, is read only there; the rest (a Go module's
/// `go.sum` in a workspace, a Nix input's `flake.lock`, the npm locks of
/// a linked package) count wherever they are.
fn reads(work: &Work<'_>, ecosystem: Ecosystem, directory: &str, path: &str) -> bool {
    let leaf = patchula_manager::roles::leaf(path);
    let above = within(directory, contract::directory(path));
    if VERSION_FILES.contains(&leaf) && above {
        return true;
    }
    if ecosystem == Ecosystem::FluxBundle {
        return work.jobs.iter().any(|job| {
            job.ecosystem == ecosystem && job.directory == directory && job.package() == Some(path)
        });
    }
    Manager::ALL
        .iter()
        .filter(|manager| contract::ecosystem(**manager) == Some(ecosystem))
        .any(|manager| {
            let roles = patchula_manager::roles::eco_roles(*manager, path);
            if !(roles.read || roles.writable || roles.settings || roles.registry || roles.steers) {
                return false;
            }
            !roles::files(*manager).locks.project.contains(&leaf) || above
        })
}
fn materialized(path: &str) -> bool {
    let roles = patchula_manager::roles::roles(path);
    roles.writable || roles.read
}
/// The directory whose `.cargo` holds `path`, a Cargo configuration file.
fn directory_of_cargo_config(path: &str) -> &str {
    directory(directory(path))
}
/// Open `path` for writing, creating it and keeping what it holds: the
/// lock files and the partition use marker.
fn open_or_create(path: impl AsRef<Path>) -> std::io::Result<std::fs::File> {
    std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}
fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c,std::path::Component::Normal(s) if s != ".git"))
}
fn write(root: &Path, path: &str, content: &str) -> Result<(), String> {
    if !safe_path(path) {
        return Err("unsafe repository path".into());
    }
    let target = root.join(path);
    std::fs::create_dir_all(target.parent().ok_or("missing parent")?).map_err(|e| e.to_string())?;
    std::fs::write(target, content).map_err(|e| e.to_string())
}
fn remove(root: &Path, path: &str) -> Result<(), String> {
    if !safe_path(path) {
        return Err("unsafe repository path".into());
    }
    std::fs::remove_file(root.join(path)).map_err(|e| e.to_string())
}
/// Put the tree back to `files`, a `collect` of it: every file whose bytes
/// or mode differ is rewritten, and every file not in `files` removed.
fn restore(root: &Path, files: &BTreeMap<String, Blob>) -> Result<(), String> {
    let now = collect(root)?;
    for path in now.keys().filter(|path| !files.contains_key(*path)) {
        std::fs::remove_file(root.join(path)).map_err(|e| e.to_string())?;
    }
    for (path, blob) in files
        .iter()
        .filter(|(path, blob)| now.get(*path) != Some(blob))
    {
        if !safe_path(path) {
            return Err("unsafe repository path".into());
        }
        let target = root.join(path);
        std::fs::create_dir_all(target.parent().ok_or("missing parent")?)
            .map_err(|e| e.to_string())?;
        std::fs::write(&target, &blob.bytes).map_err(|e| e.to_string())?;
        set_mode(&target, blob.mode)?;
    }
    Ok(())
}
/// Give the file at `path` the permissions Git checks `mode` out with.
fn set_mode(path: &Path, mode: Mode) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = std::fs::Permissions::from_mode(match mode {
        Mode::Regular => 0o644,
        Mode::Executable => 0o755,
    });
    std::fs::set_permissions(path, permissions).map_err(|e| e.to_string())
}
/// The Git mode of a regular file with `metadata`: executable when its
/// owner may execute it, as Git reads it.
fn mode_of(metadata: &std::fs::Metadata) -> Mode {
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode() & 0o100 == 0 {
        Mode::Regular
    } else {
        Mode::Executable
    }
}
/// Read the regular file at `path` as a run left it. Anything else there,
/// or a file past the generated size limit, is an error.
fn read_blob(path: &Path) -> Result<Blob, String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if metadata.file_type().is_symlink() {
        return Err("tool produced a symbolic link".into());
    }
    if !metadata.is_file() {
        return Err("tool produced a special file".into());
    }
    if metadata.len() > GENERATED_LIMIT {
        return Err("generated file exceeds 16 MiB".into());
    }
    Ok(Blob {
        bytes: std::fs::read(path).map_err(|e| e.to_string())?,
        mode: mode_of(&metadata),
    })
}
/// The text files among `files`, for the readers that parse them.
fn texts(files: &BTreeMap<String, Blob>) -> BTreeMap<String, String> {
    files
        .iter()
        .filter_map(|(path, blob)| Some((path.clone(), blob.as_text()?.to_owned())))
        .collect()
}
/// [`collect`] on the blocking pool: a generated tree can hold many files,
/// and reading them must not stall the runtime's other work.
async fn collect_off_thread(root: &Path) -> Result<BTreeMap<String, Blob>, String> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || collect(&root))
        .await
        .map_err(|e| e.to_string())?
}
/// Every file in the shared tree, with its bytes and mode, past the
/// directories its tools fill that never enter a commit.
fn collect(root: &Path) -> Result<BTreeMap<String, Blob>, String> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Blob>) -> Result<(), String> {
        for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if matches!(
                entry.file_name().to_str(),
                Some("node_modules" | ".terraform" | "target" | ".git" | ".yarn" | ".aube")
            ) {
                continue;
            }
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() {
                walk(root, &path, files)?;
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_str()
                .ok_or("non UTF-8 path")?
                .to_owned();
            files.insert(relative, read_blob(&path)?);
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files)?;
    Ok(files)
}

#[cfg(test)]
mod tests;

/// The default checksum transport: a network client built on first use, so a
/// runner that never touches a Gradle wrapper needs no network setup.
struct NetworkTransport;
impl patchula_http::Transport for NetworkTransport {
    fn send(&self, request: reqwest::Request) -> patchula_http::Exchange<'_> {
        Box::pin(async move {
            static NETWORK: std::sync::OnceLock<Option<patchula_http::Network>> =
                std::sync::OnceLock::new();
            let network = NETWORK
                .get_or_init(|| patchula_http::Network::new().ok())
                .as_ref()
                .ok_or(patchula_http::Error::Configuration)?;
            network.send(request).await
        })
    }
}
