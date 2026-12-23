//! The runtime every ecosystem's lock regeneration shares: the run's
//! driver, checkout, baseline, config and tool versions, plus the small
//! filesystem helpers the drivers use.
use super::*;

/// Everything one directory's lock regeneration needs.
#[derive(Clone, Copy)]
pub(super) struct Context<'a> {
    pub driver: &'a Path,
    pub root: &'a Path,
    pub baseline: &'a BTreeMap<String, BaseFile>,
    pub directory: &'a str,
    pub config: &'a Config,
    pub versions: &'a BTreeMap<String, String>,
    pub maintenance: bool,
    /// Whether the run creates the lockfile its jobs name.
    pub creates: bool,
    /// Whether every file the run can read decided public-only, so its
    /// tools may share the `public` cache partition.
    pub public: bool,
}

impl Context<'_> {
    pub(super) fn cwd(&self) -> PathBuf {
        self.root.join(self.directory)
    }
    /// The release-age wait a maintenance run holds what it newly locks to,
    /// or `None` for an update: its own releases were chosen under the wait.
    pub(super) fn refresh(&self, jobs: &[&Job]) -> Option<Wait> {
        self.maintenance
            .then(|| Wait(jobs.iter().map(|job| job.wait_hours).max().unwrap_or(0)))
    }
    pub(super) fn version(&self, tool: &str) -> Result<String, String> {
        version(self.versions, tool)
    }
    pub(super) fn packages(&self, jobs: &[&Job]) -> BTreeSet<String> {
        jobs.iter()
            .filter_map(|j| j.package().map(str::to_owned))
            .collect()
    }
    pub(super) fn file_changed(&self, leaf: &str) -> bool {
        let path = join(self.directory, leaf);
        self.baseline.get(&path).map(|b| b.content.as_ref())
            != std::fs::read_to_string(self.root.join(&path))
                .ok()
                .as_deref()
    }
    /// Fail when a non-maintenance run left `leaf` byte-identical to baseline.
    pub(super) fn ensure_lock_changed(&self, leaf: &str, trigger: Trigger) -> Result<(), Failure> {
        if !self.maintenance && !self.file_changed(leaf) {
            return Err(unchanged(leaf, self.directory, trigger));
        }
        Ok(())
    }
    /// Fail when a non-maintenance run with either a manifest edit or
    /// targeted jobs left `leaf` byte-identical to baseline.
    pub(super) fn ensure_lock_moved(
        &self,
        leaf: &str,
        manifest: &str,
        targeted: bool,
    ) -> Result<(), Failure> {
        if self.maintenance {
            return Ok(());
        }
        let edited = self.file_changed(manifest);
        if !edited && !targeted {
            return Ok(());
        }
        let trigger = if edited {
            Trigger::ManifestEdit
        } else {
            Trigger::TargetedUpgrade
        };
        self.ensure_lock_changed(leaf, trigger)
    }
    /// Write `~/.netrc` under the driver's HOME when `hosts` is non-empty,
    /// returning the guard that removes it on drop.
    pub(super) fn write_netrc(&self, netrc: &str, hosts: &[String]) -> Result<Private, String> {
        let mut private = Private::default();
        if !hosts.is_empty() {
            let home = self.driver.join("home");
            std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
            private.write(&home.join(".netrc"), netrc)?;
        }
        Ok(private)
    }
}

pub(super) use super::contract::join;

/// A maintenance run's release-age wait, in whole hours; `0` waits for
/// nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Wait(pub u32);

