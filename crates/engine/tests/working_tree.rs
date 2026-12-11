//! A working tree is read as GitHub would see it once pushed: tracked files and
//! untracked ones Git does not ignore.
use patchula_config::Config;
use patchula_engine::repository::{View, local_view};
use patchula_manager::Scanner;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

const MANIFEST: &str = r#"{"dependencies":{"left-pad":"1.3.0"}}"#;

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn scanner(pkl: &str) -> (Config, Scanner) {
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([("/repo/patchula.pkl".into(), pkl.into())]),
    )
    .unwrap();
    let scanner = Scanner::new(&config).unwrap();
    (config, scanner)
}

async fn view(root: &Path, config: &Config, scanner: &Scanner) -> View {
    local_view(root, scanner, config).await.unwrap()
}

#[tokio::test]
async fn ignored_directories_are_not_read_even_when_the_config_does_not_exclude_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, ".gitignore", "node_modules/\nforced/\n");
    write(root, ".git/info/exclude", "build/\n");
    write(root, "package.json", MANIFEST);
    write(root, "packages/app/package.json", MANIFEST);
    write(root, "node_modules/left-pad/package.json", MANIFEST);
    write(root, "node_modules/@scope/pkg/package.json", MANIFEST);
    write(root, "build/package.json", MANIFEST);
    write(root, "forced/package.json", MANIFEST);
    git(root, &["add", "package.json", ".gitignore"]);
    git(root, &["add", "-f", "forced/package.json"]);
    // The config excludes nothing, so only Git keeps the ignored files out.
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\nexclude = new Listing {}\n");
    let view = view(root, &config, &scanner).await;
    assert_eq!(
        view.files.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "forced/package.json",
            "package.json",
            "packages/app/package.json"
        ]
    );
    assert!(
        view.paths
            .iter()
            .all(|path| !path.starts_with("node_modules/")
                && !path.starts_with("build/")
                && !path.starts_with(".git/"))
    );
    assert!(view.paths.contains(".gitignore"));
}

#[tokio::test]
async fn a_directory_outside_git_is_walked_and_the_default_excludes_apply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "package.json", MANIFEST);
    write(root, "node_modules/left-pad/package.json", MANIFEST);
    write(root, "bower_components/jquery/package.json", MANIFEST);
    write(root, "tests/app/package.json", MANIFEST);
    write(root, ".git/package.json", MANIFEST);
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let view = view(root, &config, &scanner).await;
    assert_eq!(
        view.files.keys().map(String::as_str).collect::<Vec<_>>(),
        ["package.json"]
    );
    assert!(view.paths.contains("node_modules/left-pad/package.json"));
    assert!(!view.paths.iter().any(|path| path.starts_with(".git/")));
}

#[tokio::test]
async fn a_negated_exclude_reads_a_default_excluded_directory_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "examples/app/package.json", MANIFEST);
    write(root, "examples/other/package.json", MANIFEST);
    let (config, scanner) =
        scanner("amends \"PatchulaConfig.pkl\"\nexclude { \"!examples/app/**\" }\n");
    let view = view(root, &config, &scanner).await;
    assert_eq!(
        view.files.keys().map(String::as_str).collect::<Vec<_>>(),
        ["examples/app/package.json"]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_tracked_file_below_a_symlinked_directory_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("checkout");
    let outside = dir.path().join("outside");
    write(&outside, "package.json", MANIFEST);
    git(dir.path(), &["init", "-q", "checkout"]);
    write(&root, "app/package.json", MANIFEST);
    git(&root, &["add", "app/package.json"]);
    std::fs::remove_dir_all(root.join("app")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("app")).unwrap();
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let view = view(&root, &config, &scanner).await;
    assert!(
        view.files.values().all(|text| text.read().is_err()),
        "{:?}",
        view.files
    );
    assert!(!view.files.contains_key("app/package.json"));
    assert!(!view.paths.contains("app/package.json"));
}

