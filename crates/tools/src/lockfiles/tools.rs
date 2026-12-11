//! The runner's tool store: one mise data directory for every lockfile tool,
//! separate from the operator's own mise installs and kept across runs.
//! Usage is recorded per `tool@version`, so `prune` can remove versions no
//! run has needed recently, and `install` can prewarm the pinned defaults.
use super::*;

const USAGE: &str = "patchula-usage.json";
/// `tool@version`s already seeded from the user's mise installs. Each is seeded
/// at most once, so a copy that fails falls back to a normal install.
const SEEDED: &str = "patchula-seeded.json";
/// Held shared while a tool runs and exclusive while versions are removed, by
/// every process using the store, so no run loses a tool it is using.
const STORE_LOCK: &str = "patchula-store.lock";
/// Held exclusive while the usage record is rewritten.
const USAGE_LOCK: &str = "patchula-usage.lock";
/// One lock file per `tool@version`, held exclusive by whoever clears and
/// installs it, in every process using the store, so no two runs install
/// one version at once or clear each other's install.
const INSTALL_LOCKS: &str = "patchula-install-locks";
/// Tools whose mise installs are relocatable, so a hard-linked copy works from
/// the Count's store. Python, Ruby and PHP builds embed their install path,
/// .NET versions share one SDK root, and Rust goes through rustup.
const SEEDABLE: &[&str] = &["node", "go", "bun", "aube", "yarn", "uv", "terraform"];
/// Time allowed for installing tools. Some hosts are slow: static-php.dev
/// served about 44 KB/s when measured.
pub(super) const INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Time allowed for a mise install or uninstall run outside a tool call,
/// which may install every pinned default at once.
const MISE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(INSTALL_TIMEOUT.as_secs() * 2);

/// Where packslip installs the pinned mise in the store, one directory per
/// version, when the host has no mise of its own.
const STORE_MISE: &str = "patchula-mise";
/// Tokens packslip reads for GitHub's API.
const GITHUB_TOKENS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
/// The signer fingerprint mise publishes for its packslip releases.
const MISE_SIGNER: &str = "ps1_nlhmwtfeufglxv5myvwvronk7a";

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|file| file.is_file())
    })
}

fn store_mise(tools: &Path) -> Option<PathBuf> {
    let mise = tools
        .join(STORE_MISE)
        .join(default_version("mise").ok()?)
        .join("bin/mise");
    mise.is_file().then_some(mise)
}

/// packslip installs only beneath directories no one but their owner (the
/// installing user or root) can write, unless they carry the sticky bit. A
/// volume provisioned with a world-writable root, as Kubernetes local
/// volumes often are, fails that, so each directory above `dir` that `uid`,
/// the Count's own user, owns loses group and world write. One another user
/// owns, such as a volume root a storage driver creates for root and fsGroup
/// makes group-writable, cannot be changed: the error names it and the fix.
#[cfg(unix)]
pub(super) fn tighten_ancestors(dir: &Path, uid: u32) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = dir.canonicalize().map_err(|e| e.to_string())?;
    for ancestor in dir.ancestors() {
        let meta = std::fs::metadata(ancestor)
            .map_err(|error| format!("{}: {error}", ancestor.display()))?;
        let mode = meta.mode();
        if mode & 0o022 == 0 || mode & 0o1000 != 0 {
            continue;
        }
        if meta.uid() != uid {
            return Err(format!(
                "{} is owned by uid {} and others can write it, so packslip will not install mise beneath it; give it to the server's user (uid {uid}), for example with `chown {uid}` in an initContainer, or remove its group and world write",
                ancestor.display(),
                meta.uid()
            ));
        }
        std::fs::set_permissions(ancestor, std::fs::Permissions::from_mode(mode & 0o7755))
            .map_err(|e| format!("{}: {e}", ancestor.display()))?;
        tracing::info!(
            directory = %ancestor.display(),
            "removed group and world write so packslip installs mise beneath it"
        );
    }
    Ok(())
}

