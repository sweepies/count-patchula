//! The real Helm and uv regenerating `Chart.lock` and a uv-exported
//! `pylock.toml` through the runner.
//!
//! A loopback server is a Helm chart repository serving `fixture` at 1.0.0
//! and 2.0.0.
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;

/// A loopback chart repository.
struct Server {
    base: String,
}

impl Server {
    fn start() -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Arc::new(Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
        });
        let serving = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = serving.clone();
                std::thread::spawn(move || server.respond(stream));
            }
        });
        server
    }
    fn chart(version: &str) -> Vec<u8> {
        real_sparse_registry::gzip(&real_sparse_registry::tar(&[(
            "fixture/Chart.yaml".into(),
            format!("apiVersion: v2\nname: fixture\nversion: {version}\n").into_bytes(),
        )]))
    }
    fn answer(&self, path: &str) -> Option<(&'static str, Vec<u8>)> {
        let base = &self.base;
        match path
            .trim_matches('/')
            .split('/')
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["charts", "index.yaml"] => {
                let entries: String = ["1.0.0", "2.0.0"]
                    .iter()
                    .map(|version| {
                        format!(
                            "  - apiVersion: v2\n    name: fixture\n    version: {version}\n    urls:\n      - {base}/charts/fixture-{version}.tgz\n"
                        )
                    })
                    .collect();
                Some((
                    "application/yaml",
                    format!("apiVersion: v1\nentries:\n  fixture:\n{entries}").into_bytes(),
                ))
            }
            ["charts", file] => {
                let version = file.strip_prefix("fixture-")?.strip_suffix(".tgz")?;
                Some(("application/gzip", Self::chart(version)))
            }
            _ => None,
        }
    }
    fn respond(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                break;
            }
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
        let path = path.split(['?', '#']).next().unwrap_or(&path).to_owned();
        let mut stream = stream;
        let response = match self.answer(&path) {
            Some((kind, body)) => {
                let mut head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                head.extend(body);
                head
            }
            None => {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        };
        let _ = stream.write_all(&response);
    }
}

/// Plan `files` with `edits` applied and `jobs` to run, through the real
/// tools, and return the plan.
async fn run(
    files: &BTreeMap<String, String>,
    edits: &[(&str, String)],
    jobs: Vec<Job>,
    changes: Vec<patchula_update::Change>,
    maintenance_run: bool,
) -> Plan {
    let executor = fixture(files.clone(), false, true);
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor);
    let mut snapshot = snapshot(files);
    let config = config();
    let mut p = refresh(&config, &snapshot).unwrap().unwrap();
    if !maintenance_run {
        let mut draft = Draft::from(p).update().lock_jobs(jobs).changes(changes);
        for (path, content) in edits {
            draft = draft.content(*path, content.clone());
        }
        p = draft.build();
    }
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    p
}

fn change(
    source: Source,
    package: &str,
    file: &str,
    value: &str,
    version: &str,
) -> patchula_update::Change {
    patchula_update::Change {
        registry: None,
        source,
        package: package.into(),
        file: file.into(),
        current: "1.0.0".into(),
        current_version: Some("1.0.0".into()),
        value: Some(value.into()),
        version: Some(version.into()),
        digest: None,
        kind: patchula_words::Update::Major,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    }
}

/// The real Helm without the Count's runner: `helm dependency update` in
/// `dir`, with configuration, data and cache of its own.
fn helm(dir: &Path) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    Command::new("mise")
        .args([
            "exec",
            &default_spec("helm"),
            "--",
            "helm",
            "dependency",
            "update",
            ".",
        ])
        .current_dir(dir)
        .env("MISE_OFFLINE", "1")
        .env("HELM_CACHE_HOME", home.path().join("cache"))
        .env("HELM_CONFIG_HOME", home.path().join("config"))
        .env("HELM_DATA_HOME", home.path().join("data"))
        .output()
        .unwrap()
}

fn chart(base: &str, version: &str) -> String {
    format!(
        "apiVersion: v2\nname: app\nversion: 0.1.0\ndependencies:\n  - name: fixture\n    version: {version}\n    repository: {base}/charts\n"
    )
}

