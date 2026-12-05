//! Persistent, partitioned caches for the package data lockfile tools
//! download, under `tool-caches/` in the runner's cache directory.
//!
//! Each tool's cache lives in one of three partitions, chosen in
//! `Runner::use_caches`:
//!
//! - `private-<hash>` when the run receives registry credentials, keyed by
//!   the sorted `Credential::scope()`s of those entries, so packages fetched
//!   with one installation's credentials never reach another's cache.
//! - `public`, shared by every installation and the CLI, when the run holds
//!   no credentials and every file it can read decided public-only.
//! - `installation-<id>` for every other run without credentials: one that
//!   might fetch private content keeps it in its installation's partition,
//!   where no other installation can pick it up.
//!
//! There is no read-only lower layer: a private run does not touch
//! `public`, since a public package of the same name could then satisfy it
//! without the private feed (dependency confusion), and a stale proxy
//! listing could resolve `latest` wrong. A private partition warms after
//! its first run. Repositories that commit their own credentials are
//! refused upstream, so nothing credentialed enters `public`.
//!
//! A run holds its partition's lock file, `tool-caches/<name>.lock`, shared,
//! so eviction never removes a partition in use. Tools whose caches document
//! concurrent use (Cargo's package cache, the Go module cache, npm's cacache,
//! uv's cache) share a partition freely; for the rest an exclusive
//! `<partition>/<tool>.lock` serialises them.
//!
//! A tool whose cache no variable moves on its own gets the partition's
//! directory linked into its per-run HOME for the run instead: `mise lock`
//! shares only mise's download store this way, and keeps the rest of its
//! cache in the run.
use super::*;
use std::time::{Duration, SystemTime};

/// The partitions' directory inside the runner's cache.
pub(super) const ROOT: &str = "tool-caches";
const PUBLIC: &str = "public";
/// The file inside a partition whose mtime records its last use.
const USED: &str = ".used";
/// A partition unused for this long is pruned.
const AGE: Duration = Duration::from_secs(14 * 86_400);
/// How often one process prunes each root, at most.
const EVERY: Duration = Duration::from_secs(3600);

/// A tool binary a lockfile run executes: the name `mise exec` runs and
/// its persistent-cache wiring, declared once so a rename cannot silently
/// drop the cache partition or the tool's environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Bin {
    Cargo,
    Go,
    Npm,
    Aube,
    Bun,
    Yarn,
    Composer,
    Uv,
    Poetry,
    Pdm,
    Bundle,
    Terraform,
    Nix,
    Apm,
    ActionsLock,
    Mise,
    Flux,
    Helm,
    Pkl,
}

/// One binary's cache wiring, or `None` for a tool with no cache to keep.
#[derive(Clone, Copy)]
pub(super) struct Cache {
    /// `(ENV_VAR, partition-relative directory)` pairs placing the cache.
    env: &'static [(&'static str, &'static str)],
    /// `(HOME-relative path, partition-relative directory)` pairs: a cache
    /// directory the tool keeps at a fixed place under its HOME, linked to
    /// the partition for the run (`Hold::link`).
    links: &'static [(&'static str, &'static str)],
    /// Take the partition's `<bin>.lock` exclusively while it runs.
    serial: bool,
}

