use patchula_config::Config;
use patchula_manager::{Extraction, Scanner, apply, edits};
use patchula_words::{Manager, Source};

fn config() -> Config {
    static CONFIG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
    let mut config = CONFIG
        .get_or_init(|| {
            patchula_config::load_files(
                "/repo/patchula.pkl",
                std::collections::BTreeMap::from([(
                    "/repo/patchula.pkl".into(),
                    "amends \"PatchulaConfig.pkl\"".into(),
                )]),
            )
            .unwrap()
        })
        .clone();
    config.managers = vec![Manager::Pkl];
    config
}

fn extract(path: &str, text: &str) -> Extraction {
    Scanner::new(&config())
        .unwrap()
        .extract(&[(path.to_owned(), text.into())].into_iter().collect())
        .unwrap()
}

/// Each dependency as (name, package, current, located text).
fn read(text: &str) -> Vec<(String, String, String, String)> {
    extract("hk.pkl", text)
        .dependencies
        .into_iter()
        .map(|dep| {
            assert_eq!(dep.manager, Manager::Pkl);
            assert_eq!(dep.source, Source::Pkl);
            assert_eq!(dep.extract, None);
            (
                dep.name,
                dep.package,
                dep.current,
                text[dep.location.start..dep.location.end].to_owned(),
            )
        })
        .collect()
}

fn row(name: &str, package: &str, version: &str) -> (String, String, String, String) {
    (name.into(), package.into(), version.into(), version.into())
}

/// The package is the URI without scheme and version; a release URI's
/// version is located twice, once in the tag and once after the `@`.
#[test]
fn every_uri_form_names_its_package() {
    let text = concat!(
        "amends \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0#/Config.pkl\"\n",
        "import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0#/toml.pkl\"\n",
        "import* \"package://pkg.pkl-lang.org/github.com/owner/repo/lib@0.3.1-rc.1#/*.pkl\"\n",
        "local x = import(\"package://github.com/a/b/releases/download/b-1.2.3-final/b@1.2.3#/B.pkl\")\n",
    );
    let hk = "github.com/jdx/hk/releases/download/v%version%/hk";
    let b = "github.com/a/b/releases/download/b-%version%-final/b";
    assert_eq!(
        read(text),
        [
            row("hk", hk, "2.9.0"),
            row("hk", hk, "2.9.0"),
            row("pkl.toml", "pkg.pkl-lang.org/pkl-pantry/pkl.toml", "1.0.0"),
            row(
                "lib",
                "pkg.pkl-lang.org/github.com/owner/repo/lib",
                "0.3.1-rc.1"
            ),
            row("b", b, "1.2.3"),
            row("b", b, "1.2.3"),
        ]
    );
    // The package names its stream: the repository and the tag spelling.
    for (package, repository, tag, version) in [
        (hk, "jdx/hk", "v2.11.1", "2.11.1"),
        (
            "pkg.pkl-lang.org/pkl-pantry/pkl.toml",
            "apple/pkl-pantry",
            "pkl.toml@1.0.3",
            "1.0.3",
        ),
        (
            "pkg.pkl-lang.org/github.com/owner/repo/lib",
            "owner/repo",
            "lib@1.0.0",
            "1.0.0",
        ),
        (b, "a/b", "b-1.3.0-final", "1.3.0"),
    ] {
        let stream = patchula_config::PklPackage::parse(package).unwrap();
        assert_eq!(stream.repository, repository, "{package}");
        assert_eq!(stream.version(tag), Some(version), "{package}");
    }
}

/// Two packages of one monorepo are two packages, whatever their versions.
#[test]
fn monorepo_packages_stay_apart() {
    let text = concat!(
        "import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0#/toml.pkl\"\n",
        "import \"package://pkg.pkl-lang.org/pkl-pantry/k8s.contrib@1.0.0#/x.pkl\"\n",
    );
    let deps = extract("x.pkl", text).dependencies;
    assert_eq!(deps.len(), 2);
    assert_ne!(deps[0].id(), deps[1].id());
    assert_ne!(deps[0].declaration().key(), deps[1].declaration().key());
}