/// The real Helm moves `Chart.lock` with the chart's edit, keeps none of the
/// archives it downloads, and leaves a lock that already records what it
/// resolves byte for byte as it was.
#[tokio::test]
async fn real_helm_regenerates_chart_lock() {
    let server = Server::start();
    let base = server.base.clone();
    // A lock Helm wrote for 1.0.0, with the digest Helm computes.
    let seed = |version: &str| -> String {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Chart.yaml"), chart(&base, version)).unwrap();
        let output = helm(dir.path());
        assert!(output.status.success(), "{output:?}");
        std::fs::read_to_string(dir.path().join("Chart.lock")).unwrap()
    };
    let lock = seed("1.0.0");
    let files = BTreeMap::from([
        ("Chart.yaml".to_string(), chart(&base, "1.0.0")),
        ("Chart.lock".to_string(), lock.clone()),
    ]);
    let package = format!("{base}/charts|fixture");
    let p = run(
        &files,
        &[("Chart.yaml", chart(&base, "2.0.0"))],
        vec![Job::new(Ecosystem::Helm, "", Scope::Directory)],
        vec![change(
            Source::Helm,
            &package,
            "Chart.yaml",
            "2.0.0",
            "2.0.0",
        )],
        false,
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let locked = patchula_manager::helm::locked(&p.contents()["Chart.lock"]).unwrap();
    assert_eq!(locked, vec![(package.clone(), "2.0.0".to_string())]);
    assert!(
        p.contents().keys().all(|path| !path.starts_with("charts/")),
        "{:?}",
        p.contents().keys()
    );
    // A chart without a lock gets the one Helm writes itself.
    let unlocked = BTreeMap::from([("Chart.yaml".to_string(), chart(&base, "1.0.0"))]);
    let executor = fixture(unlocked.clone(), false, true);
    let (p, warnings) = create(&unlocked, &[(Manager::Helm, "Chart.lock")], executor).await;
    assert_eq!(
        p.contents().keys().collect::<Vec<_>>(),
        ["Chart.lock"],
        "{:?} {warnings:?}",
        p.action()
    );
    // Maintenance resolves what the lock records: nothing to publish.
    let p = run(&files, &[], Vec::new(), Vec::new(), true).await;
    assert!(
        !p.action()
            .files
            .iter()
            .any(|file| file.path == "Chart.lock"),
        "{:?}",
        p.action()
    );
}

/// A chart in `app/` with the repository's `fixture` and a `file://`
/// dependency on `local`.
fn chart_with_local(base: &str, version: &str, local: &str) -> String {
    format!(
        "{}  - name: common\n    version: 0.1.0\n    repository: {local}\n",
        chart(base, version)
    )
}

/// A `file://` dependency regenerates `Chart.lock` with the real Helm when
/// it names a chart directory inside the repository, and holds the update
/// when it names anything else, before Helm runs.
#[tokio::test]
async fn real_helm_follows_file_charts_only_inside_the_repository() {
    let server = Server::start();
    let base = server.base.clone();
    let package = format!("{base}/charts|fixture");
    let plan = |local: &str| {
        let files = BTreeMap::from([
            (
                "app/Chart.yaml".to_string(),
                chart_with_local(&base, "1.0.0", local),
            ),
            (
                "app/Chart.lock".to_string(),
                "dependencies: []\n".to_string(),
            ),
            (
                "common/Chart.yaml".to_string(),
                "apiVersion: v2\nname: common\nversion: 0.1.0\n".to_string(),
            ),
        ]);
        let edit = chart_with_local(&base, "2.0.0", local);
        let package = package.clone();
        async move {
            run(
                &files,
                &[("app/Chart.yaml", edit)],
                vec![Job::new(Ecosystem::Helm, "app", Scope::Directory)],
                vec![change(
                    Source::Helm,
                    &package,
                    "app/Chart.yaml",
                    "2.0.0",
                    "2.0.0",
                )],
                false,
            )
            .await
        }
    };
    let p = plan("file://../common").await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let lock = &p.contents()["app/Chart.lock"];
    assert!(lock.contains("name: common"), "{lock}");
    assert!(
        p.contents().keys().all(|path| !path.contains("charts/")),
        "{:?}",
        p.contents().keys()
    );
    // As written in `Chart.yaml`, and as the reason shows it: Helm drops
    // the bell and reads `file://../../outside`, and keeps the tab.
    for (local, shown) in [
        ("file://../../outside", "file://../../outside"),
        (
            "file://../common/../../outside",
            "file://../common/../../outside",
        ),
        ("file:///etc", "file:///etc"),
        ("file://../missing", "file://../missing"),
        ("FILE://../../outside", "FILE://../../outside"),
        ("\"\\afile://../../outside\"", "\\u{7}file://../../outside"),
        ("\"file://../common\\t\"", "file://../common\\t"),
    ] {
        let p = plan(local).await;
        assert_eq!(
            p.action().status,
            BranchStatus::Skipped,
            "{local}: {:?}",
            p.action()
        );
        assert!(
            p.action()
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("Chart.lock") && reason.contains(shown)),
            "{local}: {:?}",
            p.action().reason
        );
    }
}

