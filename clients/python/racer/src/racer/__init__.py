# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Python client for Racer, the Unbounded node-local object cache."""

from .client import (
    HOST,
    STREAM,
    DEFAULT_MODE_RETRY_SECONDS,
    Client,
    Metadata,
    ReadResult,
    socket_path_for,
)
from .errors import (
    GpuCopyBusy,
    GpuCopyError,
    GpuCopyRejected,
    GpuCopyUnknown,
    GpuCopyUnsupported,
    GpuCopyUntouched,
    NotFound,
    PrefetchError,
    ProtocolError,
    RacerError,
    StatusError,
    TruncatedError,
    UnsatisfiableRange,
    VersionUnavailable,
)
from ._wire import PAGE_SIZE
from .prefetch import (
    PrefetchBytes,
    PrefetchRef,
    PrefetchRefStatus,
    PrefetchSpec,
    PrefetchStatus,
    PrefetchWindow,
    split_prefetch,
)
from .host import HostBuffer
from .keys import Request, canonical_json, object_key, object_request

__all__ = [
    "DEFAULT_MODE_RETRY_SECONDS",
    "HOST",
    "PAGE_SIZE",
    "STREAM",
    "Client",
    "GpuCopyBusy",
    "GpuCopyError",
    "GpuCopyRejected",
    "GpuCopyUnknown",
    "GpuCopyUnsupported",
    "GpuCopyUntouched",
    "HostBuffer",
    "Metadata",
    "NotFound",
    "PrefetchBytes",
    "PrefetchError",
    "PrefetchRef",
    "PrefetchRefStatus",
    "PrefetchSpec",
    "PrefetchStatus",
    "PrefetchWindow",
    "ProtocolError",
    "RacerError",
    "ReadResult",
    "Request",
    "StatusError",
    "TruncatedError",
    "UnsatisfiableRange",
    "VersionUnavailable",
    "canonical_json",
    "object_key",
    "object_request",
    "socket_path_for",
    "split_prefetch",
]
