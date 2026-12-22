//! Opt-in recording, fail-closed offline replay, and secret scanning for tests.
#![forbid(unsafe_code)]

pub mod app_key;
mod blobs;
pub mod derived;
pub mod github;
mod mise;
mod redact;
pub mod state;
pub mod transcripts;
mod versions;
pub use mise::{Call, MiseFixture, MiseRecorder, MiseReplay, Outcome, Run, mise_version};
pub use redact::Redactor;

use patchula_http::{Exchange, Response, Transport};
use reqwest::{
    Request, StatusCode,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use sha2::Digest as _;

type Headers = BTreeMap<String, Vec<String>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "format",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Body {
    Json(serde_json::Value),
    Text(String),
}

impl Body {
    fn read(bytes: &[u8]) -> Result<Self, Error> {
        match serde_json::from_slice(bytes) {
            Ok(json) => Ok(Self::Json(json)),
            Err(_) => String::from_utf8(bytes.to_vec())
                .map(Self::Text)
                .map_err(|_| failure("cassettes support UTF-8/JSON bodies, not binary streams")),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        match self {
            Self::Json(json) => serde_json::to_vec(json).expect("JSON value is serializable"),
            Self::Text(text) => text.as_bytes().to_vec(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedRequest {
    pub method: String,
    pub url: String,
    pub headers: Headers,
    pub body: Body,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedResponse {
    pub status: u16,
    pub headers: Headers,
    pub body: Body,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interaction {
    pub request: RecordedRequest,
    pub response: RecordedResponse,
}

/// Provenance is either a real endpoint recording or explicitly simulated.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cassette {
    pub schema_version: u32,
    pub provenance: String,
    pub interactions: Vec<Interaction>,
}

/// The request headers a replayed request must match; every other header,
/// credentials included, is free to differ from the recording.
const MATCH_HEADERS: [&str; 5] = [
    "accept",
    "content-type",
    "if-none-match",
    "if-modified-since",
    "x-github-api-version",
];

/// A cassette or fixture failure: unreadable, invalid or secret-bearing
/// fixture data. Test setup APIs return it; an unmatched replay request
/// surfaces as an ordinary transport error instead.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}

/// Lowercase hex of `bytes`.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn failure(message: impl Into<String>) -> Error {
    Error(message.into())
}

fn headers(headers: &HeaderMap, redactor: &Redactor) -> Headers {
    headers
        .keys()
        .map(|name| {
            let values = headers
                .get_all(name)
                .iter()
                .map(|value| redactor.field(name.as_str(), value.to_str().unwrap_or("[REDACTED]")))
                .collect();
            (name.to_string(), values)
        })
        .collect()
}

fn request_key(request: &Request, redactor: &Redactor) -> Result<RecordedRequest, Error> {
    let body = match request.body() {
        None => &[][..],
        Some(body) => body
            .as_bytes()
            .ok_or_else(|| failure("streaming request bodies cannot be matched"))?,
    };
    let mut body = Body::read(body)?;
    redactor.body(&mut body);
    let selected = headers(request.headers(), redactor)
        .into_iter()
        .filter(|(name, _)| {
            MATCH_HEADERS
                .iter()
                .any(|selected| name.eq_ignore_ascii_case(selected))
        })
        .collect();
    Ok(RecordedRequest {
        method: request.method().to_string(),
        url: redactor.url(request.url()),
        headers: selected,
        body,
    })
}

/// Replay contains data and a consumption cursor only: no client, socket or fallback.
pub struct Replay {
    cassette: Cassette,
    used: Mutex<Vec<bool>>,
    redactor: Redactor,
}

impl Replay {
    pub fn open(path: &Path, redactor: Redactor) -> Result<Self, Error> {
        let bytes = std::fs::read(path).map_err(|_| {
            failure(format!(
                "cannot read cassette {} (record explicitly with mise run fixtures:record)",
                path.display()
            ))
        })?;
        let cassette = Cassette::parse(&bytes)?;
        cassette.check(&redactor)?;
        // A malformed recorded response fails here, not mid-replay.
        for interaction in &cassette.interactions {
            respond(&interaction.response)?;
        }
        Ok(Self {
            used: Mutex::new(vec![false; cassette.interactions.len()]),
            cassette,
            redactor,
        })
    }

    pub fn assert_finished(&self) -> Result<(), Error> {
        let count = self
            .used
            .lock()
            .map_err(|_| failure("replay lock poisoned"))?
            .iter()
            .filter(|used| !**used)
            .count();
        if count == 0 {
            Ok(())
        } else {
            Err(failure(format!("{count} unused cassette interactions")))
        }
    }
}

fn respond(response: &RecordedResponse) -> Result<Response, Error> {
    let mut headers = HeaderMap::new();
    for (name, values) in &response.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| failure("invalid cassette header name"))?;
        for value in values {
            headers.append(
                name.clone(),
                HeaderValue::from_str(value)
                    .map_err(|_| failure("invalid cassette header value"))?,
            );
        }
    }
    Ok(Response {
        status: StatusCode::from_u16(response.status)
            .map_err(|_| failure("invalid cassette status"))?,
        headers,
        body: bytes::Bytes::from(response.body.bytes()),
        stale: None,
    })
}

impl Transport for Replay {
    fn send(&self, request: Request) -> Exchange<'_> {
        Box::pin(async move {
            let key =
                request_key(&request, &self.redactor).unwrap_or_else(|error| panic!("{error}"));
            let mut used = self
                .used
                .lock()
                .unwrap_or_else(|_| panic!("replay lock poisoned"));
            let index = match self
                .cassette
                .interactions
                .iter()
                .enumerate()
                .position(|(index, interaction)| !used[index] && interaction.request == key)
            {
                Some(index) => index,
                None => {
                    // An unmatched request is an ordinary transport failure:
                    // callers decide whether a missing interaction matters.
                    return Err(patchula_http::Error::Network);
                }
            };
            used[index] = true;
            Ok(respond(&self.cassette.interactions[index].response)
                .expect("responses are checked when the cassette opens"))
        })
    }
}

pub struct Recorder {
    path: PathBuf,
    network: Arc<dyn Transport>,
    cassette: Mutex<Cassette>,
    redactor: Redactor,
    addressed: Mutex<std::collections::BTreeSet<String>>,
}

impl Recorder {
    pub fn new(
        path: &Path,
        redactor: Redactor,
        network: Arc<dyn Transport>,
        provenance: String,
    ) -> Self {
        Self {
            path: path.to_owned(),
            network,
            cassette: Mutex::new(Cassette {
                schema_version: 1,
                provenance,
                interactions: Vec::new(),
            }),
            redactor,
            addressed: Mutex::default(),
        }
    }
}

impl Transport for Recorder {
    fn send(&self, request: Request) -> Exchange<'_> {
        Box::pin(async move {
            let key =
                request_key(&request, &self.redactor).unwrap_or_else(|error| panic!("{error}"));
            let response = self.network.send(request).await?;
            // A registry body is checked against the digest it was requested
            // by, even after a redirect, so it is kept byte for byte rather
            // than as reformatted JSON.
            let verbatim = {
                let mut addressed = self
                    .addressed
                    .lock()
                    .unwrap_or_else(|_| panic!("recorder lock poisoned"));
                if let Some((_, digest)) = key.url.split_once("/sha256:") {
                    addressed.insert(digest.chars().take(64).collect::<String>());
                }
                let hex: String = sha2::Sha256::digest(&response.body)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                addressed.contains(&hex)
            };
            // So is a Git blob GitHub answered raw, even one holding JSON.
            let mut body = match String::from_utf8(response.body.to_vec()) {
                Ok(text) if verbatim || blobs::sha(text.as_bytes()) == blob_oid(&key) => {
                    Body::Text(text)
                }
                _ => Body::read(&response.body).unwrap_or_else(|error| panic!("{error}")),
            };
            // A blob's content is the repository's, kept as GitHub served it;
            // everything around it is redacted.
            let blobs = blobs::take(&key, &mut body);
            if blobs
                .iter()
                .any(|(_, content)| self.redactor.has_credential(content))
            {
                panic!("a recorded Git blob holds a credential, which redacting would break");
            }
            self.redactor.body(&mut body);
            blobs::put(&mut body, blobs);
            undate_token(&key.url, &mut body);
            let interaction = Interaction {
                request: key,
                response: RecordedResponse {
                    status: response.status.as_u16(),
                    headers: headers(&response.headers, &self.redactor),
                    body,
                },
            };
            let mut cassette = self
                .cassette
                .lock()
                .unwrap_or_else(|_| panic!("recorder lock poisoned"));
            cassette.interactions.push(interaction);
            save(&self.path, &cassette, &self.redactor).unwrap_or_else(|error| panic!("{error}"));
            Ok(response)
        })
    }
}

/// The blob SHA a `GET …/git/blobs/{sha}` request names, or an empty string.
fn blob_oid(request: &RecordedRequest) -> String {
    reqwest::Url::parse(&request.url)
        .ok()
        .filter(|_| request.method == "GET")
        .and_then(|url| {
            let segments: Vec<&str> = url.path_segments()?.collect();
            match segments.as_slice() {
                [.., "git", "blobs", oid] => Some((*oid).to_owned()),
                _ => None,
            }
        })
        .unwrap_or_default()
}

/// Whether `url` is an OCI/Docker registry token endpoint (`*/token` or
/// `*/auth` with a `repository:` pull scope).
fn is_registry_token_url(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let path = url.path().trim_end_matches('/');
    (path.ends_with("/token") || path.ends_with("/auth"))
        && url
            .query_pairs()
            .any(|(k, v)| k == "scope" && v.starts_with("repository:"))
}

/// Drop a registry token answer's `issued_at`. The Count expires a token
/// from its issue time, so a recorded one would be expired in every replay
/// and each read would mint again; without it, a replayed token lives from
/// the replay, as the live one did from the recording.
fn undate_token(url: &str, body: &mut Body) {
    if is_registry_token_url(url)
        && let Body::Json(serde_json::Value::Object(fields)) = body
        && (fields.contains_key("token") || fields.contains_key("access_token"))
    {
        fields.remove("issued_at");
    }
}

/// Set to `1` to record fixtures from the network instead of replaying them.
pub const RECORD_VAR: &str = "PATCHULA_RECORD";
/// The GitHub token variables a recording run reads.
pub const GH_TOKEN_VAR: &str = "GH_TOKEN";
pub const GITHUB_TOKEN_VAR: &str = "GITHUB_TOKEN";

/// Whether this run records fixtures from the network.
pub fn recording() -> bool {
    std::env::var(RECORD_VAR).as_deref() == Ok("1")
}

/// Lazy factory proves no network client is constructed in default replay mode.
pub fn from_env(
    path: &Path,
    redactor: Redactor,
    network: impl FnOnce() -> Result<Arc<dyn Transport>, patchula_http::Error>,
) -> Result<Arc<dyn Transport>, Error> {
    if recording() {
        let network = network().map_err(|error| failure(error.to_string()))?;
        Ok(Arc::new(Recorder::new(
            path,
            redactor,
            network,
            "Recorded by patchula from the request URLs; never imported from other bots".into(),
        )))
    } else {
        Ok(Arc::new(Replay::open(path, redactor)?))
    }
}

pub fn save(path: &Path, cassette: &Cassette, redactor: &Redactor) -> Result<(), Error> {
    write_fixture(path, cassette, |_| cassette.check(redactor))
}

/// Write `fixture` to `path` as pretty JSON once `check` finds no secret in
/// its bytes: a temporary file in the same directory, renamed over the
/// fixture, so a stopped recording never leaves half a file.
fn write_fixture(
    path: &Path,
    fixture: &impl Serialize,
    check: impl FnOnce(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut bytes =
        serde_json::to_vec_pretty(fixture).map_err(|_| failure("cannot serialize fixture"))?;
    check(&bytes)?;
    bytes.push(b'\n');
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|_| failure("cannot create fixture directory"))?;
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .map_err(|_| failure("cannot create fixture temporary file"))?;
    file.write_all(&bytes)
        .map_err(|_| failure("cannot write fixture"))?;
    file.persist(path)
        .map_err(|_| failure("cannot persist fixture"))?;
    Ok(())
}

impl Cassette {
    /// Fails when `redactor` finds a possible secret in the cassette. Git
    /// blob contents, kept as GitHub served them, are checked for literals and
    /// tokens as files hold them, not for URL credentials.
    pub fn check(&self, redactor: &Redactor) -> Result<(), Error> {
        let (interactions, blobs) = blobs::without(&self.interactions);
        if blobs.iter().any(|content| redactor.has_credential(content)) {
            return Err(failure("possible secret in a cassette's Git blob"));
        }
        let scanned = Self {
            schema_version: self.schema_version,
            provenance: self.provenance.clone(),
            interactions,
        };
        redactor
            .check(&serde_json::to_vec(&scanned).map_err(|_| failure("cannot serialize cassette"))?)
    }

    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let cassette: Self =
            serde_json::from_slice(bytes).map_err(|_| failure("invalid cassette JSON"))?;
        if cassette.schema_version != 1 {
            return Err(failure("unsupported cassette schema version"));
        }
        Ok(cassette)
    }
}

/// Recursively check every JSON cassette; errors report paths, never secret values.
pub fn check_directory(path: &Path, redactor: &Redactor) -> Result<usize, Error> {
    let mut count = 0;
    for entry in
        std::fs::read_dir(path).map_err(|_| failure(format!("cannot scan {}", path.display())))?
    {
        let path = entry
            .map_err(|_| failure("cannot read fixture entry"))?
            .path();
        if path.is_dir() {
            count += check_directory(&path, redactor)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let bytes = std::fs::read(&path).map_err(|_| failure("cannot read fixture"))?;
            let mise = path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|dir| dir == "mise");
            match Cassette::parse(&bytes) {
                Ok(cassette) if !mise => cassette.check(redactor),
                _ => redactor.check(&bytes),
            }
            .map_err(|_| failure(format!("possible secret in cassette {}", path.display())))?;
            let parsed = if mise {
                mise::parse(&bytes).map(drop)
            } else {
                Cassette::parse(&bytes).map(drop)
            };
            parsed.map_err(|error| failure(format!("{}: {error}", path.display())))?;
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod undate_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn undate_token_only_touches_registry_token_urls() {
        for url in [
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository%3Alibrary%2Fnode%3Apull",
            "https://ghcr.io/token?service=ghcr.io&scope=repository%3Aorg%2Fimg%3Apull",
            "https://gitlab.com/jwt/auth?service=container_registry&scope=repository%3Aorg%2Fimg%3Apull",
            "https://quay.io/v2/auth?service=quay.io&scope=repository%3Aorg%2Fimg%3Apull",
            "https://public.ecr.aws/token/?service=public.ecr.aws&scope=repository%3Adocker%2Falpine%3Apull",
        ] {
            let mut body = Body::Json(json!({
                "token": "abc",
                "issued_at": "2026-01-01T00:00:00Z"
            }));
            undate_token(url, &mut body);
            assert_eq!(body, Body::Json(json!({"token": "abc"})), "{url}");
        }

        for url in [
            "https://api.example.invalid/v1/session",
            "https://api.example.invalid/token",
            "https://auth.docker.io/token?service=registry.docker.io&scope=catalog",
        ] {
            let expected = Body::Json(json!({
                "token": "abc",
                "issued_at": "2026-01-01T00:00:00Z"
            }));
            let mut body = expected.clone();
            undate_token(url, &mut body);
            assert_eq!(body, expected, "{url}");
        }
    }
}
