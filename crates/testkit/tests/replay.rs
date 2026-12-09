#![forbid(unsafe_code)]

use patchula_http::{Exchange, Response, Transport};
use patchula_testkit::{Recorder, Redactor, Replay, check_directory};
use reqwest::{Method, Request, header::HeaderValue};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}
fn request() -> Request {
    let mut request = Request::new(
        Method::POST,
        "https://offline.invalid/graphql".parse().unwrap(),
    );
    request
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    *request.body_mut() =
        Some(r#"{"variables":{"cursor":null},"query":"query { viewer { login } }"}"#.into());
    request
}

#[tokio::test]
async fn replay_matches_body_headers_method_and_url_without_a_network_client() {
    let path = fixtures().join("testkit/smoke.json");
    for change in 0..4 {
        let mut request = request();
        match change {
            0 => *request.method_mut() = Method::GET,
            1 => request.url_mut().set_path("/other"),
            2 => {
                request.headers_mut().clear();
            }
            _ => *request.body_mut() = Some("{}".into()),
        }
        let replay = Replay::open(&path, Redactor::default()).unwrap();
        assert!(
            replay.send(request).await.is_err(),
            "change {change} matched"
        );
    }
    let replay = Arc::new(Replay::open(&path, Redactor::default()).unwrap());
    assert!(replay.assert_finished().is_err());
    assert_eq!(replay.send(request()).await.unwrap().status, 200);
    replay.assert_finished().unwrap();
    assert!(replay.send(request()).await.is_err());
    if !patchula_testkit::recording() {
        let transport = patchula_testkit::from_env(&path, Redactor::default(), || {
            panic!("replay must never construct a network client")
        })
        .unwrap();
        transport.send(request()).await.unwrap();
    }
}

struct Echo;
impl Transport for Echo {
    fn send(&self, request: Request) -> Exchange<'_> {
        Box::pin(async move {
            let mut headers = request.headers().clone();
            headers.insert("set-cookie", HeaderValue::from_static("session=private"));
            Ok(Response {
                status: reqwest::StatusCode::OK,
                headers,
                body: request.body().unwrap().as_bytes().unwrap().to_vec().into(),
                stale: None,
            })
        })
    }
}

#[tokio::test]
async fn recording_redacts_before_atomic_write_and_replays_with_other_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("secrets.json");
    let redactor = Redactor::default().with_literals(["custom-private-value".into()]);
    let recorder = Recorder::new(
        &path,
        redactor.clone(),
        Arc::new(Echo),
        "Simulated redaction test".into(),
    );
    let mut request = request();
    let url = "https://user:password@offline.invalid/graphql?access_token=private-query&safe=yes"; // betterleaks:allow
    *request.url_mut() = url.parse().unwrap();
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_static("Bearer private-auth"),
    );
    request
        .headers_mut()
        .insert("cookie", HeaderValue::from_static("private-cookie"));
    *request.body_mut() = Some(r#"{"authorization":"private-json","nested":["ghp_abc123","ghs_123_eyJhbGci.payload-signature.last","gho_abc123","github_pat_abc123","v1.0123456789abcdef0123456789abcdef01234567","custom-private-value"],"url":"https://example.com/?token=private-link"}"#.into());
    recorder.send(request.try_clone().unwrap()).await.unwrap();
    let stored = std::fs::read_to_string(&path).unwrap();
    for private in [
        "private-query",
        "private-auth",
        "private-cookie",
        "private-json",
        "private-link",
        "session=private",
        "custom-private-value",
        "ghp_abc123",
        "ghs_123_eyJhbGci",
        "payload-signature",
        "gho_abc123",
        "github_pat_abc123",
        "v1.0123456789abcdef0123456789abcdef01234567",
        "user:password",
    ] {
        assert!(!stored.contains(private), "secret was written");
    }
    assert!(stored.contains("REDACTED"));
    redactor.check(stored.as_bytes()).unwrap();
    assert_eq!(check_directory(directory.path(), &redactor).unwrap(), 1);
    let replay = Replay::open(&path, redactor).unwrap();
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_static("Bearer other-auth"),
    );
    replay.send(request).await.unwrap();
    replay.assert_finished().unwrap();
}

