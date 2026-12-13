//! Cache inputs from the workspace and Cargo.lock. Only relative paths
//! enter the digest, so different checkouts of a release share keys.
#[path = "input_table.rs"]
pub mod input_table;

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// A Cargo.lock's packages by name: the versions it resolves from a
/// `source` (registry or git), sorted, and whether any entry of that name
/// has no source (a workspace or path crate).
struct Locked<'a> {
    versions: BTreeMap<&'a str, Vec<&'a str>>,
    local: BTreeSet<&'a str>,
}

fn locked(lock: &str) -> Locked<'_> {
    let mut locked = Locked {
        versions: BTreeMap::new(),
        local: BTreeSet::new(),
    };
    // Each `[[package]]` entry: its name, version and whether it has a
    // source. Another table (`[[patch.unused]]`, `[metadata]`) ends it.
    let mut entries: Vec<(Option<&str>, Option<&str>, bool)> = Vec::new();
    let mut in_package = false;
    for line in lock.lines() {
        if line.starts_with('[') {
            in_package = line == "[[package]]";
            if in_package {
                entries.push((None, None, false));
            }
        } else if in_package && let Some(entry) = entries.last_mut() {
            if let Some(rest) = line.strip_prefix("name = ") {
                entry.0 = Some(rest.trim_matches('"'));
            } else if let Some(rest) = line.strip_prefix("version = ") {
                entry.1 = Some(rest.trim_matches('"'));
            } else if line.starts_with("source = ") {
                entry.2 = true;
            }
        }
    }
    for (name, version, sourced) in entries {
        let (Some(name), Some(version)) = (name, version) else {
            continue;
        };
        if sourced {
            locked.versions.entry(name).or_default().push(version);
        } else {
            locked.local.insert(name);
        }
    }
    for versions in locked.versions.values_mut() {
        versions.sort_unstable();
    }
    locked
}

pub type Keyed = (String, u32, String);

/// The build watches each declared source (including directories). The
/// per-file digest is shared across rows that depend on the same source.
pub fn fingerprints(
    root: &Path,
    lock: &str,
    table: &str,
    mut watch: impl FnMut(&Path),
) -> Result<Vec<Keyed>, String> {
    let locked = locked(lock);
    let mut digests = BTreeMap::new();
    let mut rows = Vec::new();
    for row in input_table::parse(table)? {
        let name = row.name;
        let mut hasher = Sha256::new();
        let mut files = BTreeSet::new();
        for source in row.sources {
            let path = root.join(&source);
            watch(&path);
            if source.ends_with('/') {
                files.extend(input_table::files_under(&path));
            } else {
                files.insert(path);
            }
        }
        for path in files {
            let relative = path
                .strip_prefix(root)
                .expect("workspace source")
                .to_str()
                .expect("UTF-8 source path")
                .replace('\\', "/");
            let digest = match digests.entry(path) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let bytes = std::fs::read(entry.key())
                        .map_err(|error| format!("{name}: listed source {relative}: {error}"))?;
                    entry.insert(Sha256::digest(bytes))
                }
            };
            hasher.update(relative.as_bytes());
            hasher.update(b"\0");
            hasher.update(digest);
        }
        hasher.update(b"\0");
        for dep in &row.deps {
            if locked.local.contains(dep.as_str()) {
                return Err(format!(
                    "{name}: listed dependency {dep} is a workspace or path crate, locked at \
                     the workspace version rather than by its code — list its sources instead"
                ));
            }
            let versions = locked
                .versions
                .get(dep.as_str())
                .ok_or_else(|| format!("{name}: listed dependency {dep} is not in Cargo.lock"))?;
            hasher.update(dep.as_bytes());
            hasher.update(b"\0");
            hasher.update(versions.join(",").as_bytes());
            hasher.update(b"\0");
        }
        let hex: String = hasher
            .finalize()
            .iter()
            .take(6)
            .map(|b| format!("{b:02x}"))
            .collect();
        rows.push((name, row.version, hex));
    }
    Ok(rows)
}
