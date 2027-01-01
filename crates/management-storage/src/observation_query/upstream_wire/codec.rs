//! PostgreSQL body encoding for legacy JSON and compact upstream uploads.
use super::{
    Capture, Error, LEGACY_BODY_BYTES, MAX_BODY_BYTES, MAX_PAYLOAD_BYTES, UpstreamCaptureLimits,
};
use hiroute_domain::CanonicalDigest;
use sha2::{Digest, Sha256};
use std::io::Read;

// The leading byte cannot begin a valid JSON value. The last byte versions
// the complete layout, including the compression algorithm.
const FAMILY: &[u8] = b"\x89HRW";
const LEGACY_VERSION: u8 = 1;
const EXTENDED_VERSION: u8 = 2;
const HEADER_LEN: usize = FAMILY.len() + 1 + 4 * 4;
const HASH_LEN: usize = 32;
const MAX_METADATA_BYTES: usize = 8 * 1024;

pub(super) fn is_binary(body: &[u8]) -> bool {
    body.starts_with(FAMILY)
}

fn checksum(header: &[u8], frame: &[u8], upload_digest: &str) -> [u8; HASH_LEN] {
    let mut hash = Sha256::new();
    hash.update(header);
    hash.update(upload_digest.as_bytes());
    hash.update(frame);
    hash.finalize().into()
}

pub(super) fn encode(
    mut capture: Capture,
    upload_len: usize,
    upload_digest: &str,
) -> Result<Vec<u8>, Error> {
    let request = std::mem::take(&mut capture.request.bytes);
    let response = std::mem::take(&mut capture.response.bytes);
    let metadata = serde_json::to_vec(&capture).map_err(|_| Error::Corrupt)?;
    if metadata.len() > MAX_METADATA_BYTES {
        return Err(Error::Corrupt);
    }
    let mut stored = Vec::new();
    stored.extend_from_slice(FAMILY);
    let extended = request.len() > LEGACY_BODY_BYTES || response.len() > LEGACY_BODY_BYTES;
    stored.push(if extended {
        EXTENDED_VERSION
    } else {
        LEGACY_VERSION
    });
    for len in [upload_len, metadata.len(), request.len(), response.len()] {
        stored.extend_from_slice(&(len as u32).to_le_bytes());
    }
    let mut clear = Vec::with_capacity(metadata.len() + request.len() + response.len());
    clear.extend_from_slice(&metadata);
    clear.extend_from_slice(&request);
    clear.extend_from_slice(&response);
    let frame = if extended {
        let mut compressor = zstd::bulk::Compressor::new(1).map_err(super::storage)?;
        compressor
            .set_parameter(zstd::zstd_safe::CParameter::WindowLog(20))
            .map_err(super::storage)?;
        compressor.compress(&clear).map_err(super::storage)?
    } else {
        zstd::bulk::compress(&clear, 1).map_err(super::storage)?
    };
    if stored.len() + HASH_LEN + frame.len() > MAX_PAYLOAD_BYTES {
        return Err(Error::Corrupt);
    }
    let digest = checksum(&stored, &frame, upload_digest);
    stored.extend_from_slice(&digest);
    stored.extend_from_slice(&frame);
    Ok(stored)
}

pub(super) fn legacy(body: &[u8], upload_digest: &str) -> Result<Capture, Error> {
    if body.len() > MAX_PAYLOAD_BYTES || CanonicalDigest::of_bytes(body).as_str() != upload_digest {
        return Err(Error::Corrupt);
    }
    let capture: Capture = serde_json::from_slice(body).map_err(|_| Error::Corrupt)?;
    capture
        .require_limits(UpstreamCaptureLimits::default())
        .map_err(|_| Error::Corrupt)?;
    Ok(capture)
}

pub(super) fn require_identity(
    capture: &Capture,
    request: &str,
    ordinal: u32,
) -> Result<(), Error> {
    capture.validate().map_err(|_| Error::Corrupt)?;
    if capture.request_id != request || capture.attempt_ordinal != ordinal {
        return Err(Error::Corrupt);
    }
    Ok(())
}

pub(super) fn decode(body: &[u8], upload_digest: &str) -> Result<Capture, Error> {
    if !is_binary(body) || body.len() > MAX_PAYLOAD_BYTES || body.len() <= HEADER_LEN + HASH_LEN {
        return Err(Error::Corrupt);
    }
    let body_limit = match body[FAMILY.len()] {
        LEGACY_VERSION => LEGACY_BODY_BYTES,
        EXTENDED_VERSION => MAX_BODY_BYTES,
        _ => return Err(Error::Corrupt),
    };
    let (header, rest) = body.split_at(HEADER_LEN);
    let (digest, frame) = rest.split_at(HASH_LEN);
    if digest != checksum(header, frame, upload_digest) {
        return Err(Error::Corrupt);
    }
    let mut lengths = header[FAMILY.len() + 1..]
        .chunks_exact(4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("four-byte length")) as usize);
    let upload = lengths.next().expect("upload length");
    let metadata = lengths.next().expect("metadata length");
    let request = lengths.next().expect("request length");
    let response = lengths.next().expect("response length");
    if upload == 0
        || upload > MAX_PAYLOAD_BYTES
        || metadata > MAX_METADATA_BYTES
        || request > body_limit
        || response > body_limit
    {
        return Err(Error::Corrupt);
    }
    if zstd::zstd_safe::find_frame_compressed_size(frame).ok() != Some(frame.len()) {
        return Err(Error::Corrupt);
    }
    let expected = metadata + request + response;
    let mut decoder = zstd::stream::read::Decoder::new(frame).map_err(|_| Error::Corrupt)?;
    decoder.window_log_max(20).map_err(|_| Error::Corrupt)?;
    let output_limit = expected + 1;
    let mut clear = Vec::with_capacity(output_limit);
    decoder
        .take(output_limit as u64)
        .read_to_end(&mut clear)
        .map_err(|_| Error::Corrupt)?;
    if clear.len() != expected {
        return Err(Error::Corrupt);
    }
    let mut capture: Capture =
        serde_json::from_slice(&clear[..metadata]).map_err(|_| Error::Corrupt)?;
    if !capture.request.bytes.is_empty() || !capture.response.bytes.is_empty() {
        return Err(Error::Corrupt);
    }
    capture.request.bytes = clear[metadata..metadata + request].to_vec();
    capture.response.bytes = clear[metadata + request..].to_vec();
    Ok(capture)
}

pub(super) fn read_capture(
    body: &[u8],
    digest: &str,
    request: &str,
    ordinal: u32,
) -> Result<Capture, Error> {
    let capture = if is_binary(body) {
        decode(body, digest)?
    } else {
        legacy(body, digest)?
    };
    require_identity(&capture, request, ordinal)?;
    Ok(capture)
}

#[cfg(test)]
fn read(
    body: &[u8],
    digest: &str,
    request: &str,
    ordinal: u32,
) -> Result<serde_json::Value, Error> {
    serde_json::to_value(read_capture(body, digest, request, ordinal)?).map_err(|_| Error::Corrupt)
}

#[cfg(test)]
mod tests;
