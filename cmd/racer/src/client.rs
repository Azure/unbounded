//! Validate subscriptions and HEAD metadata while preserving opaque fields.
//!
//! Wire values follow pkg/racersdk: canonical lowercase keys, quoted strong pins,
//! signed-63-bit decimal ranges, and byte-preserving opaque context.
use crate::error::Error;
use crate::error::Operation;
use crate::error::Result;
use crate::http::ConnectionLease;
use crate::http::Delivery;
use crate::http::HttpIo;
use crate::model::ByteRange;
#[cfg(test)]
use crate::model::CacheKey;
#[cfg(test)]
use crate::model::MAX_FIELD_BYTES;
use crate::model::ObjectId;
use crate::model::ObjectMetadata;
use crate::model::PageSlice;
use crate::model::ResolvedRange;
use crate::read::ReadPayload;
use crate::read::ReadResponse;
use crate::read::range_stream::DirectItem;
use crate::read::range_stream::RangeStream;
use crate::runtime::RequestScope;
use crate::security::Authorization;
use crate::security::OpaqueMetadata;
use crate::security::OriginContext;
use crate::telemetry::Observer;
use http1::Header;
use http1::MessageHead;
#[cfg(test)]
use http1::StartLine;
use racer_wire::control::CacheId;
use std::collections::VecDeque;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

pub mod direct;
pub mod listener;
pub mod origin_directory;
mod prefetch;

/// One in-flight hangup watch for a client connection. The caller owns the
/// child scope and decides how a completed poll affects its request.
pub(super) struct DisconnectWatch<'a> {
    watcher: Option<Operation<'a, u32>>,
}

impl<'a> DisconnectWatch<'a> {
    pub(super) fn new(
        io: &'a HttpIo,
        connection: &ConnectionLease,
        scope: &'a RequestScope,
    ) -> Self {
        Self {
            watcher: Some(io.disconnected(connection, scope)),
        }
    }

    /// Poll the watch. A completed result is returned once.
    pub(super) fn poll(&mut self, cx: &mut Context<'_>) -> Option<Result<u32>> {
        let watcher = self.watcher.as_mut()?;
        match watcher.as_mut().poll(cx) {
            Poll::Ready(result) => {
                self.watcher = None;
                Some(result)
            }
            Poll::Pending => None,
        }
    }

    /// Fence the underlying reactor operation before reusing the connection.
    pub(super) async fn finish(mut self) {
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.await;
        }
    }
}

pub use direct::DIRECT_WINDOW_PAGES;
use direct::DetachedDelivery;
use direct::DirectPage;
use direct::DirectSink;
use direct::GpuService;

/// A sealed page whose detached delivery is running.
struct InFlightPage {
    write: DetachedDelivery,
    /// Set once `write` resolves.
    result: Option<Result<()>>,
    report: crate::read::sealed::SealedReport,
    slice: PageSlice,
    /// Object offset of the slice.
    offset: u64,
}

use racer_wire::object::client::MAX_HEAD_BYTES;
pub use racer_wire::object::client::ReadKind;
use racer_wire::object::client::frame;

/// A validated client operation and its byte-preserving origin context.
pub struct ClientRequest {
    pub kind: ReadKind,

    pub origin: OriginContext,
}

/// Apply the shared wire parser before attaching the socket's authorized cache.
#[derive(Clone)]
pub struct RequestParser {
    wire: racer_wire::object::client::RequestParser,
}

impl RequestParser {
    /// Set the raw HTTP head cap used by both framing and semantic validation.
    pub fn new(header_limit: usize) -> Self {
        Self {
            wire: racer_wire::object::client::RequestParser::new(header_limit),
        }
    }

    /// Apply this cap to raw HTTP framing before calling the semantic parser.
    pub(crate) fn header_limit(&self) -> usize {
        self.wire.header_limit()
    }

    /// Codec must validate the raw head and its byte limit before calling this.
    /// In particular, context fields must have exactly one separator space and
    /// must not have their value trimmed by the codec. Decoded fields cannot
    /// reconstruct wire length: unknown fields need not have a separator SP.
    pub fn parse(&self, cache: &CacheId, head: MessageHead) -> Result<ClientRequest> {
        let request = self.wire.parse(&head)?;
        Ok(ClientRequest {
            kind: request.kind,
            origin: OriginContext {
                object: ObjectId {
                    cache: cache.clone(),
                    key: request.key,
                },
                metadata: request
                    .metadata
                    .map(OpaqueMetadata::from_header)
                    .transpose()?,
                authorization: request
                    .authorization
                    .map(Authorization::from_header)
                    .transpose()?,
            },
        })
    }
}