#[test]
fn fixture_scanner_rejects_raw_escaped_url_and_custom_secrets() {
    let redactor = Redactor::default().with_literals(["extra-secret".into()]);
    for json in [
        r#"{"body":"ghp_secret"}"#,
        r#"{"body":"\u0067hp_secret"}"#,
        r#"{"body":"https://example.com/?access_token=anything"}"#,
        r#"{"body":"https://example.com/?auth=anything&key=private"}"#,
        r#"{"body":"https://example.com/path/%67hp%5Fsecret"}"#,
        r#"{"body":"https://example.com/?safe=%67hs%5Fsecret"}"#,
        r#"{"authorization":["anything"]}"#,
        r#"{"set-cookie":["session=anything"]}"#,
        r#"{"body":"extra-secret"}"#,
        r#"{"body":"v1.0123456789abcdef0123456789abcdef01234567"}"#,
    ] {
        assert!(
            redactor.check(json.as_bytes()).is_err(),
            "scanner accepted a secret"
        );
    }
    assert!(check_directory(&fixtures(), &redactor).unwrap() >= 1);
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("leak.json"),
        r#"{"body":"ghs_secret"}"#,
    )
    .unwrap();
    let error = check_directory(directory.path(), &redactor).unwrap_err();
    assert!(error.to_string().contains("leak.json"));
    assert!(!format!("{error:?}").contains("ghs_secret"));
}

#[test]
fn redaction_preserves_release_versions_but_removes_complete_stateless_tokens() {
    let redactor = Redactor::default();
    assert_eq!(
        redactor.text("release v1.24.0 https://example.com/v1.24.0"),
        "release v1.24.0 https://example.com/v1.24.0"
    );
    assert_eq!(
        redactor.text("ghs_1234_eyJhbGci.payload-with-dash.signature"),
        "[REDACTED]"
    );
}

#[test]
fn a_url_with_nothing_to_redact_keeps_its_bytes_however_it_serializes() {
    let redactor = Redactor::default();
    let kept = "see https://example.com/a?x=a%20b&y=1 and https://example.com/p%2Fq";
    assert_eq!(redactor.text(kept), kept);
    assert_eq!(
        redactor.text("https://example.com/a?x=a%20b&token=abc"),
        "https://example.com/a?x=a+b&token=%5BREDACTED%5D"
    );
}

/// Answers every request with `body`.
struct Fixed(&'static str);
impl Transport for Fixed {
    fn send(&self, _request: Request) -> Exchange<'_> {
        Box::pin(async move {
            Ok(Response {
                status: reqwest::StatusCode::OK,
                headers: Default::default(),
                body: self.0.as_bytes().to_vec().into(),
                stale: None,
            })
        })
    }
}

