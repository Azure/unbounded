// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

//! Racer client-socket protocol: metadata `HEAD` and plain `GET` over
//! HTTP/1.1 on a Unix socket. Heads are decoded and fields validated with the
//! protocol crate the dataplane uses. Errors are mapped straight to sidecar
//! failures with the SDK's classification: transport problems are
//! unavailable (503), protocol violations are bad gateway (502), and Racer
//! status codes keep their meaning.

use crate::object::{Failure, Identity, RangeSpec};
use racer_object_wire::http::Codec;
use racer_object_wire::http::range::ContentRange;
use racer_object_wire::object::{ContentType, StrongEtag, parse_decimal};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Largest response head Racer may send.
const MAX_HEAD: usize = 32 * 1024;
/// Racer holds an ingress slot per open connection, so only a few idle Stat
/// connections are kept in total, shared by all workers.
const STAT_IDLE: usize = 4;
const QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound on each body read or splice wait.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_CONN_AGE: Duration = Duration::from_secs(300);

/// Object metadata reported by Racer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Meta {
    pub size: u64,
    pub etag: Vec<u8>,
    pub content_type: Option<Vec<u8>>,
}

struct IdleConn {
    stream: UnixStream,
    expires: Instant,
    idle_since: Instant,
}

/// Racer client shared by all connections.
pub struct Client {
    path: PathBuf,
    idle: Mutex<Vec<IdleConn>>,
    /// Idle connections held by all workers' pools together.
    idle_total: Arc<AtomicUsize>,
    /// Process-wide cap on `idle_total`.
    max_idle: usize,
    stat_lane: Arc<Semaphore>,
    bulk_lane: Arc<Semaphore>,
    jitter: AtomicU64,
}

/// Per-connection scratch buffers so requests do not allocate.
#[derive(Default)]
pub struct Scratch {
    pub request: Vec<u8>,
    pub response: Vec<u8>,
}