/// A chart directory `outside` beside `repo`, and `repo/app` holding
/// `files`, laid out for the real Helm without the Count. `file://../../outside`
/// from `app` names the chart outside the repository.
fn outside_layout(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("outside")).unwrap();
    std::fs::write(
        temp.path().join("outside/Chart.yaml"),
        "apiVersion: v2\nname: outside\nversion: 6.6.6\n",
    )
    .unwrap();
    let app = temp.path().join("repo/app");
    std::fs::create_dir_all(&app).unwrap();
    for (name, text) in files {
        std::fs::write(app.join(name), text).unwrap();
    }
    (temp, app)
}

/// The `outside` dependency of the control charts.
const OUTSIDE: &str = "name: outside\n    version: 6.6.6\n    repository: file://../../outside";

/// Plan the update of `app/Chart.yaml`'s `fixture` from 1.0.0 to 2.0.0
/// through the runner, with `extra` files beside the chart.
async fn plan_app(base: &str, before: &str, after: &str, extra: &[(&str, &str)]) -> Plan {
    let mut files = BTreeMap::from([
        ("app/Chart.yaml".to_string(), before.to_string()),
        (
            "app/Chart.lock".to_string(),
            "dependencies: []\n".to_string(),
        ),
    ]);
    for (name, text) in extra {
        files.insert(format!("app/{name}"), (*text).to_string());
    }
    run(
        &files,
        &[("app/Chart.yaml", after.to_string())],
        vec![Job::new(Ecosystem::Helm, "app", Scope::Directory)],
        vec![change(
            Source::Helm,
            &format!("{base}/charts|fixture"),
            "app/Chart.yaml",
            "2.0.0",
            "2.0.0",
        )],
        false,
    )
    .await
}

fn assert_held(p: &Plan, case: &str, shown: &str) {
    assert_eq!(
        p.action().status,
        BranchStatus::Skipped,
        "{case}: {:?}",
        p.action()
    );
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains(shown)),
        "{case}: {:?}",
        p.action().reason
    );
}