/// Make sure a host without mise has the pinned one: with packslip on PATH,
/// install mise into the tool store, verified against mise's signer. Returns
/// the mise lockfile tools will run with, or `None` when there is no mise and
/// no packslip to install it.
pub async fn bootstrap_mise(tools: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(mise) = on_path("mise") {
        return Ok(Some(mise));
    }
    let Some(packslip) = on_path("packslip") else {
        return Ok(store_mise(tools));
    };
    install_mise(&SystemExecutor, &packslip, tools)
        .await
        .map(Some)
}

pub(super) async fn install_mise(
    executor: &dyn Executor,
    packslip: &Path,
    tools: &Path,
) -> Result<PathBuf, String> {
    // Replicas sharing a volume, or a server beside `patchula tools install`,
    // may bootstrap at once: whoever waited finds the finished install.
    let _store = lock_store(tools, true).await?;
    if let Some(mise) = store_mise(tools) {
        return Ok(mise);
    }
    let version = default_version("mise")?;
    let root = tools.join(STORE_MISE);
    let install = root.join(version);
    // packslip refuses to replace a tree a failed attempt left unmarked.
    if install.exists() {
        std::fs::remove_dir_all(&install).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    // packslip keeps its download cache and trust state under HOME and its
    // temporary files under TMPDIR; the pin is passed on every install, so
    // neither needs to outlive it. Both live in the store rather than the
    // system temporary directory, which packslip refuses whenever others can
    // write it without the sticky bit, as a Kubernetes emptyDir with an
    // fsGroup allows.
    let mut scratch = tempfile::Builder::new();
    scratch.prefix(".packslip-");
    // Private whatever the umask: packslip refuses a HOME others can write.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let home = scratch.tempdir_in(&root).map_err(|e| e.to_string())?;
    let temp = home.path().join("tmp");
    std::fs::create_dir(&temp).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata(home.path())
            .map_err(|e| e.to_string())?
            .uid();
        tighten_ancestors(&root, uid)?;
    }
    let spec = patchula_process::CommandSpec {
        program: packslip.into(),
        args: vec![
            "install".into(),
            "github.com/jdx/mise".into(),
            "--version".into(),
            version.into(),
            "--pin".into(),
            MISE_SIGNER.into(),
            "--install-dir".into(),
            install.to_string_lossy().into_owned(),
            "--bin-dir".into(),
            root.join("bin").to_string_lossy().into_owned(),
        ],
        cwd: home.path().into(),
        // A token only raises GitHub's limit for anonymous API requests, which
        // hosts behind a shared address can run out of.
        env: [
            ("PATH", Some("/usr/local/bin:/usr/bin:/bin".into())),
            ("HOME", Some(home.path().as_os_str().into())),
            ("TMPDIR", Some(temp.as_os_str().into())),
            ("NO_COLOR", Some("1".into())),
        ]
        .into_iter()
        .chain(GITHUB_TOKENS.map(|key| (key, std::env::var_os(key))))
        .filter_map(|(key, value)| Some((key.into(), value?)))
        .collect(),
        secrets: GITHUB_TOKENS
            .iter()
            .filter_map(|key| std::env::var(key).ok())
            .collect(),
        timeout: INSTALL_TIMEOUT,
        output_limit: super::process::OUTPUT_LIMIT,
        complete_output: false,
    };
    executor.run(spec).await.map_err(|e| {
        format!(
            "packslip could not install mise {version}: {}",
            plain(&e.to_string())
        )
    })?;
    let mise = store_mise(tools)
        .ok_or_else(|| format!("packslip installed mise {version} without bin/mise"))?;
    drop(home);
    // Only the pinned version is ever started, so earlier ones are removed,
    // with any scratch an interrupted install left.
    for entry in std::fs::read_dir(&root)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        if entry.path().is_dir() && entry.file_name() != "bin" && entry.file_name() != *version {
            std::fs::remove_dir_all(entry.path()).map_err(|e| e.to_string())?;
        }
    }
    Ok(mise)
}