/// A settings file behind a symlink could name a private registry, so it is
/// read as unreadable, never as absent: its packages' lookups fail rather than
/// go to the public registry.
#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_settings_file_is_unreadable_not_absent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("checkout");
    git(dir.path(), &["init", "-q", "checkout"]);
    write(
        &root,
        "pyproject.toml",
        "[project]\nname = \"p\"\ndependencies = [\"acme-a>=1\"]\n",
    );
    write(
        &root,
        "config/uv.toml",
        "index-url = \"https://pypi.acme.dev/simple\"\n",
    );
    std::os::unix::fs::symlink("config/uv.toml", root.join("uv.toml")).unwrap();
    write(
        &root,
        "Gemfile",
        "source \"https://rubygems.org\"\ngem \"rake\", \"~> 13.0\"\n",
    );
    write(
        &root,
        "config/bundle",
        "BUNDLE_MIRROR__ALL: \"https://gems.acme.dev\"\n",
    );
    std::fs::create_dir_all(root.join(".bundle")).unwrap();
    std::os::unix::fs::symlink("../config/bundle", root.join(".bundle/config")).unwrap();
    // A linked `.bundle` directory, which Git lists as one path.
    write(
        &root,
        "app/Gemfile",
        "source \"https://rubygems.org\"\ngem \"rack\", \"~> 3.0\"\n",
    );
    write(
        &root,
        "config/bundle-dir/config",
        "BUNDLE_MIRROR__ALL: \"https://gems.acme.dev\"\n",
    );
    std::os::unix::fs::symlink("../config/bundle-dir", root.join("app/.bundle")).unwrap();
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let view = view(&root, &config, &scanner).await;
    let files = &view.files;
    assert_eq!(
        files.get("uv.toml"),
        Some(&patchula_manager::Text::Unread(
            patchula_manager::Unread::Failed
        ))
    );
    let extraction = scanner.extract(files).unwrap();
    let registry = extraction
        .dependencies
        .iter()
        .find(|d| d.name == "acme-a")
        .and_then(|d| d.registry.clone());
    assert!(
        registry
            .as_ref()
            .map(|r| r.recorded())
            .is_some_and(|r| r.contains("uv.toml the Count cannot read")),
        "{registry:?}"
    );
    assert_eq!(
        files.get(".bundle/config"),
        Some(&patchula_manager::Text::Unread(
            patchula_manager::Unread::Failed
        ))
    );
    assert_eq!(
        files.get("app/.bundle/config"),
        Some(&patchula_manager::Text::Unread(
            patchula_manager::Unread::Failed
        ))
    );
    let rake = extraction
        .dependencies
        .iter()
        .find(|d| d.name == "rake")
        .and_then(|d| d.registry.clone());
    assert!(
        rake.as_ref()
            .map(|r| r.recorded())
            .is_some_and(|r| r.contains(".bundle/config, which the Count cannot read")),
        "{rake:?}"
    );
}

/// The same on a local checkout: the link is unreadable, never its target,
/// with the warning GitHub's scan gives.
#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_manifest_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, "base/package.json", MANIFEST);
    std::os::unix::fs::symlink("base/package.json", root.join("package.json")).unwrap();
    let (config, scanner) =
        scanner("amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"npm\" }\n");
    let view = view(root, &config, &scanner).await;
    assert_eq!(
        view.files.get("package.json"),
        Some(&patchula_manager::Text::Unread(
            patchula_manager::Unread::Link
        ))
    );
    let extraction = scanner.extract(&view.files).unwrap();
    assert!(
        extraction.warnings.iter().any(|w| w.message
            == "package.json: skipped: it is a symbolic link, which the Count does not follow"),
        "{:?}",
        extraction.warnings
    );
}

/// The sources of a build Gradle settings include are read in a second
/// pass, since only the settings say where it is.
#[tokio::test]
async fn the_sources_of_an_included_gradle_build_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("checkout");
    git(dir.path(), &["init", "-q", "checkout"]);
    write(
        &root,
        "settings.gradle.kts",
        "includeBuild(\"tools/logic\")\n",
    );
    write(
        &root,
        "build.gradle.kts",
        "repositories { mavenCentral() }\n",
    );
    write(
        &root,
        "tools/logic/src/main/kotlin/Repos.kt",
        "fun add(p: Project) { p.repositories.mavenLocal() }\n",
    );
    write(&root, "app/src/main/kotlin/App.kt", "fun main() {}\n");
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let view = view(&root, &config, &scanner).await;
    assert!(
        view.files
            .contains_key("tools/logic/src/main/kotlin/Repos.kt")
    );
    assert!(!view.files.contains_key("app/src/main/kotlin/App.kt"));
}

/// A tracked file deleted from the working tree is absent, not unreadable:
/// `git ls-files` still lists it, but nothing resolves, so deleting
/// `.npmrc` cannot fail the scoped lookups it would have guided.
#[tokio::test]
async fn a_deleted_tracked_file_is_absent_not_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, ".npmrc", "@acme:registry=https://npm.acme.dev\n");
    write(root, "package.json", MANIFEST);
    // Forced, so a global exclude cannot leave it untracked.
    git(root, &["add", "-f", ".npmrc", "package.json"]);
    let tracked = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", ".npmrc"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&tracked.stdout).trim(), ".npmrc");
    std::fs::remove_file(root.join(".npmrc")).unwrap();
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let view = view(root, &config, &scanner).await;
    assert!(!view.files.contains_key(".npmrc"), "{:?}", view.files);
    assert!(!view.paths.contains(".npmrc"));
}