/// Helm reads `requirements.yaml`'s dependencies over `Chart.yaml`'s for a
/// chart of any `apiVersion`, so the Count checks its `file://`
/// repositories too, and holds a chart whose `requirements.yaml` names a
/// chart outside the repository before Helm runs. Helm reads
/// `requirements.lock` in place of `Chart.lock`, so a chart with one is
/// held as well.
#[tokio::test]
async fn real_helm_reads_requirements_yaml() {
    let server = Server::start();
    let base = server.base.clone();
    let requirements = format!("dependencies:\n  - {OUTSIDE}\n");
    // The control: Helm resolves the outside chart `requirements.yaml`
    // names, beside a `Chart.yaml` that names only the repository's.
    let (_control, app) = outside_layout(&[
        ("Chart.yaml", &chart(&base, "1.0.0")),
        ("requirements.yaml", &requirements),
    ]);
    let output = helm(&app);
    assert!(output.status.success(), "{output:?}");
    let lock = std::fs::read_to_string(app.join("Chart.lock")).unwrap();
    assert!(
        lock.contains("file://../../outside") && lock.contains("6.6.6"),
        "{lock}"
    );
    let p = plan_app(
        &base,
        &chart(&base, "1.0.0"),
        &chart(&base, "2.0.0"),
        &[("requirements.yaml", &requirements)],
    )
    .await;
    assert_held(&p, "requirements.yaml", "file://../../outside");

    // The control: with the lock Helm wrote moved to `requirements.lock`,
    // Helm reads it as the chart's lock and writes no `Chart.lock`.
    let (_control, app) = outside_layout(&[("Chart.yaml", &chart(&base, "1.0.0"))]);
    let output = helm(&app);
    assert!(output.status.success(), "{output:?}");
    std::fs::rename(app.join("Chart.lock"), app.join("requirements.lock")).unwrap();
    let output = helm(&app);
    assert!(output.status.success(), "{output:?}");
    assert!(!app.join("Chart.lock").exists());
    let requirements_lock = std::fs::read_to_string(app.join("requirements.lock")).unwrap();
    let p = plan_app(
        &base,
        &chart(&base, "1.0.0"),
        &chart(&base, "2.0.0"),
        &[("requirements.lock", &requirements_lock)],
    )
    .await;
    assert_held(&p, "requirements.lock", "requirements.lock");
}

/// A `Chart.yaml` Helm reads differently from a plain YAML reader (the last
/// of duplicate keys, the first of several documents, merge keys, field
/// names in any case) makes the real Helm read a chart outside the
/// repository; the Count holds each before Helm runs instead of reading it
/// as listing no such dependency, and reads a field name in any case as
/// the field.
#[tokio::test]
async fn real_helm_chart_yaml_read_as_helm_reads_it() {
    let server = Server::start();
    let base = server.base.clone();
    let head = "apiVersion: v2\nname: app\nversion: 0.1.0\n";
    // Each chart's `FIXTURE` is the repository's `fixture` at the
    // version planned.
    let fixture = |version: &str| {
        format!("  - name: fixture\n    version: {version}\n    repository: {base}/charts\n")
    };
    let cases = [
        (
            "duplicate keys",
            format!("dependencies:\nFIXTUREdependencies:\nFIXTURE  - {OUTSIDE}\n"),
        ),
        (
            "duplicate keys in a dependency",
            format!(
                "dependencies:\nFIXTURE  - name: outside\n    version: 6.6.6\n    repository: {base}/charts\n    repository: file://../../outside\n"
            ),
        ),
        (
            "multiple documents",
            format!("dependencies:\nFIXTURE  - {OUTSIDE}\n---\n{head}"),
        ),
        (
            "merge keys",
            "dependencies:\nFIXTURE  - <<: {name: outside, version: 6.6.6, repository: \"file://../../outside\"}\n".to_string(),
        ),
        (
            "merge keys through an alias",
            "x-outside: &outside\n  name: outside\n  version: 6.6.6\n  repository: file://../../outside\ndependencies:\nFIXTURE  - <<: *outside\n".to_string(),
        ),
        (
            "field names in another case",
            "dependencies:\nFIXTURE  - name: outside\n    version: 6.6.6\n    Repository: file://../../outside\n".to_string(),
        ),
    ];
    for (case, body) in &cases {
        let chart = |version: &str| format!("{head}{}", body.replace("FIXTURE", &fixture(version)));
        // The control: Helm reads the outside chart and records it.
        let (_control, app) = outside_layout(&[("Chart.yaml", &chart("1.0.0"))]);
        let output = helm(&app);
        assert!(output.status.success(), "{case}: {output:?}");
        let lock = std::fs::read_to_string(app.join("Chart.lock")).unwrap();
        assert!(
            lock.contains("file://../../outside") && lock.contains("6.6.6"),
            "{case}: {lock}"
        );
        let p = plan_app(&base, &chart("1.0.0"), &chart("2.0.0"), &[]).await;
        // A field name in another case is the field Helm reads, and its
        // repository is checked as any other.
        let shown = if case.contains("case") {
            "file://../../outside"
        } else {
            "Chart.yaml"
        };
        assert_held(&p, case, shown);
    }
}

