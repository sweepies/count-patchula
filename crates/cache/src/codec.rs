//! How a state row keeps its value: JSON or postcard (`State::BINARY`),
//! through zstd for a `State::COMPRESSED` type. `tests/state-versions.tsv`
//! hashes this file into every binary state: postcard is not
//! self-describing, so a row this code wrote another way could decode into
//! the wrong value instead of failing.
use crate::{Result, State};
use std::io::Write;

/// `value` as its state row keeps it.
pub(crate) fn encode<T: State>(value: &T) -> Result<Vec<u8>> {
    if !T::COMPRESSED {
        let mut bytes = Vec::new();
        serialize(value, &mut bytes)?;
        return Ok(bytes);
    }
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3)?;
    {
        let mut writer = std::io::BufWriter::with_capacity(1 << 16, &mut encoder);
        serialize(value, &mut writer)?;
        writer.flush()?;
    }
    Ok(encoder.finish()?)
}

/// A state row read back as `T`; an error is a row this build cannot read.
pub(crate) fn decode<T: State>(bytes: &[u8]) -> Result<T> {
    if !T::COMPRESSED {
        return parse(bytes);
    }
    // Parsing a decompressed slice is much faster than parsing through the
    // streaming decoder, whose reader serde_json pulls a byte at a time.
    parse(&zstd::decode_all(bytes)?)
}

fn serialize<T: State>(value: &T, writer: impl Write) -> Result<()> {
    if T::BINARY {
        postcard::to_io(value, writer)?;
    } else {
        serde_json::to_writer(writer, value)?;
    }
    Ok(())
}

/// `bytes` as one whole `T`: trailing bytes fail, as they do for JSON.
fn parse<T: State>(bytes: &[u8]) -> Result<T> {
    if !T::BINARY {
        return Ok(serde_json::from_slice(bytes)?);
    }
    match postcard::take_from_bytes(bytes)? {
        (value, []) => Ok(value),
        _ => Err(postcard::Error::DeserializeBadEncoding.into()),
    }
}
