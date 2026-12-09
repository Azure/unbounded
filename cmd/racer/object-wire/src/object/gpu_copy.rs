//! `POST /v1/gpu-copies`: copy bytes between two client GPU allocations on
//! the node.
//!
//! The request carries exactly two descriptors, source then destination,
//! exported from CUDA allocations, and these fields, each exactly once as a
//! canonical decimal:
//!
//! - `Racer-Source-Allocation-Size` and `Racer-Destination-Allocation-Size`:
//!   the sizes the client passed to `cuMemCreate`.
//! - `Racer-Source-Offset` and `Racer-Destination-Offset`: where the copy
//!   starts in each allocation.
//! - `Racer-Copy-Length`: bytes to copy, at least 1.
//!
//! Each `offset + length` must fit in its allocation. The body is empty.
//! `Authorization` and `Racer-Metadata` are validated as on object reads and
//! otherwise ignored.
//!
//! Every response has an empty body, `Connection: close`, and
//! `Racer-Gpu-Copy`, which says what the destination holds:
//!
//! - `done` (200): the copy completed.
//! - `untouched` (400, 405, 431, 501, 503): no device work was submitted;
//!   the destination is unchanged and the client may copy another way.
//! - `unknown` (500): the copy was submitted and failed, so the destination
//!   window holds unknown bytes.

use crate::http::{Header, MessageHead, StartLine, is_token, trim_ows};
use crate::object::client::validate_opaque;
use crate::object::model::parse_decimal;
use crate::object::{Error, Result};

/// The route's path.
pub const GPU_COPY_PATH: &str = "/v1/gpu-copies";

/// Descriptors a request carries: source, then destination.
pub const DESCRIPTORS: usize = 2;

/// The response field that says what the destination holds.
pub const STATE_HEADER: &str = "Racer-Gpu-Copy";

/// Whether a request target selects this route rather than objects. Targets
/// under the path, or with a query, select it and are then rejected.
pub fn is_gpu_copy_target(target: &str) -> bool {
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    path == GPU_COPY_PATH
        || path
            .strip_prefix(GPU_COPY_PATH)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// One side of a copy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Side {
    /// The size the client passed to `cuMemCreate`.
    pub allocation_size: u64,

    /// Where the copy starts in the allocation.
    pub offset: u64,
}

/// A validated copy request. Each side's `offset + length` fits in its
/// allocation, and `length` is at least 1.
///
/// Both sides may name the same allocation. Overlapping source and destination
/// windows within one allocation give undefined bytes even though the copy
/// reports done; callers must not overlap them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpuCopyRequest {
    pub source: Side,

    pub destination: Side,

    pub length: u64,
}

/// What the destination holds after a response, sent as [`STATE_HEADER`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyState {
    /// The copy completed.
    Done,

    /// No device work was submitted; the destination is unchanged.
    Untouched,

    /// The copy was submitted and failed; the destination window holds
    /// unknown bytes.
    Unknown,
}

impl CopyState {
    /// The [`STATE_HEADER`] value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Untouched => "untouched",
            Self::Unknown => "unknown",
        }
    }

    /// The state a status code reports. Only 200 is done and only 500 is
    /// unknown; every other status means nothing was submitted.
    pub fn for_status(status: u16) -> Self {
        match status {
            200 => Self::Done,
            500 => Self::Unknown,
            _ => Self::Untouched,
        }
    }
}