fn blob_sha(content: &str) -> String {
    use sha1::Digest;
    let mut digest = sha1::Sha1::new();
    digest.update(format!("blob {}\0", content.len()));
    digest.update(content);
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A workflow line a public repository holds: a URL with credentials in it,
/// which redaction would rewrite.
const WORKFLOW: &str = "# basic auth, then a bearer token\nenv:\n  npm_config_cache: ~/.npm\nrun: git remote set-url origin \"https://x-access-token:${GH_TOKEN}@github.com/${REPOSITORY}\"\n";

async fn record(path: &Path, redactor: &Redactor, request: Request, body: &'static str) {
    Recorder::new(
        path,
        redactor.clone(),
        Arc::new(Fixed(body)),
        "Simulated blob test".into(),
    )
    .send(request)
    .await
    .unwrap();
}

/// A Git blob's content is recorded as GitHub served it, so it still hashes to
/// its SHA on replay, and the scans accept it; text around it, and content
/// that does not hash to the SHA its request named, is redacted.
#[tokio::test]
async fn recording_keeps_git_blob_contents_as_served() {
    let redactor = Redactor::default().with_literals(["custom-private-value".into()]);
    let directory = tempfile::tempdir().unwrap();
    // A GraphQL batch: `b0` is the blob `$o0` names, `b1` is not `$o1`.
    let graphql = directory.path().join("graphql.json");
    let mut request = Request::new(
        Method::POST,
        "https://api.github.com/graphql".parse().unwrap(),
    );
    *request.body_mut() = Some(
        format!(
            r#"{{"query":"q","variables":{{"owner":"o","name":"n","o0":"{}","o1":"{}"}}}}"#,
            blob_sha(WORKFLOW),
            blob_sha("something else"),
        )
        .into(),
    );
    let answer = serde_json::json!({
        "data": {"repository": {
            "b0": {"text": WORKFLOW, "isBinary": false, "isTruncated": false},
            "b1": {"text": WORKFLOW, "isBinary": false, "isTruncated": false},
        }},
        "url": "https://user:password@offline.invalid/", // betterleaks:allow
    })
    .to_string();
    record(
        &graphql,
        &redactor,
        request.try_clone().unwrap(),
        answer.leak(),
    )
    .await;
    let replay = Replay::open(&graphql, redactor.clone()).unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&replay.send(request).await.unwrap().body).unwrap();
    assert_eq!(body["data"]["repository"]["b0"]["text"], WORKFLOW);
    let b1 = body["data"]["repository"]["b1"]["text"].as_str().unwrap();
    assert!(!b1.contains("x-access-token"), "{b1}");
    assert!(!body["url"].as_str().unwrap().contains("password"));
    // REST's raw bytes, JSON among them, keep every byte.
    let raw = directory.path().join("raw.json");
    let content: &'static str =
        "{\n  \"repository\": \"https://x-access-token:${T}@github.com/a/b\"\n}\n";
    let url = format!(
        "https://api.github.com/repos/o/n/git/blobs/{}",
        blob_sha(content)
    );
    let request = Request::new(Method::GET, url.parse().unwrap());
    record(&raw, &redactor, request.try_clone().unwrap(), content).await;
    let replay = Replay::open(&raw, redactor.clone()).unwrap();
    assert_eq!(replay.send(request).await.unwrap().body, content.as_bytes());
    assert_eq!(check_directory(directory.path(), &redactor).unwrap(), 2);
}

/// A blob holding one of the recording's literals or a token is refused, by
/// the recorder and by the scans.
#[tokio::test]
async fn a_git_blob_holding_a_credential_is_refused() {
    for content in [
        "token: custom-private-value\n",
        "token: ghp_0123456789abcdefghijABCDEFGHIJ012345\n", // betterleaks:allow
        "npm: npm_0123456789abcdefghijABCDEFGHIJ012345\n",   // betterleaks:allow
    ] {
        refused(content).await;
    }
}

async fn refused(content: &'static str) {
    let redactor = Redactor::default().with_literals(["custom-private-value".into()]);
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "https://api.github.com/repos/o/n/git/blobs/{}",
        blob_sha(content)
    );
    let path = directory.path().join("raw.json");
    let recorder = Recorder::new(
        &path,
        redactor.clone(),
        Arc::new(Fixed(content)),
        "Simulated".into(),
    );
    let request = Request::new(Method::GET, url.parse().unwrap());
    let recorded = tokio::spawn(async move { recorder.send(request).await.map(drop) });
    assert!(recorded.await.is_err(), "the recorder kept a credential");
    assert!(!path.exists());
    let cassette = serde_json::json!({
        "schema_version": 1,
        "provenance": "Simulated",
        "interactions": [{
            "request": {"method": "GET", "url": url, "headers": {}, "body": {"format": "text", "value": ""}},
            "response": {"status": 200, "headers": {}, "body": {"format": "text", "value": content}},
        }],
    });
    std::fs::write(&path, cassette.to_string()).unwrap();
    assert!(check_directory(directory.path(), &redactor).is_err());
    assert!(Replay::open(&path, redactor).is_err());
}

/// A cassette field the scanner does not know fails rather than going
/// unscanned.
#[test]
fn a_cassette_with_an_unknown_field_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("extra.json"),
        r#"{"schema_version":1,"provenance":"Simulated","interactions":[],"note":"anything"}"#,
    )
    .unwrap();
    assert!(check_directory(directory.path(), &Redactor::default()).is_err());
    std::fs::write(
        directory.path().join("extra.json"),
        r#"{"schema_version":1,"provenance":"Simulated","interactions":[{"request":{"method":"GET","url":"https://offline.invalid/","headers":{},"body":{"format":"text","value":"","note":"anything"}},"response":{"status":200,"headers":{},"body":{"format":"text","value":""}}}]}"#,
    )
    .unwrap();
    assert!(check_directory(directory.path(), &Redactor::default()).is_err());
}