impl Bin {
    /// The binary's name on the command line.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Go => "go",
            Self::Npm => "npm",
            Self::Aube => "aube",
            Self::Bun => "bun",
            Self::Yarn => "yarn",
            Self::Composer => "composer",
            Self::Uv => "uv",
            Self::Poetry => "poetry",
            Self::Pdm => "pdm",
            Self::Bundle => "bundle",
            Self::Terraform => "terraform",
            Self::Nix => "nix",
            Self::Apm => "apm",
            Self::ActionsLock => "gh-actions-lock",
            Self::Mise => "mise",
            Self::Flux => "flux",
            Self::Helm => "helm",
            Self::Pkl => "pkl",
        }
    }
    /// The program `Run::Direct` starts: the binary itself, except Poetry
    /// and PDM, which only ever run under the Count's launchers, through
    /// Python.
    pub(super) fn program(self) -> &'static str {
        match self {
            Self::Poetry | Self::Pdm => "python",
            other => other.name(),
        }
    }
    /// How the binary's cache is wired, keyed by the binary itself rather
    /// than a string a call site could rename.
    pub(super) fn cache(self) -> Option<Cache> {
        let cache = |env, serial| Cache {
            env,
            links: &[],
            serial,
        };
        Some(match self {
            // Documented concurrent-safe caches, shared freely within a
            // partition: Cargo locks its package cache itself, the Go module
            // cache is designed for concurrent use, and so are npm's cacache
            // and uv's cache. Cargo keeps credentials out of CARGO_HOME;
            // tokens are env vars.
            Self::Cargo => cache(&[("CARGO_HOME", "cargo")], false),
            Self::Go => cache(&[("GOMODCACHE", "gomod")], false),
            Self::Npm => cache(&[("NPM_CONFIG_CACHE", "npm")], false),
            Self::Uv => cache(&[("UV_CACHE_DIR", "uv")], false),
            // No documented concurrency guarantee: one run at a time per
            // partition.
            Self::Aube => cache(
                &[
                    ("AUBE_CACHE_DIR", "aube/cache"),
                    ("AUBE_STORE_DIR", "aube/store"),
                ],
                true,
            ),
            Self::Bun => cache(&[("BUN_INSTALL_CACHE_DIR", "bun")], true),
            Self::Yarn => cache(&[("YARN_GLOBAL_FOLDER", "yarn")], true),
            Self::Composer => cache(&[("COMPOSER_CACHE_DIR", "composer")], true),
            Self::Poetry => cache(&[("POETRY_CACHE_DIR", "poetry")], true),
            Self::Pdm => cache(&[("PDM_CACHE_DIR", "pdm")], true),
            Self::Bundle => cache(&[("BUNDLE_USER_CACHE", "bundler")], true),
            // Chart repository indexes and downloaded charts.
            Self::Helm => cache(&[("HELM_CACHE_HOME", "helm")], true),
            // Only mise's download store, `$MISE_CACHE_DIR/downloads-cas`,
            // which mise keys by URL and request headers (revalidated with
            // the server) or by a checksum together with the URL that served
            // it, and hashes again before use: a planted download cannot pose
            // as another URL's. Its version listings and release metadata are
            // keyed by tool name, not by every option that steers them
            // (`api_url`), so they stay in the run's own cache. No variable
            // moves the store alone, so it is linked under the run's
            // `XDG_CACHE_HOME` (`sandbox_env`'s `HOME/cache`). mise documents
            // no concurrency guarantee for it.
            Self::Mise => Cache {
                env: &[],
                links: &[("cache/mise/downloads-cas", "mise/downloads-cas")],
                serial: true,
            },
            // Terraform's `providers lock` keeps no package cache, nix and
            // apm keep their own, `flux install --export` prints embedded
            // manifests, and `pkl project resolve` runs with `--no-cache`:
            // it reads only package metadata.
            Self::Terraform
            | Self::Nix
            | Self::Apm
            | Self::ActionsLock
            | Self::Flux
            | Self::Pkl => {
                return None;
            }
        })
    }
}

/// A tool-cache partition: the directory a run's package data lives in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Partition {
    /// `public`: shared by every installation and the CLI.
    Public,
    /// `private-<hash>`: runs holding credentials, keyed by the hash of
    /// their scopes.
    Private(String),
    /// `installation-<id>`: one installation's own partition.
    Installation(String),
}

impl Partition {
    /// The partition credentialed runs holding `scopes` share, keyed by the
    /// scopes alone, never their secrets. The name is not a secret either —
    /// installation scopes are guessable — so a partition is protected by
    /// what it holds, not by being unfindable. Runs without credentials
    /// choose between `public` and their installation's partition by what
    /// they can fetch, in `Runner::use_caches`.
    pub(super) fn private(scopes: &[String]) -> Self {
        Self::Private(hash(scopes.join("\n").as_bytes()))
    }
    /// The partition a directory name denotes, or `None` for one no run
    /// creates.
    fn parse(name: &str) -> Option<Self> {
        if name == PUBLIC {
            return Some(Self::Public);
        }
        if let Some(scope) = name.strip_prefix("private-") {
            return Some(Self::Private(scope.into()));
        }
        name.strip_prefix("installation-")
            .map(|id| Self::Installation(id.into()))
    }
}