/// packslip's error report on one line, without its colours or the source
/// location after it.
fn plain(error: &str) -> String {
    let mut text = String::new();
    let mut chars = error.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else {
            text.push(c);
        }
    }
    let report = text.split("Location:").next().unwrap_or_default();
    report.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `PATCHULA_TOOLS_DIR`, or `tools/` beside the worktrees in the cache directory.
pub fn tools_dir(workspace: &Path) -> PathBuf {
    std::env::var_os("PATCHULA_TOOLS_DIR")
        .map_or_else(|| workspace.with_file_name("tools"), PathBuf::from)
}

fn lock_file(dir: &Path, name: &str) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    open_or_create(dir.join(name)).map_err(|e| e.to_string())
}

/// Lock the store for a tool run (shared) or a removal (exclusive), waiting
/// off the async runtime while another process holds it.
pub(super) async fn lock_store(dir: &Path, exclusive: bool) -> Result<std::fs::File, String> {
    let file = lock_file(dir, STORE_LOCK)?;
    tokio::task::spawn_blocking(move || {
        if exclusive {
            file.lock()
        } else {
            file.lock_shared()
        }
        .map(|()| file)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("cannot lock the tool store: {e}"))
}

/// Lock each of `tools` for installing, in sorted spec order so two calls
/// that share tools cannot deadlock, waiting off the async runtime. Taken
/// before the store lock, never while holding it.
pub(super) async fn lock_installs(
    dir: &Path,
    tools: &[(String, String)],
) -> Result<Vec<std::fs::File>, String> {
    let specs: BTreeSet<String> = tools
        .iter()
        .map(|(tool, version)| format!("{tool}@{version}"))
        .collect();
    let dir = dir.join(INSTALL_LOCKS);
    tokio::task::spawn_blocking(move || {
        specs
            .iter()
            .map(|spec| {
                // A spec holds `/` and `:`; its hash is a plain file name.
                let file = lock_file(&dir, &format!("{}.lock", hash(spec.as_bytes())))?;
                file.lock()
                    .map_err(|e| format!("cannot lock {spec} for installing: {e}"))?;
                Ok(file)
            })
            .collect()
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Whether mise installed `tool` in the store `dir` through a plugin
/// backend (`patchula_mise::plugin_backend`), which no mise of the Count
/// runs: such an install may not work without its plugin (a vfox Yarn
/// leaves its binary where only the plugin's hook finds it), so it counts
/// as missing. Only a registry shorthand, never a `backend:tool`, has one.
fn plugin_installed(dir: &Path, tool: &str) -> bool {
    !tool.contains(':')
        && std::fs::read_to_string(dir.join("installs").join(tool).join(".mise.backend.toml"))
            .ok()
            .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
            .and_then(|doc| doc.get("full")?.as_str().map(patchula_mise::plugin_backend))
            .unwrap_or(false)
}

/// The usage record, empty when there is none. A record that cannot be
/// read or parsed also reads as empty, which makes every tool unproven, so
/// it is logged.
fn read_usage(dir: &Path) -> BTreeMap<String, i64> {
    let path = dir.join(USAGE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "tool usage record is unreadable");
            return BTreeMap::new();
        }
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        tracing::warn!(%error, path = %path.display(), "tool usage record is corrupt");
        BTreeMap::new()
    })
}
fn write_usage(dir: &Path, usage: &BTreeMap<String, i64>) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let temp = dir.join(format!("{USAGE}.tmp"));
    std::fs::write(&temp, serde_json::to_vec(usage).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    std::fs::rename(temp, dir.join(USAGE)).map_err(|e| e.to_string())
}

/// Every pinned default the runner installs and keeps: each descriptor's
/// install specs, in `Ecosystem` order.
pub(super) fn defaults() -> Result<Vec<(String, String)>, String> {
    let doc = tool_defaults()?;
    Ok(descriptors()
        .flat_map(|tool| tool.install_specs(doc))
        .collect())
}

/// Recreate `from` at `to` with hard links, keeping symlinks as symlinks. The
/// copy shares the user's files but is the Count's own directory: removing it
/// never touches the original. Symlinks must resolve inside `root`, the version
/// directory being copied: relative ones are kept, absolute ones (mise's own
/// `.mise-bins`) are pointed at the same file under `published`, where the copy
/// will live. Any other link refuses the copy.
#[cfg(unix)]
fn link_tree(root: &Path, published: &Path, from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let link = std::fs::read_link(&source)?;
            let resolved = from.join(&link).canonicalize().ok();
            let inside = resolved
                .as_deref()
                .and_then(|path| path.strip_prefix(root).ok());
            let link = match inside {
                Some(_) if link.is_relative() => link,
                Some(rest) => published.join(rest),
                None => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        format!("{} links outside the install", source.display()),
                    ));
                }
            };
            std::os::unix::fs::symlink(link, &target)?;
        } else if kind.is_dir() {
            link_tree(root, published, &source, &target)?;
        } else {
            std::fs::hard_link(&source, &target)?;
        }
    }
    Ok(())
}

