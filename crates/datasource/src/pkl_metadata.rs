//! A Pkl package's metadata document, as the Count keeps it: the checksum
//! of its exact bytes, which a URI that pins one is checked against, and
//! the fields that say which version it describes and where its archive
//! is published.
use patchula_http::{CacheError, Derived, conditional};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What the Count reads from one version's metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PklMetadata {
    /// `sha256:` and the lowercase hex SHA-256 of the document's bytes, as
    /// Pkl computes it for `::sha256:` in a package URI.
    pub checksum: String,
    /// The `version` the document describes.
    pub version: Option<String>,
    /// Where the package's archive is downloaded from.
    pub package_zip_url: Option<String>,
}

/// Reads through to `inner`, hashing every byte that passes.
struct Hashing<'a> {
    inner: &'a mut dyn std::io::Read,
    hasher: Sha256,
}
impl std::io::Read for Hashing<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.hasher.update(&buf[..read]);
        Ok(read)
    }
}

fn metadata(body: &mut dyn std::io::Read) -> Result<Vec<u8>, CacheError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Document {
        version: Option<serde_json::Value>,
        package_zip_url: Option<serde_json::Value>,
    }
    let mut hashing = Hashing {
        inner: body,
        hasher: Sha256::new(),
    };
    let doc: Document =
        conditional::json_document(&mut hashing).map_err(|_| CacheError::Document)?;
    // The checksum covers every byte, whatever the parser left unread.
    std::io::copy(&mut hashing, &mut std::io::sink()).map_err(|_| CacheError::Document)?;
    let hex: String = hashing
        .hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let text = |value: Option<serde_json::Value>| value.and_then(|v| v.as_str().map(str::to_owned));
    serde_json::to_vec(&PklMetadata {
        checksum: format!("sha256:{hex}"),
        version: text(doc.version),
        package_zip_url: text(doc.package_zip_url),
    })
    .map_err(|_| CacheError::Document)
}

pub(crate) const PKL_METADATA: Derived<CacheError> = Derived::new("pkl-metadata", 1, metadata);

#[cfg(test)]
mod tests {
    use super::*;

    /// The checksum is over the document exactly as served, trailing
    /// whitespace included, as Pkl checks it.
    #[test]
    fn the_checksum_covers_every_byte() {
        let body =
            b"{\"version\": \"1.0.0\", \"packageZipUrl\": \"https://example.com/x.zip\"}\n\n";
        let read: PklMetadata = serde_json::from_slice(&metadata(&mut &body[..]).unwrap()).unwrap();
        let expected: String = Sha256::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(read.checksum, format!("sha256:{expected}"));
        assert_eq!(read.version.as_deref(), Some("1.0.0"));
        assert_eq!(
            read.package_zip_url.as_deref(),
            Some("https://example.com/x.zip")
        );
        assert!(metadata(&mut &b"not json"[..]).is_err());
    }
}