impl std::fmt::Display for Partition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Public => f.write_str(PUBLIC),
            Self::Private(scope) => write!(f, "private-{scope}"),
            Self::Installation(id) => write!(f, "installation-{id}"),
        }
    }
}

/// The locks a run holds on its partition, dropped when it finishes, and
/// the links it placed in the run's HOME, removed first.
pub(super) struct Hold {
    dir: PathBuf,
    links: &'static [(&'static str, &'static str)],
    linked: Vec<PathBuf>,
    _shared: std::fs::File,
    _serial: Option<std::fs::File>,
}

impl Hold {
    /// Link the partition's directories into the run's `home`, replacing
    /// whatever an earlier run in the same driver left there, until the
    /// hold drops.
    pub(super) fn link(&mut self, home: &Path) -> Result<(), String> {
        for (at, target) in self.links {
            let path = home.join(at);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
                Ok(_) => std::fs::remove_file(&path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
            .map_err(|e| e.to_string())?;
            symlink(&self.dir.join(target), &path).map_err(|e| e.to_string())?;
            self.linked.push(path);
        }
        Ok(())
    }
}

impl Drop for Hold {
    /// A link outlives no hold: once the partition is released it may be
    /// evicted, or the next run in the driver may choose another one.
    fn drop(&mut self) {
        for path in &self.linked {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn symlink(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(windows)]
fn symlink(target: &Path, path: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, path)
}

/// Open (creating) `path` and lock it; a run's shared hold keeps eviction out,
/// a serial tool's exclusive one serialises the partition between its runs.
/// Eviction removes a lock file while holding it exclusively, so between
/// open and flock the path may have been deleted and recreated: a lock
/// taken on the removed inode guards nothing. When the path no longer
/// names the file held, it is dropped and the current one is taken.
fn lock(path: &Path, exclusive: bool) -> Result<std::fs::File, String> {
    for _ in 0..8 {
        let file = open_or_create(path).map_err(|e| e.to_string())?;
        if exclusive {
            file.lock()
        } else {
            file.lock_shared()
        }
        .map_err(|e| format!("cannot lock tool cache {}: {e}", path.display()))?;
        if same(&file, path) {
            return Ok(file);
        }
    }
    Err(format!(
        "cannot lock tool cache {}: replaced while locking",
        path.display()
    ))
}

/// Whether `path` still names the inode `file` holds.
#[cfg(unix)]
fn same(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(held), Ok(named)) => held.ino() == named.ino() && held.dev() == named.dev(),
        _ => false,
    }
}

/// Whether `path` still names the file `file` holds. Other platforms
/// cannot tell one from the other cheaply; the check exists for the
/// Unix hosts the Count runs on.
#[cfg(not(unix))]
fn same(file: &std::fs::File, path: &Path) -> bool {
    file.metadata().is_ok() && path.exists()
}

/// Mark the partition used now.
fn touch(partition: &Path) -> Result<(), String> {
    open_or_create(partition.join(USED))
        .and_then(|file| file.set_modified(SystemTime::now()))
        .map_err(|e| e.to_string())
}

/// Hold `partition`'s directory for one `bin` run, and return its
/// environment. Blocking, so callers run it off the async runtime. A Go
/// module cache is written read-only; eviction makes it writable again.
pub(super) fn acquire(
    root: &Path,
    partition: &Partition,
    bin: Bin,
    cache: Cache,
) -> Result<(Vec<(String, String)>, Hold), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let name = partition.to_string();
    let shared = lock(&root.join(format!("{name}.lock")), false)?;
    let dir = root.join(&name);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    touch(&dir)?;
    let env: Vec<(String, String)> = cache
        .env
        .iter()
        .map(|(key, path)| {
            (
                (*key).to_owned(),
                dir.join(path).to_string_lossy().into_owned(),
            )
        })
        .collect();
    for (_, value) in &env {
        std::fs::create_dir_all(value).map_err(|e| e.to_string())?;
    }
    for (_, target) in cache.links {
        std::fs::create_dir_all(dir.join(target)).map_err(|e| e.to_string())?;
    }
    let serial = cache
        .serial
        .then(|| lock(&dir.join(format!("{}.lock", bin.name())), true))
        .transpose()?;
    Ok((
        env,
        Hold {
            dir,
            links: cache.links,
            linked: Vec::new(),
            _shared: shared,
            _serial: serial,
        },
    ))
}

