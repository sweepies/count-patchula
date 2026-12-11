//! The pinned mise, run through the runner as `mise lock` is, keeps the
//! downloads it makes in the tool-cache partition, so a second run reuses
//! them. The artifact comes from a loopback server that sends an `ETag` and
//! answers a matching `If-None-Match` with `304 Not Modified`: mise asks
//! that only for a download its store holds. An `http:` tool whose URL
//! carries a login is one `mise lock` downloads to checksum, as it records
//! the URL without the login, so the test needs no other host.
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

const BODY: &[u8] = b"count-patchula demo artifact\n";
const ETAG: &str = "\"demo-1\"";

/// Serves `BODY` at any path and records each answer's status.
pub(super) struct Artifact {
    pub(super) addr: std::net::SocketAddr,
    statuses: Arc<Mutex<Vec<u16>>>,
}

impl Artifact {
    pub(super) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let statuses = Arc::new(Mutex::new(Vec::new()));
        let seen = statuses.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut conditional = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("if-none-match")
                        && value.trim() == ETAG
                    {
                        conditional = true;
                    }
                }
                let status = if conditional { 304 } else { 200 };
                seen.lock().unwrap().push(status);
                let head = if conditional {
                    format!(
                        "HTTP/1.1 304 Not Modified\r\nETag: {ETAG}\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nETag: {ETAG}\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        BODY.len()
                    )
                };
                let _ = stream.write_all(head.as_bytes());
                if !conditional {
                    let _ = stream.write_all(BODY);
                }
            }
        });
        Self { addr, statuses }
    }
    fn statuses(&self) -> Vec<u16> {
        self.statuses.lock().unwrap().clone()
    }
}

/// The pinned mise, in the developer's store as the other task tools are:
/// installed there when it is missing.
pub(super) fn ensure_mise() -> String {
    let spec = format!("{}@{}", patchula_mise_run::PACKAGE, default_version("mise"));
    let probe = Command::new("mise")
        .args(["--no-config", "exec", &spec, "--", "mise", "--version"])
        .env("MISE_DATA_DIR", mise_store())
        .env("MISE_EXEC_AUTO_INSTALL", "false")
        .output()
        .unwrap();
    let installed = probe.status.success()
        && String::from_utf8_lossy(&probe.stdout)
            .split_whitespace()
            .any(|word| word == default_version("mise"));
    if !installed {
        let status = Command::new("mise")
            .args(["install", &spec])
            .env("MISE_DATA_DIR", mise_store())
            .status()
            .unwrap();
        assert!(status.success(), "mise install {spec} failed");
    }
    spec
}

/// The system executor with tools from the developer's store, which the
/// runner neither installs into nor clears.
struct Store;
impl Executor for Store {
    fn run(
        &self,
        mut spec: CommandSpec,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, Failure>> + Send + '_>> {
        if store_command(&spec.args).is_some() {
            return Box::pin(async { Ok(Vec::new()) });
        }
        spec.env
            .insert("MISE_DATA_DIR".into(), mise_store().into_os_string());
        for key in ["MISE_AUTO_INSTALL", "MISE_EXEC_AUTO_INSTALL"] {
            spec.env.insert(key.into(), "false".into());
        }
        Box::pin(async move { SystemExecutor.run(spec).await })
    }
}

/// `mise lock` for `project` through `runner`, in a fresh driver as each
/// lockfile generation has, returning the lockfile it wrote.
async fn lock(runner: &Runner, driver: &Path, project: &Path) -> String {
    std::fs::create_dir_all(driver).unwrap();
    std::fs::write(project.join("mise.lock"), "").unwrap();
    runner
        .tool(
            driver,
            Invocation {
                descriptor: &mise::DESCRIPTOR,
                tools: vec![(patchula_mise_run::PACKAGE.into(), default_version("mise"))],
                bin: caches::Bin::Mise,
                cwd: None,
                env: Vec::new(),
                held: credentials::Held::default(),
                refused: None,
                public: false,
                args: vec![
                    "--cd".into(),
                    project.to_string_lossy().into_owned(),
                    "lock".into(),
                    "--platform".into(),
                    "linux-x64".into(),
                    "http:demo".into(),
                ],
            },
        )
        .await
        .unwrap();
    // The store is linked into the run's HOME only while the run holds it;
    // a run without the tool caches keeps mise's own store there.
    assert!(
        !std::fs::symlink_metadata(driver.join("home/cache/mise/downloads-cas"))
            .is_ok_and(|meta| meta.file_type().is_symlink()),
        "the link outlived the run"
    );
    std::fs::read_to_string(project.join("mise.lock")).unwrap()
}

/// A second `mise lock` asks the server only whether the artifact changed,
/// and records the same checksum; without the tool caches every run
/// downloads it again.
#[tokio::test]
async fn real_mise_lock_reuses_its_download_store_across_runs() {
    ensure_mise();
    let server = Artifact::start();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("mise.toml"),
        format!(
            "[tools]\n\"http:demo\" = {{ version = \"1.0.0\", url = \"http://u:p@{}/demo-1.0.0.tar.gz\" }}\n",
            server.addr
        ),
    )
    .unwrap();
    let checksum = {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(BODY);
        format!(
            "checksum = \"sha256:{}\"",
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    };
    let cached = Runner::new(temp.path().join("cache"), "x").with_executor(Arc::new(Store));
    for n in 1..=2 {
        let lock = lock(&cached, &temp.path().join(format!("driver-{n}")), &project).await;
        assert!(lock.contains(&checksum), "{lock}");
        assert!(!lock.contains("u:p@"), "{lock}");
    }
    assert_eq!(server.statuses(), [200, 304]);
    // An `http:` tool is not public, so the store is the installation's.
    let store = temp
        .path()
        .join("cache/tool-caches/installation-local/mise/downloads-cas/blobs");
    assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);

    let uncached = Runner::new(temp.path().join("cache-off"), "x")
        .with_cache_limit(0)
        .with_executor(Arc::new(Store));
    for n in 3..=4 {
        let lock = lock(
            &uncached,
            &temp.path().join(format!("driver-{n}")),
            &project,
        )
        .await;
        assert!(lock.contains(&checksum), "{lock}");
    }
    assert_eq!(server.statuses(), [200, 304, 200, 200]);
}
