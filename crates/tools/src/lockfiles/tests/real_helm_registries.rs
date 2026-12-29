//! The real Helm reaching a chart repository and an OCI registry that sit
//! on a port of their own over TLS and answer only requests with basic
//! credentials, as private registries on ports such as 5000 or 8443 do.
//! The operator entry for that host and port reaches Helm; one for the bare
//! host does not, and Helm sends it nowhere. A chart of `apiVersion: v1`
//! regenerates `requirements.lock` from the same repository.
use super::*;
use patchula_http::{Auth, Credential};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

const USER: &str = "ci";
const PASSWORD: &str = "s3cret";

/// A loopback chart repository under `/charts` and OCI registry with
/// `charts/fixture` at 1.0.0 and 2.0.0, over TLS on an ephemeral port.
struct Registry {
    /// `127.0.0.1:<port>`.
    host: String,
    config: Arc<rustls::ServerConfig>,
    certs: tempfile::TempDir,
    /// Every request's path and whether it carried the credentials.
    requests: Mutex<Vec<(String, bool)>>,
}

impl Registry {
    fn start() -> Arc<Self> {
        // A CA the run trusts through SSL_CERT_FILE, and a leaf for the
        // loopback address it issues; both are generated per test.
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
        let registry = Arc::new(Self {
            host: listener.local_addr().unwrap().to_string(),
            config: Arc::new(config),
            certs,
            requests: Mutex::new(Vec::new()),
        });
        let serving = registry.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let registry = serving.clone();
                std::thread::spawn(move || registry.serve(stream));
            }
        });
        registry
    }
    fn cert_file(&self) -> PathBuf {
        self.certs.path().join("ca.pem")
    }
    /// Whether any request carried the credentials.
    fn authorized(&self) -> bool {
        self.requests.lock().unwrap().iter().any(|(_, ok)| *ok)
    }
    fn chart(version: &str) -> Vec<u8> {
        real_sparse_registry::gzip(&real_sparse_registry::tar(&[(
            "fixture/Chart.yaml".into(),
            format!("apiVersion: v2\nname: fixture\nversion: {version}\n").into_bytes(),
        )]))
    }
    fn config_blob(version: &str) -> Vec<u8> {
        format!("{{\"apiVersion\":\"v2\",\"name\":\"fixture\",\"version\":\"{version}\"}}")
            .into_bytes()
    }
    fn digest(bytes: &[u8]) -> String {
        format!("sha256:{}", patchula_manager::hash(bytes))
    }
    fn manifest(version: &str) -> Vec<u8> {
        let config = Self::config_blob(version);
        let layer = Self::chart(version);
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.cncf.helm.config.v1+json",
                "digest": Self::digest(&config),
                "size": config.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.cncf.helm.chart.content.v1.tar+gzip",
                "digest": Self::digest(&layer),
                "size": layer.len(),
            }],
        })
        .to_string()
        .into_bytes()
    }
    /// The content type and body at `path`.
    fn answer(&self, path: &str) -> Option<(&'static str, Vec<u8>)> {
        const VERSIONS: [&str; 2] = ["1.0.0", "2.0.0"];
        match path
            .trim_start_matches('/')
            .split('/')
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["charts", "index.yaml"] => {
                let entries: String = VERSIONS
                    .iter()
                    .map(|version| {
                        format!(
                            "  - apiVersion: v2\n    name: fixture\n    version: {version}\n    urls:\n      - fixture-{version}.tgz\n"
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
                VERSIONS
                    .contains(&version)
                    .then(|| ("application/gzip", Self::chart(version)))
            }
            ["v2", ""] => Some(("application/json", b"{}".to_vec())),
            ["v2", "charts", "fixture", "tags", "list"] => Some((
                "application/json",
                serde_json::json!({ "name": "charts/fixture", "tags": VERSIONS })
                    .to_string()
                    .into_bytes(),
            )),
            ["v2", "charts", "fixture", "manifests", reference] => VERSIONS
                .iter()
                .map(|version| Self::manifest(version))
                .zip(VERSIONS)
                .find(|(manifest, version)| {
                    version == reference || Self::digest(manifest) == *reference
                })
                .map(|(manifest, _)| ("application/vnd.oci.image.manifest.v1+json", manifest)),
            ["v2", "charts", "fixture", "blobs", digest] => VERSIONS
                .iter()
                .flat_map(|version| [Self::config_blob(version), Self::chart(version)])
                .find(|blob| Self::digest(blob) == *digest)
                .map(|blob| ("application/octet-stream", blob)),
            _ => None,
        }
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
        let mut words = head.split_whitespace();
        let method = words.next().unwrap_or_default().to_owned();
        let target = words.next().unwrap_or("/");
        let path = target.split(['?', '#']).next().unwrap_or(target).to_owned();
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
        let (status, headers, body) = if !authorized {
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"fixture\"\r\n".to_string(),
                Vec::new(),
            )
        } else {
            match self.answer(&path) {
                Some((kind, body)) => (
                    "200 OK",
                    format!(
                        "Content-Type: {kind}\r\nDocker-Content-Digest: {}\r\n",
                        Self::digest(&body)
                    ),
                    body,
                ),
                None => ("404 Not Found", String::new(), Vec::new()),
            }
        };
        let mut response = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        if method != "HEAD" {
            response.extend(body);
        }
        let _ = tls.write_all(&response);
        let _ = tls.flush();
        tls.conn.send_close_notify();
        let _ = tls.conn.complete_io(tls.sock);
    }
}

