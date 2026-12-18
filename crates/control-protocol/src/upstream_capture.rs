//! Bounds shared by the workspace policy, Gateway, and management receiver.

use crate::{tier2::v1::CompactWireCaptureV1, v1::UpstreamCaptureLimitsV1};
use prost::Message;

pub const DEFAULT_BODY_KIB: u32 = 256;
pub const MAX_BODY_KIB: u32 = 1024;
pub const MAX_BODY_BYTES: usize = MAX_BODY_KIB as usize * 1024;
pub const LEGACY_BODY_BYTES: usize = DEFAULT_BODY_KIB as usize * 1024;
pub const MAX_UPLOAD_BYTES: usize = 3 * 1024 * 1024;
pub const MAX_RECEIPT_BYTES: usize = 64 * 1024;
pub const MAX_UPLOAD_RPC_BYTES: usize = MAX_UPLOAD_BYTES + 64 * 1024;
pub const LEGACY_UPLOAD_SCHEMA: &str = "hiroute.upstream-wire-capture/v1";
// Non-JSON prefix includes the version of the entire paired upload format.
const COMPACT_UPLOAD_PREFIX: &[u8] = b"\x89HRU\x01";

pub fn encode_compact_upload(capture: CompactWireCaptureV1) -> Vec<u8> {
    let mut payload = Vec::with_capacity(COMPACT_UPLOAD_PREFIX.len() + capture.encoded_len());
    payload.extend_from_slice(COMPACT_UPLOAD_PREFIX);
    capture.encode(&mut payload).expect("encoding into Vec");
    payload
}

pub fn decode_compact_upload(
    payload: &[u8],
) -> Option<Result<CompactWireCaptureV1, prost::DecodeError>> {
    payload
        .strip_prefix(COMPACT_UPLOAD_PREFIX)
        .map(CompactWireCaptureV1::decode)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UpstreamCaptureLimits {
    request_kib: u32,
    response_kib: u32,
}

impl UpstreamCaptureLimits {
    pub fn new(request_kib: u32, response_kib: u32) -> Option<Self> {
        let range = DEFAULT_BODY_KIB..=MAX_BODY_KIB;
        (range.contains(&request_kib) && range.contains(&response_kib)).then_some(Self {
            request_kib,
            response_kib,
        })
    }

    pub fn from_wire(value: Option<&UpstreamCaptureLimitsV1>) -> Option<Self> {
        match value {
            Some(value) => Self::new(value.request_kib, value.response_kib),
            None => Some(Self::default()),
        }
    }

    pub fn to_wire(self) -> Option<UpstreamCaptureLimitsV1> {
        (self != Self::default()).then_some(UpstreamCaptureLimitsV1 {
            request_kib: self.request_kib,
            response_kib: self.response_kib,
        })
    }

    pub fn request_kib(self) -> u32 {
        self.request_kib
    }

    pub fn response_kib(self) -> u32 {
        self.response_kib
    }

    pub fn request_bytes(self) -> usize {
        self.request_kib as usize * 1024
    }

    pub fn response_bytes(self) -> usize {
        self.response_kib as usize * 1024
    }
}

impl Default for UpstreamCaptureLimits {
    fn default() -> Self {
        Self {
            request_kib: DEFAULT_BODY_KIB,
            response_kib: DEFAULT_BODY_KIB,
        }
    }
}