/// Validate a completed read before committing success headers. Keep this boundary
/// independent of acquisition so canceled or inconsistent successes fail closed.
#[allow(clippy::too_many_arguments)]
async fn handle_read_result(
    connection: ConnectionLease,
    kind: &ReadKind,
    object: &ObjectId,
    read_result: Result<ReadResponse>,
    responses: &Responses,
    admission: &crate::admission::Quotas,
    scope: &RequestScope,
    observation: &mut crate::telemetry::RequestMetrics,
    timeout: Duration,
    sink: Option<Box<dyn DirectSink>>,
) -> Result<Option<ConnectionLease>> {
    let response = match read_result {
        Ok(response) => response,
        Err(error) => {
            admission.policy().observer().record(
                crate::telemetry::Failure::new(crate::telemetry::Stage::ClientRead, error)
                    .request(scope),
            );
            let error = if error == Error::NotFound && kind.pin().is_some() {
                Error::VersionUnavailable
            } else {
                error
            };
            observation.fail(error);
            responses.send_error(connection, error, scope).await?;
            return Ok(None);
        }
    };
    if let Err(error) = scope.check() {
        observation.fail(error);
        responses.send_error(connection, error, scope).await?;
        return Ok(None);
    }
    if &response.metadata.version.object != object {
        responses
            .send_error(connection, Error::BadGateway, scope)
            .await?;
        return Ok(None);
    }
    if let Err(error) = responses.validate(kind, &response) {
        observation.fail(error);
        responses.send_error(connection, error, scope).await?;
        return Ok(None);
    }
    let watch_scope = scope.child(scope.request, scope.deadline.0)?;
    let socket = connection.socket();
    // Keep four slots for duplex sends, receives, and listener progress. Tiny
    // rings retain the synchronous fallback rather than losing delivery capacity.
    let watch_room = admission
        .policy()
        .limits()
        .queue_entries
        .get()
        .saturating_sub(responses.io.reactor().in_flight())
        > 4;
    let mut watch =
        watch_room.then(|| DisconnectWatch::new(&responses.io, &connection, &watch_scope));
    let mut poll_disconnect = !watch_room;
    let mut send = if let Some(sink) = sink {
        responses.send_direct(
            connection,
            response,
            kind,
            sink,
            scope,
            observation,
            timeout,
        )
    } else if kind.direct().is_some() {
        Box::pin(async { Err(Error::Internal) })
    } else if let ReadKind::Get { range, .. } = kind {
        responses.send_get(
            connection,
            response,
            range.is_some(),
            scope,
            observation,
            timeout,
        )
    } else {
        responses.send_observed(connection, response, scope, observation)
    };
    let result = std::future::poll_fn(|cx| {
        // Give delivery first use of queue capacity. A synchronous response
        // needs no watch, and its I/O must not be rejected by auxiliary polling.
        if let Poll::Ready(result) = send.as_mut().poll(cx) {
            return Poll::Ready(result);
        }
        if let Some(result) = watch.as_mut().and_then(|watch| watch.poll(cx)) {
            match result {
                Ok(events)
                    if events & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) as u32 == 0 =>
                {
                    // Linux can add RDHUP even to a HUP-only PollAdd. Do not
                    // cancel a reader or rearm a permanently ready half-close.
                    poll_disconnect = true;
                }
                // The watch is auxiliary. It must neither consume delivery's
                // queue headroom nor impose the acquisition deadline on a body
                // that has its own write-stall deadline.
                Err(Error::Overloaded | Error::DeadlineExceeded) => poll_disconnect = true,
                _ => {
                    let _ = scope.cancel();
                }
            }
        }
        if poll_disconnect && socket.peer_disconnected() {
            let _ = scope.cancel();
        }
        Poll::Pending
    })
    .await;
    drop(send);
    // Fence the watch before returning a reusable connection or releasing its slot.
    let _ = watch_scope.cancel();
    if let Some(watch) = watch {
        watch.finish().await;
    }
    match result {
        Ok(connection) => Ok(Some(connection)),
        Err(error) => {
            // A nested NextSlice record may precede this generic send outcome.
            admission.policy().observer().record(
                crate::telemetry::Failure::new(crate::telemetry::Stage::ClientWrite, error)
                    .request(scope),
            );
            observation.fail(error);
            Err(error)
        }
    }
}

/// Validate admitted reads and deliver HEAD or duplex subscription responses.
pub struct Responses {
    observer: Observer,