impl Client {
    /// `max_connections` bounds concurrent Stats and object reads.
    pub fn new(path: PathBuf, max_connections: usize) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64 | 1);
        Self {
            path,
            idle: Mutex::new(Vec::with_capacity(STAT_IDLE)),
            idle_total: Arc::new(AtomicUsize::new(0)),
            max_idle: STAT_IDLE.min(max_connections),
            stat_lane: Arc::new(Semaphore::new(max_connections)),
            bulk_lane: Arc::new(Semaphore::new(max_connections)),
            jitter: AtomicU64::new(seed),
        }
    }

    /// A client for another worker: its own idle pool (no cross-thread
    /// wakeups), sharing this client's read limits and idle budget so they
    /// stay global.
    pub fn sibling(&self) -> Self {
        Self {
            path: self.path.clone(),
            idle: Mutex::new(Vec::with_capacity(self.max_idle)),
            idle_total: self.idle_total.clone(),
            max_idle: self.max_idle,
            stat_lane: self.stat_lane.clone(),
            bulk_lane: self.bulk_lane.clone(),
            jitter: AtomicU64::new(self.jitter.load(Ordering::Relaxed).rotate_left(17) | 1),
        }
    }

    #[cfg(test)]
    fn idle_len(&self) -> usize {
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    async fn admit(lane: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, Failure> {
        match tokio::time::timeout(QUEUE_TIMEOUT, lane.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(Failure::Unavailable),
        }
    }

    async fn dial(&self) -> Result<UnixStream, Failure> {
        match tokio::time::timeout(DIAL_TIMEOUT, UnixStream::connect(&self.path)).await {
            Ok(Ok(stream)) => Ok(stream),
            _ => Err(Failure::Unavailable),
        }
    }

    /// Rotate pooled connections over 75-100% of the maximum age so Racer
    /// restarts and rebalancing take effect.
    fn expiry(&self, now: Instant) -> Instant {
        let mut x = self.jitter.load(Ordering::Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.jitter.store(x, Ordering::Relaxed);
        let quarter = MAX_CONN_AGE.as_millis() as u64 / 4;
        now + MAX_CONN_AGE - Duration::from_millis(x % (quarter + 1))
    }

    fn pooled(&self) -> Option<(UnixStream, Instant)> {
        let now = Instant::now();
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(conn) = idle.pop() {
            self.idle_total.fetch_sub(1, Ordering::Relaxed);
            if now < conn.expires && now.duration_since(conn.idle_since) < IDLE_TIMEOUT {
                return Some((conn.stream, conn.expires));
            }
        }
        None
    }

    fn recycle(&self, stream: UnixStream, expires: Instant) {
        // Reserve a slot in the process-wide budget; without one the
        // connection is dropped (closed).
        let reserved = self
            .idle_total
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.max_idle).then_some(n + 1)
            })
            .is_ok();
        if reserved {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.push(IdleConn {
                stream,
                expires,
                idle_since: Instant::now(),
            });
        }
    }

    /// Metadata of the current version, over a pooled keep-alive connection.
    pub async fn stat(&self, id: &Identity, scratch: &mut Scratch) -> Result<Meta, Failure> {
        let _permit = Self::admit(&self.stat_lane).await?;
        stat_request(id, &mut scratch.request);

        let mut fresh = false;
        loop {
            let (mut stream, expires, reused) = match (!fresh).then(|| self.pooled()).flatten() {
                Some((stream, expires)) => (stream, expires, true),
                None => (self.dial().await?, self.expiry(Instant::now()), false),
            };
            let exchange = async {
                stream.write_all(&scratch.request).await?;
                read_head(&mut stream, &mut scratch.response).await
            };
            let result = match tokio::time::timeout(HEADER_TIMEOUT, exchange).await {
                Ok(result) => result,
                Err(_) => return Err(Failure::Unavailable),
            };
            let head_len = match result {
                Ok(n) => n,
                // A pooled connection may have been closed by Racer while
                // idle. Retry once on a fresh connection if nothing arrived.
                Err(HeadError::Io(kind, started)) => {
                    if reused && !started && stale(kind) {
                        fresh = true;
                        continue;
                    }
                    return Err(Failure::Unavailable);
                }
                Err(HeadError::Protocol) => return Err(Failure::BadGateway),
            };
            let (result, close) = parse_head(&scratch.response[..head_len], |head| {
                (head.stat(), head.close)
            })?;
            // Well-formed error responses (404, 412, ...) leave the
            // connection in a clean state; only protocol violations and
            // upstream 5xx gateway failures are not reused.
            if result != Err(Failure::BadGateway) && !close && scratch.response.len() == head_len {
                self.recycle(stream, expires);
            }
            return result;
        }
    }

    /// Start a `GET`. `pin` fixes the version; the range is forwarded to
    /// Racer in canonical form.
    pub async fn get(
        &self,
        id: &Identity,
        pin: Option<&[u8]>,
        range: RangeSpec,
        scratch: &mut Scratch,
    ) -> Result<Body, Failure> {
        let permit = Self::admit(&self.bulk_lane).await?;
        let ranged = get_request(id, pin, range, &mut scratch.request);

        let mut stream = self.dial().await?;
        // The body keeps the head buffer for already-received body bytes;
        // `Body::recycle` returns it to the scratch space.
        let mut response = std::mem::take(&mut scratch.response);
        let exchange = async {
            stream.write_all(&scratch.request).await?;
            read_head(&mut stream, &mut response).await
        };
        let head_len = match tokio::time::timeout(HEADER_TIMEOUT, exchange).await {
            Ok(Ok(n)) => n,
            Ok(Err(HeadError::Protocol)) => return Err(Failure::BadGateway),
            Ok(Err(HeadError::Io(..))) | Err(_) => return Err(Failure::Unavailable),
        };
        let (meta, first, end) = parse_head(&response[..head_len], |head| head.get(pin, ranged))??;
        Ok(Body {
            stream,
            buf: response,
            pos: head_len,
            meta,
            first,
            end,
            remaining: end - first,
            _permit: permit,
        })
    }
}

/// Metadata request.
pub fn stat_request(id: &Identity, request: &mut Vec<u8>) {
    request.clear();
    request.extend_from_slice(b"HEAD /v1/objects/");
    request.extend_from_slice(&id.key);
    request.extend_from_slice(b" HTTP/1.1\r\nHost: racer\r\nRacer-Metadata: ");
    request.extend_from_slice(&id.metadata);
    request.extend_from_slice(b"\r\n\r\n");
}

/// `GET` request: the canonical range (omitted for a full read) and an
/// optional `If-Match` version pin. Returns whether a `Range` was sent.
pub fn get_request(
    id: &Identity,
    pin: Option<&[u8]>,
    range: RangeSpec,
    request: &mut Vec<u8>,
) -> bool {
    request.clear();
    request.extend_from_slice(b"GET /v1/objects/");
    request.extend_from_slice(&id.key);
    request.extend_from_slice(b" HTTP/1.1\r\nHost: racer\r\n");
    let at = request.len();
    request.extend_from_slice(b"Range: ");
    let ranged = range.racer_header(request);
    if ranged {
        request.extend_from_slice(b"\r\n");
    } else {
        request.truncate(at);
    }
    if let Some(pin) = pin {
        request.extend_from_slice(b"If-Match: ");
        request.extend_from_slice(pin);
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"Racer-Metadata: ");
    request.extend_from_slice(&id.metadata);
    request.extend_from_slice(b"\r\n\r\n");
    ranged
}