/// Parse a request head whose target satisfies [`is_gpu_copy_target`].
/// `header_limit` caps the decoded method, target and fields.
pub fn parse(head: &MessageHead, header_limit: usize) -> Result<GpuCopyRequest> {
    let StartLine::Request { method, target } = &head.start else {
        return Err(Error::InvalidRequest);
    };
    if !is_gpu_copy_target(target) {
        return Err(Error::InvalidRequest);
    }
    // Method first: an unsupported method is 405 regardless of other faults.
    if method != "POST" {
        return Err(Error::MethodNotAllowed);
    }
    if target != GPU_COPY_PATH {
        return Err(Error::InvalidRequest);
    }
    let mut decoded = method.len().saturating_add(target.len());
    let mut seen = Vec::new();
    let mut host = None;
    let mut content_length = false;
    let mut source_size = None;
    let mut source_offset = None;
    let mut destination_size = None;
    let mut destination_offset = None;
    let mut length = None;
    for header in &head.headers {
        decoded = decoded
            .saturating_add(header.name.len())
            .saturating_add(header.value.len());
        if decoded > header_limit {
            return Err(Error::HeaderTooLarge);
        }
        if header.name.is_empty()
            || !header.name.bytes().all(is_token)
            || header
                .value
                .iter()
                .any(|&b| b == 0x7f || (b < 0x20 && b != b'\t'))
        {
            return Err(Error::InvalidRequest);
        }
        let name = header.name.to_ascii_lowercase();
        let value = header.value.as_slice();
        if matches!(
            name.as_str(),
            "host" | "content-length" | "authorization" | "racer-metadata"
        ) {
            if seen.contains(&name) {
                return Err(Error::InvalidRequest);
            }
            seen.push(name.clone());
        }
        match name.as_str() {
            "host" => host = Some(trim_ows(value) == b"racer"),
            "content-length" if value == b"0" => content_length = true,
            "content-length" | "transfer-encoding" | "content-encoding" | "trailer" | "upgrade"
            | "expect" => return Err(Error::InvalidRequest),
            "connection"
                if value
                    .split(|&b| b == b',')
                    .any(|token| trim_ows(token).eq_ignore_ascii_case(b"upgrade")) =>
            {
                return Err(Error::InvalidRequest);
            }
            "racer-source-allocation-size" => once(&mut source_size, value)?,
            "racer-source-offset" => once(&mut source_offset, value)?,
            "racer-destination-allocation-size" => once(&mut destination_size, value)?,
            "racer-destination-offset" => once(&mut destination_offset, value)?,
            "racer-copy-length" => once(&mut length, value)?,
            "authorization" | "racer-metadata" => validate_opaque(value)?,
            _ => {}
        }
    }
    if host != Some(true) || !content_length {
        return Err(Error::InvalidRequest);
    }
    let length = length
        .filter(|&length| length != 0)
        .ok_or(Error::InvalidRequest)?;
    let side = |allocation_size: Option<u64>, offset: Option<u64>| -> Result<Side> {
        let side = Side {
            allocation_size: allocation_size.ok_or(Error::InvalidRequest)?,
            offset: offset.ok_or(Error::InvalidRequest)?,
        };
        side.offset
            .checked_add(length)
            .filter(|&end| end <= side.allocation_size)
            .ok_or(Error::InvalidRequest)?;
        Ok(side)
    };
    Ok(GpuCopyRequest {
        source: side(source_size, source_offset)?,
        destination: side(destination_size, destination_offset)?,
        length,
    })
}

/// Check the descriptors that came with the head: exactly
/// [`DESCRIPTORS`], with no ancillary data lost.
pub fn check_descriptors(count: usize, truncated: bool) -> Result<()> {
    if truncated || count != DESCRIPTORS {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}

/// The response head for `status`: an empty body, the copy state, and
/// `Connection: close`.
pub fn response_head(status: u16) -> MessageHead {
    let mut headers = vec![Header::new("Content-Length", "0")];
    if status == 405 {
        headers.push(Header::new("Allow", "POST"));
    }
    headers.extend([
        Header::new(STATE_HEADER, CopyState::for_status(status).as_str()),
        Header::new("Connection", "close"),
    ]);
    MessageHead {
        start: StartLine::Response { status },
        headers,
    }
}

/// Store a decimal field, rejecting a repeated one.
fn once(slot: &mut Option<u64>, value: &[u8]) -> Result<()> {
    if slot.replace(parse_decimal(value)?).is_some() {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}
