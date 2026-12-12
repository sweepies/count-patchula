use serde::Serialize;
use sha2::{Digest, Sha256};

/// The lowercase hex SHA-256 of `bytes`: what declaration keys, plan
/// fingerprints and receipt hashes are made with.
pub fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}
/// [`hash`] of `value`'s JSON, streamed into the digest rather than built
/// as one buffer: the same answer as hashing `serde_json::to_vec(value)`.
pub fn hash_json<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<String> {
    struct Sink(Sha256);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = std::io::BufWriter::with_capacity(1 << 16, Sink(Sha256::new()));
    serde_json::to_writer(&mut writer, value)?;
    let digest = writer
        .into_inner()
        .map_err(|e| serde_json::Error::io(e.into_error()))?;
    Ok(hex(&digest.0.finalize()))
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