fn stale(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
    )
}

enum HeadError {
    /// Transport failure, and whether any response byte arrived.
    Io(io::ErrorKind, bool),
    Protocol,
}

impl From<io::Error> for HeadError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind(), false)
    }
}

/// Read one response head into `buf` (cleared first) and return its length.
/// Bytes after the head stay in `buf`: they belong to the body.
async fn read_head(stream: &mut UnixStream, buf: &mut Vec<u8>) -> Result<usize, HeadError> {
    buf.clear();
    let mut scanned: usize = 0;
    loop {
        if buf.capacity() - buf.len() < 1024 {
            buf.reserve(4096);
        }
        let n = stream
            .read_buf(buf)
            .await
            .map_err(|e| HeadError::Io(e.kind(), !buf.is_empty()))?;
        if n == 0 {
            return Err(HeadError::Io(io::ErrorKind::UnexpectedEof, !buf.is_empty()));
        }
        let from = scanned.saturating_sub(3);
        if let Some(i) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let len = from + i + 4;
            return if len > MAX_HEAD {
                Err(HeadError::Protocol)
            } else {
                Ok(len)
            };
        }
        scanned = buf.len();
        if scanned > MAX_HEAD {
            return Err(HeadError::Protocol);
        }
    }
}

/// Fields of a Racer response head after raw validation.
#[derive(Default)]
struct Head<'a> {
    status: u16,
    content_length: Option<&'a [u8]>,
    content_type: Option<&'a [u8]>,
    content_range: Option<&'a [u8]>,
    etag: Option<&'a [u8]>,
    expires: Option<&'a [u8]>,
    racer_content_type: Option<&'a [u8]>,
    delivery: Option<&'a [u8]>,
    allow: Option<&'a [u8]>,
    close: bool,
    forbidden: bool,
}

/// A response head decoded by the dataplane's codec, which owns its fields.
struct Decoded(racer_object_wire::http::MessageHead);

fn decode_head(raw: &[u8]) -> Result<Decoded, Failure> {
    match Codec::<()>::new(MAX_HEAD).trim_ows().decode_head(raw) {
        Ok(Some((head, n))) if n == raw.len() => Ok(Decoded(head)),
        _ => Err(Failure::BadGateway),
    }
}

/// Decode `raw` and run `check` on its fields.
fn parse_head<T>(raw: &[u8], check: impl FnOnce(&Head<'_>) -> T) -> Result<T, Failure> {
    let decoded = decode_head(raw)?;
    Ok(check(&fields(&decoded)?))
}

fn fields(decoded: &Decoded) -> Result<Head<'_>, Failure> {
    let bad = Failure::BadGateway;
    let racer_object_wire::http::StartLine::Response { status } = decoded.0.start else {
        return Err(bad);
    };
    let mut head = Head {
        status,
        ..Head::default()
    };
    for h in &decoded.0.headers {
        let value = h.value.as_slice();
        if value.iter().any(|&c| (c < 0x20 && c != b'\t') || c == 0x7f) {
            return Err(bad);
        }
        let name = h.name.as_str();
        let slot = if name.eq_ignore_ascii_case("content-length") {
            &mut head.content_length
        } else if name.eq_ignore_ascii_case("content-type") {
            &mut head.content_type
        } else if name.eq_ignore_ascii_case("content-range") {
            &mut head.content_range
        } else if name.eq_ignore_ascii_case("etag") {
            &mut head.etag
        } else if name.eq_ignore_ascii_case("racer-expires-at") {
            &mut head.expires
        } else if name.eq_ignore_ascii_case("racer-content-type") {
            &mut head.racer_content_type
        } else if name.eq_ignore_ascii_case("racer-delivery") {
            &mut head.delivery
        } else if name.eq_ignore_ascii_case("allow") {
            if head.allow.is_none() {
                head.allow = Some(value);
            }
            continue;
        } else if name.eq_ignore_ascii_case("connection") {
            for token in value.split(|&c| c == b',') {
                let token = token.trim_ascii();
                head.close |= token.eq_ignore_ascii_case(b"close");
                head.forbidden |= token.eq_ignore_ascii_case(b"upgrade");
            }
            continue;
        } else {
            head.forbidden |= [
                "transfer-encoding",
                "content-encoding",
                "trailer",
                "upgrade",
                "expect",
                "if-none-match",
                "if-modified-since",
                "if-unmodified-since",
                "if-range",
            ]
            .iter()
            .any(|f| name.eq_ignore_ascii_case(f));
            // Other singleton fields only matter for duplicate detection.
            continue;
        };
        // Singleton fields must not repeat.
        if slot.replace(value).is_some() {
            return Err(bad);
        }
    }
    if head.forbidden {
        return Err(bad);
    }
    Ok(head)
}