#[test]
fn comments_strings_and_other_imports_are_not_packages() {
    let text = concat!(
        "// import \"package://github.com/a/b/releases/download/v1.0.0/b@1.0.0#/B.pkl\"\n",
        "/* amends \"package://github.com/a/b/releases/download/v1.0.0/b@1.0.0#/B.pkl\" */\n",
        "x = \"import \\\"package://github.com/a/b/releases/download/v1.0.0/b@1.0.0#/B.pkl\\\"\"\n",
        "y = \"package://github.com/a/b/releases/download/v1.0.0/b@1.0.0#/B.pkl\"\n",
        "import \"local.pkl\"\n",
        "import \"https://example.com/x.pkl\"\n",
        "import \"@deps/x.pkl\"\n",
        "import \"pkl:json\"\n",
    );
    let extraction = extract("x.pkl", text);
    assert!(extraction.dependencies.is_empty());
    assert!(extraction.skipped.is_empty());
}

/// Pkl reads a package from any host, so the Count does: a path that is
/// none of the three release forms is the package as written, and its
/// lookup finds the versions through the host's metadata.
#[test]
fn packages_on_any_host_are_read() {
    let text = concat!(
        "import \"package://example.com/x/y@1.0.0#/Y.pkl\"\n",
        "import \"package://pkl.example.com:8443/team/lib@2.1.0-rc.1#/Lib.pkl\"\n",
        "import \"package://github.com/a/b/archive/b@1.0.0#/B.pkl\"\n",
        "import \"package://github.com/a/b/releases/download/latest/b@1.0.0#/B.pkl\"\n",
        "import \"package://github.com/a/b/releases/download/1.1.1.1.1/b@1.1.1#/B.pkl\"\n",
        "import \"package://GitHub.com/a/b/releases/download/v1.0.0/b@1.0.0#/B.pkl\"\n",
        "import \"package://pkg.pkl-lang.org/github.com/foo@1.0.0#/X.pkl\"\n",
    );
    assert_eq!(
        read(text),
        [
            row("y", "example.com/x/y", "1.0.0"),
            row("lib", "pkl.example.com:8443/team/lib", "2.1.0-rc.1"),
            row("b", "github.com/a/b/archive/b", "1.0.0"),
            // A tag without the version, or with it more than once, is part
            // of the path: only the version after the `@` moves.
            row("b", "github.com/a/b/releases/download/latest/b", "1.0.0"),
            row("b", "github.com/a/b/releases/download/1.1.1.1.1/b", "1.1.1"),
            row("b", "GitHub.com/a/b/releases/download/v1.0.0/b", "1.0.0"),
            row("foo", "pkg.pkl-lang.org/github.com/foo", "1.0.0"),
        ]
    );
    for dep in extract("x.pkl", text).dependencies {
        assert!(patchula_config::PklPackage::parse(&dep.package).is_none());
        assert!(
            patchula_config::pkl_package(&dep.package),
            "{}",
            dep.package
        );
    }
}

/// A URI that pins a checksum records it as the dependency's digest, and
/// the occurrence after the `@` covers it, so the update writes both.
#[test]
fn a_checksum_is_the_digest_of_the_declaration() {
    let hex = "ab5ec52c453bda3db3b4cb7302a8700ddb4565febc532d5173c0b97e317785d1";
    let text = format!(
        "import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0::sha256:{hex}#/toml.pkl\"\n\
         amends \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0::sha256:{hex}#/Config.pkl\"\n"
    );
    let deps = extract("x.pkl", &text).dependencies;
    let located: Vec<_> = deps
        .iter()
        .map(|dep| {
            (
                dep.current.as_str(),
                dep.digest.as_deref(),
                &text[dep.location.start..dep.location.end],
            )
        })
        .collect();
    let digest = format!("sha256:{hex}");
    let checksummed = format!("1.0.0::sha256:{hex}");
    let release = format!("2.9.0::sha256:{hex}");
    assert_eq!(
        located,
        [
            ("1.0.0", Some(digest.as_str()), checksummed.as_str()),
            // The tag's copy is the version alone.
            ("2.9.0", Some(digest.as_str()), "2.9.0"),
            ("2.9.0", Some(digest.as_str()), release.as_str()),
        ]
    );
    assert!(deps.iter().all(|dep| dep.proposing().pin.checksum));
}