/// A selected file that is not UTF-8 refuses the local read, the same way
/// GitHub extraction refuses the repository, rather than being dropped.
#[tokio::test]
async fn a_selected_non_utf8_file_refuses_the_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, "package.json", MANIFEST);
    write(root, "app/package.json", MANIFEST);
    std::fs::write(root.join("app/package.json"), b"{\"x\":\xff}").unwrap();
    git(root, &["add", "."]);
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let Err(error) = local_view(root, &scanner, &config).await else {
        panic!("the read succeeded")
    };
    assert_eq!(error.to_string(), "selected file is not UTF-8");
}

/// `.pkl` is also Python's pickle extension: a `.pkl` file that is not
/// text, or larger than any Pkl module, is left out unread, rather than
/// refusing the repository. A real module beside them is still read.
#[tokio::test]
async fn pickles_named_pkl_do_not_refuse_the_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, "config.pkl", "amends \"base.pkl\"\n");
    std::fs::write(root.join("model.pkl"), b"\x80\x04\x95\x00.").unwrap();
    write(root, "big.pkl", &"x = 1\n".repeat(200_000));
    git(root, &["add", "."]);
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let view = view(root, &config, &scanner).await;
    assert!(
        view.files.contains_key("config.pkl"),
        "{:?}",
        view.files.keys()
    );
    assert!(!view.files.contains_key("model.pkl"));
    assert!(!view.files.contains_key("big.pkl"));
    // Neither warned about nor skipped, so auto-merge and cleanup stay on
    // and reports stay quiet.
    assert!(view.warnings.is_empty(), "{:?}", view.warnings);
    assert!(view.unsupported.is_empty());
}

/// Only `.pkl` names are shared with pickles: a settings file or any other
/// name a `files` override gives the pkl manager is read as every selected
/// file is, so a settings file that is not text is unreadable and any
/// other refuses the read.
#[tokio::test]
async fn a_pkl_files_override_does_not_loosen_other_names() {
    let config_text = concat!(
        "amends \"PatchulaConfig.pkl\"\n",
        "managers = new Listing { \"pkl\" }\n",
        "files = new Listing { new FileSet { manager = \"pkl\"; paths = new Listing { \".npmrc\"; \"app.yaml\" } } }\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    std::fs::write(root.join(".npmrc"), b"\xff").unwrap();
    git(root, &["add", "."]);
    let (config, scanner) = scanner(config_text);
    let view = view(root, &config, &scanner).await;
    assert!(
        matches!(
            view.files.get(".npmrc"),
            Some(patchula_manager::Text::Unread(_))
        ),
        "{:?}",
        view.files.keys()
    );
    std::fs::write(root.join("app.yaml"), b"\xff").unwrap();
    git(root, &["add", "."]);
    let Err(error) = local_view(root, &scanner, &config).await else {
        panic!("the read succeeded")
    };
    assert_eq!(error.to_string(), "selected file is not UTF-8");
}

/// An executable file keeps the mode `git add` would record for it, so a
/// written branch carries the same mode.
#[cfg(unix)]
#[tokio::test]
async fn an_executable_file_is_listed_with_gits_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, "package.json", MANIFEST);
    write(root, "app/package.json", MANIFEST);
    std::fs::set_permissions(
        root.join("app/package.json"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    git(root, &["add", "."]);
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let view = local_view(root, &scanner, &config).await.unwrap();
    assert_eq!(
        view.blobs.get("app/package.json").map(|blob| &blob.mode),
        Some(&"100755".to_owned())
    );
    assert_eq!(
        view.blobs.get("package.json").map(|blob| &blob.mode),
        Some(&"100644".to_owned())
    );
}

/// A repository whose index Git cannot read fails the listing with Git's
/// error rather than falling back to a silent walk.
#[tokio::test]
async fn a_corrupt_index_fails_the_git_listing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, "package.json", MANIFEST);
    git(root, &["add", "."]);
    std::fs::write(root.join(".git/index"), b"not-an-index").unwrap();
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let Err(error) = local_view(root, &scanner, &config).await else {
        panic!("the view succeeded")
    };
    assert!(
        error.to_string().starts_with("git ls-files failed:"),
        "{error}"
    );
}

/// A tracked path that is not UTF-8 fails the Git listing rather than being
/// dropped silently.
#[cfg(unix)]
#[tokio::test]
async fn a_non_utf8_tracked_name_fails_the_listing() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    write(root, "package.json", MANIFEST);
    std::fs::write(
        root.join(std::ffi::OsStr::from_bytes(b"bad\xffname")),
        MANIFEST,
    )
    .unwrap();
    git(root, &["add", "-A"]);
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let Err(error) = local_view(root, &scanner, &config).await else {
        panic!("the view succeeded")
    };
    assert!(
        error.to_string().contains("repository path is not UTF-8"),
        "{error}"
    );
}

