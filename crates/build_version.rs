//! The version the Count reports, for the build scripts of the crates that
//! print it: `PATCHULA_VERSION` when the release build sets it from the tag
//! it builds (`1.2.3-rc.1` for a prerelease, which is built from the
//! release's own commit), otherwise the package's. Each crate reads it as
//! `env!("PATCHULA_VERSION")`.
pub fn emit() {
    println!("cargo:rerun-if-env-changed=PATCHULA_VERSION");
    let package = std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    let version = std::env::var("PATCHULA_VERSION")
        .ok()
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| package.clone());
    let release = version
        .split_once("-rc.")
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(version.as_str(), |(release, _)| release);
    assert!(
        release == package,
        "PATCHULA_VERSION {version} is neither {package} nor one of its prereleases"
    );
    println!("cargo:rustc-env=PATCHULA_VERSION={version}");
}