/// Canonical wire decimal: no sign, no leading zeros, at most `i64::MAX`.
fn decimal(s: &[u8]) -> Option<u64> {
    parse_decimal(s).ok()
}

/// Racer status to sidecar failure.
fn status_failure(status: u16) -> Failure {
    match status {
        400 | 405 | 431 => Failure::BadRequest,
        401 | 403 => Failure::Forbidden,
        404 => Failure::NotFound,
        412 => Failure::PreconditionFailed,
        416 => Failure::RangeNotSatisfiable(None),
        503 => Failure::Unavailable,
        _ => Failure::BadGateway,
    }
}

impl Head<'_> {
    fn metadata(&self) -> Result<Meta, Failure> {
        let bad = Failure::BadGateway;
        let etag = self
            .etag
            .filter(|t| StrongEtag::parse(t).is_ok())
            .ok_or(bad)?;
        self.expires.and_then(decimal).ok_or(bad)?;
        let content_type = match self.racer_content_type {
            Some(t) if ContentType::parse(t).is_err() => return Err(bad),
            other => other.map(<[u8]>::to_vec),
        };
        Ok(Meta {
            size: 0,
            etag: etag.to_vec(),
            content_type,
        })
    }

    /// Validate a metadata response.
    fn stat(&self) -> Result<Meta, Failure> {
        let bad = Failure::BadGateway;
        let length = self.content_length.and_then(decimal).ok_or(bad)?;
        if self.status != 200 && self.status != 206 {
            let failure = status_failure(self.status);
            let known = matches!(
                self.status,
                400 | 401 | 403 | 404 | 405 | 412 | 416 | 431 | 500 | 502 | 503
            );
            if !known
                || length != 0
                || self.etag.is_some()
                || self.expires.is_some()
                || self.racer_content_type.is_some()
            {
                return Err(bad);
            }
            if self.status == 416 {
                let cr = self.content_range.ok_or(bad)?;
                cr.strip_prefix(b"bytes */").and_then(decimal).ok_or(bad)?;
            } else if self.content_range.is_some() {
                return Err(bad);
            }
            if self.status == 405 && self.allow != Some(b"GET, HEAD, POST") {
                return Err(bad);
            }
            return Err(failure);
        }
        if self.status != 200 || self.content_range.is_some() {
            return Err(bad);
        }
        let mut meta = self.metadata()?;
        meta.size = length;
        Ok(meta)
    }

    /// Validate a `GET` response and return metadata plus the selected
    /// `[first, end)`: a 200 with the whole object for an unranged request,
    /// or a 206 whose `Content-Range` is the selection.
    fn get(&self, pin: Option<&[u8]>, ranged: bool) -> Result<(Meta, u64, u64), Failure> {
        let bad = Failure::BadGateway;
        let length = self.content_length.and_then(decimal).ok_or(bad)?;
        if self.status != 200 && self.status != 206 {
            if length != 0 {
                return Err(bad);
            }
            let content_range = self.content_range.filter(|v| !v.is_empty());
            if self.status == 416 {
                let size = content_range
                    .and_then(|v| v.strip_prefix(b"bytes */"))
                    .and_then(decimal)
                    .ok_or(bad)?;
                return Err(Failure::RangeNotSatisfiable(Some(size)));
            } else if content_range.is_some() {
                return Err(bad);
            }
            return Err(status_failure(self.status));
        }
        if !self.close
            || self.delivery.is_some()
            || self.content_type != Some(b"application/octet-stream")
        {
            return Err(bad);
        }
        let (first, end, size) = match (self.status, ranged, self.content_range) {
            (200, false, None) => (0, length, length),
            (206, true, Some(value)) => {
                let range = ContentRange::parse_with(value, parse_decimal).map_err(|_| bad)?;
                if range.last - range.first + 1 != length {
                    return Err(bad);
                }
                (range.first, range.last + 1, range.total)
            }
            _ => return Err(bad),
        };
        let mut meta = self.metadata()?;
        meta.size = size;
        if pin.is_some_and(|p| p != meta.etag.as_slice()) {
            return Err(bad);
        }
        Ok((meta, first, end))
    }
}

/// An open `GET` body: exactly `end - first` raw bytes, from `buffered()`
/// first, then the socket. Racer sends only authenticated bytes and closes
/// the connection short of the length on failure.
pub struct Body {
    pub stream: UnixStream,
    /// Bytes read past the response head; `buf[pos..]` is unread body.
    buf: Vec<u8>,
    pos: usize,
    pub meta: Meta,
    pub first: u64,
    pub end: u64,
    /// Body bytes not yet taken.
    remaining: u64,
    _permit: OwnedSemaphorePermit,
}