/// A partition's last use: its marker's mtime, else its directory's.
fn used_at(partition: &Path) -> SystemTime {
    std::fs::metadata(partition.join(USED))
        .or_else(|_| std::fs::metadata(partition))
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| SystemTime::now())
}

fn size(dir: &Path) -> u64 {
    fn walk(dir: &Path, total: &mut u64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                walk(&entry.path(), total);
            } else if meta.is_file() {
                *total += meta.len();
            }
        }
    }
    let mut total = 0;
    walk(dir, &mut total);
    total
}

/// Restore the owner's write permission on `path`, where a tool wrote it
/// read-only, as a Go module cache does. A symlink
/// is never followed: its mode is its target's concern, not the
/// partition's, and removing the link is enough.
fn unreadonly(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    let permissions = meta.permissions();
    if !permissions.readonly() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(permissions.mode() | 0o200),
        );
    }
    #[cfg(not(unix))]
    {
        let mut permissions = permissions;
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(path, permissions);
    }
}

/// Restore write permission everywhere under `dir`, so a partition written
/// by a tool whose cache is read-only (a Go module cache) can still
/// be removed.
fn make_writable(dir: &Path) {
    unreadonly(dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        unreadonly(&path);
        // `file_type` does not follow a link, so a symlinked directory
        // under the partition is removed, never descended into.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&path);
        }
    }
}

/// Remove `partition`'s directory when nothing holds it: the lock is only
/// tried exclusively, so a run's shared hold keeps it.
fn evict(root: &Path, partition: &Partition) -> bool {
    let name = partition.to_string();
    let Ok(file) = open_or_create(root.join(format!("{name}.lock"))) else {
        return false;
    };
    if file.try_lock().is_err() {
        return false;
    }
    let dir = root.join(&name);
    make_writable(&dir);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {
            // The lock file goes with its partition while the exclusive
            // hold lasts, so a new partition of the name cannot race a
            // leftover lock.
            let _ = std::fs::remove_file(root.join(format!("{name}.lock")));
            true
        }
        Err(error) => {
            tracing::warn!(%error, partition = %name, "tool cache partition was not removed");
            false
        }
    }
}

/// Whether it is time to prune `root` again: at most once per `EVERY` per
/// root per process. The server builds one Runner per installation, so the
/// record is process-wide, keyed by root, not per Runner. A prune records
/// itself only when it actually ran — when `prune.lock` is held elsewhere,
/// a skipped call must stay eligible.
pub(super) fn due(root: &Path) -> bool {
    PRUNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(root)
        .is_none_or(|ran| ran.elapsed() >= EVERY)
}

/// When the last prune of `root` ran.
static PRUNED: std::sync::Mutex<BTreeMap<PathBuf, std::time::Instant>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Mark `root` pruned: called only by a prune that ran.
fn record(root: &Path) {
    PRUNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(root.to_path_buf(), std::time::Instant::now());
}

