//! Client request semantics and response heads, independent of I/O and admission.

use crate::http::{Header, MessageHead, StartLine, is_token, trim_ows};
use crate::object::model::{
    ByteRange, CacheKey, MAX_FIELD_BYTES, MAX_WIRE_INTEGER, ObjectMetadata, ResolvedRange,
    StrongEtag, parse_decimal,
};
use crate::object::{Error, Result};
use std::collections::HashSet;
use std::time::UNIX_EPOCH;

/// Maximum client request head size, including raw HTTP framing.
pub const MAX_HEAD_BYTES: usize = 32 * 1024;

/// Pages a stream read may buffer ahead of the socket without `Racer-Read-Ahead`.
pub const DEFAULT_READ_AHEAD: usize = 2;

/// Largest accepted `Racer-Read-Ahead`.
pub const MAX_READ_AHEAD: usize = 64;

/// A metadata read, a plain stream read, or a direct read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadKind {
    Head,
    HeadPinned {
        etag: StrongEtag,
    },
    /// `GET`: the plaintext range as the response body.
    Get {
        pin: Option<StrongEtag>,

        range: Option<ByteRange>,

        /// Pages the dataplane may buffer ahead of the socket.
        read_ahead: usize,
    },
    /// Write the plaintext into a client file instead of the socket.
    HostRead {
        pin: Option<StrongEtag>,

        range: Option<ByteRange>,

        destination: Destination,
    },
    /// Write the plaintext into a client GPU allocation.
    GpuRead {
        pin: Option<StrongEtag>,

        range: Option<ByteRange>,

        destination: Destination,

        /// The size the client passed to `cuMemCreate`.
        allocation_size: u64,

        /// The UUID of the GPU that holds the allocation, from
        /// `Racer-Gpu-Uuid`. Absent from older clients.
        gpu_uuid: Option<[u8; 16]>,
    },
}

/// The client window `[offset, offset + length)` that a direct read may write.
/// The parser guarantees `length > 0` and that the end fits in a wire integer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Destination {
    pub offset: u64,

    pub length: u64,
}

impl Destination {
    /// Exclusive end of the window.
    pub fn end(&self) -> u64 {
        self.offset + self.length
    }
}

/// Where a direct read puts the plaintext, sent as `Racer-Delivery`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectDelivery {
    Host,
    Gpu,
}

impl DirectDelivery {
    /// The `Racer-Delivery` header value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Gpu => "gpu",
        }
    }
}

impl ReadKind {
    /// Whether this request returns metadata without a subscription body.
    pub fn is_head(&self) -> bool {
        matches!(self, Self::Head | Self::HeadPinned { .. })
    }

    /// The explicitly requested immutable version, if any.
    pub fn pin(&self) -> Option<&StrongEtag> {
        match self {
            Self::HeadPinned { etag } => Some(etag),
            Self::Get { pin, .. } | Self::HostRead { pin, .. } | Self::GpuRead { pin, .. } => {
                pin.as_ref()
            }
            _ => None,
        }
    }

    /// The requested range of a body read, if any.
    pub fn range(&self) -> Option<ByteRange> {
        match self {
            Self::Get { range, .. }
            | Self::HostRead { range, .. }
            | Self::GpuRead { range, .. } => *range,
            _ => None,
        }
    }

    /// Whether this request writes into a client descriptor, not the socket.
    /// Exactly these requests must carry one descriptor.
    pub fn direct(&self) -> Option<DirectDelivery> {
        match self {
            Self::HostRead { .. } => Some(DirectDelivery::Host),
            Self::GpuRead { .. } => Some(DirectDelivery::Gpu),
            _ => None,
        }
    }

    /// The destination window of a direct read.
    pub fn destination(&self) -> Option<Destination> {
        match self {
            Self::HostRead { destination, .. } | Self::GpuRead { destination, .. } => {
                Some(*destination)
            }
            _ => None,
        }
    }
}

/// Validated request borrowing opaque fields; credential ownership stays with the app.
/// Deliberately neither Clone nor Debug, to avoid duplicating or logging secrets.
pub struct ClientRequest<'a> {
    pub kind: ReadKind,

    pub key: CacheKey,

    pub metadata: Option<&'a [u8]>,

    pub authorization: Option<&'a [u8]>,
}

/// Bounded semantic parser. Raw HTTP framing must be checked before calling it.
#[derive(Clone)]
pub struct RequestParser {
    header_limit: usize,
}