/// The same non-UTF-8 name outside a work tree fails the walker's listing.
#[cfg(unix)]
#[tokio::test]
async fn a_non_utf8_name_fails_the_plain_walk() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "package.json", MANIFEST);
    std::fs::write(
        root.join(std::ffi::OsStr::from_bytes(b"bad\xffname")),
        MANIFEST,
    )
    .unwrap();
    let (config, scanner) = scanner("amends \"PatchulaConfig.pkl\"\n");
    let Err(error) = local_view(root, &scanner, &config).await else {
        panic!("the view succeeded")
    };
    assert!(
        error.to_string().contains("repository path is not UTF-8"),
        "{error}"
    );
}

/// A local directory without `patchula.pkl` is skipped with the opt-in
/// reason, not errored: the Count visits only repositories that invite him.
#[tokio::test]
async fn a_local_directory_without_config_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "package.json", MANIFEST);
    let cache = patchula_cache::Cache::open(":memory:", Default::default())
        .await
        .unwrap();
    let engine = patchula_engine::Engine::with_transport(
        "offline-token",
        cache,
        4,
        std::sync::Arc::new(NoTransport),
    )
    .unwrap();
    let report = engine
        .lookup_at(
            patchula_engine::Options {
                local: Some(dir.path().to_owned()),
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Skipped, "{repo:?}");
    assert!(
        repo.reason.as_deref().unwrap().contains("no patchula.pkl"),
        "{repo:?}"
    );
}

/// A directory name that is not a valid repository name still gets a
/// stable identity: the checkout reports as `local/` plus a hash of the
/// name, while a valid name keeps `local/<name>` unchanged.
#[tokio::test]
async fn a_directory_named_anything_is_looked_up() {
    let dir = tempfile::tempdir().unwrap();
    let odd = dir.path().join("count patchula@t3-üñïcode");
    std::fs::create_dir(&odd).unwrap();
    write(&odd, "package.json", MANIFEST);
    let named = dir.path().join("count-patchula");
    std::fs::create_dir(&named).unwrap();
    write(&named, "package.json", MANIFEST);
    let cache = patchula_cache::Cache::open(":memory:", Default::default())
        .await
        .unwrap();
    let engine = patchula_engine::Engine::with_transport(
        "offline-token",
        cache,
        4,
        std::sync::Arc::new(NoTransport),
    )
    .unwrap();
    for (checkout, repository) in [
        (
            odd,
            "local/0b4ab6c9dcf025d9fcc3edc10273ee8b27c9ca0622e77f3c828012287853bba6",
        ),
        (named, "local/count-patchula"),
    ] {
        let report = engine
            .lookup_at(
                patchula_engine::Options {
                    local: Some(checkout),
                    ..Default::default()
                },
                chrono::Utc::now(),
            )
            .await
            .unwrap();
        let repo = &report.repositories[0];
        assert_eq!(repo.status, patchula_report::Status::Skipped, "{repo:?}");
        assert_eq!(repo.repository, repository, "{repo:?}");
    }
}

/// A local checkout that commits registry credentials is refused: its
/// lockfile tools would fetch what they buy into the shared public cache
/// partition.
#[tokio::test]
async fn a_local_checkout_that_commits_credentials_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "patchula.pkl",
        "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"npm\" }\n",
    );
    write(dir.path(), "package.json", MANIFEST);
    write(dir.path(), ".npmrc", "//npm.acme.test/:_authToken=t0ken\n");
    let cache = patchula_cache::Cache::open(":memory:", Default::default())
        .await
        .unwrap();
    let engine = patchula_engine::Engine::with_transport(
        "offline-token",
        cache,
        4,
        std::sync::Arc::new(NoTransport),
    )
    .unwrap();
    let report = engine
        .lookup_at(
            patchula_engine::Options {
                local: Some(dir.path().to_owned()),
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let repo = &report.repositories[0];
    assert_eq!(repo.status, patchula_report::Status::Error, "{repo:?}");
    assert!(
        repo.reason
            .as_deref()
            .unwrap()
            .contains(".npmrc holds a credential in repository config"),
        "{repo:?}"
    );
}

/// A local read needs no transport: reaching one would be a bug.
struct NoTransport;
impl patchula_http::Transport for NoTransport {
    fn send(&self, _: reqwest::Request) -> patchula_http::Exchange<'_> {
        panic!("a local lookup must not reach the network")
    }
}