/// An operator entry for tools with the registry's credentials.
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

/// Plan the update of `fixture` in `manifest` to 2.0.0 through the real
/// Helm, with `entries` as the operator's registry entries and the
/// registry's CA trusted.
async fn plan(
    registry: &Registry,
    entries: &[Credential],
    files: &BTreeMap<String, String>,
    manifest: &str,
    edit: String,
    source: Source,
    package: &str,
) -> Plan {
    let mut executor = fixture(files.clone(), false, true);
    Arc::get_mut(&mut executor).unwrap().ca = Some(registry.cert_file());
    let temp = tempfile::tempdir().unwrap();
    let runner = test_runner(temp.path(), executor).with_registries(entries);
    let mut snapshot = snapshot(files);
    let config = config();
    let p = refresh(&config, &snapshot).unwrap().unwrap();
    let change = patchula_update::Change {
        registry: None,
        source,
        package: package.into(),
        file: manifest.into(),
        current: "1.0.0".into(),
        current_version: Some("1.0.0".into()),
        value: Some("2.0.0".into()),
        version: Some("2.0.0".into()),
        digest: None,
        kind: patchula_words::Update::Major,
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
    let mut p = Draft::from(p)
        .update()
        .lock_jobs(vec![Job::new(
            Ecosystem::Helm,
            directory(manifest),
            Scope::Directory,
        )])
        .changes(vec![change])
        .content(manifest, edit)
        .build();
    prepare_one(&runner, &mut p, &mut snapshot, &config).await;
    p
}

fn dependencies(repository: &str, version: &str) -> String {
    format!(
        "dependencies:\n  - name: fixture\n    version: {version}\n    repository: {repository}\n"
    )
}

/// An entry for the registry's host and port gives the real Helm the
/// credentials for an https chart repository and an OCI registry there,
/// and the lock moves; an entry for the bare host gives it nothing, so
/// every request goes without credentials and the update is held.
#[tokio::test]
async fn real_helm_gets_credentials_for_a_registry_on_its_own_port() {
    let registry = Registry::start();
    let host = registry.host.clone();
    let head = "apiVersion: v2\nname: app\nversion: 0.1.0\n";
    for (repository, source, package) in [
        (
            format!("https://{host}/charts"),
            Source::Helm,
            format!("https://{host}/charts|fixture"),
        ),
        (
            format!("oci://{host}/charts"),
            Source::Oci,
            format!("{host}/charts/fixture"),
        ),
    ] {
        let chart = |version: &str| format!("{head}{}", dependencies(&repository, version));
        let files = BTreeMap::from([
            ("Chart.yaml".to_string(), chart("1.0.0")),
            ("Chart.lock".to_string(), "dependencies: []\n".to_string()),
        ]);
        let p = plan(
            &registry,
            &[entry(&format!("https://{host}"))],
            &files,
            "Chart.yaml",
            chart("2.0.0"),
            source,
            &package,
        )
        .await;
        assert_eq!(
            p.action().status,
            BranchStatus::Planned,
            "{repository}: {:?}",
            p.action()
        );
        let locked = patchula_manager::helm::locked(&p.contents()["Chart.lock"]).unwrap();
        assert_eq!(locked, vec![(package.clone(), "2.0.0".to_string())]);
        assert!(registry.authorized(), "{repository}");

        // The control: the bare host's entry, which Helm would send to
        // https's own port only.
        registry.requests.lock().unwrap().clear();
        let p = plan(
            &registry,
            &[entry("https://127.0.0.1")],
            &files,
            "Chart.yaml",
            chart("2.0.0"),
            source,
            &package,
        )
        .await;
        assert_ne!(
            p.action().status,
            BranchStatus::Planned,
            "{repository}: {:?}",
            p.action()
        );
        let requests = registry.requests.lock().unwrap();
        assert!(
            !requests.is_empty(),
            "{repository}: Helm reached the registry"
        );
        assert!(
            requests.iter().all(|(_, authorized)| !authorized),
            "{repository}: {requests:?}"
        );
        drop(requests);
        registry.requests.lock().unwrap().clear();
    }
}

/// A chart of `apiVersion: v1` lists its dependencies in
/// `requirements.yaml`, and the real Helm writes `requirements.lock` for
/// it, never `Chart.lock`; the update moves it. A v1 chart that also holds
/// a `Chart.lock`, which Helm reads in place of `requirements.lock`, is
/// held before Helm runs.
#[tokio::test]
async fn real_helm_regenerates_requirements_lock_for_a_v1_chart() {
    let registry = Registry::start();
    let host = registry.host.clone();
    let repository = format!("https://{host}/charts");
    let package = format!("{repository}|fixture");
    let chart = "apiVersion: v1\nname: app\nversion: 0.1.0\n";
    let mut files = BTreeMap::from([
        ("app/Chart.yaml".to_string(), chart.to_string()),
        (
            "app/requirements.yaml".to_string(),
            dependencies(&repository, "1.0.0"),
        ),
        (
            "app/requirements.lock".to_string(),
            "dependencies: []\n".to_string(),
        ),
    ]);
    let entries = [entry(&format!("https://{host}"))];
    let p = plan(
        &registry,
        &entries,
        &files,
        "app/requirements.yaml",
        dependencies(&repository, "2.0.0"),
        Source::Helm,
        &package,
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Planned, "{:?}", p.action());
    let locked = patchula_manager::helm::locked(&p.contents()["app/requirements.lock"]).unwrap();
    assert_eq!(locked, vec![(package.clone(), "2.0.0".to_string())]);
    assert!(
        p.contents()
            .keys()
            .all(|path| path != "app/Chart.lock" && !path.contains("charts/")),
        "{:?}",
        p.contents().keys()
    );

    files.insert("app/Chart.lock".into(), "dependencies: []\n".into());
    registry.requests.lock().unwrap().clear();
    let p = plan(
        &registry,
        &entries,
        &files,
        "app/requirements.yaml",
        dependencies(&repository, "2.0.0"),
        Source::Helm,
        &package,
    )
    .await;
    assert_eq!(p.action().status, BranchStatus::Skipped, "{:?}", p.action());
    assert!(
        p.action()
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("Chart.lock")),
        "{:?}",
        p.action().reason
    );
    assert!(registry.requests.lock().unwrap().is_empty());
}