impl RequestParser {
    /// Cap decoded input as well as the separately enforced raw head limit.
    pub fn new(header_limit: usize) -> Self {
        Self {
            header_limit: header_limit.min(MAX_HEAD_BYTES),
        }
    }

    /// Cap to apply to raw framing before semantic parsing.
    pub fn header_limit(&self) -> usize {
        self.header_limit
    }

    /// Preserve opaque bytes and require canonical SDK keys and ranges.
    pub fn parse<'a>(&self, head: &'a MessageHead) -> Result<ClientRequest<'a>> {
        let StartLine::Request { method, target } = &head.start else {
            return Err(Error::InvalidRequest);
        };
        let mut decoded_bytes = method.len().saturating_add(target.len());
        let path = target
            .strip_prefix("/v1/objects/")
            .ok_or(Error::InvalidRequest)?;
        // Only the exact suffixes select a direct read; anything else keeps the
        // plain object path and its existing key validation.
        let (key_text, direct) = match path.split_once('/') {
            Some((key, "host-read")) => (key, Some(DirectDelivery::Host)),
            Some((key, "gpu-read")) => (key, Some(DirectDelivery::Gpu)),
            _ => (path, None),
        };
        let mut destination_offset = None;
        let mut destination_length = None;
        let mut allocation_size = None;
        let mut gpu_uuid = None;
        let mut seen = HashSet::new();
        let mut host = None;
        let mut pin = None;
        let mut range = None;
        let mut metadata = None;
        let mut authorization = None;
        let mut content_length = false;
        let mut read_ahead = DEFAULT_READ_AHEAD;
        for header in &head.headers {
            decoded_bytes = decoded_bytes
                .saturating_add(header.name.len())
                .saturating_add(header.value.len());
            if decoded_bytes > self.header_limit {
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
                "host"
                    | "content-length"
                    | "content-type"
                    | "content-range"
                    | "etag"
                    | "if-match"
                    | "range"
                    | "racer-expires-at"
                    | "racer-content-type"
                    | "racer-metadata"
                    | "authorization"
                    | "racer-read-ahead"
            ) && !seen.insert(name.clone())
            {
                return Err(Error::InvalidRequest);
            }
            match name.as_str() {
                "host" => host = Some(trim_ows(value) == b"racer"),
                "content-length" if value == b"0" => content_length = true,
                "content-length"
                | "content-range"
                | "etag"
                | "racer-expires-at"
                | "racer-content-type"
                | "transfer-encoding"
                | "content-encoding"
                | "trailer"
                | "upgrade"
                | "expect"
                | "if-none-match"
                | "if-modified-since"
                | "if-unmodified-since"
                | "if-range" => return Err(Error::InvalidRequest),
                "connection"
                    if value
                        .split(|&b| b == b',')
                        .any(|token| trim_ows(token).eq_ignore_ascii_case(b"upgrade")) =>
                {
                    return Err(Error::InvalidRequest);
                }
                "if-match" => {
                    if value.len() > MAX_FIELD_BYTES {
                        return Err(Error::HeaderTooLarge);
                    }
                    pin = Some(StrongEtag::parse(value)?);
                }
                "range" => range = Some(ByteRange::parse(value)?),
                // Direct reads are paced by the dataplane alone.
                "racer-read-ahead" if direct.is_some() => {}
                "racer-read-ahead" => {
                    read_ahead = decimal(value, 1, MAX_READ_AHEAD as u64)? as usize
                }
                "racer-destination-offset" if direct.is_some() => {
                    once(&mut destination_offset, parse_decimal(value)?)?;
                }
                "racer-destination-length" if direct.is_some() => {
                    once(&mut destination_length, parse_decimal(value)?)?;
                }
                "racer-allocation-size" if direct == Some(DirectDelivery::Gpu) => {
                    once(&mut allocation_size, parse_decimal(value)?)?;
                }
                "racer-gpu-uuid" if direct == Some(DirectDelivery::Gpu) => {
                    if gpu_uuid.is_some() {
                        return Err(Error::InvalidRequest);
                    }
                    gpu_uuid = Some(parse_gpu_uuid(trim_ows(value))?);
                }
                "racer-metadata" => {
                    validate_opaque(value)?;
                    metadata = Some(value);
                }
                "authorization" => {
                    validate_opaque(value)?;
                    authorization = Some(value);
                }
                _ => {}
            }
        }
        if decoded_bytes > self.header_limit {
            return Err(Error::HeaderTooLarge);
        }
        if host != Some(true) {
            return Err(Error::InvalidRequest);
        }
        let key = CacheKey::parse_hex(key_text.as_bytes())?;
        let kind = match (method.as_str(), direct) {
            ("POST", Some(_)) if !content_length => return Err(Error::InvalidRequest),
            ("POST", Some(delivery)) => {
                let destination = Destination {
                    offset: destination_offset.ok_or(Error::InvalidRequest)?,
                    length: destination_length
                        .filter(|&length| length != 0)
                        .ok_or(Error::InvalidRequest)?,
                };
                destination
                    .offset
                    .checked_add(destination.length)
                    .filter(|&end| end <= MAX_WIRE_INTEGER)
                    .ok_or(Error::InvalidRequest)?;
                match delivery {
                    DirectDelivery::Host => ReadKind::HostRead {
                        pin,
                        range,
                        destination,
                    },
                    DirectDelivery::Gpu => {
                        let allocation_size = allocation_size
                            .filter(|&size| destination.end() <= size)
                            .ok_or(Error::InvalidRequest)?;
                        ReadKind::GpuRead {
                            pin,
                            range,
                            destination,
                            allocation_size,
                            gpu_uuid,
                        }
                    }
                }
            }
            (_, Some(_)) => return Err(Error::MethodNotAllowed),
            (method, None) => match method {
                "HEAD" if range.is_none() => match pin {
                    Some(etag) => ReadKind::HeadPinned { etag },
                    None => ReadKind::Head,
                },
                "HEAD" => return Err(Error::InvalidRequest),
                "GET" => ReadKind::Get {
                    pin,
                    range,
                    read_ahead,
                },
                _ => return Err(Error::MethodNotAllowed),
            },
        };
        Ok(ClientRequest {
            kind,
            key,
            metadata,
            authorization,
        })
    }
}