    io: Rc<HttpIo>,

    delivery: Rc<Delivery>,

    /// The `gpu-read` backend once known. Filled from `lazy_gpu` when the
    /// first `gpu-read` on this worker starts (or finds) the GPU helper.
    gpu: std::cell::RefCell<Option<Rc<dyn GpuService>>>,

    /// The process GPU slot while it waits for its first `gpu-read`.
    lazy_gpu: Option<Arc<crate::gpu_slot::GpuSlot>>,

    /// The worker's crypto client. With it, a `host-read` into a memfd
    /// sealed against shrinking decrypts pages straight into the memfd.
    host_crypto: Option<Rc<crate::security::CryptoClient>>,
}

/// Write one complete direct-read frame while retaining the connection lease.
async fn send_frame(
    io: &HttpIo,
    connection: ConnectionLease,
    bytes: [u8; 21],
    scope: &RequestScope,
) -> Result<ConnectionLease> {
    Ok(io.write_body_bytes(connection, &bytes, scope).await?.lease)
}

impl Responses {
    /// Send a validated `GET` body with throwaway metrics.
    pub fn send_get_unobserved<'a>(
        &'a self,
        connection: ConnectionLease,
        response: ReadResponse,
        partial: bool,
        scope: &'a RequestScope,
        timeout: Duration,
    ) -> Operation<'a, ConnectionLease> {
        Box::pin(async move {
            let metrics = crate::telemetry::Metrics::default();
            let mut observation = metrics.request()?;
            self.send_get(
                connection,
                response,
                partial,
                scope,
                &mut observation,
                timeout,
            )
            .await
        })
    }

    /// Deliver a `GET` body with request metrics and progress-based deadlines.
    /// Each page is released once the socket accepted all of its bytes, so the
    /// stream's read-ahead window bounds the plaintext held for this request.
    /// Every slice is verified plaintext; a failure after the head closes the
    /// connection short of `Content-Length`.
    pub(crate) fn send_get<'a>(
        &'a self,
        mut connection: ConnectionLease,
        mut response: ReadResponse,
        partial: bool,
        scope: &'a RequestScope,
        observation: &'a mut crate::telemetry::RequestMetrics,
        timeout: Duration,
    ) -> Operation<'a, ConnectionLease> {
        Box::pin(async move {
            let head = racer_wire::object::client::get_head(
                &response.metadata,
                response.payload.range(),
                partial,
            )?;
            let expected = response.payload.range().map_or(0, |r| r.len());
            let mut first = if let ReadPayload::Stream(stream) = &mut response.payload {
                match stream.next_slice().await {
                    Ok(Some(reader)) => Some(reader),
                    result => {
                        let error = result.err().unwrap_or(Error::BadGateway);
                        self.observer.record(
                            crate::telemetry::Failure::new(
                                crate::telemetry::Stage::FirstSlice,
                                error,
                            )
                            .request(scope)
                            .detail(
                                crate::telemetry::Detail::ClientDelivery {
                                    boundary: crate::telemetry::ClientBoundary::Stream,
                                    sent: 0,
                                    expected,
                                },
                            ),
                        );
                        observation.fail(error);
                        return self.send_error(connection, error, scope).await;
                    }
                }
            } else {
                None
            };
            connection.poison();
            connection = self.io.send_head(connection, head, scope).await?.connection;
            let mut sent = 0;
            if let ReadPayload::Stream(stream) = &mut response.payload {
                let range = stream.range();
                stream.enable_progress(timeout);
                while sent < expected {
                    let mut progress_scope = scope.clone();
                    progress_scope.deadline.0 = progress_scope.clock().now() + timeout;
                    let reader = if let Some(reader) = first.take() {
                        reader
                    } else {
                        let boundary =
                            std::cell::Cell::new(crate::telemetry::ClientBoundary::Stream);
                        std::future::poll_fn(|cx| {
                            if let Err(error) = progress_scope.check() {
                                boundary.set(crate::telemetry::ClientBoundary::Scope);
                                return Poll::Ready(Err(error));
                            }
                            stream.next_slice().as_mut().poll(cx)
                        })
                        .await
                        .inspect_err(|&error| {
                            self.observer.record(
                                crate::telemetry::Failure::new(
                                    crate::telemetry::Stage::NextSlice,
                                    error,
                                )
                                .request(scope)
                                .detail(
                                    crate::telemetry::Detail::ClientDelivery {
                                        boundary: boundary.get(),
                                        sent,
                                        expected,
                                    },
                                ),
                            );
                        })?
                        .ok_or(Error::BadGateway)?
                    };
                    let slice = reader.slice();
                    if range.slice_at(slice.page)? != Some(slice)
                        || reader.bytes_sent() != 0
                        || slice.length == 0
                        || u64::from(slice.length) > expected - sent
                    {
                        return Err(Error::BadGateway);
                    }
                    // Acquisition continues while the payload is blocked on
                    // this socket.
                    let mut write =
                        self.delivery
                            .finish_progressing(reader, connection, &progress_scope);
                    connection = std::future::poll_fn(|cx| {
                        if let Poll::Ready(result) = write.as_mut().poll(cx) {
                            return Poll::Ready(result);
                        }
                        stream.poll_prefetch(cx);
                        Poll::Pending
                    })
                    .await?;
                    stream.release_page(slice.page, slice.length)?;
                    sent += u64::from(slice.length);
                }
            }
            observation.success();
            Ok(connection)
        })
    }

    /// Deliver a direct read: write each page through `sink`, then send its
    /// payload-less page frame. The sink is finished before the kind 2 frame,
    /// and on a best-effort basis when delivery fails.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_direct<'a>(
        &'a self,
        connection: ConnectionLease,
        response: ReadResponse,
        kind: &'a ReadKind,
        mut sink: Box<dyn DirectSink>,
        scope: &'a RequestScope,
        observation: &'a mut crate::telemetry::RequestMetrics,
        timeout: Duration,
    ) -> Operation<'a, ConnectionLease> {
        Box::pin(async move {
            let result = self
                .send_direct_inner(
                    connection,
                    response,
                    kind,
                    sink.as_mut(),
                    scope,
                    observation,
                    timeout,
                )
                .await;
            if result.is_err() {
                // Give device work a short, independent bound to settle.
                if let Ok(final_scope) =
                    scope.child(scope.request, scope.clock().now() + Duration::from_secs(1))
                {
                    let _ = sink.finish(&final_scope).await;
                }
            }
            result
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_direct_inner(
        &self,
        mut connection: ConnectionLease,
        mut response: ReadResponse,
        kind: &ReadKind,
        sink: &mut dyn DirectSink,
        scope: &RequestScope,
        observation: &mut crate::telemetry::RequestMetrics,
        timeout: Duration,
    ) -> Result<ConnectionLease> {
        use crate::telemetry::Event;
        let started = scope.clock().now();
        let elapsed = |since: std::time::Instant| {
            u64::try_from(
                scope
                    .clock()
                    .now()
                    .saturating_duration_since(since)
                    .as_nanos(),
            )
            .unwrap_or(u64::MAX)
        };
        let delivery = kind.direct().ok_or(Error::Internal)?;
        let (first_page_ns, first_page_count, request_ns, request_count) = match delivery {
            racer_wire::object::client::DirectDelivery::Host => (
                Event::HostReadFirstPageNs,
                Event::HostReadFirstPageCount,
                Event::HostReadRequestNs,
                Event::HostReadRequestCount,
            ),
            racer_wire::object::client::DirectDelivery::Gpu => (
                Event::GpuReadFirstPageNs,
                Event::GpuReadFirstPageCount,
                Event::GpuReadRequestNs,
                Event::GpuReadRequestCount,
            ),
        };
        let destination = kind.destination().ok_or(Error::Internal)?;
        let head = racer_wire::object::client::direct_head(
            &response.metadata,
            response.payload.range(),
            delivery,
        )?;
        let expected = response.payload.range().map_or(0, |r| r.len());
        if expected > destination.length {
            return Err(Error::InvalidRequest);
        }
        let mut first = if let ReadPayload::Stream(stream) = &mut response.payload {
            // A host sink that decrypts into a mapped file asks for sealed
            // pages, so the CPU decrypts only pages it holds as plaintext
            // anyway.
            if let Some(target) = sink.sealed_target() {
                stream.set_sealed(target)?;
            }
            match stream.next_direct().await {
                Ok(Some(item)) => Some(item),
                result => {
                    let error = result.err().unwrap_or(Error::BadGateway);
                    self.observer.record(
                        crate::telemetry::Failure::new(crate::telemetry::Stage::FirstSlice, error)
                            .request(scope),
                    );
                    observation.fail(error);
                    return self.send_error(connection, error, scope).await;
                }
            }
        } else {
            None
        };
        if first.is_some() {
            observation.add(first_page_ns, elapsed(started));
            observation.add(first_page_count, 1);
        }
        connection.poison();
        connection = self.io.send_head(connection, head, scope).await?.connection;
        let mut sent = 0;
        let mut pages = 0;
        if let ReadPayload::Stream(stream) = &mut response.payload {
            let range = stream.range();
            stream.enable_progress(timeout);
            // Sealed pages the sink can decrypt without borrowing it run
            // concurrently, up to the direct window; frames still go out in
            // page order as the oldest page finishes.
            let depth = DIRECT_WINDOW_PAGES.max(1);
            let mut inflight: VecDeque<InFlightPage> = VecDeque::new();
            // A page that must go through the serial `deliver` once every
            // earlier page is done.
            let mut held: Option<(DirectItem, PageSlice, u64, u64)> = None;
            let mut fetched = 0;
            let mut ready = first.take();
            loop {
                if sent >= expected && inflight.is_empty() && held.is_none() && ready.is_none() {
                    break;
                }
                let mut progress_scope = scope.clone();
                progress_scope.deadline.0 = progress_scope.clock().now() + timeout;
                if held.is_some() && inflight.is_empty() {
                    let (item, slice, offset, target) = held.take().ok_or(Error::Internal)?;
                    self.deliver_serial(sink, stream, item, slice, target, &progress_scope)
                        .await?;
                    stream.release_page(slice.page, slice.length)?;
                    connection = send_frame(
                        &self.io,
                        connection,
                        frame(1, slice.page.0, offset, slice.length),
                        &progress_scope,
                    )
                    .await?;
                    sent += u64::from(slice.length);
                    pages += 1;
                    continue;
                }
                let item = match ready.take() {
                    Some(item) => Some(item),
                    None => {
                        let fetch = held.is_none() && fetched < expected && inflight.len() < depth;
                        let step = std::future::poll_fn(|cx| {
                            progress_scope.check()?;
                            // Start the next page first, so its decrypt can
                            // overlap the ones already running.
                            if fetch {
                                if let Poll::Ready(result) = stream.next_direct().as_mut().poll(cx)
                                {
                                    return Poll::Ready(
                                        result.map(|item| Some(item.ok_or(Error::BadGateway))),
                                    );
                                }
                            } else {
                                // Keep the fetch window moving while writes run.
                                stream.poll_prefetch(cx);
                            }
                            for page in inflight.iter_mut() {
                                if page.result.is_none()
                                    && let Poll::Ready(result) = page.write.as_mut().poll(cx)
                                {
                                    page.result = Some(result);
                                }
                            }
                            if inflight.front().is_some_and(|page| page.result.is_some()) {
                                return Poll::Ready(Ok(None));
                            }
                            Poll::Pending
                        })
                        .await
                        .inspect_err(|&error| {
                            self.observer.record(
                                crate::telemetry::Failure::new(
                                    crate::telemetry::Stage::NextSlice,
                                    error,
                                )
                                .request(scope),
                            );
                        })?;
                        step.transpose()?
                    }
                };
                let Some(item) = item else {
                    // The oldest in-flight page finished.
                    let page = inflight.pop_front().ok_or(Error::Internal)?;
                    let result = page.result.ok_or(Error::Internal)?;
                    let mut report = page.report;
                    report.prefer_retained();
                    match result {
                        Ok(()) => stream.report_sealed(report, true),
                        Err(Error::CorruptRecord) => stream.report_sealed(report, false),
                        Err(_) => {}
                    }
                    result?;
                    let slice = page.slice;
                    stream.release_page(slice.page, slice.length)?;
                    connection = send_frame(
                        &self.io,
                        connection,
                        frame(1, slice.page.0, page.offset, slice.length),
                        &progress_scope,
                    )
                    .await?;
                    sent += u64::from(slice.length);
                    pages += 1;
                    continue;
                };
                let slice = match &item {
                    DirectItem::Plaintext(reader) => reader.slice(),
                    DirectItem::Sealed(_, slice) => *slice,
                };
                if range.slice_at(slice.page)? != Some(slice)
                    || slice.length == 0
                    || u64::from(slice.length) > expected - fetched
                {
                    return Err(Error::BadGateway);
                }
                let offset = slice
                    .page
                    .0
                    .checked_mul(range.page_size().get())
                    .and_then(|n| n.checked_add(u64::from(slice.offset)))
                    .ok_or(Error::BadGateway)?;
                // The parser and validate bound offset + range length.
                let target = destination
                    .offset
                    .checked_add(offset - range.start())
                    .ok_or(Error::BadGateway)?;
                fetched += u64::from(slice.length);
                match item {
                    DirectItem::Sealed(sealed, _) => {
                        let report = sealed.report();
                        let start = u64::from(slice.offset);
                        let span = start..start + u64::from(slice.length);
                        match sink.deliver_sealed_detached(sealed, span, target, &progress_scope) {
                            Ok(mut write) => {
                                // Poll once so the job is queued to a helper now.
                                let waker = std::task::Waker::noop();
                                let result = match write
                                    .as_mut()
                                    .poll(&mut std::task::Context::from_waker(waker))
                                {
                                    Poll::Ready(result) => Some(result),
                                    Poll::Pending => None,
                                };
                                inflight.push_back(InFlightPage {
                                    write,
                                    result,
                                    report,
                                    slice,
                                    offset,
                                });
                                observation
                                    .add(Event::HostReadInflightPages, inflight.len() as u64);
                                observation.add(Event::HostReadInflightPagesCount, 1);
                            }
                            Err(sealed) => {
                                held = Some((
                                    DirectItem::Sealed(sealed, slice),
                                    slice,
                                    offset,
                                    target,
                                ));
                            }
                        }
                    }
                    item @ DirectItem::Plaintext(_) => {
                        held = Some((item, slice, offset, target));
                    }
                }
            }
        }
        let mut final_scope = scope.clone();
        final_scope.deadline.0 = final_scope.clock().now() + timeout;
        sink.finish(&final_scope).await?;
        connection =
            send_frame(&self.io, connection, frame(2, pages, sent, 0), &final_scope).await?;
        observation.success();
        observation.add(request_ns, elapsed(started));
        observation.add(request_count, 1);
        Ok(connection)
    }

    /// Deliver one page through the sink's borrowing `deliver`, keeping the
    /// fetch window moving while it runs.
    async fn deliver_serial(
        &self,
        sink: &mut dyn DirectSink,
        stream: &mut RangeStream,
        item: DirectItem,
        slice: PageSlice,
        target: u64,
        progress_scope: &RequestScope,
    ) -> Result<()> {
        // A plaintext lease must outlive the write that borrows it.
        let reader;
        let (page, report) = match item {
            DirectItem::Plaintext(lease) => {
                reader = Some(lease);
                (DirectPage::Plaintext(reader.as_ref().unwrap()), None)
            }
            DirectItem::Sealed(sealed, _) => {
                reader = None;
                let report = sealed.report();
                let start = u64::from(slice.offset);
                (
                    DirectPage::Sealed {
                        page: sealed,
                        range: start..start + u64::from(slice.length),
                    },
                    Some(report),
                )
            }
        };
        let mut write = sink.deliver(page, target, progress_scope);
        let result = std::future::poll_fn(|cx| {
            if let Poll::Ready(result) = write.as_mut().poll(cx) {
                return Poll::Ready(result);
            }
            stream.poll_prefetch(cx);
            Poll::Pending
        })
        .await;
        drop(write);
        if let Some(mut report) = report {
            // Release a registered RDMA buffer the decrypt already copied
            // out, before the owner persists. The owner drops a copy the
            // decrypt rejected, as it would after a failed CPU decrypt, and
            // may persist one it accepted.
            report.prefer_retained();
            match result {
                Ok(()) => stream.report_sealed(report, true),
                Err(Error::CorruptRecord) => stream.report_sealed(report, false),
                Err(_) => {}
            }
        }
        drop(reader);
        result
    }

    /// Attach delivery resources with a no-op observer until configured.
    pub fn new(io: Rc<HttpIo>, delivery: Rc<Delivery>) -> Self {
        Self {
            io,
            delivery,
            observer: Observer::default(),
            gpu: Default::default(),
            lazy_gpu: None,
            host_crypto: None,
        }
    }

    /// Decrypt `host-read` pages straight into a sealed memfd with `crypto`.
    pub fn with_host_crypto(mut self, crypto: Rc<crate::security::CryptoClient>) -> Self {
        self.host_crypto = Some(crypto);
        self
    }

    /// Serve `gpu-read` with this backend. Without one, `gpu-read` is 501.
    pub fn with_gpu(mut self, gpu: Rc<dyn GpuService>) -> Self {
        self.gpu = std::cell::RefCell::new(Some(gpu));
        self
    }

    /// Serve `gpu-read` with the helper in `slot`, starting it on the first
    /// `gpu-read` (see [`Self::prepare_gpu`]).
    pub fn with_lazy_gpu(mut self, slot: Arc<crate::gpu_slot::GpuSlot>) -> Self {
        self.lazy_gpu = Some(slot);
        self
    }

    /// Before opening a `gpu-read` sink: start the GPU helper if this is the
    /// process's first `gpu-read`, or pick up one another worker started.
    /// Awaits without blocking the worker. Other requests never call this,
    /// so nothing else touches a GPU.
    ///
    /// The wait honors `scope`: an expired or canceled request stops waiting
    /// and releases its connection, while the shared start keeps running for
    /// later requests.
    pub(crate) async fn prepare_gpu(&self, scope: &RequestScope) -> Result<()> {
        if self.gpu.borrow().is_some() {
            return Ok(());
        }
        let Some(slot) = &self.lazy_gpu else {
            return Ok(());
        };
        let cancellation = scope.cancellation.subscribe()?;
        let mut start = std::pin::pin!(slot.get_or_start());
        let started = std::future::poll_fn(|cx| {
            cancellation.register(cx.waker());
            scope.check()?;
            start.as_mut().poll(cx).map(Ok::<_, Error>)
        })
        .await?;
        let Some(helper) = started else {
            return Ok(());
        };
        let mut gpu = self.gpu.borrow_mut();
        if gpu.is_none() {
            *gpu = Some(Rc::new(crate::gpu::GpuClient::new(helper)));
        }
        Ok(())
    }

    /// Whether this worker serves `gpu-read`.
    pub(crate) fn has_gpu(&self) -> bool {
        self.gpu.borrow().is_some()
    }

    /// Check the descriptors that came with a request and open its sink.
    pub(crate) fn open_sink(
        &self,
        kind: &ReadKind,
        received: http1::connection::ReceivedDescriptors,
    ) -> Result<Option<Box<dyn DirectSink>>> {
        let gpu = self.gpu.borrow().clone();
        direct::open_sink(
            kind,
            received,
            &self.delivery,
            gpu.as_ref(),
            self.host_crypto.as_ref(),
        )
    }

    /// Route detailed delivery failures to the worker's observer.
    pub(crate) fn with_observer(mut self, observer: Observer) -> Self {
        self.observer = observer;
        self
    }

    /// Version unavailable -> 412, transient unavailable -> 503, range -> 206.
    /// Define malformed/unsatisfiable/unsupported method mappings in one place.
    #[cfg(test)]
    pub fn error_head(&self, error: Error) -> Result<MessageHead> {
        error_head(error)
    }

    /// Send a final error head with a bounded grace period for an expired request.
    pub fn send_error<'a>(
        &'a self,
        mut connection: ConnectionLease,
        error: Error,
        scope: &'a RequestScope,
    ) -> Operation<'a, ConnectionLease> {
        Box::pin(async move {
            let mut head = error_head(error)?;
            head.headers.push(header("Connection", "close"));
            connection.poison();
            // A failed operation's expired scope cannot write its own 503. Allow
            // only a short, independently bounded final head, then close.
            let final_scope;
            let scope = if scope.check().is_err() {
                final_scope =
                    scope.child(scope.request, scope.clock().now() + Duration::from_secs(1))?;
                &final_scope
            } else {
                scope
            };
            Ok(self.io.send_head(connection, head, scope).await?.connection)
        })
    }

    /// Check the coordinator's immutable result against the original operation
    /// before any headers escape. The request's sensitive context is not retained.
    pub fn validate(&self, kind: &ReadKind, response: &ReadResponse) -> Result<()> {
        if kind
            .pin()
            .is_some_and(|pin| pin != &response.metadata.version.etag)
        {
            return Err(Error::BadGateway);
        }
        match kind {
            ReadKind::Get { range, .. } => {
                let expected = expected_subscription_range(*range, response)?;
                if response.payload.range() != expected {
                    return Err(Error::BadGateway);
                }
                racer_wire::object::client::get_head(
                    &response.metadata,
                    response.payload.range(),
                    range.is_some(),
                )?;
                return Ok(());
            }
            ReadKind::HostRead {
                range, destination, ..
            }
            | ReadKind::GpuRead {
                range, destination, ..
            } => {
                let expected = expected_subscription_range(*range, response)?;
                if response.payload.range() != expected {
                    return Err(Error::BadGateway);
                }
                // Reject before the 200 head: the window must hold the range.
                if expected.map_or(0, |range| range.len()) > destination.length {
                    return Err(Error::InvalidRequest);
                }
                let delivery = kind.direct().ok_or(Error::Internal)?;
                racer_wire::object::client::direct_head(
                    &response.metadata,
                    response.payload.range(),
                    delivery,
                )?;
                return Ok(());
            }
            ReadKind::Head | ReadKind::HeadPinned { .. } => {
                if !matches!(&response.payload, ReadPayload::Empty) {
                    return Err(Error::BadGateway);
                }
            }
        }
        success_head(&response.metadata, None)?;
        Ok(())
    }

    /// Send HEAD metadata. Object bodies use the duplex subscription sender.
    pub fn send<'a>(
        &'a self,
        connection: ConnectionLease,
        response: ReadResponse,
        scope: &'a RequestScope,
    ) -> Operation<'a, ConnectionLease> {
        self.send_inner(connection, response, scope, None)
    }

    /// Deliver HEAD metadata and record successful completion.
    pub(crate) fn send_observed<'a>(
        &'a self,
        connection: ConnectionLease,
        response: ReadResponse,
        scope: &'a RequestScope,
        observation: &'a mut crate::telemetry::RequestMetrics,
    ) -> Operation<'a, ConnectionLease> {
        self.send_inner(connection, response, scope, Some(observation))
    }

    /// Reject streams before committing a metadata-only response.
    fn send_inner<'a>(
        &'a self,
        mut connection: ConnectionLease,
        response: ReadResponse,
        scope: &'a RequestScope,
        mut observation: Option<&'a mut crate::telemetry::RequestMetrics>,
    ) -> Operation<'a, ConnectionLease> {
        Box::pin(async move {
            scope.check()?;
            if !matches!(&response.payload, ReadPayload::Empty) {
                return Err(Error::BadGateway);
            }
            let head = racer_wire::object::client::success_head(&response.metadata, None)?;
            connection = self.io.send_head(connection, head, scope).await?.connection;
            connection.finish_exchange()?;
            if let Some(observation) = observation.as_mut() {
                observation.success();
            }
            Ok(connection)
        })
    }
}