#[test]
fn unreadable_package_uris_are_skipped_with_a_reason() {
    let upper = "AB5EC52C453BDA3DB3B4CB7302A8700DDB4565FEBC532D5173C0B97E317785D1";
    let text = format!(
        "import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0::sha256:abc#/toml.pkl\"\n\
         import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0::sha256:{upper}#/toml.pkl\"\n\
         import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0::md5:abc#/toml.pkl\"\n\
         import \"package://pkg.pkl-lang.org/p/x@1.0#/X.pkl\"\n\
         import \"package://user:secret@example.com/x/y@1.0.0#/Y.pkl\"\n\
         import \"package://pkg.pkl-lang.org/p/x\\u{{40}}1.0.0#/X.pkl\"\n\
         import \"package://example.com/a/b@1.0.0?token=secret#/A.pkl\"\n\
         import \"package://user:pa/ss@example.com/a/b@1.0.0#/A.pkl\"\n\
         import \"package://github.com/apple/pkl-pantry/releases/download/pkl.toml%401.0.0/pkl.toml@1.0.0#/toml.pkl\"\n\
         import \"package://[::1]/a/b@1.0.0#/A.pkl\"\n\
         import \"package://pkg.pkl-lang.org/pkl-pantry/..@1.0.0#/A.pkl\"\n\
         import \"package://pkg.pkl-lang.org/pkl-pantry/a|b@1.0.0#/A.pkl\"\n\
         import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0?x=::y#/toml.pkl\"\n\
         import \"package://example.com\"\n\
         import \"package://example.com:8443x/a/b@1.0.0#/A.pkl\"\n\
         import \"package://example.com/a/b@c@1.0.0#/A.pkl\"\n"
    );
    let extraction = extract("x.pkl", &text);
    assert!(
        extraction.dependencies.is_empty(),
        "{:?}",
        extraction.dependencies
    );
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            // A checksum is never shown.
            (
                Some(1),
                "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0"
            ),
            (
                Some(2),
                "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0"
            ),
            (
                Some(3),
                "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0"
            ),
            (Some(4), "package://pkg.pkl-lang.org/p/x@1.0"),
            (Some(5), "<unreadable URL>"),
            (Some(6), "package://pkg.pkl-lang.org/p/x@1.0.0"),
            // The query, which may hold a token, is never shown.
            (Some(7), "package://example.com/a/b@1.0.0"),
            // A password holding `/` ends the host early; it is hidden anyway.
            (Some(8), "<unreadable URL>"),
            (
                Some(9),
                "package://github.com/apple/pkl-pantry/releases/download/pkl.toml%401.0.0/pkl.toml@1.0.0",
            ),
            (Some(10), "<unreadable URL>"),
            (Some(11), "package://pkg.pkl-lang.org/pkl-pantry/..@1.0.0"),
            (Some(12), "package://pkg.pkl-lang.org/pkl-pantry/a|b@1.0.0"),
            (
                Some(13),
                "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0"
            ),
            (Some(14), "package://example.com"),
            (Some(15), "<unreadable URL>"),
            (Some(16), "package://example.com/a/b@c@1.0.0"),
        ]
    );
    // Each skip says why; a bad checksum, a bad version and an escape are
    // different reasons.
    let reason = |line: usize| {
        extraction
            .skipped
            .iter()
            .find(|s| s.line == Some(line))
            .map(|s| s.reason.as_str())
            .unwrap()
    };
    assert!(extraction.skipped.iter().all(|s| !s.reason.is_empty()));
    assert_eq!(reason(1), reason(2));
    assert_ne!(reason(1), reason(4));
    assert_ne!(reason(4), reason(6));
    assert_ne!(reason(1), reason(6));
}

fn replace(text: &str, value: &str) -> Result<String, String> {
    let extraction = extract("hk.pkl", text);
    assert!(!extraction.dependencies.is_empty());
    let mut changes = Vec::new();
    for dep in &extraction.dependencies {
        changes.extend(edits(dep, text, value, None)?);
    }
    apply(text, changes)
}