impl Runner {
    /// Before downloading a tool, borrow the user's own mise install of the
    /// same version when there is one: hard links make it instant and use no
    /// extra disk. Only relocatable tools, only once per version, and only
    /// when both stores are on one filesystem; otherwise mise installs it.
    /// Callers hold the store exclusively, which also orders the seeded
    /// record's writes.
    #[cfg(unix)]
    pub(super) fn seed(&self, tools: &[(String, String)]) {
        let Some(source) = &self.seed else {
            return;
        };
        if source == &self.mise_data {
            return;
        }
        let path = self.mise_data.join(SEEDED);
        let mut seeded: BTreeSet<String> = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut changed = false;
        for (tool, version) in tools {
            let spec = format!("{tool}@{version}");
            if !SEEDABLE.contains(&tool.as_str())
                || seeded.contains(&spec)
                || plugin_installed(source, tool)
            {
                continue;
            }
            let installs = source.join("installs").join(tool);
            let Ok(from) = installs.join(version).canonicalize() else {
                continue;
            };
            let to = self.mise_data.join("installs").join(tool);
            // A version that resolves outside its tool's directory lives in a
            // root shared with other versions, which a copy cannot reproduce.
            let own = installs
                .canonicalize()
                .is_ok_and(|dir| from.starts_with(dir));
            if !own || !from.is_dir() || to.join(version).exists() {
                continue;
            }
            seeded.insert(spec.clone());
            changed = true;
            // Build the copy where only this process writes, then publish it in
            // one rename. Another run seeding the same version either finishes
            // first, and this rename fails, or finds a complete install.
            let staging = to.join(format!(".patchula-seed-{}-{version}", std::process::id()));
            // The tool's backend metadata goes first: once the version is
            // published, mise treats it as installed, so nothing may fail after.
            let linked = std::fs::create_dir_all(&to)
                .and_then(|()| link_tree(&from, &to.join(version), &from, &staging))
                .and_then(|()| {
                    let backend = installs.join(".mise.backend.toml");
                    if backend.is_file() && !to.join(".mise.backend.toml").exists() {
                        std::fs::copy(backend, to.join(".mise.backend.toml")).map(drop)
                    } else {
                        Ok(())
                    }
                })
                .and_then(|()| std::fs::rename(&staging, to.join(version)));
            match linked {
                Ok(()) => tracing::info!(tool = %spec, "seeded from the user's mise install"),
                Err(error) => {
                    let _ = std::fs::remove_dir_all(&staging);
                    tracing::debug!(tool = %spec, %error, "not seeded; mise will install it");
                }
            }
        }
        if changed {
            let write = std::fs::create_dir_all(&self.mise_data).and_then(|()| {
                std::fs::write(&path, serde_json::to_vec(&seeded).expect("set serializes"))
            });
            if let Err(error) = write {
                tracing::warn!(%error, "seeded tools were not recorded");
            }
        }
    }
    #[cfg(not(unix))]
    pub(super) fn seed(&self, _: &[(String, String)]) {}
    /// Whether every `tool@version` has been installed and recorded, so a
    /// call needs no `mise install`; pruning forgets versions as it removes
    /// them.
    pub(super) fn installed(&self, tools: &[(String, String)]) -> bool {
        let usage = read_usage(&self.mise_data);
        tools.iter().all(|(tool, version)| {
            usage.contains_key(&format!("{tool}@{version}"))
                && !plugin_installed(&self.mise_data, tool)
        })
    }
    /// Remove every install of a tool mise installed through a plugin
    /// backend, and forget its versions' use, so mise installs it again from
    /// the next backend. The caller holds the store exclusively.
    fn clear_plugin_installs(&self, tools: &[(String, String)]) {
        for (tool, _) in tools {
            if !plugin_installed(&self.mise_data, tool) {
                continue;
            }
            let dir = self.mise_data.join("installs").join(tool);
            if let Err(error) = std::fs::remove_dir_all(&dir) {
                tracing::warn!(%error, %tool, "plugin backend install was not removed");
                continue;
            }
            tracing::info!(%tool, "removed an install made through a plugin backend");
            let _file = match lock_file(&self.mise_data, USAGE_LOCK)
                .and_then(|file| file.lock().map(|()| file).map_err(|e| e.to_string()))
            {
                Ok(file) => file,
                Err(error) => {
                    tracing::warn!(%error, "tool usage was not updated");
                    continue;
                }
            };
            let mut usage = read_usage(&self.mise_data);
            usage.retain(|spec, _| spec.rsplit_once('@').map(|(name, _)| name) != Some(tool));
            if let Err(error) = write_usage(&self.mise_data, &usage) {
                tracing::warn!(%error, "tool usage was not updated");
            }
        }
    }
    /// Uninstall versions never recorded. An install cut short (a timeout, a
    /// crash) can leave a directory mise treats as installed but that holds
    /// no binaries; only a `mise install` that finished proves it complete.
    /// Rust goes through rustup, and the pinned mise package is also what
    /// version lookups run, which install it without recording a use, so
    /// neither is ever uninstalled here.
    pub(super) async fn clear_unproven(&self, tools: &[(String, String)]) {
        let usage = read_usage(&self.mise_data);
        for (tool, version) in tools {
            let spec = format!("{tool}@{version}");
            if tool != "rust"
                && tool != patchula_mise_run::PACKAGE
                && !usage.contains_key(&spec)
                && let Err(error) = self.mise(vec!["uninstall".into(), spec]).await
                && !error.contains("is not installed")
            {
                tracing::warn!(%error, "unproven tool install was not removed");
            }
        }
    }
    pub(super) fn record_use(&self, tools: &[(String, String)]) {
        let _file = match lock_file(&self.mise_data, USAGE_LOCK)
            .and_then(|file| file.lock().map(|()| file).map_err(|e| e.to_string()))
        {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(%error, "tool usage was not recorded");
                return;
            }
        };
        let mut usage = read_usage(&self.mise_data);
        let now = chrono::Utc::now().timestamp();
        for (tool, version) in tools {
            usage.insert(format!("{tool}@{version}"), now);
        }
        if let Err(error) = write_usage(&self.mise_data, &usage) {
            tracing::warn!(%error, "tool usage was not recorded");
        }
    }
    /// Run `work` on the blocking pool with a clone of this runner: the
    /// tool store's file locks and I/O must not stall the async runtime.
    pub(super) async fn off_runtime(
        &self,
        work: impl FnOnce(&Runner) + Send + 'static,
    ) -> Result<(), String> {
        let runner = self.clone();
        tokio::task::spawn_blocking(move || work(&runner))
            .await
            .map_err(|e| e.to_string())
    }
    /// The directory this runner installs tools into.
    pub fn tools(&self) -> &Path {
        &self.mise_data
    }
    /// Find the mise every tool runs through, installing the pinned one
    /// when the host has none. Called before any store lock is taken, since
    /// the install takes the store exclusively; a failed install fails
    /// this call, and the next one tries again.
    pub(super) async fn ready_mise(&self) -> Result<(), String> {
        self.mise.path().await.map(drop)
    }
    async fn mise(&self, args: Vec<String>) -> Result<(), String> {
        let driver = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut spec = self.command(driver.path()).await?;
        spec.timeout = MISE_TIMEOUT;
        spec.args.extend(args);
        self.executor
            .run(spec)
            .await
            .map(|_| ())
            .map_err(|e| format!("mise: {e}"))
    }
    /// Ready `tools` for a first use: clear installs made through a plugin
    /// backend and what an unfinished install left, and seed from the
    /// user's store. The caller holds the store
    /// exclusively, so no run loses a tool.
    pub(super) async fn first_use(&self, tools: &[(String, String)]) -> Result<(), String> {
        let cleared = tools.to_vec();
        self.off_runtime(move |runner| runner.clear_plugin_installs(&cleared))
            .await?;
        self.clear_unproven(tools).await;
        let tools = tools.to_vec();
        self.off_runtime(move |runner| runner.seed(&tools)).await
    }
    /// Install the pinned default toolchains, e.g. while building an image,
    /// holding their install locks and the store exclusively throughout,
    /// in the order `hold_installed` takes them.
    pub async fn prewarm(&self) -> Result<Vec<String>, String> {
        self.ready_mise().await?;
        let tools = defaults()?;
        let _installing = lock_installs(&self.mise_data, &tools).await?;
        let _store = lock_store(&self.mise_data, true).await?;
        self.first_use(&tools).await?;
        let specs: Vec<String> = tools.iter().map(|(t, v)| format!("{t}@{v}")).collect();
        let mut args = vec!["install".to_string()];
        args.extend(specs.iter().cloned());
        self.mise(args).await?;
        self.off_runtime(move |runner| runner.record_use(&tools))
            .await?;
        Ok(specs)
    }
    /// Uninstall tool versions no run has used for `days`; pinned defaults stay.
    /// The nix store holds only fetched flake inputs and is emptied every time.
    pub async fn prune(&self, days: i64) -> Result<Vec<String>, String> {
        self.ready_mise().await?;
        let cutoff = chrono::Utc::now().timestamp() - days * 86_400;
        let keep: BTreeSet<String> = defaults()?
            .iter()
            .map(|(t, v)| format!("{t}@{v}"))
            .collect();
        let stale = {
            let _store = lock_store(&self.mise_data, true).await?;
            let stale: Vec<String> = read_usage(&self.mise_data)
                .into_iter()
                .filter(|(spec, used)| *used < cutoff && !keep.contains(spec))
                .map(|(spec, _)| spec)
                .collect();
            for spec in &stale {
                self.mise(vec!["uninstall".into(), spec.clone()]).await?;
            }
            // The usage lock waits off the async runtime, as every store
            // lock does.
            let dir = self.mise_data.clone();
            tokio::task::spawn_blocking(move || {
                let file = lock_file(&dir, USAGE_LOCK)?;
                file.lock().map_err(|e| e.to_string())?;
                let mut usage = read_usage(&dir);
                for spec in &stale {
                    usage.remove(spec);
                }
                write_usage(&dir, &usage)?;
                Ok::<_, String>(stale)
            })
            .await
            .map_err(|e| e.to_string())??
        };
        // nix store gc runs as a tool, after the store lock is released, and
        // leaves paths a running nix holds.
        let mut pruned = stale;
        if self.prune_nix().await? {
            pruned.push("nix store".into());
        }
        Ok(pruned)
    }
}
