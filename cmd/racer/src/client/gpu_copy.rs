//! Serve `POST /v1/gpu-copies` on the client socket: copy bytes between two
//! client GPU allocations on this node. Each request gets an empty response
//! whose `Racer-Gpu-Copy` field says what the destination holds, and the
//! connection then closes.
//!
//! This is the only route that starts a GPU helper waiting in standby. The
//! request's descriptors close when it ends; the helper's imports keep the
//! allocations mapped for as long as device work may use them, even after
//! the client goes away.
//!
//! Both descriptors may refer to the same allocation. Overlapping source and
//! destination windows within one allocation give undefined bytes even though
//! the copy reports done, so callers must not overlap them. The route does
//! not reject overlap because two descriptors for one allocation cannot
//! always be detected.

use super::DisconnectWatch;
use super::Responses;
use crate::error::Error;
use crate::error::Result;
use crate::gpu::CopyOutcome;
use crate::gpu::CopySide;
use crate::gpu_telemetry::GpuCopyOutcome;
use crate::http::{ConnectionLease, HttpIo};
use crate::runtime::RequestScope;
use crate::telemetry::Event;
use http1::MessageHead;
use http1::connection::ReceivedDescriptors;
use racer_wire::object::gpu_copy;
use std::future::Future;
use std::os::fd::OwnedFd;
use std::task::Poll;
use std::time::Duration;

/// How long a copy may take to report its outcome after its request expired
/// or was canceled, and how long the final head may take to send.
const SETTLE: Duration = Duration::from_secs(1);

/// Whether a request head selects this route rather than objects.
pub(super) fn is_gpu_copy(head: &MessageHead) -> bool {
    matches!(
        &head.start,
        http1::StartLine::Request { target, .. } if gpu_copy::is_gpu_copy_target(target)
    )
}

/// How a request ended.
enum Ended {
    /// Answer with this outcome.
    Answered(CopyOutcome),

    /// The client hung up; there is no one to answer.
    Gone,
}

/// How a watched wait ended.
enum Watched<T> {
    Ready(T),

    /// The client hung up.
    Gone,

