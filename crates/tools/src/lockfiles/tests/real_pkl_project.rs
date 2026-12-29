//! The real Pkl regenerating `PklProject.deps.json` through the runner.
//!
//! Real `pkl project package` builds the packages a loopback host serves
//! over TLS: `lib` 1.0.0 and 1.1.0, which depends on `util` 1.2.0, `util`
//! 1.0.0 and 1.2.0, and `priv` 1.0.0 and 2.0.0 under `/private`, which
//! answers only requests with the operator's credentials. The repository's
//! own project throws when it is evaluated, which the Count's run never
//! does. Each lock the Count writes is byte for byte the one real `pkl
//! project resolve` writes for the repository's own project without that
//! trap, and real `pkl eval` evaluates the project's module against it.
use super::*;
use patchula_http::{Auth, Credential};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;

const USER: &str = "ci";
const PASSWORD: &str = "s3cret";

/// A loopback package host over TLS, serving the files `pkl project
/// package` wrote under `/pkgs` and `/private`.
struct Host {
    /// `127.0.0.1:<port>`.
    authority: String,
    config: Arc<rustls::ServerConfig>,
    certs: tempfile::TempDir,
    files: tempfile::TempDir,
    /// Every request's path and whether it carried the credentials.
    requests: Mutex<Vec<(String, bool)>>,
}