/// Drop partitions unused for `AGE`, then least-recently-used private ones,
/// then `public`, until `root` is within `cap` bytes. A partition a run holds
/// is never removed. One prune runs per root at a time, across processes too:
/// a concurrent prune could over-evict, so a held `prune.lock` skips this one.
pub(super) fn prune(root: &Path, cap: u64, now: SystemTime) -> Result<(), String> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let guard = open_or_create(root.join("prune.lock")).map_err(|e| e.to_string())?;
    if guard.try_lock().is_err() {
        return Ok(());
    }
    let _guard = guard;
    record(root);
    let mut partitions = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(partition) = Partition::parse(&name) else {
            continue;
        };
        partitions.push((partition, entry.path(), used_at(&entry.path())));
    }
    let mut kept = Vec::new();
    for (partition, path, used) in partitions {
        let stale = now
            .duration_since(used)
            .map(|age| age > AGE)
            .unwrap_or(false);
        if !stale || !evict(root, &partition) {
            kept.push((partition, used, size(&path)));
        }
    }
    let mut total: u64 = kept.iter().map(|(_, _, size)| *size).sum();
    if total <= cap {
        return Ok(());
    }
    // The least recently used private partition goes first, `public` last.
    kept.sort_by_key(|(_, used, _)| *used);
    let mut rest = Vec::new();
    for (partition, used, size) in kept.into_iter() {
        if total > cap && partition != Partition::Public && evict(root, &partition) {
            total -= size;
        } else {
            rest.push((partition, used, size));
        }
    }
    if total > cap {
        for (partition, _, _) in rest {
            if partition == Partition::Public {
                evict(root, &partition);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Restoring write permission never follows a symlink: the link is
    /// skipped, so its target outside the partition keeps its mode.
    #[test]
    fn unreadonly_never_follows_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        std::fs::write(&outside, "x").unwrap();
        let mut permissions = std::fs::metadata(&outside).unwrap().permissions();
        permissions.set_mode(0o444);
        std::fs::set_permissions(&outside, permissions).unwrap();
        let partition = temp.path().join("public");
        std::fs::create_dir_all(&partition).unwrap();
        std::os::unix::fs::symlink(&outside, partition.join("link")).unwrap();
        make_writable(&partition);
        let mode = std::fs::metadata(&outside).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o444, "the symlink's target was followed");
    }

    /// Removing a partition removes its lock file too, while the
    /// eviction still holds the lock exclusively.
    #[test]
    fn an_evicted_partitions_lock_file_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("private-x")).unwrap();
        std::fs::File::create(root.join("private-x.lock")).unwrap();
        assert!(evict(root, &Partition::Private("x".into())));
        assert!(!root.join("private-x").exists());
        assert!(!root.join("private-x.lock").exists());
    }

    /// A lock file deleted and recreated while a lock on the old inode
    /// was being taken is re-opened: the hold ends on the file the path
    /// names, not on a removed one that guards nothing.
    #[test]
    fn a_replaced_lock_file_is_retaken() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("private-x.lock");
        // The evictor holds the file exclusively, as `evict` does.
        let evictor = std::fs::File::create(&path).unwrap();
        evictor.lock().unwrap();
        let path_in = path.clone();
        let run = std::thread::spawn(move || lock(&path_in, false).unwrap());
        // Give the run a moment to open the file and block on the lock,
        // then evict: remove the path and recreate it under a new inode.
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::fs::remove_file(&path).unwrap();
        let recreated = std::fs::File::create(&path).unwrap();
        drop(evictor);
        let held = run.join().unwrap();
        assert_eq!(
            held.metadata().unwrap().ino(),
            recreated.metadata().unwrap().ino(),
            "the run must hold the file the path names now"
        );
    }

    /// A partition a run still holds is not evicted, and its lock file
    /// stays put.
    #[test]
    fn a_held_partition_keeps_its_lock_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("private-x")).unwrap();
        let file = std::fs::File::create(root.join("private-x.lock")).unwrap();
        file.lock_shared().unwrap();
        assert!(!evict(root, &Partition::Private("x".into())));
        assert!(root.join("private-x").exists());
        assert!(root.join("private-x.lock").exists());
    }

    /// `due` stays true while `prune.lock` is held — the skipped prune
    /// never ran, so it records nothing — and goes false after a prune
    /// that ran. The prune that runs works on a root no guard has locked:
    /// a child another test forks shares a just-released lock's
    /// description until it execs, and would hold the same root a moment
    /// longer.
    #[test]
    fn a_prune_marks_due_only_when_it_ran() {
        let temp = tempfile::tempdir().unwrap();
        let held = temp.path().join("tool-caches-due-test");
        std::fs::create_dir_all(&held).unwrap();
        assert!(due(&held));
        let guard = std::fs::File::create(held.join("prune.lock")).unwrap();
        guard.lock().unwrap();
        prune(&held, 0, SystemTime::now()).unwrap();
        assert!(due(&held), "a skipped prune still counts as due");
        let free = temp.path().join("tool-caches-due-test-free");
        std::fs::create_dir_all(&free).unwrap();
        assert!(due(&free));
        prune(&free, 0, SystemTime::now()).unwrap();
        assert!(!due(&free), "a real prune marks itself done");
    }
}
