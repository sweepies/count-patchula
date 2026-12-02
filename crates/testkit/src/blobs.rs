//! Git blob contents in a recorded response. The Count takes a blob only when
//! its bytes hash to the SHA it asked for, so a recording keeps them as GitHub
//! served them: redacting a URL inside a workflow file would make the replayed
//! blob fail that check. Only content that hashes to the SHA its request named
//! is a blob here; it came from the repository. It is still checked for the
//! recording's literals and for token shapes, only not rewritten.
use crate::{Body, Interaction, RecordedRequest};
use serde_json::Value;
use sha1::{Digest, Sha1};

/// Where a blob's content sits in a response body.
enum At {
    /// The whole body: REST's raw media type.
    Body,
    /// A JSON string, by its pointer: a GraphQL batch's `text`.
    Field(String),
}

/// The Git blob SHA of `content`.
pub(crate) fn sha(content: &[u8]) -> String {
    let mut digest = Sha1::new();
    digest.update(format!("blob {}\0", content.len()));
    digest.update(content);
    crate::hex(&digest.finalize())
}

/// The blob contents of `body`, the response to `request`, that hash to the
/// SHA the request named: `GET …/git/blobs/{sha}` answered raw, or a GraphQL
/// batch whose alias `b{i}` reads the object `$o{i}`.
fn find(request: &RecordedRequest, body: &Body) -> Vec<At> {
    let Ok(url) = reqwest::Url::parse(&request.url) else {
        return Vec::new();
    };
    let segments: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    match (request.method.as_str(), segments.as_slice(), body) {
        ("GET", [.., "git", "blobs", oid], Body::Text(text)) if sha(text.as_bytes()) == *oid => {
            vec![At::Body]
        }
        ("POST", [.., "graphql"], Body::Json(response)) => {
            let Body::Json(query) = &request.body else {
                return Vec::new();
            };
            let Some(variables) = query["variables"].as_object() else {
                return Vec::new();
            };
            variables
                .iter()
                .filter_map(|(name, oid)| {
                    let index = name.strip_prefix('o').filter(|index| {
                        !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())
                    })?;
                    let pointer = format!("/data/repository/b{index}/text");
                    let text = response.pointer(&pointer)?.as_str()?;
                    (Some(sha(text.as_bytes()).as_str()) == oid.as_str())
                        .then_some(At::Field(pointer))
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Takes the blob contents out of `body`, leaving empty strings, and returns
/// them with where they were, for [`put`] to restore.
pub(crate) fn take(request: &RecordedRequest, body: &mut Body) -> Vec<(Option<String>, String)> {
    let found = find(request, body);
    found
        .into_iter()
        .filter_map(|at| match (at, &mut *body) {
            (At::Body, Body::Text(text)) => Some((None, std::mem::take(text))),
            (At::Field(pointer), Body::Json(json)) => match json.pointer_mut(&pointer)? {
                Value::String(text) => Some((Some(pointer), std::mem::take(text))),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Puts the contents [`take`] took back into `body`.
pub(crate) fn put(body: &mut Body, taken: Vec<(Option<String>, String)>) {
    for (pointer, content) in taken {
        match (pointer, &mut *body) {
            (None, Body::Text(text)) => *text = content,
            (Some(pointer), Body::Json(json)) => {
                if let Some(value) = json.pointer_mut(&pointer) {
                    *value = Value::String(content);
                }
            }
            _ => {}
        }
    }
}

/// The interactions with their responses' blob contents taken out, and those
/// contents.
pub(crate) fn without(interactions: &[Interaction]) -> (Vec<Interaction>, Vec<String>) {
    let mut interactions = interactions.to_vec();
    let mut contents = Vec::new();
    for interaction in &mut interactions {
        contents.extend(
            take(&interaction.request, &mut interaction.response.body)
                .into_iter()
                .map(|(_, content)| content),
        );
    }
    (interactions, contents)
}