#[test]
fn an_update_moves_every_copy_of_the_version() {
    let text = "amends \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0#/Config.pkl\"\nimport \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0#/Builtins.pkl\"\n";
    assert_eq!(
        replace(text, "2.11.1").unwrap(),
        text.replace("v2.9.0/hk@2.9.0", "v2.11.1/hk@2.11.1")
    );
    let pantry = "import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0#/toml.pkl\"\n";
    assert_eq!(
        replace(pantry, "1.0.3").unwrap(),
        pantry.replace("@1.0.0", "@1.0.3")
    );
    let suffixed =
        "import \"package://github.com/a/b/releases/download/b-1.2.3-final/b@1.2.3#/B.pkl\"\n";
    assert_eq!(
        replace(suffixed, "1.3.0").unwrap(),
        suffixed.replace("b-1.2.3-final/b@1.2.3", "b-1.3.0-final/b@1.3.0")
    );
}

#[test]
fn an_unsafe_replacement_is_refused() {
    let text =
        "import \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0#/Config.pkl\"\n";
    for value in ["2.11.1\"", "2.11.1 x", "2.11.1\\"] {
        assert!(replace(text, value).is_err(), "{value}");
    }
}

/// A checksummed URI moves with the new version's checksum, in the copy
/// after the `@` only, and never without one.
#[test]
fn a_checksum_moves_with_its_version() {
    let old = "ab5ec52c453bda3db3b4cb7302a8700ddb4565febc532d5173c0b97e317785d1";
    let new = "1f8ec750430794149605ec2237ac51ce2e9eb010b29d64996ad8860ddc7feb8f";
    let text = format!(
        "amends \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0::sha256:{old}#/Config.pkl\"\n\
         import \"package://example.com/x/y@1.0.0::sha256:{old}#/Y.pkl\"\n"
    );
    let deps = extract("hk.pkl", &text).dependencies;
    let digest = format!("sha256:{new}");
    let edit = |dep: &patchula_manager::Dependency, value: &str, digest: Option<&str>| {
        edits(dep, &text, value, digest).and_then(|changes| apply(&text, changes))
    };
    let mut changes = Vec::new();
    for dep in deps.iter().filter(|dep| dep.name == "hk") {
        changes.extend(edits(dep, &text, "2.11.1", Some(&digest)).unwrap());
    }
    assert_eq!(
        apply(&text, changes).unwrap(),
        text.replace(
            &format!("v2.9.0/hk@2.9.0::sha256:{old}"),
            &format!("v2.11.1/hk@2.11.1::sha256:{new}")
        )
    );
    let y = deps.iter().find(|dep| dep.name == "y").unwrap();
    assert_eq!(
        edit(y, "1.2.0", Some(&digest)).unwrap(),
        text.replace(
            &format!("y@1.0.0::sha256:{old}"),
            &format!("y@1.2.0::sha256:{new}")
        )
    );
    let upper = format!("sha256:{}", new.to_uppercase());
    for (value, digest) in [
        // No checksum for the new version.
        ("1.2.0", None),
        ("1.2.0", Some("sha256:abc")),
        ("1.2.0", Some(upper.as_str())),
        ("1.2.0", Some(new)),
        ("1.2.0\"", Some(digest.as_str())),
    ] {
        assert!(edit(y, value, digest).is_err(), "{value} {digest:?}");
    }
}

#[test]
fn an_edit_refuses_a_file_that_changed_under_it() {
    let text =
        "import \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0#/Config.pkl\"\n";
    let dep = extract("hk.pkl", text).dependencies.remove(0);
    let moved = text.replace("v2.9.0/hk@2.9.0", "v2.9.1/hk@2.9.1");
    assert!(edits(&dep, &moved, "2.11.1", None).is_err());
}

/// Every Pkl module is read except the repository's own config, whose
/// imports config loading already limits to local modules, and so is every
/// `PklProject`.
#[test]
fn every_module_but_the_repository_config_is_read() {
    let scanner = Scanner::new(&config()).unwrap();
    for (path, needed) in [
        ("hk.pkl", true),
        ("deep/dir/module.pkl", true),
        ("sub/patchula.pkl", true),
        ("patchula.pkl", false),
        ("PklProject", true),
        ("sub/PklProject", true),
        ("PklProject.deps.json", false),
        ("module.pkl.txt", false),
    ] {
        assert_eq!(scanner.needs(path), needed, "{path}");
    }
}