impl Wait {
    /// The wait in whole hours, or `None` when there is none.
    pub(super) fn hours(self) -> Option<u32> {
        (self.0 > 0).then_some(self.0)
    }
    /// The publish date a release must not be newer than, in RFC 3339, or
    /// `None` when there is no wait.
    pub(super) fn cutoff(self) -> Option<String> {
        let hours = self.hours()?;
        let cutoff = chrono::Utc::now() - chrono::Duration::hours(hours.into());
        Some(cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    }
}

/// Whether `version` is at least `major.minor`.
pub(super) fn at_least(version: &str, major: u32, minor: u32) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>());
    match (parts.next(), parts.next()) {
        (Some(Ok(a)), Some(Ok(b))) => (a, b) >= (major, minor),
        (Some(Ok(a)), None) => a > major,
        _ => false,
    }
}

/// How a message names `directory`.
pub(super) fn describe_dir(directory: &str) -> &str {
    if directory.is_empty() {
        "the repository root"
    } else {
        directory
    }
}

/// What asked a run to move its lock, for the failure when it did not.
#[derive(Clone, Copy)]
pub(super) enum Trigger {
    ManifestEdit,
    TargetedUpgrade,
}

/// The failure for a lock at `leaf` in `directory` that the run left as it
/// was although `trigger` asked it to move.
pub(super) fn unchanged(leaf: &str, directory: &str, trigger: Trigger) -> Failure {
    let trigger = match trigger {
        Trigger::ManifestEdit => "the manifest edit",
        Trigger::TargetedUpgrade => "the targeted upgrade",
    };
    format!(
        "{leaf} did not change after {trigger} in {}",
        describe_dir(directory)
    )
    .into()
}

/// Whether `version` is dot-separated runs of digits, with exactly `parts`
/// of them when given.
pub(super) fn numeric(version: &str, parts: Option<usize>) -> bool {
    parts.is_none_or(|parts| version.split('.').count() == parts)
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn version(versions: &BTreeMap<String, String>, tool: &str) -> Result<String, String> {
    versions
        .get(tool)
        .cloned()
        .ok_or_else(|| format!("missing {tool} version"))
}

/// Repository files a run writes over, put back when dropped, so a run
/// that fails, stops early or is cancelled leaves them as they were.
#[derive(Default)]
pub(super) struct Replaced(BTreeMap<PathBuf, String>);

impl Replaced {
    /// Write `text` over `path`, whose text before the run is `original`.
    /// The original is recorded first, so a write that fails partway is put
    /// back too.
    pub(super) fn replace(
        &mut self,
        path: &Path,
        original: String,
        text: &str,
    ) -> Result<(), String> {
        self.0.entry(path.to_path_buf()).or_insert(original);
        std::fs::write(path, text).map_err(|e| e.to_string())
    }
    /// Take `path`, whose text before the run is `original`, away until
    /// the files are put back.
    pub(super) fn hide(&mut self, path: &Path, original: String) -> Result<(), String> {
        self.0.entry(path.to_path_buf()).or_insert(original);
        std::fs::remove_file(path).map_err(|e| e.to_string())
    }
    /// Put every file back. Each is forgotten only once it is written back,
    /// so a failure leaves the rest for `Drop` to retry.
    pub(super) fn restore(&mut self) -> Result<(), String> {
        while let Some(entry) = self.0.first_entry() {
            std::fs::write(entry.key(), entry.get()).map_err(|e| e.to_string())?;
            entry.remove();
        }
        Ok(())
    }
}

impl Drop for Replaced {
    fn drop(&mut self) {
        for (path, text) in std::mem::take(&mut self.0) {
            let _ = std::fs::write(path, text);
        }
    }
}

/// Files only this user can read, removed when dropped, so tools that run
/// later never see what they hold.
#[derive(Default)]
pub(super) struct Private(Vec<std::path::PathBuf>);

impl Private {
    /// Write `text` to a new file at `path`, replacing whatever is there
    /// without following it. The file is removed on drop even if writing fails.
    pub(super) fn write(&mut self, path: &Path, text: &str) -> Result<(), String> {
        use std::io::Write;
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(path).map_err(|e| e.to_string())?;
        self.0.push(path.to_path_buf());
        file.write_all(text.as_bytes()).map_err(|e| e.to_string())
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}