/// Map a body read error: EOF and resets are truncation, which the SDK
/// classifies as unavailable; timeouts are too.
fn body_io(_: io::Error) -> Failure {
    Failure::Unavailable
}

impl Body {
    pub fn len(&self) -> u64 {
        self.end - self.first
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.first
    }

    /// A body over `stream` for `[first, end)` whose response head was
    /// already consumed, with `buffered` body bytes read past it.
    #[cfg(test)]
    pub fn for_test(stream: UnixStream, first: u64, end: u64, buffered: Vec<u8>) -> Self {
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        Self {
            stream,
            buf: buffered,
            pos: 0,
            meta: Meta::default(),
            first,
            end,
            remaining: end - first,
            _permit: permit,
        }
    }

    /// Give the head buffer back to the connection's scratch space.
    pub fn recycle(self, scratch: &mut Scratch) {
        let mut buf = self.buf;
        buf.clear();
        scratch.response = buf;
    }

    /// Body bytes not yet taken.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Unread body bytes already buffered in userspace.
    pub fn buffered(&self) -> usize {
        let buffered = self.buf.len() - self.pos;
        usize::try_from(self.remaining).map_or(buffered, |r| buffered.min(r))
    }

    /// Copy up to `out.len()` body bytes, from the buffer first, then with a
    /// single socket read. Returns the number of bytes copied.
    pub async fn read_some(&mut self, out: &mut [u8]) -> Result<usize, Failure> {
        let out = match usize::try_from(self.remaining) {
            Ok(remaining) if remaining < out.len() => &mut out[..remaining],
            _ => out,
        };
        if out.is_empty() {
            return Ok(0);
        }
        let buffered = self.buffered();
        let n = if buffered > 0 {
            let n = buffered.min(out.len());
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            n
        } else {
            match tokio::time::timeout(BODY_TIMEOUT, self.stream.read(out)).await {
                Ok(Ok(0)) => return Err(Failure::Unavailable),
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(body_io(e)),
                Err(_) => return Err(Failure::Unavailable),
            }
        };
        self.remaining -= n as u64;
        Ok(n)
    }

    /// Take up to `max` buffered body bytes without copying.
    pub fn take_buffered(&mut self, max: usize) -> &[u8] {
        let n = self.buffered().min(max);
        let start = self.pos;
        self.pos += n;
        self.remaining -= n as u64;
        &self.buf[start..start + n]
    }

    pub async fn read_exact(&mut self, mut out: &mut [u8]) -> Result<(), Failure> {
        while !out.is_empty() {
            let n = self.read_some(out).await?;
            out = &mut out[n..];
        }
        Ok(())
    }

    /// Record `n` body bytes moved straight from the socket, as by splice.
    pub fn consumed(&mut self, n: u64) {
        self.remaining -= n;
    }
}