/// The `Chart.lock` Helm wrote is discarded when it records a `file://`
/// dependency outside the checkout, whatever let Helm read it, and kept
/// when the dependency is a chart directory inside.
#[test]
fn real_helm_lock_recording_an_outside_chart_is_discarded() {
    let (temp, app) = outside_layout(&[(
        "Chart.yaml",
        &format!(
            "apiVersion: v2\nname: app\nversion: 0.1.0\ndependencies:\n  - {OUTSIDE}\n  - name: common\n    version: 0.1.0\n    repository: file://../common\n"
        ),
    )]);
    let root = temp.path().join("repo");
    let common = "apiVersion: v2\nname: common\nversion: 0.1.0\n";
    std::fs::create_dir_all(root.join("common")).unwrap();
    std::fs::write(root.join("common/Chart.yaml"), common).unwrap();
    let output = helm(&app);
    assert!(output.status.success(), "{output:?}");
    std::fs::remove_dir_all(app.join("charts")).unwrap();
    let lock = std::fs::read_to_string(app.join("Chart.lock")).unwrap();
    let baseline = BTreeMap::from([(
        "common/Chart.yaml".to_string(),
        BaseFile {
            sha: String::new(),
            mode: "100644".into(),
            content: common.into(),
        },
    )]);
    let held = super::super::helm::recorded_outside("app", &baseline, &root, "Chart.lock", &lock);
    assert!(
        matches!(&held, Err(contract::Failure::Refused(reason)) if reason.contains("file://../../outside")),
        "{held:?}"
    );
    // The same lock without the outside chart is kept.
    let inside: String = {
        let mut value: serde_yaml_ng::Value = serde_yaml_ng::from_str(&lock).unwrap();
        value["dependencies"]
            .as_sequence_mut()
            .unwrap()
            .retain(|dependency| dependency["name"] != "outside");
        serde_yaml_ng::to_string(&value).unwrap()
    };
    assert!(inside.contains("file://../common") && !inside.contains("outside"));
    super::super::helm::recorded_outside("app", &baseline, &root, "Chart.lock", &inside).unwrap();
}

/// A `pylock.toml` uv exported is exported again from the regenerated
/// `uv.lock` with the options its header records; one pip wrote is refused.
#[tokio::test]
async fn real_uv_exports_pylock_again() {
    let project = "[project]\nname = \"fixture\"\nversion = \"1.0.0\"\nrequires-python = \">=3.12\"\ndependencies = []\n";
    let pylock = "# This file was autogenerated by uv via the following command:\n#    uv export --format pylock.toml -o pylock.toml --no-dev\nlock-version = \"1.0\"\ncreated-by = \"uv\"\nrequires-python = \">=3.9\"\n";
    let files = BTreeMap::from([
        ("pyproject.toml".to_string(), project.to_string()),
        (
            "uv.lock".to_string(),
            "version = 1\nrequires-python = \">=3.9\"\n".to_string(),
        ),
        ("pylock.toml".to_string(), pylock.to_string()),
        (
            ".python-version".to_string(),
            format!("{}\n", default_version("python")),
        ),
    ]);
    let p = run(&files, &[], Vec::new(), Vec::new(), true).await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let exported = &p.contents()["pylock.toml"];
    assert!(
        exported.contains("requires-python = \">=3.12\""),
        "{exported}"
    );
    assert!(exported.contains("--no-dev"), "{exported}");
    assert!(exported.contains("created-by = \"uv\""), "{exported}");
    let mut pip = files.clone();
    pip.insert(
        "pylock.toml".into(),
        "lock-version = \"1.0\"\ncreated-by = \"pip\"\n".into(),
    );
    let p = run(&pip, &[], Vec::new(), Vec::new(), true).await;
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("pylock.toml")),
        "{:?}",
        p.action()
    );
    assert!(!p.action().files.iter().any(|f| f.path == "pylock.toml"));
}
