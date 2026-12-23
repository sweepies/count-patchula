//! What the scoped warnings cannot prove by type: that a file which fails
//! to parse, or cannot be read, leaves every declaration it changes
//! uncertain under the matching rule, so no PR touching that declaration is
//! closed or merged. Each corpus file in turn is replaced with text no
//! manager parses, and then marked unread, the corpus is extracted again,
//! and every declaration that disappeared or changed must be reached by the
//! warnings that extraction gave. An unread file reaches readers a broken
//! one does not (a properties file another file's variables resolve
//! through, an inherited parent), so both run.
use patchula_manager::{Dependency, Files, Scanner, Text, Unread};
use patchula_report::{Repository, Status};
use patchula_update::evidence::Target;
use patchula_update::{Depends, Evidence};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

fn walk(root: &Path, dir: &Path, scanner: &Scanner, files: &mut Files, all: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, scanner, files, all);
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if scanner.needs(&relative)
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            files.insert(relative.clone(), text.into());
        }
        all.push(relative);
    }
}

/// Every declaration, keyed as a PR's targets name it, with what it
/// declares.
fn declarations(dependencies: &[Dependency]) -> BTreeMap<Target, BTreeSet<String>> {
    let mut out = BTreeMap::<Target, BTreeSet<String>>::new();
    for dep in dependencies {
        out.entry(Target {
            file: dep.file.clone(),
            source: dep.source,
            package: dep.package.clone(),
        })
        .or_default()
        .insert(format!(
            "{} {} {:?} {:?} {:?}",
            dep.name, dep.current, dep.resolved, dep.digest, dep.registry
        ));
    }
    out
}

/// Extracting the corpus once per file is slow, so the files are shared out
/// between the cores.
fn unreached(broken: impl Fn() -> Text + Sync) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus");
    let config = patchula_config::load(&root).unwrap();
    let scanner = Scanner::new(&config).unwrap();
    let mut files = Files::new();
    let mut all = Vec::new();
    walk(&root, &root, &scanner, &mut files, &mut all);
    loop {
        let more = scanner.more(&files, all.iter().map(String::as_str));
        if more.is_empty() {
            break;
        }
        for path in more {
            let text = std::fs::read_to_string(root.join(&path)).unwrap();
            files.insert(path, text.into());
        }
    }
    let baseline = declarations(&scanner.extract(&files).unwrap().dependencies);
    let paths: Vec<&String> = files.keys().collect();
    let next = AtomicUsize::new(0);
    let check = || {
        let mut unreached = Vec::new();
        while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
            unreached.extend(unreached_by(path, broken(), &scanner, &files, &baseline));
        }
        unreached
    };
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    let mut unreached: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..workers).map(|_| scope.spawn(check)).collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    unreached.sort();
    unreached
}

/// The declarations that changed when `path` was replaced with `broken`,
/// and that no warning reaches.
fn unreached_by(
    path: &str,
    broken: Text,
    scanner: &Scanner,
    files: &Files,
    baseline: &BTreeMap<Target, BTreeSet<String>>,
) -> Vec<String> {
    let mut unreached = Vec::new();
    let mut corrupted = files.clone();
    corrupted.insert(path.to_owned(), broken);
    let extraction = match scanner.extract(&corrupted) {
        Ok(extraction) => extraction,
        // The whole repository fails, and nothing is closed or merged.
        Err(_) => return unreached,
    };
    // A file a lenient format reads as holding nothing, with no
    // warning, is a file whose declarations were removed: closing
    // their PRs is right.
    if extraction.warnings.is_empty() {
        return unreached;
    }
    let evidence = Evidence::of(&Repository {
        repository: "corpus".into(),
        status: Status::Complete,
        reason: None,
        package_files: Vec::new(),
        warnings: extraction.warnings.clone(),
        skipped: Vec::new(),
        notices: Vec::new(),
        lookup_failures: Vec::new(),
        tooling: Vec::new(),
        default_branch: None,
        commit: None,
    });
    let after = declarations(&extraction.dependencies);
    for (target, declared) in baseline {
        if after.get(target) == Some(declared) {
            continue;
        }
        let depends = Depends::Targets {
            targets: BTreeSet::from([target.clone()]),
            files: BTreeSet::new(),
            whole_extraction: false,
        };
        if evidence.certain(&depends).is_some() {
            unreached.push(format!(
                "{path} broken: {} {} {} changed, warnings {:?}",
                target.file,
                target.source,
                target.package,
                extraction
                    .warnings
                    .iter()
                    .map(|w| (&w.scope, &w.message))
                    .collect::<Vec<_>>()
            ));
        }
    }
    unreached
}

#[test]
fn a_file_that_fails_to_parse_leaves_what_it_changes_uncertain() {
    let unreached = unreached(|| "{{{ [[[ <<< \"\n\t= : ]]] }}} >".into());
    assert!(unreached.is_empty(), "{unreached:#?}");
}

#[test]
fn a_file_that_cannot_be_read_leaves_what_it_changes_uncertain() {
    let unreached = unreached(|| Text::Unread(Unread::Failed));
    assert!(unreached.is_empty(), "{unreached:#?}");
}