impl Host {
    fn start() -> Arc<Self> {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let mut leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        leaf.use_authority_key_identifier_extension = true;
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);
        let cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
        let mut config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let certs = tempfile::tempdir().unwrap();
        std::fs::write(certs.path().join("ca.pem"), ca.pem()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = Arc::new(Self {
            authority: listener.local_addr().unwrap().to_string(),
            config: Arc::new(config),
            certs,
            files: tempfile::tempdir().unwrap(),
            requests: Mutex::new(Vec::new()),
        });
        let serving = host.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let host = serving.clone();
                std::thread::spawn(move || host.serve(stream));
            }
        });
        host
    }
    fn cert_file(&self) -> PathBuf {
        self.certs.path().join("ca.pem")
    }
    fn requests(&self) -> Vec<(String, bool)> {
        self.requests.lock().unwrap().clone()
    }
    fn serve(&self, mut stream: TcpStream) {
        let Ok(mut conn) = rustls::ServerConnection::new(self.config.clone()) else {
            return;
        };
        let mut tls = rustls::Stream::new(&mut conn, &mut stream);
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match tls.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let target = head.split_whitespace().nth(1).unwrap_or("/");
        let path = target
            .split(['?', '#'])
            .next()
            .unwrap_or(target)
            .replace("%40", "@");
        let expected = {
            use base64::Engine;
            format!(
                "basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{PASSWORD}"))
            )
        };
        let authorized = head.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("authorization")
                    && value.trim().eq_ignore_ascii_case(&expected)
            })
        });
        self.requests
            .lock()
            .unwrap()
            .push((path.clone(), authorized));
        let file = match path.trim_start_matches('/').split_once('/') {
            Some((dir @ ("pkgs" | "private"), name)) if !name.contains('/') => {
                Some((dir == "private", self.files.path().join(dir).join(name)))
            }
            _ => None,
        };
        let (status, body) = match file {
            Some((true, _)) if !authorized => ("401 Unauthorized", Vec::new()),
            Some((_, file)) => match std::fs::read(file) {
                Ok(body) => ("200 OK", body),
                Err(_) => ("404 Not Found", Vec::new()),
            },
            None => ("404 Not Found", Vec::new()),
        };
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend(body);
        let _ = tls.write_all(&response);
        let _ = tls.flush();
        tls.conn.send_close_notify();
        let _ = tls.conn.complete_io(tls.sock);
    }
    /// The package URI of `name` at `version` under `dir`.
    fn uri(&self, dir: &str, name: &str, version: &str) -> String {
        format!("package://{}/{dir}/{name}@{version}", self.authority)
    }
    /// The SHA-256 Pkl wrote beside the metadata of `name` at `version`.
    fn checksum(&self, dir: &str, name: &str, version: &str) -> String {
        std::fs::read_to_string(
            self.files
                .path()
                .join(dir)
                .join(format!("{name}@{version}.sha256")),
        )
        .unwrap()
        .trim()
        .to_owned()
    }
    /// A settings module that gives Pkl the credentials for `/private`, as
    /// a user of the repository would have them.
    fn settings(&self, dir: &Path) -> PathBuf {
        use base64::Engine;
        let path = dir.join("settings.pkl");
        std::fs::write(
            &path,
            format!(
                "amends \"pkl:settings\"\nhttp {{ headers {{ [\"https://{}/private/**\"] {{ [\"Authorization\"] = \"Basic {}\" }} }} }}\n",
                self.authority,
                base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{PASSWORD}"))
            ),
        )
        .unwrap();
        path
    }
    /// Real `pkl` with the host's CA trusted, the given settings and no
    /// package cache, in `dir`.
    fn pkl(&self, dir: &Path, settings: &Path, args: &[&str]) -> std::process::Output {
        let mut command = Command::new("pkl");
        command.args(args).current_dir(dir).args([
            "--ca-certificates",
            self.cert_file().to_str().unwrap(),
            "--settings",
            settings.to_str().unwrap(),
            "--no-cache",
        ]);
        command.output().expect("pkl runs")
    }
    /// Package `name` at `version` under `dir`, depending on `dependencies`
    /// (name and URI); its module `Main.pkl` says which version it is.
    fn package(&self, dir: &str, name: &str, version: &str, dependencies: &[(&str, String)]) {
        let work = tempfile::tempdir().unwrap();
        let project = work.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let declared: String = dependencies
            .iter()
            .map(|(name, uri)| format!("  [\"{name}\"] {{ uri = \"{uri}\" }}\n"))
            .collect();
        std::fs::write(
            project.join("PklProject"),
            format!(
                "amends \"pkl:Project\"\npackage {{\n  name = \"{name}\"\n  baseUri = \"package://{authority}/{dir}/{name}\"\n  version = \"{version}\"\n  packageZipUrl = \"https://{authority}/{dir}/{name}@\\(version).zip\"\n}}\ndependencies {{\n{declared}}}\n",
                authority = self.authority
            ),
        )
        .unwrap();
        std::fs::write(
            project.join("Main.pkl"),
            format!("version = \"{version}\"\n"),
        )
        .unwrap();
        let settings = self.settings(work.path());
        if !dependencies.is_empty() {
            let output = self.pkl(
                work.path(),
                &settings,
                &["project", "resolve", project.to_str().unwrap()],
            );
            assert!(output.status.success(), "{output:?}");
        }
        let out = self.files.path().join(dir);
        let output = self.pkl(
            work.path(),
            &settings,
            &[
                "project",
                "package",
                project.to_str().unwrap(),
                "--skip-publish-check",
                "--output-path",
                out.to_str().unwrap(),
            ],
        );
        assert!(output.status.success(), "{output:?}");
    }
}

/// The repository's own project, written as a person writes one: comments,
/// a package section, evaluator settings, and a description that throws
/// whenever the project is evaluated.
fn project(host: &Host, lib: &str, util: &str, private: &str) -> String {
    let checksum = host.checksum("private", "priv", private);
    format!(
        "/// The app's project.\n\
         amends \"pkl:Project\"\n\
         \n\
         package {{\n\
         \x20 name = \"app\"\n\
         \x20 baseUri = \"package://example.invalid/app\"\n\
         \x20 version = \"0.1.0\"\n\
         \x20 packageZipUrl = \"https://example.invalid/app@\\(version).zip\"\n\
         \x20 description = throw(\"{TRAP}\")\n\
         }}\n\
         \n\
         evaluatorSettings {{ timeout = 30.s }}\n\
         \n\
         dependencies {{\n\
         \x20 // The library.\n\
         \x20 [\"lib\"] {{uri = \"{}\"}}\n\
         \x20 [\"util\"] {{\n\
         \x20   uri = \"{}\"\n\
         \x20 }}\n\
         \x20 [\"priv\"] {{\n\
         \x20   uri = \"{}\"\n\
         \x20   checksums {{ sha256 = \"{checksum}\" }}\n\
         \x20 }}\n\
         }}\n",
        host.uri("pkgs", "lib", lib),
        host.uri("pkgs", "util", util),
        host.uri("private", "priv", private),
    )
}

