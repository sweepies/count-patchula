//! Emit the version and fingerprint for every state and HTTP representation.
//! Cargo watches directory inputs as directories so added and removed files
//! trigger a rebuild as well as edits.
#[path = "build_support.rs"]
mod build_support;

use std::fmt::Write as _;
use std::path::Path;

fn read(path: &Path) -> String {
    println!("cargo:rerun-if-changed={}", path.display());
    std::fs::read_to_string(path).unwrap_or_else(|error| {
        panic!(
            "{}: {error} — patchula-cache builds only inside the count-patchula \
             workspace, whose Cargo.lock and tests/*-versions.tsv key its cache",
            path.display()
        )
    })
}

/// A `const {name}: &[(&str, u32, &str)]` of one table's rows:
/// name, version and fingerprint.
fn rows(out: &mut String, constant: &str, root: &Path, lock: &str, file: &str) {
    let table = root.join("tests").join(file);
    let rows = build_support::fingerprints(root, lock, &read(&table), |path| {
        println!("cargo:rerun-if-changed={}", path.display());
    })
    .unwrap_or_else(|error| panic!("{}: {error}", table.display()));
    writeln!(out, "const {constant}: &[(&str, u32, &str)] = &[").unwrap();
    for (name, version, fingerprint) in rows {
        writeln!(out, "    ({name:?}, {version}, {fingerprint:?}),").unwrap();
    }
    writeln!(out, "];").unwrap();
}

fn main() {
    println!("cargo:rerun-if-changed=build_support.rs");
    println!("cargo:rerun-if-changed=input_table.rs");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let root = Path::new(&manifest)
        .parent()
        .and_then(Path::parent)
        .expect("crates/cache sits two levels under the workspace root");
    let lock = read(&root.join("Cargo.lock"));
    let mut out = String::new();
    rows(&mut out, "STATE_ROWS", root, &lock, "state-versions.tsv");
    rows(
        &mut out,
        "DERIVED_ROWS",
        root,
        &lock,
        "derived-versions.tsv",
    );
    let dest =
        Path::new(&std::env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("fingerprints.rs");
    std::fs::write(dest, out).expect("write fingerprints.rs");
}
