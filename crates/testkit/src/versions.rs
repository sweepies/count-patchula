//! Check the build's cache input tables against the owning crates.
#[path = "../../cache/input_table.rs"]
mod input_table;
pub(crate) use input_table::files_under;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The workspace root: two directories up from this crate.
pub(crate) fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("a crate in the workspace")
}

pub(crate) fn table(file: &str) -> Vec<input_table::Row> {
    let path = root().join("tests").join(file);
    let table = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    input_table::parse(&table).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

pub(crate) fn check(
    file: &str,
    krate: &str,
    registered: &BTreeMap<&'static str, u32>,
    declared: BTreeSet<String>,
) {
    let mut seen = BTreeSet::new();
    for row in table(file) {
        let owned = row
            .sources
            .first()
            .is_some_and(|source| source.starts_with(&format!("crates/{krate}/")));
        match registered.get(row.name.as_str()) {
            Some(&version) => {
                assert_eq!(
                    version, row.version,
                    "{}: bump the version and update the row together",
                    row.name
                );
                seen.insert(row.name);
            }
            None if owned => {
                panic!("{}: a stale row in tests/{file}", row.name)
            }
            None => {}
        }
    }
    for name in registered.keys() {
        assert!(
            seen.contains(*name),
            "{name}: no row in tests/{file} — add one"
        );
    }
    for name in declared {
        assert!(
            registered.contains_key(name.as_str()),
            "{name}: declared in crates/{krate}/src but not registered — list it in \
             the parity test and add a row to tests/{file}"
        );
    }
}