/// A module pklr cannot lex is skipped with a warning, never read as empty.
#[test]
fn an_unlexable_module_is_skipped_with_a_warning() {
    let extraction = extract(
        "x.pkl",
        "x = \"\\(import(\"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0\"))",
    );
    assert!(extraction.dependencies.is_empty());
    assert_eq!(extraction.warnings.len(), 1, "{:?}", extraction.warnings);
    assert!(
        extraction.warnings[0]
            .message
            .starts_with("x.pkl: skipped:"),
        "{:?}",
        extraction.warnings
    );
}

/// A file that never writes `package:` imports nothing and warns nothing,
/// so text `.pkl` files that are no Pkl modules leave auto-merge and
/// cleanup on: Git LFS pointers and pickles of protocols 0 and 1, which can
/// be valid UTF-8.
#[test]
fn files_without_package_uris_are_not_lexed() {
    for text in [
        "version https://git-lfs.github.com/spec/v1\noid sha256:4ef92c37e5c5c0d5a4e6b9c8f1d2e3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e0\nsize 52428800\n",
        "version https://git-lfs.github.com/spec/v1\r\noid sha256:4ef92c37e5c5c0d5a4e6b9c8f1d2e3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e0\r\nsize 52428800\r\n",
        "}q\u{0}U\u{1}aq\u{1}K\u{1}s.",
        "(dp0\nS'key'\np1\nI42\ns.",
        "Vsay \"hi\np0\n.",
    ] {
        let extraction = extract("model.pkl", text);
        assert!(extraction.dependencies.is_empty(), "{text:?}");
        assert!(
            extraction.warnings.is_empty(),
            "{text:?}: {:?}",
            extraction.warnings
        );
    }
    let extraction = extract(
        "x.pkl",
        "import \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0\"\n// the end.",
    );
    assert_eq!(extraction.dependencies.len(), 1);
}

/// A URI the module only reaches through a decoded string is skipped, and a
/// decoded value never carries a line break or terminal escape into a report.
#[test]
fn decoded_uris_are_skipped_and_shown_safely() {
    let text = concat!(
        "import \"package://example.com/a\\nb\\u{1b}[31m/c@1.0.0\"\n",
        "import \"\"\"\n  package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0\n  \"\"\"\n",
    );
    let extraction = extract("x.pkl", text);
    assert!(extraction.dependencies.is_empty());
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (Some(1), "<unreadable URL>"),
            (
                Some(2),
                "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0"
            ),
        ]
    );
}

const HEX: &str = "ab5ec52c453bda3db3b4cb7302a8700ddb4565febc532d5173c0b97e317785d1";
const NEW_HEX: &str = "1f8ec750430794149605ec2237ac51ce2e9eb010b29d64996ad8860ddc7feb8f";

fn project() -> String {
    format!(
        "amends \"pkl:Project\"\n\
         \n\
         dependencies {{\n\
         \x20 [\"toml\"] {{ uri = \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0\" }}\n\
         \x20 [\"hk\"] {{\n\
         \x20   uri = \"package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0\"\n\
         \x20   checksums {{ sha256 = \"{HEX}\" }}\n\
         \x20 }}\n\
         \x20 [\"lib\"] = import(\"../lib/PklProject\")\n\
         \x20 [\"pinned\"] {{ uri = \"package://example.com/a/b@1.0.0::sha256:{HEX}\" }}\n\
         \x20 [\"escaped\"] {{ uri = \"package://example.com/a/c\\u{{40}}1.0.0\" }}\n\
         \x20 [\"fragment\"] {{ uri = \"package://example.com/a/d@1.0.0#/D.pkl\" }}\n\
         \x20 [\"short\"] {{ uri = \"package://example.com/a/e@1.0.0\"; checksums {{ sha256 = \"abc\" }} }}\n\
         \x20 [\"https\"] {{ uri = \"https://example.com/a/f@1.0.0\" }}\n\
         }}\n"
    )
}

