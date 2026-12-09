# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Errors raised by the Racer client.

Status mapping follows wire.StatusError in pkg/racersdk/internal/wire/wire.go.
"""

from __future__ import annotations


class RacerError(Exception):
    """Base class for all Racer client errors."""


class ProtocolError(RacerError):
    """The server sent something the protocol does not allow."""


class TruncatedError(RacerError):
    """The connection closed before the whole response arrived."""


class StatusError(RacerError):
    """The server answered with a non-200 status."""

    status = 0

    def __init__(self, status: int, message: str | None = None) -> None:
        super().__init__(message or f"racer: status {status}")
        self.status = status


class InvalidArgument(StatusError):
    pass


class Unauthorized(StatusError):
    pass


class Forbidden(StatusError):
    pass


class NotFound(StatusError):
    pass


class VersionUnavailable(StatusError):
    pass


class UnsatisfiableRange(StatusError):
    pass


class HeaderLimit(StatusError):
    pass


class NotImplementedStatus(StatusError):
    pass


class Unavailable(StatusError):
    pass


class GpuCopyError(RacerError):
    """Base class for GPU copy failures.

    status is the HTTP status when the dataplane sent one, or 0 when the
    failure happened before a status was received.
    """

    status = 0

    def __init__(self, status: int = 0, message: str | None = None) -> None:
        super().__init__(message or f"racer: gpu-copy failed (status {status})")
        self.status = status


class GpuCopyUntouched(GpuCopyError):
    """The destination window was not modified, so falling back or retrying is safe."""


class GpuCopyUnsupported(GpuCopyUntouched):
    """The dataplane does not implement gpu-copy, or the GPU helper cannot serve it."""


class GpuCopyBusy(GpuCopyUntouched):
    """The dataplane is overloaded. Retry later or fall back."""


class GpuCopyRejected(GpuCopyUntouched):
    """The dataplane rejected the copy request. The destination is untouched."""


class GpuCopyUnknown(GpuCopyError):
    """The copy may have run. Destination window contents are unknown.

    Retire the destination allocation and never read, reuse, or copy into it
    again: a copy the dataplane already submitted may still write to it after
    the call returns. Freeing it is safe, because the dataplane keeps the
    physical memory alive until its copy drains.
    """


class PrefetchError(StatusError):
    """A prefetch request was rejected.

    code is the machine-readable code from the JSON error body, such as
    "stale_sequence", or "" if the body was missing or invalid. retry_after is
    the Retry-After header in seconds, or None.
    """

    def __init__(self, status: int, code: str = "", message: str = "", retry_after: float | None = None) -> None:
        text = f"racer: prefetch: status {status}"
        if code:
            text += " " + code
        if message:
            text += ": " + message
        super().__init__(status, text)
        self.code = code
        self.message = message
        self.retry_after = retry_after


_BY_STATUS = {
    400: InvalidArgument,
    401: Unauthorized,
    403: Forbidden,
    404: NotFound,
    405: InvalidArgument,
    412: VersionUnavailable,
    416: UnsatisfiableRange,
    431: HeaderLimit,
    501: NotImplementedStatus,
    503: Unavailable,
}


def status_error(status: int) -> StatusError:
    return _BY_STATUS.get(status, StatusError)(status)