/// What the repository's project throws when it is evaluated.
const TRAP: &str = "the repository's project was evaluated";

/// The repository's project without the line that throws.
fn untrapped(text: &str) -> String {
    text.lines()
        .filter(|line| !line.contains(TRAP))
        .map(|line| format!("{line}\n"))
        .collect()
}

const MAIN: &str = "import \"@lib/Main.pkl\" as Lib\nimport \"@util/Main.pkl\" as Util\nimport \"@priv/Main.pkl\" as Priv\nlib = Lib.version\nutil = Util.version\npriv = Priv.version\n";

/// What real `pkl project resolve` writes for `text`, the repository's own
/// project, and what real `pkl eval` then prints for its module.
fn resolve_own(host: &Host, text: &str) -> (String, String) {
    let text = &untrapped(text);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("config");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("PklProject"), text).unwrap();
    std::fs::write(project.join("main.pkl"), MAIN).unwrap();
    let settings = host.settings(work.path());
    let output = host.pkl(
        work.path(),
        &settings,
        &["project", "resolve", project.to_str().unwrap()],
    );
    assert!(output.status.success(), "{output:?}");
    let lock = std::fs::read_to_string(project.join("PklProject.deps.json")).unwrap();
    let evaluated = eval(host, text, &lock);
    (lock, evaluated)
}