/// Store a destination field, rejecting a repeated one.
/// Parse a GPU UUID as `nvidia-smi` prints it, `GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
/// The `GPU-` prefix is optional and hex digits may be either case.
pub fn parse_gpu_uuid(value: &[u8]) -> Result<[u8; 16]> {
    let value = match value.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case(b"GPU-") => &value[4..],
        _ => value,
    };
    if value.len() != 36 {
        return Err(Error::InvalidRequest);
    }
    let mut uuid = [0; 16];
    let mut digits = 0;
    for (i, &b) in value.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return Err(Error::InvalidRequest);
            }
            continue;
        }
        let nibble = (b as char).to_digit(16).ok_or(Error::InvalidRequest)? as u8;
        uuid[digits / 2] |= if digits % 2 == 0 { nibble << 4 } else { nibble };
        digits += 1;
    }
    Ok(uuid)
}

fn once(slot: &mut Option<u64>, value: u64) -> Result<()> {
    if slot.replace(value).is_some() {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}

/// Parse a nonzero canonical decimal inside its protocol bounds.
fn decimal(value: &[u8], minimum: u64, maximum: u64) -> Result<u64> {
    if value.is_empty() || value[0] == b'0' || !value.iter().all(u8::is_ascii_digit) {
        return Err(Error::InvalidRequest);
    }
    let number = value
        .iter()
        .try_fold(0u64, |n, digit| {
            n.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
        })
        .ok_or(Error::InvalidRequest)?;
    if !(minimum..=maximum).contains(&number) {
        return Err(Error::InvalidRequest);
    }
    Ok(number)
}

/// Validate a client context field without normalizing or owning sensitive bytes.
fn validate_opaque(value: &[u8]) -> Result<()> {
    if value.len() > MAX_FIELD_BYTES {
        return Err(Error::HeaderTooLarge);
    }
    if value.is_empty()
        || value.first() == Some(&b' ')
        || value.last() == Some(&b' ')
        || value.iter().any(|&b| b < 0x20 || b == 0x7f)
    {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}

/// Encode a `GET` success head: `200` for the whole object, or `206` with
/// `Content-Range` when the request carried `Range`. The body is exactly the
/// plaintext range, so a short body is a truncated read.
pub fn get_head(
    metadata: &ObjectMetadata,
    range: Option<ResolvedRange>,
    partial: bool,
) -> Result<MessageHead> {
    let mut head = success_head(metadata, None)?;
    let (start, end) = match range {
        Some(range) if range.end() <= metadata.length => (range.start(), range.end()),
        None if metadata.length == 0 && !partial => (0, 0),
        _ => return Err(Error::BadGateway),
    };
    if !partial && (start, end) != (0, metadata.length) {
        return Err(Error::BadGateway);
    }
    head.headers
        .retain(|h| !h.name.eq_ignore_ascii_case("Content-Length"));
    if partial {
        head.start = StartLine::Response { status: 206 };
        head.headers.push(header(
            "Content-Range",
            format!("bytes {start}-{}/{}", end - 1, metadata.length),
        ));
    }
    head.headers.extend([
        header("Content-Length", (end - start).to_string()),
        header("Connection", "close"),
    ]);
    Ok(head)
}

/// Encode a direct-read success head. Page frames carry no payload, so the
/// body is `21 * (pages + 1)` bytes. An empty object has no pages.
pub fn direct_head(
    metadata: &ObjectMetadata,
    range: Option<ResolvedRange>,
    delivery: DirectDelivery,
) -> Result<MessageHead> {
    let mut head = success_head(metadata, None)?;
    head.headers
        .retain(|h| !h.name.eq_ignore_ascii_case("Content-Length"));
    let (start, end, pages) = match range {
        Some(range) if range.end() <= metadata.length => (
            range.start(),
            range.end(),
            range.last_page().0 - range.first_page().0 + 1,
        ),
        None if metadata.length == 0 => (0, 0, 0),
        _ => return Err(Error::BadGateway),
    };
    let length = pages
        .checked_add(1)
        .and_then(|n| n.checked_mul(21))
        .filter(|&n| n <= MAX_WIRE_INTEGER)
        .ok_or(Error::BadGateway)?;
    head.start = StartLine::Response { status: 200 };
    head.headers.extend([
        header("Racer-Object-Length", metadata.length.to_string()),
        header("Racer-Range-Start", start.to_string()),
        header("Racer-Range-End", end.to_string()),
        header("Content-Length", length.to_string()),
        header("Racer-Delivery", delivery.as_str()),
        header("Connection", "close"),
    ]);
    Ok(head)
}

/// Encode a direct read's fixed-width page or completion frame.
pub fn frame(kind: u8, number: u64, offset: u64, length: u32) -> [u8; 21] {
    let mut bytes = [0; 21];
    bytes[0] = kind;
    bytes[1..9].copy_from_slice(&number.to_be_bytes());
    bytes[9..17].copy_from_slice(&offset.to_be_bytes());
    bytes[17..].copy_from_slice(&length.to_be_bytes());
    bytes
}

/// Encode a HEAD success after validating immutable metadata and expiry precision.
pub fn success_head(
    metadata: &ObjectMetadata,
    range: Option<ResolvedRange>,
) -> Result<MessageHead> {
    let expiry = metadata
        .expires_at
        .as_system_time()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::BadGateway)?;
    if metadata.length > i64::MAX as u64
        || expiry.as_millis() > i64::MAX as u128
        || expiry.subsec_nanos() % 1_000_000 != 0
    {
        return Err(Error::BadGateway);
    }
    let mut headers = vec![
        header("ETag", metadata.version.etag.as_bytes()),
        header("Racer-Expires-At", expiry.as_millis().to_string()),
    ];
    if let Some(content_type) = &metadata.content_type {
        headers.push(header("Racer-Content-Type", content_type.as_bytes()));
    }
    if range.is_some() {
        return Err(Error::BadGateway);
    }
    headers.push(header("Content-Length", metadata.length.to_string()));
    headers.push(header("Content-Type", "application/octet-stream"));
    Ok(MessageHead {
        start: StartLine::Response { status: 200 },
        headers,
    })
}

/// Encode a zero-body error selected by application policy, with required metadata.
pub fn error_head(status: u16, unsatisfied_length: Option<u64>) -> Result<MessageHead> {
    let mut headers = vec![header("Content-Length", "0")];
    if status == 405 {
        headers.push(header("Allow", "GET, HEAD, POST"));
    }
    if status == 416 {
        let length = unsatisfied_length
            .filter(|length| *length <= i64::MAX as u64)
            .ok_or(Error::Internal)?;
        headers.push(header("Content-Range", format!("bytes */{length}")));
    }
    Ok(MessageHead {
        start: StartLine::Response { status },
        headers,
    })
}

/// Build one HTTP field without normalizing its bytes.
fn header(name: &str, value: impl AsRef<[u8]>) -> Header {
    Header::new(name, value)
}