/// A `PklProject` declares its packages in `dependencies`: each URI's
/// version is located as in a module, and a `checksums` block's SHA-256 is
/// the digest and one more occurrence of the declaration.
#[test]
fn a_project_declares_its_packages() {
    let text = project();
    let extraction = extract("config/PklProject", &text);
    let hk = "github.com/jdx/hk/releases/download/v%version%/hk";
    let located: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|dep| {
            (
                dep.name.as_str(),
                dep.package.as_str(),
                dep.current.as_str(),
                dep.digest.as_deref(),
                &text[dep.location.start..dep.location.end],
            )
        })
        .collect();
    let digest = format!("sha256:{HEX}");
    assert_eq!(
        located,
        [
            (
                "pkl.toml",
                "pkg.pkl-lang.org/pkl-pantry/pkl.toml",
                "1.0.0",
                None,
                "1.0.0"
            ),
            ("hk", hk, "2.9.0", Some(digest.as_str()), "2.9.0"),
            ("hk", hk, "2.9.0", Some(digest.as_str()), "2.9.0"),
            ("hk", hk, "2.9.0", Some(digest.as_str()), HEX),
        ]
    );
    assert!(!extraction.dependencies[0].proposing().pin.checksum);
    assert!(
        extraction.dependencies[1..]
            .iter()
            .all(|dep| dep.proposing().pin.checksum)
    );
    // Every other entry is skipped, each with its own reason and a value
    // that shows no checksum.
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (Some(9), "import(\"../lib/PklProject\")"),
            (Some(10), "package://example.com/a/b@1.0.0"),
            (Some(11), "package://example.com/a/c@1.0.0"),
            (Some(12), "package://example.com/a/d@1.0.0"),
            (Some(13), "package://example.com/a/e@1.0.0"),
            (Some(14), "<unreadable URL>"),
        ]
    );
    let reasons: std::collections::BTreeSet<_> = extraction
        .skipped
        .iter()
        .map(|s| s.reason.as_str())
        .collect();
    assert_eq!(reasons.len(), skipped.len(), "{reasons:?}");
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
}

/// An update moves the URI's version and writes the new version's
/// checksum into the `checksums` block, and never moves without it.
#[test]
fn a_project_update_moves_the_version_and_its_checksum() {
    let text = project();
    let deps = extract("PklProject", &text).dependencies;
    let digest = format!("sha256:{NEW_HEX}");
    let mut changes = Vec::new();
    for dep in deps.iter().filter(|dep| dep.name == "hk") {
        changes.extend(edits(dep, &text, "2.11.1", Some(&digest)).unwrap());
    }
    let moved = apply(&text, changes).unwrap();
    assert_eq!(
        moved,
        text.replace("v2.9.0/hk@2.9.0", "v2.11.1/hk@2.11.1")
            .replacen(
                &format!("sha256 = \"{HEX}\""),
                &format!("sha256 = \"{NEW_HEX}\""),
                1
            )
    );
    let project = patchula_config::pkl_project(&moved).unwrap();
    assert_eq!(project.dependencies.len(), 8);
    for dep in deps.iter().filter(|dep| dep.name == "hk") {
        assert!(edits(dep, &text, "2.11.1", None).is_err());
    }
    let toml = deps.iter().find(|dep| dep.name == "pkl.toml").unwrap();
    assert_eq!(
        apply(&text, edits(toml, &text, "1.0.3", None).unwrap()).unwrap(),
        text.replace("pkl.toml@1.0.0", "pkl.toml@1.0.3")
    );
}

/// A project whose dependencies cannot be read without evaluating it is
/// skipped whole, with the reason, and no package is read from it.
#[test]
fn a_computed_project_is_skipped_whole() {
    for text in [
        "amends \"pkl:Project\"\nlocal v = \"1.0.0\"\ndependencies { [\"a\"] { uri = \"package://example.com/a@\\(v)\" } }\n",
        "amends \"base.pkl\"\ndependencies { [\"a\"] { uri = \"package://example.com/a@1.0.0\" } }\n",
    ] {
        let extraction = extract("PklProject", text);
        assert!(extraction.dependencies.is_empty(), "{text}");
        assert_eq!(extraction.skipped.len(), 1, "{text}");
        assert_eq!(extraction.skipped[0].value, "dependencies");
        assert!(extraction.warnings.is_empty());
    }
    // A module that only shares the name's extension is not a project.
    let extraction = extract(
        "base.pkl",
        "amends \"pkl:Project\"\ndependencies { [\"a\"] { uri = \"package://example.com/a@1.0.0\" } }\n",
    );
    assert!(extraction.dependencies.is_empty());
    assert!(extraction.skipped.is_empty());
}