/// What real `pkl eval` prints for the module of a project written as
/// `text` and locked by `lock`.
fn eval(host: &Host, text: &str, lock: &str) -> String {
    let text = &untrapped(text);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("config");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("PklProject"), text).unwrap();
    std::fs::write(project.join("PklProject.deps.json"), lock).unwrap();
    std::fs::write(project.join("main.pkl"), MAIN).unwrap();
    let settings = host.settings(work.path());
    let output = host.pkl(&project, &settings, &["eval", "main.pkl"]);
    assert!(output.status.success(), "{text}\n{lock}\n{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Packages every version the tests use, and the repository's files: its
/// project at lib 1.0.0, util 1.0.0 and priv 1.0.0, locked by real Pkl.
fn setup() -> (Arc<Host>, BTreeMap<String, String>) {
    let host = Host::start();
    for version in ["1.0.0", "1.2.0"] {
        host.package("pkgs", "util", version, &[]);
    }
    host.package("pkgs", "lib", "1.0.0", &[]);
    host.package(
        "pkgs",
        "lib",
        "1.1.0",
        &[("util", host.uri("pkgs", "util", "1.2.0"))],
    );
    for version in ["1.0.0", "2.0.0"] {
        host.package("private", "priv", version, &[]);
    }
    let text = project(&host, "1.0.0", "1.0.0", "1.0.0");
    let (lock, _) = resolve_own(&host, &text);
    let files = BTreeMap::from([
        ("config/PklProject".to_string(), text),
        ("config/PklProject.deps.json".to_string(), lock),
        ("config/main.pkl".to_string(), MAIN.to_string()),
    ]);
    (host, files)
}

/// An operator entry for tools with the host's credentials.
fn entry(prefix: &str) -> Credential {
    Credential::new(
        prefix,
        Auth::Basic {
            username: USER.into(),
            password: PASSWORD.into(),
        },
    )
    .unwrap()
    .for_tools()
}

/// The repository's project with `package` moved from `current` to
/// `target` by the Count's own edit, with the new version's checksum.
fn edited(text: &str, package: &str, target: &str, digest: Option<&str>) -> String {
    let extraction = patchula_manager::Scanner::new(&config())
        .unwrap()
        .extract(
            &[("config/PklProject".to_owned(), text.to_owned().into())]
                .into_iter()
                .collect(),
        )
        .unwrap();
    let mut changes = Vec::new();
    for dep in extraction
        .dependencies
        .iter()
        .filter(|dep| dep.package == package)
    {
        changes.extend(patchula_manager::edits(dep, text, target, digest).unwrap());
    }
    assert!(!changes.is_empty(), "{package}");
    patchula_manager::apply(text, changes).unwrap()
}

/// Plan the update of `package` to `target` in `config/PklProject` through
/// the real Pkl, with `entries` as the operator's registry entries.
async fn plan(
    host: &Host,
    entries: &[Credential],
    files: &BTreeMap<String, String>,
    edit: String,
    package: &str,
    target: &str,
    digest: Option<String>,
) -> Plan {
    let mut executor = fixture(files.clone(), false, true);
    Arc::get_mut(&mut executor).unwrap().ca = Some(host.cert_file());
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor).with_registries(entries);
    let mut snapshot = snapshot(files);
    let config = config();
    let change = patchula_update::Change {
        registry: None,
        source: Source::Pkl,
        package: package.into(),
        file: "config/PklProject".into(),
        current: "1.0.0".into(),
        current_version: Some("1.0.0".into()),
        value: Some(target.into()),
        version: Some(target.into()),
        digest,
        kind: patchula_words::Update::Minor,
        merge: false,
        labels: Vec::new(),
        release_notes: false,
        body_notes: Vec::new(),
        skip_pr_limits: false,
        security: false,
        advisories: Vec::new(),
        image: None,
        via: Vec::new(),
        deprecated: None,
    };
    let mut p = Draft::new(BranchAction {
        repository: "demo/app".into(),
        branch: "patchula/pkl".into(),
        base_commit: "a".repeat(40),
        status: BranchStatus::Planned,
        reason: None,
        message: "m".into(),
        previous_commit: None,
        commit: None,
        verified: None,
        lockfile_pending: false,
        files: Vec::new(),
    })
    .update()
    .lock_jobs(vec![Job::new(Ecosystem::Pkl, "config", Scope::Directory)])
    .changes(vec![change])
    .content("config/PklProject", edit)
    .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    p
}

/// Moving `lib` regenerates the lock as Pkl resolves the repository's own
/// project: `util` follows `lib` 1.1.0 to 1.2.0, the newest version the
/// graph asks for. Moving the checksummed `priv` writes its new checksum,
/// reaches `/private` with the operator's credentials, and locks it.
/// Neither run evaluates the repository's project.
#[tokio::test]
async fn real_pkl_regenerates_the_lock_its_own_resolve_writes() {
    let (host, files) = setup();
    let text = &files["config/PklProject"];
    let authority = host.authority.clone();
    // Real Pkl evaluates the repository's own project to resolve it.
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("PklProject"), text).unwrap();
    let settings = host.settings(work.path());
    let trapped = host.pkl(work.path(), &settings, &["project", "resolve", "."]);
    assert!(
        String::from_utf8_lossy(&trapped.stderr).contains(TRAP),
        "{trapped:?}"
    );
    let entries = [entry(&format!("https://{authority}/private"))];
    for (package, target, digest) in [
        (format!("{authority}/pkgs/lib"), "1.1.0", None),
        (
            format!("{authority}/private/priv"),
            "2.0.0",
            Some(format!(
                "sha256:{}",
                host.checksum("private", "priv", "2.0.0")
            )),
        ),
    ] {
        let edit = edited(text, &package, target, digest.as_deref());
        host.requests.lock().unwrap().clear();
        let p = plan(
            &host,
            &entries,
            &files,
            edit.clone(),
            &package,
            target,
            digest,
        )
        .await;
        assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
        let requests = host.requests();
        // Resolving reads package metadata, never an archive.
        assert!(
            requests.iter().all(|(path, _)| !path.ends_with(".zip")),
            "{requests:?}"
        );
        assert!(
            requests
                .iter()
                .filter(|(path, _)| path.starts_with("/private/"))
                .all(|(_, authorized)| *authorized),
            "{requests:?}"
        );
        assert!(
            requests
                .iter()
                .filter(|(path, _)| path.starts_with("/pkgs/"))
                .all(|(_, authorized)| !*authorized),
            "{requests:?}"
        );
        let written = &p.contents()["config/PklProject.deps.json"];
        let (own, evaluated) = resolve_own(&host, &edit);
        assert_eq!(written, &own, "{package}");
        assert_eq!(eval(&host, &edit, written), evaluated);
        let expected = if target == "1.1.0" {
            ["lib = \"1.1.0\"", "util = \"1.2.0\"", "priv = \"1.0.0\""]
        } else {
            ["lib = \"1.0.0\"", "util = \"1.0.0\"", "priv = \"2.0.0\""]
        };
        for line in expected {
            assert!(evaluated.contains(line), "{evaluated}");
        }
    }
}

