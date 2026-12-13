//! Shared by the cache build script and the tests that check registration.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub version: u32,
    pub sources: Vec<String>,
    pub deps: Vec<String>,
}

pub fn parse(table: &str) -> Result<Vec<Row>, String> {
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for line in table
        .lines()
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
    {
        let fields: Vec<_> = line.split('\t').collect();
        let [name, version, sources, deps] = fields[..] else {
            return Err(format!("malformed row {line:?}"));
        };
        if !seen.insert(name) {
            return Err(format!("{name} is listed twice"));
        }
        rows.push(Row {
            name: name.into(),
            version: version
                .parse()
                .map_err(|_| format!("{name}: bad version {version:?}"))?,
            sources: sources.split(',').map(str::to_owned).collect(),
            deps: if deps == "-" {
                Vec::new()
            } else {
                deps.split(',').map(str::to_owned).collect()
            },
        });
    }
    Ok(rows)
}

/// Include new files in a listed directory and hash in path component order.
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
                .path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}