    /// The request expired or was canceled.
    Stopped(Error),
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn serve(
    connection: ConnectionLease,
    head: MessageHead,
    received: ReceivedDescriptors,
    header_limit: usize,
    responses: &Responses,
    io: &HttpIo,
    scope: &RequestScope,
    metrics: &crate::telemetry::Metrics,
    mut observation: crate::telemetry::RequestMetrics,
) -> Result<()> {
    let started = scope.clock().now();
    let request = gpu_copy::parse(&head, header_limit).and_then(|request| {
        gpu_copy::check_descriptors(received.descriptors.len(), received.truncated)
            .map(|()| request)
    });
    drop(head);
    let (ended, length) = match request {
        Err(error) => {
            drop(received);
            (Ended::Answered(CopyOutcome::Untouched(error.into())), 0)
        }
        Ok(request) => {
            let mut descriptors = received.descriptors.into_iter();
            let (Some(source), Some(destination)) = (descriptors.next(), descriptors.next()) else {
                return Err(Error::Internal);
            };
            let ended = copy(
                &connection,
                io,
                scope,
                responses,
                request,
                source,
                destination,
            )
            .await?;
            (ended, request.length)
        }
    };
    let outcome = match ended {
        Ended::Answered(outcome) => outcome,
        Ended::Gone => {
            metrics.record_gpu_copy(GpuCopyOutcome::Canceled);
            observation.fail(Error::Canceled);
            return Ok(());
        }
    };
    metrics.record_gpu_copy(GpuCopyOutcome::classify(outcome));
    match outcome {
        CopyOutcome::Done => {
            metrics.record(Event::GpuCopyBytes, length);
            metrics.record_duration(
                Event::GpuCopyCount,
                Event::GpuCopyNs,
                started,
                scope.clock().now(),
            );
            observation.success();
        }
        CopyOutcome::Untouched(error) => observation.fail(error),
        CopyOutcome::Unknown => observation.fail(Error::Internal),
    }
    send(connection, status(outcome), io, scope).await
}

/// Start the GPU helper if it waits in standby, then run the copy. A client
/// that hangs up cancels a copy that has not started; one already on the
/// GPU finishes and then releases its imports.
async fn copy(
    connection: &ConnectionLease,
    io: &HttpIo,
    scope: &RequestScope,
    responses: &Responses,
    request: gpu_copy::GpuCopyRequest,
    source: OwnedFd,
    destination: OwnedFd,
) -> Result<Ended> {
    let Some(slot) = responses.gpu_slot() else {
        return Ok(Ended::Answered(CopyOutcome::Untouched(
            Error::NotImplemented,
        )));
    };
    let helper = match watched(io, connection, scope, slot.get_or_start()).await? {
        Watched::Ready(Some(helper)) => helper,
        Watched::Ready(None) => {
            return Ok(Ended::Answered(CopyOutcome::Untouched(
                Error::NotImplemented,
            )));
        }
        Watched::Gone => return Ok(Ended::Gone),
        Watched::Stopped(error) => return Ok(Ended::Answered(CopyOutcome::Untouched(error))),
    };
    let side = |fd, side: gpu_copy::Side| CopySide {
        fd,
        allocation_size: side.allocation_size,
        offset: side.offset,
    };
    let copy = helper.copy(
        side(source, request.source),
        side(destination, request.destination),
        request.length,
    );
    let mut copy = match copy {
        Ok(copy) => copy,
        Err(error) => return Ok(Ended::Answered(CopyOutcome::Untouched(error))),
    };
    match watched(io, connection, scope, &mut copy).await? {
        Watched::Ready(outcome) => Ok(Ended::Answered(outcome)),
        // Dropping the copy cancels it.
        Watched::Gone => Ok(Ended::Gone),
        Watched::Stopped(error) => {
            // A copy already on the GPU still runs, so the answer must wait
            // for what the destination holds. Give it a short bound.
            copy.cancel();
            let settle = scope.child(scope.request, scope.clock().now() + SETTLE)?;
            let mut timer = io.reactor().sleep_until(settle.deadline.0, &settle);
            let settled = std::future::poll_fn(|cx| {
                if let Poll::Ready(outcome) = std::pin::Pin::new(&mut copy).poll(cx) {
                    return Poll::Ready(Some(outcome));
                }
                timer.as_mut().poll(cx).map(|_| None)
            })
            .await;
            Ok(Ended::Answered(match settled {
                Some(CopyOutcome::Untouched(Error::Canceled)) => CopyOutcome::Untouched(error),
                Some(outcome) => outcome,
                None => CopyOutcome::Unknown,
            }))
        }
    }
}

/// Await `future` while watching for the client hanging up and for the
/// request expiring or being canceled.
async fn watched<F: Future>(
    io: &HttpIo,
    connection: &ConnectionLease,
    scope: &RequestScope,
    future: F,
) -> Result<Watched<F::Output>> {
    let socket = connection.socket();
    let watch_scope = scope.child(scope.request, scope.deadline.0)?;
    let mut disconnected = DisconnectWatch::new(io, connection, &watch_scope);
    let cancellation = scope.cancellation.subscribe()?;
    let mut future = std::pin::pin!(future);
    let mut hung_up = false;
    let result = std::future::poll_fn(|cx| {
        cancellation.register(cx.waker());
        hung_up |= disconnected
            .poll(cx)
            .is_some_and(|result| result.is_ok_and(|events| events & libc::POLLHUP as u32 != 0));
        if let Poll::Ready(output) = future.as_mut().poll(cx) {
            return Poll::Ready(Watched::Ready(output));
        }
        if hung_up || socket.peer_disconnected() {
            return Poll::Ready(Watched::Gone);
        }
        if let Err(error) = scope.check() {
            return Poll::Ready(Watched::Stopped(error));
        }
        Poll::Pending
    })
    .await;
    let _ = watch_scope.cancel();
    disconnected.finish().await;
    Ok(result)
}

/// The status for an outcome. Only 200 is done and only 500 is unknown.
fn status(outcome: CopyOutcome) -> u16 {
    match outcome {
        CopyOutcome::Done => 200,
        CopyOutcome::Unknown => 500,
        CopyOutcome::Untouched(Error::InvalidRequest | Error::InvalidRange) => 400,
        CopyOutcome::Untouched(Error::MethodNotAllowed) => 405,
        CopyOutcome::Untouched(Error::HeaderTooLarge) => 431,
        CopyOutcome::Untouched(Error::NotImplemented) => 501,
        CopyOutcome::Untouched(_) => 503,
    }
}

/// Send the final head, with a short bound of its own when the request
/// already expired, then close.
async fn send(
    mut connection: ConnectionLease,
    status: u16,
    io: &HttpIo,
    scope: &RequestScope,
) -> Result<()> {
    connection.poison();
    let final_scope;
    let scope = if scope.check().is_err() {
        final_scope = scope.child(scope.request, scope.clock().now() + SETTLE)?;
        &final_scope
    } else {
        scope
    };
    io.send_head(connection, gpu_copy::response_head(status), scope)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_pair_with_one_destination_state() {
        for (outcome, code) in [
            (CopyOutcome::Done, 200),
            (CopyOutcome::Unknown, 500),
            (CopyOutcome::Untouched(Error::InvalidRequest), 400),
            (CopyOutcome::Untouched(Error::InvalidRange), 400),
            (CopyOutcome::Untouched(Error::MethodNotAllowed), 405),
            (CopyOutcome::Untouched(Error::HeaderTooLarge), 431),
            (CopyOutcome::Untouched(Error::NotImplemented), 501),
            (CopyOutcome::Untouched(Error::Overloaded), 503),
            (CopyOutcome::Untouched(Error::Unavailable), 503),
            (CopyOutcome::Untouched(Error::Canceled), 503),
            (CopyOutcome::Untouched(Error::DeadlineExceeded), 503),
            (CopyOutcome::Untouched(Error::Internal), 503),
        ] {
            assert_eq!(status(outcome), code, "{outcome:?}");
            let expected = match outcome {
                CopyOutcome::Done => gpu_copy::CopyState::Done,
                CopyOutcome::Unknown => gpu_copy::CopyState::Unknown,
                CopyOutcome::Untouched(_) => gpu_copy::CopyState::Untouched,
            };
            assert_eq!(gpu_copy::CopyState::for_status(code), expected);
        }
    }
}