/// Without an operator entry for `/private`, Pkl reaches it without
/// credentials and the update is held.
#[tokio::test]
async fn real_pkl_without_credentials_holds_the_update() {
    let (host, files) = setup();
    let authority = host.authority.clone();
    let package = format!("{authority}/private/priv");
    let digest = format!("sha256:{}", host.checksum("private", "priv", "2.0.0"));
    let edit = edited(
        &files["config/PklProject"],
        &package,
        "2.0.0",
        Some(&digest),
    );
    host.requests.lock().unwrap().clear();
    // An entry for another path on the host is not sent there either.
    let entries = [entry(&format!("https://{authority}/pkgs"))];
    let p = plan(
        &host,
        &entries,
        &files,
        edit,
        &package,
        "2.0.0",
        Some(digest),
    )
    .await;
    assert_ne!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let requests = host.requests();
    assert!(
        requests
            .iter()
            .any(|(path, _)| path.starts_with("/private/")),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .filter(|(path, _)| path.starts_with("/private/"))
            .all(|(_, authorized)| !*authorized),
        "{requests:?}"
    );
}

/// A project the Count cannot render, one with a local dependency, and one
/// another project's lock records as a local dependency are refused with
/// the reason before Pkl runs.
#[tokio::test]
async fn real_pkl_never_runs_on_a_project_it_cannot_render() {
    let (host, files) = setup();
    let authority = host.authority.clone();
    let package = format!("{authority}/pkgs/lib");
    let text = &files["config/PklProject"];
    let moved = edited(text, &package, "1.1.0", None);
    let computed = moved.replace("[\"lib\"] {uri = \"", "[\"lib\"] {uri = \"\\(\"\")");
    let local = moved.replace(
        "  // The library.\n",
        "  [\"other\"] = import(\"../other/PklProject\")\n",
    );
    let mut depended = files.clone();
    depended.insert(
        "app/PklProject".into(),
        "amends \"pkl:Project\"\ndependencies { [\"config\"] = import(\"../config/PklProject\") }\n"
            .into(),
    );
    depended.insert(
        "app/PklProject.deps.json".into(),
        "{\n  \"schemaVersion\": 1,\n  \"resolvedDependencies\": {\n    \"package://example.invalid/app@0\": {\n      \"type\": \"local\",\n      \"uri\": \"projectpackage://example.invalid/app@0.1.0\",\n      \"path\": \"../config\"\n    }\n  }\n}\n"
            .into(),
    );
    for (files, edit, why) in [
        (&files, computed, "without evaluating it"),
        (&files, local, "local dependency"),
        (
            &depended,
            moved,
            "the project in app depends on this one locally",
        ),
    ] {
        host.requests.lock().unwrap().clear();
        let p = plan(&host, &[], files, edit, &package, "1.1.0", None).await;
        assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
        assert!(
            p.action()
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains(why)),
            "{:?}",
            p.action().reason
        );
        assert!(host.requests().is_empty(), "{:?}", host.requests());
    }
}
