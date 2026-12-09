//! A checksummed Pkl package URI moved by the Count, checked by real Pkl.
//!
//! Real `pkl project package` builds two versions of a package published
//! at `package://pkl.example.test/pkgs/lib`. A local server serves them to
//! real Pkl through `--http-rewrite`, and the Count reads the same files
//! through its own client: the checksums it computes are Pkl's own, the
//! host's versions are the ones it serves, and the module it rewrites
//! evaluates against the new version.
use patchula_cache::Cache;
use patchula_datasource::{Catalog, Client, Version};
use patchula_http::{Cached, Exchange, Response, Transport};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const HOST: &str = "pkl.example.test";
const PACKAGE: &str = "pkl.example.test/pkgs/lib";

/// The package files under `/pkgs/`, served by name.
fn file(dir: &Path, path: &str) -> Option<Vec<u8>> {
    let name = path.strip_prefix("/pkgs/")?.replace("%40", "@");
    if name.contains('/') {
        return None;
    }
    std::fs::read(dir.join(name)).ok()
}

/// The Count's view of the host: every `https://pkl.example.test/pkgs/…`
/// request answered from the package directory, anything else refused.
struct Files(PathBuf);
impl Transport for Files {
    fn send(&self, request: reqwest::Request) -> Exchange<'_> {
        let url = request.url().clone();
        assert_eq!(url.host_str(), Some(HOST), "{url}");
        let body = file(&self.0, url.path());
        Box::pin(async move {
            Ok(Response {
                status: if body.is_some() {
                    reqwest::StatusCode::OK
                } else {
                    reqwest::StatusCode::NOT_FOUND
                },
                headers: Default::default(),
                body: body.unwrap_or_default().into(),
                stale: None,
            })
        })
    }
}

/// Real Pkl's view of the host: the same files over plain HTTP on a local
/// port, which `--http-rewrite` points the host at.
fn serve(dir: PathBuf) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            // Drain the headers.
            let mut header = String::new();
            while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                header.clear();
            }
            let path = line.split(' ').nth(1).unwrap_or_default();
            let mut stream = &stream;
            let _ = match file(&dir, path) {
                Some(body) => stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .and_then(|()| stream.write_all(&body)),
                None => stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            };
        }
    });
    port
}

fn pkl(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("pkl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("pkl runs")
}

/// Package `lib` at `version`, its module saying which version it is.
fn package(root: &Path, out: &Path, version: &str) {
    let project = root.join(format!("lib-{version}"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("PklProject"),
        format!(
            "amends \"pkl:Project\"\npackage {{\n  name = \"lib\"\n  baseUri = \"package://{PACKAGE}\"\n  version = \"{version}\"\n  packageZipUrl = \"https://{PACKAGE}@\\(version).zip\"\n}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        project.join("Lib.pkl"),
        format!("version = \"{version}\"\n"),
    )
    .unwrap();
    let output = pkl(
        root,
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

async fn client(dir: &Path, files: PathBuf) -> Client {
    let cache = Cache::open(dir.join("cache.sqlite"), Default::default())
        .await
        .unwrap();
    let transport = Arc::new(Files(files));
    Client::new(
        patchula_github::Client::with_transport(
            "offline",
            cache.clone(),
            Default::default(),
            transport.clone(),
        )
        .unwrap(),
        Cached::with_options(
            cache.clone(),
            transport,
            patchula_http::Options {
                registry_retries: 0,
                ..patchula_datasource::http_options()
            },
        )
        .unwrap(),
        cache,
    )
    .with_versions_host(false)
}

#[tokio::test]
async fn real_pkl_evaluates_the_checksum_the_count_writes() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    for version in ["1.0.0", "1.1.0"] {
        package(dir.path(), &out, version);
    }
    let port = serve(out.clone());
    let client = client(dir.path(), out.clone()).await;

    // The checksum the Count computes is the one Pkl wrote beside the
    // metadata it built.
    let mut checksums = BTreeMap::new();
    for version in ["1.0.0", "1.1.0"] {
        let metadata = client.pkl_metadata(PACKAGE, version).await.unwrap();
        let pkl_own = std::fs::read_to_string(out.join(format!("lib@{version}.sha256"))).unwrap();
        assert_eq!(metadata.checksum, format!("sha256:{}", pkl_own.trim()));
        checksums.insert(version, metadata.checksum);
    }

    // Of the releases a listing names, only those the host serves count,
    // each carrying its checksum.
    let catalog = Catalog {
        versions: ["1.2.0", "1.1.0", "1.0.0", "0.9.0"]
            .into_iter()
            .map(|version| Version::new(version.into()))
            .collect(),
        dist_tags: BTreeMap::new(),
        ..Default::default()
    };
    let served = client.pkl_served(PACKAGE, "1.0.0", catalog).await.unwrap();
    let versions: Vec<_> = served
        .versions
        .iter()
        .map(|v| (v.version.as_str(), v.digest.as_deref()))
        .collect();
    assert_eq!(
        versions,
        [
            ("1.1.0", Some(checksums["1.1.0"].as_str())),
            ("1.0.0", None)
        ]
    );

    let module = dir.path().join("main.pkl");
    let eval = |text: &str| {
        std::fs::write(&module, text).unwrap();
        let rewrite = format!("https://{HOST}/=http://127.0.0.1:{port}/");
        pkl(
            dir.path(),
            &[
                "eval",
                "--no-cache",
                "--http-rewrite",
                &rewrite,
                "--allowed-resources",
                "prop:,http:,https:,package:,projectpackage:",
                module.to_str().unwrap(),
            ],
        )
    };
    let text = format!(
        "import \"package://{PACKAGE}@1.0.0::{}#/Lib.pkl\"\nresult = Lib.version\n",
        checksums["1.0.0"]
    );
    let before = eval(&text);
    assert!(before.status.success(), "{before:?}");
    assert!(String::from_utf8_lossy(&before.stdout).contains("\"1.0.0\""));

    // The Count's edit moves the version and its checksum together.
    let config = patchula_config::load_files(
        "/repo/patchula.pkl",
        BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"\nmanagers = new Listing { \"pkl\" }\n".into(),
        )]),
    )
    .unwrap();
    let extraction = patchula_manager::Scanner::new(&config)
        .unwrap()
        .extract(
            &[("main.pkl".to_owned(), text.clone().into())]
                .into_iter()
                .collect(),
        )
        .unwrap();
    let [dep] = extraction.dependencies.as_slice() else {
        panic!("{:?}", extraction.dependencies);
    };
    let changes = patchula_manager::edits(dep, &text, "1.1.0", Some(&checksums["1.1.0"])).unwrap();
    let moved = patchula_manager::apply(&text, changes).unwrap();
    let after = eval(&moved);
    assert!(after.status.success(), "{moved}\n{after:?}");
    assert!(String::from_utf8_lossy(&after.stdout).contains("\"1.1.0\""));

    // Pkl does check the checksum: the new version under the old one fails.
    let stale = moved.replace(&checksums["1.1.0"], &checksums["1.0.0"]);
    assert!(!eval(&stale).status.success());
}