impl Drop for Client {
    /// Release the budget held by connections still in this pool.
    fn drop(&mut self) {
        let n = self.idle.get_mut().unwrap_or_else(|e| e.into_inner()).len();
        self.idle_total.fetch_sub(n, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> UnixStream {
        UnixStream::pair().unwrap().0
    }

    fn far() -> Instant {
        Instant::now() + MAX_CONN_AGE
    }

    #[tokio::test]
    async fn idle_budget_is_process_wide() {
        let a = Client::new(PathBuf::from("/nonexistent"), 64);
        let workers: Vec<Client> = (0..7).map(|_| a.sibling()).collect();
        for w in std::iter::once(&a).chain(&workers) {
            for _ in 0..3 {
                w.recycle(conn(), far());
            }
        }
        let held: usize = a.idle_len() + workers.iter().map(Client::idle_len).sum::<usize>();
        assert_eq!(held, STAT_IDLE);
        assert_eq!(a.idle_total.load(Ordering::Relaxed), STAT_IDLE);

        // Taking a connection frees budget for another worker.
        let last = workers.iter().rev().find(|w| w.idle_len() > 0).unwrap();
        let other = workers.iter().find(|w| w.idle_len() == 0).unwrap();
        assert!(last.pooled().is_some());
        other.recycle(conn(), far());
        assert_eq!(other.idle_len(), 1);
        other.recycle(conn(), far());
        assert_eq!(other.idle_len(), 1);

        // Dropping a pool releases its budget.
        drop(workers);
        assert_eq!(a.idle_total.load(Ordering::Relaxed), a.idle_len());
    }

    #[tokio::test]
    async fn idle_budget_respects_max_connections() {
        let a = Client::new(PathBuf::from("/nonexistent"), 1);
        let b = a.sibling();
        a.recycle(conn(), far());
        b.recycle(conn(), far());
        assert_eq!(a.idle_len() + b.idle_len(), 1);
    }

    #[tokio::test]
    async fn expired_idle_releases_budget() {
        let a = Client::new(PathBuf::from("/nonexistent"), 64);
        let b = a.sibling();
        for _ in 0..STAT_IDLE {
            a.recycle(conn(), Instant::now());
        }
        assert_eq!(a.idle_total.load(Ordering::Relaxed), STAT_IDLE);
        assert!(a.pooled().is_none());
        assert_eq!(a.idle_total.load(Ordering::Relaxed), 0);
        b.recycle(conn(), far());
        assert_eq!(b.idle_len(), 1);
    }

    async fn serve_one(listener: tokio::net::UnixListener, responses: Vec<&'static [u8]>) {
        use tokio::io::AsyncReadExt;
        let (mut s, _) = listener.accept().await.unwrap();
        for r in responses {
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                let mut b = [0u8; 1];
                if s.read(&mut b).await.unwrap() == 0 {
                    return;
                }
                buf.push(b[0]);
            }
            s.write_all(r).await.unwrap();
        }
        // Keep the connection open until the client hangs up.
        let mut b = [0u8; 1];
        let _ = s.read(&mut b).await;
    }

    fn sock(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[tokio::test]
    async fn stat_error_reuses_connection() {
        let path = sock("se");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let not_found: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let server = tokio::spawn(serve_one(listener, vec![not_found, not_found]));
        let client = Client::new(path.clone(), 64);
        let mut scratch = Scratch::default();
        assert_eq!(
            client.stat(&id(), &mut scratch).await,
            Err(Failure::NotFound)
        );
        assert_eq!(client.idle_len(), 1);
        // The listener accepts once, so the second stat must reuse it.
        assert_eq!(
            client.stat(&id(), &mut scratch).await,
            Err(Failure::NotFound)
        );
        assert_eq!(client.idle_len(), 1);
        drop(client);
        server.await.unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn stat_bad_error_not_pooled() {
        for (name, resp) in [
            (
                "sb1",
                &b"HTTP/1.1 404 Not Found\r\nContent-Length: 1\r\n\r\nx"[..],
            ),
            (
                "sb2",
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
            (
                "sb3",
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
            ),
        ] {
            let path = sock(name);
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let server = tokio::spawn(serve_one(listener, vec![resp]));
            let client = Client::new(path.clone(), 64);
            let mut scratch = Scratch::default();
            assert!(client.stat(&id(), &mut scratch).await.is_err(), "{name}");
            assert_eq!(client.idle_len(), 0, "{name}");
            drop(client);
            server.await.unwrap();
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn decimals() {
        assert_eq!(decimal(b"0"), Some(0));
        assert_eq!(decimal(b"9223372036854775807"), Some(i64::MAX as u64));
        for bad in [&b""[..], b"01", b"+1", b"9223372036854775808", b"1 "] {
            assert_eq!(decimal(bad), None, "{bad:?}");
        }
    }

    fn head(raw: &str) -> Result<Meta, Failure> {
        parse_head(raw.as_bytes(), |head| head.stat())?
    }

    #[test]
    fn stat_heads() {
        let ok = head("HTTP/1.1 200 OK\r\nETag: \"v\"\r\nRacer-Expires-At: 1\r\nRacer-Content-Type: text/plain\r\nContent-Length: 10\r\n\r\n").unwrap();
        assert_eq!(ok.size, 10);
        assert_eq!(ok.etag, b"\"v\"");
        assert_eq!(ok.content_type.as_deref(), Some(&b"text/plain"[..]));
        for (status, want) in [
            (400, Failure::BadRequest),
            (401, Failure::Forbidden),
            (403, Failure::Forbidden),
            (404, Failure::NotFound),
            (412, Failure::PreconditionFailed),
            (431, Failure::BadRequest),
            (500, Failure::BadGateway),
            (502, Failure::BadGateway),
            (503, Failure::Unavailable),
            (418, Failure::BadGateway),
        ] {
            let got = head(&format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n"));
            assert_eq!(got, Err(want), "{status}");
        }
        assert_eq!(
            head("HTTP/1.1 405 X\r\nContent-Length: 0\r\nAllow: GET, HEAD, POST\r\n\r\n"),
            Err(Failure::BadRequest)
        );
        for bad in [
            "HTTP/1.1 405 X\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 404 X\r\nContent-Length: 1\r\n\r\n",
            "HTTP/1.1 404 X\r\nContent-Length: 0\r\nETag: \"v\"\r\n\r\n",
            "HTTP/1.1 416 X\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nETag: v\r\nRacer-Expires-At: 1\r\nContent-Length: 10\r\n\r\n",
            "HTTP/1.1 200 OK\r\nETag: \"v\"\r\nContent-Length: 10\r\n\r\n",
            "HTTP/1.1 200 OK\r\nETag: \"v\"\r\nETag: \"v\"\r\nRacer-Expires-At: 1\r\nContent-Length: 10\r\n\r\n",
            "HTTP/1.1 200 OK\r\nETag: \"v\"\r\nRacer-Expires-At: 1\r\nContent-Length: 10\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.0 200 OK\r\nETag: \"v\"\r\nRacer-Expires-At: 1\r\nContent-Length: 10\r\n\r\n",
            "HTTP/1.1 206 OK\r\nETag: \"v\"\r\nRacer-Expires-At: 1\r\nContent-Length: 10\r\n\r\n",
        ] {
            assert_eq!(head(bad), Err(Failure::BadGateway), "{bad}");
        }
    }

    fn get(raw: &str, pin: Option<&[u8]>, ranged: bool) -> Result<(Meta, u64, u64), Failure> {
        parse_head(raw.as_bytes(), |head| head.get(pin, ranged))?
    }

    #[test]
    fn get_heads() {
        let ok = "HTTP/1.1 206 Partial Content\r\nETag: \"v\"\r\nRacer-Expires-At: 1\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 2-4/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
        let (meta, first, end) = get(ok, None, true).unwrap();
        assert_eq!((meta.size, first, end), (10, 2, 5));
        assert_eq!(get(ok, Some(b"\"w\""), true), Err(Failure::BadGateway));
        // A 206 answers only a ranged request, a 200 only a full one.
        assert_eq!(get(ok, None, false), Err(Failure::BadGateway));
        let full = "HTTP/1.1 200 OK\r\nETag: \"v\"\r\nRacer-Expires-At: 1\r\nContent-Type: application/octet-stream\r\nContent-Length: 10\r\nConnection: close\r\n\r\n";
        let (meta, first, end) = get(full, None, false).unwrap();
        assert_eq!((meta.size, first, end), (10, 0, 10));
        assert_eq!(get(full, None, true), Err(Failure::BadGateway));
        assert_eq!(
            get(
                &full.replace("Connection", "Content-Range: bytes 0-9/10\r\nConnection"),
                None,
                false
            ),
            Err(Failure::BadGateway)
        );
        assert_eq!(
            get(
                "HTTP/1.1 416 X\r\nContent-Length: 0\r\nContent-Range: bytes */7\r\nConnection: close\r\n\r\n",
                None,
                true
            ),
            Err(Failure::RangeNotSatisfiable(Some(7)))
        );
        assert_eq!(
            get("HTTP/1.1 416 X\r\nContent-Length: 0\r\n\r\n", None, true),
            Err(Failure::BadGateway)
        );
        assert_eq!(
            get("HTTP/1.1 412 X\r\nContent-Length: 0\r\n\r\n", None, true),
            Err(Failure::PreconditionFailed)
        );
        for (from, to) in [
            ("Content-Length: 3", "Content-Length: 4"),
            ("bytes 2-4/10", "bytes 2-4/4"),
            ("bytes 2-4/10", "bytes 4-2/10"),
            ("bytes 2-4/10", "bytes 02-4/10"),
            ("bytes 2-4/10", "bytes */10"),
            ("Content-Range: bytes 2-4/10\r\n", ""),
            ("application/octet-stream", "text/plain"),
            ("ETag: \"v\"", "ETag: v"),
            ("Racer-Expires-At: 1\r\n", ""),
            ("Connection: close\r\n", ""),
            (
                "Connection: close",
                "Connection: close\r\nRacer-Delivery: host",
            ),
            (
                "Connection: close",
                "Connection: close\r\nContent-Encoding: gzip",
            ),
        ] {
            assert_eq!(
                get(&ok.replace(from, to), None, true),
                Err(Failure::BadGateway),
                "{to}"
            );
        }
        let (meta, ..) = get(
            &ok.replace("Connection", "Racer-Content-Type: text/plain\r\nConnection"),
            Some(b"\"v\""),
            true,
        )
        .unwrap();
        assert_eq!(meta.content_type.as_deref(), Some(&b"text/plain"[..]));
        assert_eq!(
            get("HTTP/1.1 404 X\r\nContent-Length: 0\r\n\r\n", None, false),
            Err(Failure::NotFound)
        );
        assert_eq!(
            get("HTTP/1.1 404 X\r\nContent-Length: 3\r\n\r\n", None, false),
            Err(Failure::BadGateway)
        );
    }

    fn id() -> Identity {
        crate::object::identity(b"bucket", b"key", b"").unwrap()
    }

    #[test]
    fn stat_requests() {
        let id = id();
        let mut out = b"stale".to_vec();
        stat_request(&id, &mut out);
        let want = format!(
            "HEAD /v1/objects/{} HTTP/1.1\r\nHost: racer\r\nRacer-Metadata: {}\r\n\r\n",
            id.key_str(),
            std::str::from_utf8(&id.metadata).unwrap()
        );
        assert_eq!(String::from_utf8(out).unwrap(), want);
    }

    #[test]
    fn get_requests() {
        let id = id();
        let request = |pin: Option<&[u8]>, range| {
            let mut out = b"stale".to_vec();
            let ranged = get_request(&id, pin, range, &mut out);
            (String::from_utf8(out).unwrap(), ranged)
        };
        let prefix = format!(
            "GET /v1/objects/{} HTTP/1.1\r\nHost: racer\r\n",
            id.key_str()
        );
        let metadata = format!(
            "Racer-Metadata: {}\r\n\r\n",
            std::str::from_utf8(&id.metadata).unwrap()
        );
        assert_eq!(
            request(None, RangeSpec::Full),
            (format!("{prefix}{metadata}"), false)
        );
        assert_eq!(
            request(None, RangeSpec::Suffix(3)),
            (format!("{prefix}Range: bytes=-3\r\n{metadata}"), true)
        );
        assert_eq!(
            request(Some(b"\"v\""), RangeSpec::Closed(2, 5)),
            (
                format!("{prefix}Range: bytes=2-5\r\nIf-Match: \"v\"\r\n{metadata}"),
                true
            )
        );
        assert_eq!(
            request(Some(b"\"v\""), RangeSpec::Full),
            (format!("{prefix}If-Match: \"v\"\r\n{metadata}"), false)
        );
    }

    #[tokio::test]
    async fn body_reads_exactly_its_length() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(b"defghij").await.unwrap();
        drop(theirs);
        let mut body = Body::for_test(ours, 0, 6, b"abc".to_vec());
        assert_eq!(body.take_buffered(2), b"ab");
        let mut out = [0; 16];
        assert_eq!(body.read_some(&mut out).await, Ok(1));
        assert_eq!(&out[..1], b"c");
        body.read_exact(&mut out[..3]).await.unwrap();
        assert_eq!(&out[..3], b"def");
        // Bytes past the length are never returned.
        assert_eq!(body.remaining(), 0);
        assert_eq!(body.read_some(&mut out).await, Ok(0));
        // A body cut short fails.
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(b"xy").await.unwrap();
        drop(theirs);
        let mut body = Body::for_test(ours, 0, 3, Vec::new());
        assert_eq!(
            body.read_exact(&mut out[..3]).await,
            Err(Failure::Unavailable)
        );
    }

    async fn read(chunks: &[&[u8]], close: bool) -> (Result<usize, HeadError>, Vec<u8>) {
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let chunks: Vec<Vec<u8>> = chunks.iter().map(|c| c.to_vec()).collect();
        let writer = tokio::spawn(async move {
            for c in chunks {
                theirs.write_all(&c).await.unwrap();
                tokio::task::yield_now().await;
            }
            if !close {
                std::future::pending::<()>().await;
            }
        });
        let mut buf = b"stale".to_vec();
        let result = read_head(&mut ours, &mut buf).await;
        writer.abort();
        (result, buf)
    }

    #[tokio::test]
    async fn response_heads() {
        // Split across reads, including inside the terminator; body bytes
        // that arrive with the head stay buffered.
        let (r, buf) = read(&[b"HTTP/1.1 200 OK\r\nA: b\r", b"\n\r", b"\nbody"], false).await;
        let len = r.ok().unwrap();
        assert_eq!(&buf[..len], b"HTTP/1.1 200 OK\r\nA: b\r\n\r\n");
        assert_eq!(&buf[len..], b"body");
        // EOF before anything arrived, and after a partial head.
        let (r, _) = read(&[], true).await;
        assert!(matches!(
            r,
            Err(HeadError::Io(io::ErrorKind::UnexpectedEof, false))
        ));
        let (r, _) = read(&[b"HTTP/1.1 200"], true).await;
        assert!(matches!(
            r,
            Err(HeadError::Io(io::ErrorKind::UnexpectedEof, true))
        ));
        // Oversized heads, with and without a terminator.
        let filler = format!("X: {}\r\n", "a".repeat(MAX_HEAD));
        let (r, _) = read(&[b"HTTP/1.1 200 OK\r\n", filler.as_bytes(), b"\r\n"], true).await;
        assert!(matches!(r, Err(HeadError::Protocol)));
        let (r, _) = read(&[b"HTTP/1.1 200 OK\r\n", filler.as_bytes()], false).await;
        assert!(matches!(r, Err(HeadError::Protocol)));
    }
}