/// Resolve the request's expected body shape, treating invalid successes as 502.
/// The range a response must carry for `range`, resolved at the page size the response's
/// stream was cut at (the published cluster page size), so only the bytes are compared.
fn expected_subscription_range(
    range: Option<ByteRange>,
    response: &ReadResponse,
) -> Result<Option<ResolvedRange>> {
    let length = response.metadata.length;
    if length == 0 && range.is_none() {
        return Ok(None);
    }
    let page = response
        .payload
        .range()
        .map_or(crate::model::PageSize::DEFAULT, |r| r.page_size());
    range
        .unwrap_or(ByteRange::From(0))
        .resolve_paged(length, page)
        .map(Some)
        .map_err(|_| Error::BadGateway)
}

/// Construct a header without normalizing its value bytes.
fn header(name: &str, value: impl AsRef<[u8]>) -> Header {
    Header::new(name, value)
}

/// Map acquisition and validation errors to the SDK's HTTP response contract.
fn error_head(error: Error) -> Result<MessageHead> {
    let status = match error {
        Error::InvalidRequest | Error::InvalidRange => 400,
        Error::NotImplemented => 501,
        Error::MethodNotAllowed => 405,
        Error::HeaderTooLarge => 431,
        Error::Unauthorized | Error::OriginRejected => 401,
        Error::Forbidden | Error::OriginForbidden => 403,
        Error::NotFound => 404,
        Error::VersionUnavailable => 412,
        Error::UnsatisfiableRangeWithLength(length) if length <= i64::MAX as u64 => 416,
        Error::BadGateway | Error::CorruptRecord => 502,
        Error::Unavailable | Error::Overloaded | Error::FlightFull | Error::DeadlineExceeded | Error::Canceled | Error::StaleFlight | Error::IncompatibleMembership | Error::HopBudgetExhausted | Error::MissingKey
        // Clock rollback or peer restart can reject an otherwise valid attempt's
        // freshness. It is unavailable to this client, not an internal failure.
        | Error::Replay | Error::Io | Error::Os(_) => 503,
        Error::RenameUncertain(_) | Error::PublishedNotDurable(_) => 500,
        // A bare unsatisfiable error has lost required version metadata. Never
        // invent a total length to make a syntactically valid but false 416.
        _ => 500,
    };
    let length = match error {
        Error::UnsatisfiableRangeWithLength(length) => Some(length),
        _ => None,
    };
    racer_wire::object::client::error_head(status, length).map_err(Into::into)
}

/// Encode metadata-only success headers using the shared wire contract.
fn success_head(metadata: &ObjectMetadata, range: Option<ResolvedRange>) -> Result<MessageHead> {
    racer_wire::object::client::success_head(metadata, range).map_err(Into::into)
}

#[cfg(test)]
mod tests;
