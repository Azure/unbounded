# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Racer client over the node-local Unix socket.

Request heads and response checks mirror pkg/racersdk (client.go, object.go)
and pkg/racersdk/internal/wire/wire.go.
"""

from __future__ import annotations

import array
import json
import logging
import os
import socket
import threading
import time
from dataclasses import dataclass
from typing import Callable, Optional

from . import _wire as wire
from . import prefetch as _prefetch
from .errors import (
    GpuCopyBusy,
    GpuCopyRejected,
    GpuCopyUnknown,
    GpuCopyUnsupported,
    GpuCopyUntouched,
    PrefetchError,
    ProtocolError,
    RacerError,
    StatusError,
    TruncatedError,
    UnsatisfiableRange,
)
from .prefetch import PrefetchSpec, PrefetchStatus
from .keys import Request

OnPage = Optional[Callable[[int, int], None]]

HOST = "host"
STREAM = "stream"

DEFAULT_STAGING_BYTES = 4 * wire.PAGE_SIZE

# Seconds before a mode remembered as unsupported is tried again.
DEFAULT_MODE_RETRY_SECONDS = 300.0

_SUPPORTED = "supported"
_UNSUPPORTED = "unsupported"

log = logging.getLogger(__name__)


@dataclass
class _ModeEntry:
    state: str
    since: float  # clock() when the state was recorded


def _copy_integer(name: str, value: object) -> int:
    """Validate one gpu-copy value before a connection is opened."""
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{name} must be an int")
    if value < 0 or value > wire.MAX_WIRE_INTEGER:
        raise ValueError(f"{name} must be between 0 and {wire.MAX_WIRE_INTEGER}")
    return value


def _copy_fd(name: str, value: object) -> int:
    """Validate a descriptor as a non-negative C int."""
    fd = _copy_integer(name, value)
    if fd > 0x7FFFFFFF:
        raise ValueError(f"{name} is not a file descriptor")
    return fd


def _dest_device(dest) -> int | None:
    """Return the CUDA device ordinal of a read destination, if it has one."""
    device = getattr(dest, "device", None)
    if isinstance(device, int) and not isinstance(device, bool):
        return device
    index = getattr(device, "index", None)
    return index if isinstance(index, int) else None


def socket_path_for(cache: str | None = None, socket_path: str | None = None) -> str:
    """Resolve the client socket path.

    Order: explicit socket_path, then $RACER_SOCKET, then
    /run/racer/<cache>/client/socket (pkg/racersdk/client.go).
    """
    if socket_path:
        return socket_path
    env = os.environ.get("RACER_SOCKET")
    if env:
        return env
    if not cache:
        raise RacerError("need a cache name, a socket path, or RACER_SOCKET")
    if "/" in cache or cache in (".", ".."):
        raise RacerError("invalid cache name")
    return f"/run/racer/{cache}/client/socket"


@dataclass(frozen=True)
class Metadata:
    etag: str
    size: int
    expires_at_ms: int
    content_type: str | None = None


@dataclass(frozen=True)
class ReadResult:
    metadata: Metadata
    first: int
    end: int
    delivery: str
    pages: int

    @property
    def length(self) -> int:
        return self.end - self.first


class _Conn:
    def __init__(self, path: str, timeout: float | None) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(timeout)
        try:
            self.sock.connect(path)
        except BaseException:
            self.sock.close()
            raise
        self.buf = bytearray()

    def close(self) -> None:
        self.sock.close()

    def send_head(self, head: bytes, fds: int | list[int] | tuple[int, ...] | None = None) -> None:
        if fds is None:
            self.sock.sendall(head)
            return
        if isinstance(fds, int):
            fds = [fds]
        # The descriptors ride on the sendmsg that carries the first head byte.
        anc = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds).tobytes())]
        sent = self.sock.sendmsg([head], anc)
        if sent < len(head):
            self.sock.sendall(head[sent:])

    def read_head(self) -> bytes:
        while True:
            i = self.buf.find(b"\r\n\r\n")
            if i >= 0:
                head = bytes(self.buf[: i + 4])
                del self.buf[: i + 4]
                return head
            if len(self.buf) > wire.MAX_HEAD_BYTES:
                raise ProtocolError("response head too large")
            chunk = self.sock.recv(65536)
            if not chunk:
                raise TruncatedError("connection closed before the response head")
            self.buf += chunk

    def readinto(self, mv: memoryview) -> None:
        n = min(len(self.buf), len(mv))
        if n:
            mv[:n] = self.buf[:n]
            del self.buf[:n]
        while n < len(mv):
            got = self.sock.recv_into(mv[n:])
            if got == 0:
                raise TruncatedError("connection closed mid-transfer")
            n += got

    def read_exact(self, size: int) -> bytes:
        out = bytearray(size)
        self.readinto(memoryview(out))
        return bytes(out)


def _response_metadata(h: wire.ResponseHead) -> Metadata | None:
    etag = h.get("etag") or ""
    try:
        wire.validate_etag(etag)
        expiry = wire.decimal(h.get("racer-expires-at"))
    except RacerError:
        return None
    ct = h.get("racer-content-type")
    if ct is not None and not wire.validate_content_type(ct):
        return None
    return Metadata(etag=etag, size=0, expires_at_ms=expiry, content_type=ct)


class Client:
    """Reads Racer objects through the client socket.

    Each read uses its own connection, so one Client may be shared by threads.
    """

    def __init__(
        self,
        cache: str | None = None,
        socket_path: str | None = None,
        timeout: float | None = 60.0,
        staging_bytes: int = DEFAULT_STAGING_BYTES,
        pin_staging: bool = True,
        mode_retry_seconds: float | None = DEFAULT_MODE_RETRY_SECONDS,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self.socket_path = socket_path_for(cache, socket_path)
        self.timeout = timeout
        if staging_bytes <= 0:
            raise RacerError("staging_bytes must be positive")
        self.staging_bytes = staging_bytes
        self.pin_staging = pin_staging
        if mode_retry_seconds is not None and mode_retry_seconds < 0:
            raise RacerError("mode_retry_seconds must not be negative")
        # None keeps an unsupported mode for the life of this Client.
        self.mode_retry_seconds = mode_retry_seconds
        self._clock = clock
        self._modes: dict[str, _ModeEntry] = {}
        self._mode_lock = threading.Lock()
        self._pool: list = []
        self._pool_lock = threading.Lock()

    # Mode memory -----------------------------------------------------------

    def mode_state(self, mode: str) -> str | None:
        """Return "supported", "unsupported", or None when unknown.

        "Unsupported" expires after mode_retry_seconds. Memory belongs to this
        Client, so another Client on the same socket probes independently.
        """
        with self._mode_lock:
            e = self._modes.get(mode)
            if e is None:
                return None
            if (
                e.state == _UNSUPPORTED
                and self.mode_retry_seconds is not None
                and self._clock() - e.since >= self.mode_retry_seconds
            ):
                del self._modes[mode]
                return None
            return e.state

    def _set_mode(self, mode: str, state: str, reason: str | None = None, next_mode: str | None = None) -> None:
        with self._mode_lock:
            prev = self._modes.get(mode)
            self._modes[mode] = _ModeEntry(state, self._clock())
        if state == _UNSUPPORTED and (prev is None or prev.state != _UNSUPPORTED):
            log.warning(
                "racer: %s-read is not available from %s (%s); falling back to %s until %s",
                mode,
                self.socket_path,
                reason or "unsupported",
                f"{next_mode} mode" if next_mode else "the next mode",
                "the life of this client"
                if self.mode_retry_seconds is None
                else f"a retry in {self.mode_retry_seconds:g}s",
            )
        elif state == _SUPPORTED and prev is not None and prev.state == _UNSUPPORTED:
            log.info("racer: %s-read is available again from %s", mode, self.socket_path)

    # Staging pool ----------------------------------------------------------

    def _take_staging(self, device: int | None = None):
        from .host import HostBuffer

        with self._pool_lock:
            if self._pool:
                return self._pool.pop()
        buf = HostBuffer(self.staging_bytes, "racer-staging")
        if self.pin_staging:
            buf.pin(0 if device is None else device)
        return buf

    def _give_staging(self, buf) -> None:
        with self._pool_lock:
            self._pool.append(buf)

    def close(self) -> None:
        with self._pool_lock:
            pool, self._pool = self._pool, []
        for b in pool:
            b.close()

    def __enter__(self) -> "Client":
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    # Heads -----------------------------------------------------------------

    @staticmethod
    def _context_headers(request: Request) -> str:
        out = ""
        if request.metadata:
            wire.validate_opaque(request.metadata)
            out += "Racer-Metadata: " + request.metadata + "\r\n"
        if request.authorization:
            wire.validate_opaque(request.authorization)
            out += "Authorization: " + request.authorization + "\r\n"
        return out

    @staticmethod
    def _range_header(offset: int, length: int | None) -> str:
        if offset < 0 or (length is not None and length < 0) or offset > wire.MAX_WIRE_INTEGER:
            raise RacerError("invalid range")
        if length and offset + length - 1 > wire.MAX_WIRE_INTEGER:
            raise RacerError("invalid range")
        if offset == 0 and not length:
            return ""
        out = f"Range: bytes={offset}-"
        if length:
            out += str(offset + length - 1)
        return out + "\r\n"

    def _head_bytes(self, head: str) -> bytes:
        raw = head.encode()
        if len(raw) > wire.MAX_HEAD_BYTES:
            raise RacerError("request head too large")
        return raw

    def _connect(self) -> _Conn:
        return _Conn(self.socket_path, self.timeout)

    # Stat ------------------------------------------------------------------

    def stat(self, request: Request, if_match: str | None = None) -> Metadata:
        """HEAD an object."""
        head = f"HEAD {wire.OBJECT_PREFIX}{request.hex} HTTP/1.1\r\nHost: racer\r\n"
        if if_match:
            wire.validate_etag(if_match)
            head += "If-Match: " + if_match + "\r\n"
        head += self._context_headers(request) + "\r\n"
        conn = self._connect()
        try:
            conn.send_head(self._head_bytes(head))
            h = wire.parse_response_head(conn.read_head())
        finally:
            conn.close()
        wire.check_error_status(h)
        size = wire.decimal(h.get("content-length"))
        if h.get("content-type") != "application/octet-stream":
            raise ProtocolError("bad Content-Type")
        m = _response_metadata(h)
        if m is None or (if_match and m.etag != if_match):
            raise ProtocolError("bad HEAD metadata")
        return Metadata(etag=m.etag, size=size, expires_at_ms=m.expires_at_ms, content_type=m.content_type)

    # Prefetch --------------------------------------------------------------

    def prefetch(self, prefetch_id: str, spec: PrefetchSpec) -> PrefetchStatus:
        """Create or update a prefetch ticket (designs/racer-prefetch.md).

        Racer loads the missing pages in the background; nothing is pinned.
        Resubmitting the same spec is idempotent. Raises PrefetchError when
        Racer rejects the request.
        """
        _prefetch.validate_id(prefetch_id)
        body = _prefetch.encode_body(spec)
        headers = "Content-Type: application/json\r\n"
        if spec.authorization:
            headers += "Authorization: " + spec.authorization + "\r\n"
        status, data = self._json_call("PUT", f"{_prefetch.PREFETCH_PATH}/{prefetch_id}", headers, body)
        return self._decode_status(data, status == 201)

    def prefetch_status(self, prefetch_id: str, refs: str | None = None) -> PrefetchStatus:
        """Return a ticket's status.

        refs is None, "failed", or "all" and selects per-ref outcomes.
        """
        _prefetch.validate_id(prefetch_id)
        target = f"{_prefetch.PREFETCH_PATH}/{prefetch_id}"
        query = _prefetch.status_query(refs)
        if query:
            target += "?" + query
        _, data = self._json_call("GET", target, "", None)
        return self._decode_status(data)

    def cancel_prefetch(self, prefetch_id: str) -> PrefetchStatus:
        """Cancel a ticket and return its canceled status. Nothing is evicted."""
        _prefetch.validate_id(prefetch_id)
        _, data = self._json_call("DELETE", f"{_prefetch.PREFETCH_PATH}/{prefetch_id}", "", None)
        return self._decode_status(data)

    def list_prefetches(self) -> list[PrefetchStatus]:
        """Return summaries of this cache's tickets on this node, sorted by id."""
        _, data = self._json_call("GET", _prefetch.PREFETCH_PATH, "", None)
        if not isinstance(data, dict) or not isinstance(data.get("prefetches"), list):
            raise ProtocolError("bad prefetch list")
        return [self._decode_status(s) for s in data["prefetches"]]

    @staticmethod
    def _decode_status(data, created: bool = False) -> PrefetchStatus:
        try:
            return _prefetch.decode_status(data, created)
        except (TypeError, ValueError) as exc:
            raise ProtocolError("bad prefetch status") from exc

    def _json_call(self, method: str, target: str, headers: str, body: bytes | None):
        head = f"{method} {target} HTTP/1.1\r\nHost: racer\r\n" + headers
        if body is not None:
            head += f"Content-Length: {len(body)}\r\n"
        raw = self._head_bytes(head + "\r\n") + (body or b"")
        conn = _Conn(self.socket_path, self.timeout)
        try:
            try:
                conn.send_head(raw)
            except (BrokenPipeError, ConnectionResetError) as send_err:
                # Racer may reject an oversized body before reading it. Recover
                # a complete rejection response if one is readable; otherwise
                # surface the original send error.
                try:
                    h = wire.parse_response_head(conn.read_head())
                    payload = self._read_body(conn, h)
                except Exception:
                    raise send_err from None
            else:
                h = wire.parse_response_head(conn.read_head())
                payload = self._read_body(conn, h)
        finally:
            conn.close()
        if h.status not in (200, 201):
            raise self._prefetch_error(h, payload)
        try:
            return h.status, json.loads(payload)
        except ValueError as exc:
            raise ProtocolError("bad prefetch JSON") from exc

    @staticmethod
    def _read_body(conn: _Conn, h: wire.ResponseHead) -> bytes:
        if h.get("transfer-encoding") is not None:
            raise ProtocolError("unexpected Transfer-Encoding")
        length = h.get("content-length")
        if length is not None:
            n = wire.decimal(length)
            if n > _prefetch.MAX_RESPONSE_BYTES:
                raise ProtocolError("prefetch response too large")
            return conn.read_exact(n)
        out = bytearray(conn.buf)
        conn.buf.clear()
        while True:
            chunk = conn.sock.recv(65536)
            if not chunk:
                return bytes(out)
            out += chunk
            if len(out) > _prefetch.MAX_RESPONSE_BYTES:
                raise ProtocolError("prefetch response too large")

    @staticmethod
    def _prefetch_error(h: wire.ResponseHead, payload: bytes) -> PrefetchError:
        retry = None
        value = (h.get("retry-after") or "").strip()
        # Accept only ASCII digits: str.isdigit() also accepts characters such
        # as superscripts that int() rejects. Malformed or oversized values
        # leave retry as None so the status and error code still surface.
        if value.isascii() and value.isdigit():
            try:
                retry = float(int(value))
            except (ValueError, OverflowError):
                retry = None
        code, message = "", ""
        try:
            data = json.loads(payload)
            if isinstance(data, dict) and isinstance(data.get("code"), str) and data["code"]:
                code = data["code"]
                message = data.get("message") if isinstance(data.get("message"), str) else ""
        except ValueError:
            # Non-JSON or malformed bodies are expected (e.g. from proxies or
            # older servers); keep the empty code/message defaults.
            code, message = "", ""
        return PrefetchError(h.status, code, message, retry)

    # Shared response checks ------------------------------------------------

    @staticmethod
    def _check_selection(
        h: wire.ResponseHead, offset: int, length: int | None, if_match: str | None
    ) -> tuple[Metadata, int, int]:
        """Validate a direct-read head (wire.ParseHostReadResponse)."""
        if not wire.connection_close(h) or h.get("content-range") is not None:
            raise ProtocolError("bad response head")
        size = wire.decimal(h.get("racer-object-length"))
        first = wire.decimal(h.get("racer-range-start"))
        end = wire.decimal(h.get("racer-range-end"))
        return Client._selection(h, size, first, end, offset, length, if_match)

    @staticmethod
    def _check_get(
        h: wire.ResponseHead, offset: int, length: int | None, if_match: str | None
    ) -> tuple[Metadata, int, int]:
        """Validate a GET head (wire.ParseGetResponse): 200 for an unranged
        read, or 206 whose Content-Range is the requested range."""
        ranged = offset != 0 or bool(length)
        body = wire.decimal(h.get("content-length"))
        if not wire.connection_close(h) or h.get("racer-delivery") is not None:
            raise ProtocolError("bad response head")
        if h.status == 200 and not ranged:
            if h.get("content-range") is not None:
                raise ProtocolError("bad response head")
            size, first, end = body, 0, body
        elif h.status == 206 and ranged:
            first, last, size = wire.parse_content_range(h.get("content-range"))
            if last - first + 1 != body:
                raise ProtocolError("Content-Length does not match Content-Range")
            end = last + 1
        else:
            raise ProtocolError("unexpected response status")
        return Client._selection(h, size, first, end, offset, length, if_match)

    @staticmethod
    def _selection(
        h: wire.ResponseHead,
        size: int,
        first: int,
        end: int,
        offset: int,
        length: int | None,
        if_match: str | None,
    ) -> tuple[Metadata, int, int]:
        if h.get("content-type") != "application/octet-stream":
            raise ProtocolError("bad Content-Type")
        m = _response_metadata(h)
        if m is None or first > end or end > size or first != offset:
            raise ProtocolError("bad response selection")
        if not length and end != size:
            raise ProtocolError("bad response selection")
        if if_match and m.etag != if_match:
            raise ProtocolError("response ETag does not match If-Match")
        if length and end - first != length:
            if end == size and length > end - first:
                raise UnsatisfiableRange(416, "range extends past the object")
            raise ProtocolError("bad response selection")
        meta = Metadata(m.etag, size, m.expires_at_ms, m.content_type)
        return meta, first, end

    # Stream mode -----------------------------------------------------------

    def _stream(
        self,
        request: Request,
        offset: int,
        length: int | None,
        if_match: str | None,
        scratch: memoryview,
        write: Callable[[int, memoryview], None],
        on_page: OnPage,
        max_length: int | None = None,
        on_head: Callable[[], None] | None = None,
    ) -> ReadResult:
        head = f"GET {wire.OBJECT_PREFIX}{request.hex} HTTP/1.1\r\nHost: racer\r\n"
        head += self._range_header(offset, length)
        if if_match:
            wire.validate_etag(if_match)
            head += "If-Match: " + if_match + "\r\n"
        head += self._context_headers(request) + "\r\n"
        if len(scratch) == 0:
            raise RacerError("empty scratch buffer")
        conn = self._connect()
        try:
            conn.send_head(self._head_bytes(head))
            h = wire.parse_response_head(conn.read_head())
            wire.check_error_status(h, (200, 206))
            meta, first, end = self._check_get(h, offset, length, if_match)
            if max_length is not None and end - first > max_length:
                # host-read may have refused this read with 400 for the same
                # reason; that refusal says nothing about support, so do not
                # confirm it.
                raise RacerError("destination is smaller than the range")
            if on_head:
                on_head()
            # The body is the raw range; report it in page-sized pieces so
            # callers can act on each page as it lands. Every byte was
            # authenticated before Racer sent it, and a short body raises
            # TruncatedError.
            pos = first
            while pos < end:
                page_end = min(end, (pos // wire.PAGE_SIZE + 1) * wire.PAGE_SIZE)
                start = pos
                while pos < page_end:
                    n = min(len(scratch), page_end - pos)
                    conn.readinto(scratch[:n])
                    write(pos, scratch[:n])
                    pos += n
                if on_page:
                    on_page(start, page_end - start)
            return ReadResult(meta, first, end, STREAM, wire.page_count(first, end))
        finally:
            conn.close()

    def read(self, request: Request, offset: int = 0, length: int | None = None, if_match: str | None = None) -> bytes:
        """Read a range into new bytes using stream mode."""
        out = bytearray()

        def write(o: int, piece: memoryview) -> None:
            out.extend(piece)

        self._stream(request, offset, length, if_match, memoryview(bytearray(1 << 20)), write, None)
        return bytes(out)

    # RPC modes -------------------------------------------------------------

    def _rpc(
        self,
        mode: str,
        request: Request,
        fd: int,
        dest_offset: int,
        dest_length: int,
        offset: int,
        length: int | None,
        if_match: str | None,
        on_frame: Callable[[int, int], None] | None,
        on_head: Callable[[], None] | None = None,
    ) -> ReadResult:
        if dest_offset < 0 or dest_length <= 0:
            raise RacerError("invalid destination window")
        head = f"POST {wire.OBJECT_PREFIX}{request.hex}/{mode}-read HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\n"
        head += self._range_header(offset, length)
        if if_match:
            wire.validate_etag(if_match)
            head += "If-Match: " + if_match + "\r\n"
        head += f"Racer-Destination-Offset: {dest_offset}\r\nRacer-Destination-Length: {dest_length}\r\n"
        head += self._context_headers(request) + "\r\n"
        conn = self._connect()
        try:
            conn.send_head(self._head_bytes(head), fd)
            h = wire.parse_response_head(conn.read_head())
            wire.check_error_status(h)
            if h.get("racer-delivery") != mode:
                raise ProtocolError("bad Racer-Delivery")
            meta, first, end = self._check_selection(h, offset, length, if_match)
            if end - first > dest_length:
                raise ProtocolError("range is larger than the destination")
            if on_head:
                on_head()
            pages = wire.page_count(first, end)
            if wire.decimal(h.get("content-length")) != wire.FRAME_SIZE * (pages + 1):
                raise ProtocolError("bad Content-Length")
            seq = wire.Sequence(first, end)
            for _ in range(pages):
                f = wire.decode_frame(conn.read_exact(wire.FRAME_SIZE))
                seq.accept(f)
                if f.kind != wire.PAGE_FRAME:
                    raise ProtocolError("missing page frame")
                if on_frame:
                    on_frame(f.offset, f.length)
            f = wire.decode_frame(conn.read_exact(wire.FRAME_SIZE))
            seq.accept(f)
            return ReadResult(meta, first, end, mode, pages)
        finally:
            conn.close()

    def host_read(
        self,
        request: Request,
        fd: int,
        dest_offset: int,
        dest_length: int,
        *,
        offset: int = 0,
        length: int | None = None,
        if_match: str | None = None,
        on_page: OnPage = None,
    ) -> ReadResult:
        """One host-read RPC with no fallback. fd is a regular file, normally a memfd."""
        return self._rpc(HOST, request, fd, dest_offset, dest_length, offset, length, if_match, on_page)

    # Fallback driver -------------------------------------------------------

    def _run_modes(self, attempts: list[tuple[str, Callable[[Callable[[], None]], ReadResult]]]) -> ReadResult:
        """Try modes in order, falling back only on HTTP 501.

        A 501 means the dataplane does not implement the mode, so this Client
        remembers it as unsupported and tries the next one. Other statuses are
        request or object errors and are raised without changing mode memory.
        """
        for i, (mode, run) in enumerate(attempts):
            state = self.mode_state(mode) if mode != STREAM else _SUPPORTED
            if state == _UNSUPPORTED:
                continue
            try:
                result = run(lambda: None)
            except StatusError as exc:
                if mode == STREAM or exc.status != 501:
                    raise
                nxt = attempts[i + 1][0] if i + 1 < len(attempts) else None
                self._set_mode(mode, _UNSUPPORTED, f"status {exc.status}: {exc}", nxt)
                continue
            if mode != STREAM and state != _SUPPORTED:
                self._set_mode(mode, _SUPPORTED)
            return result
        raise RacerError("no read mode available")

    # High level: host ------------------------------------------------------

    def read_into_host(
        self,
        request: Request,
        dest,
        dest_offset: int = 0,
        *,
        offset: int = 0,
        length: int | None = None,
        if_match: str | None = None,
        on_page: OnPage = None,
    ) -> ReadResult:
        """Read a range into host memory at dest_offset.

        dest is a HostBuffer (host-read, then stream) or any writable buffer
        (stream only). Object offset o lands at dest_offset + (o - offset).
        """
        view = memoryview(dest.view if hasattr(dest, "view") else dest).cast("B")
        window = len(view) - dest_offset
        if dest_offset < 0 or window <= 0:
            raise RacerError("invalid destination window")
        if length and length > window:
            raise RacerError("destination is smaller than the range")
        attempts = []
        if hasattr(dest, "fileno"):
            attempts.append(
                (
                    HOST,
                    lambda ok: self._rpc(
                        HOST, request, dest.fileno(), dest_offset, window, offset, length, if_match, on_page, ok
                    ),
                )
            )

        def stream(ok):
            def write(o: int, piece: memoryview) -> None:
                at = dest_offset + o - offset
                view[at : at + len(piece)] = piece

            scratch = memoryview(bytearray(min(window, 1 << 20)))
            return self._stream(request, offset, length, if_match, scratch, write, on_page, window, ok)

        attempts.append((STREAM, stream))
        try:
            return self._run_modes(attempts)
        finally:
            view.release()

    # High level: GPU -------------------------------------------------------

    def read_into_gpu(
        self,
        request: Request,
        dest,
        dest_offset: int = 0,
        *,
        offset: int = 0,
        length: int | None = None,
        if_match: str | None = None,
        on_page: OnPage = None,
    ) -> ReadResult:
        """Read a range into GPU memory at dest_offset.

        dest is a racer.cuda.GpuAllocation, a racer.tensors.TensorTarget, or
        any object with ``size`` and ``copy_from_host(offset, data)``. Modes:
        host-read into a pinned staging memfd plus a host-to-device copy, then
        stream into the staging buffer plus a copy. on_page(object_offset,
        length) runs once a page is in GPU memory.
        """
        window = dest.size - dest_offset
        if dest_offset < 0 or window <= 0:
            raise RacerError("invalid destination window")
        if length and length > window:
            raise RacerError("destination is smaller than the range")

        attempts = [
            (
                HOST,
                lambda ok: self._gpu_via_host(
                    request, dest, dest_offset, window, offset, length, if_match, on_page, ok
                ),
            ),
            (
                STREAM,
                lambda ok: self._gpu_via_stream(
                    request, dest, dest_offset, window, offset, length, if_match, on_page, ok
                ),
            ),
        ]
        return self._run_modes(attempts)

    def _gpu_via_host(self, request, dest, dest_offset, window, offset, length, if_match, on_page, ok) -> ReadResult:
        staging = self._take_staging(_dest_device(dest))
        try:
            chunk = staging.size
            if length:
                total = length
            else:
                # Resolve the size once so every chunk reads the same version.
                meta = self.stat(request, if_match=if_match)
                if offset > meta.size:
                    raise UnsatisfiableRange(416)
                total = meta.size - offset
                if_match = meta.etag
                ok()
                if total > window:
                    raise RacerError("destination is smaller than the range")
                if total == 0:
                    return self._rpc(HOST, request, staging.fileno(), 0, chunk, offset, None, if_match, None, ok)
            first_result = None
            pos = 0
            pages = 0
            while pos < total:
                n = min(chunk, total - pos)
                base = offset + pos

                def frame(o: int, size: int, base=base) -> None:
                    dest.copy_from_host(dest_offset + (o - offset), staging.view[o - base : o - base + size])
                    if on_page:
                        on_page(o, size)

                r = self._rpc(HOST, request, staging.fileno(), 0, n, base, n, if_match, frame, ok)
                if first_result is None:
                    first_result = r
                    if_match = r.metadata.etag
                pages += r.pages
                pos += n
            assert first_result is not None
            return ReadResult(first_result.metadata, offset, offset + total, HOST, pages)
        finally:
            self._give_staging(staging)

    def _gpu_via_stream(self, request, dest, dest_offset, window, offset, length, if_match, on_page, ok) -> ReadResult:
        staging = self._take_staging(_dest_device(dest))
        try:

            def write(o: int, piece: memoryview) -> None:
                dest.copy_from_host(dest_offset + (o - offset), piece)

            return self._stream(request, offset, length, if_match, staging.view, write, on_page, window, ok)
        finally:
            self._give_staging(staging)

    # GPU copies ------------------------------------------------------------

    def gpu_copy(
        self,
        source_fd: int,
        source_size: int,
        destination_fd: int,
        destination_size: int,
        length: int,
        *,
        source_offset: int = 0,
        destination_offset: int = 0,
    ) -> None:
        """Copy ``length`` bytes between two exported GPU allocations.

        Both descriptors must be POSIX fds for client-exported CUDA VMM
        allocations (see ``GpuAllocation.export_fd``). The dataplane imports
        them, copies from the source window to the destination window, and
        fences the copy before answering 200. The caller keeps ownership of
        both descriptors; this method never closes them.

        The windows must fit: ``source_offset + length <= source_size`` and
        ``destination_offset + length <= destination_size``. Invalid values
        raise ValueError before any connection is opened. When the source and
        destination windows are in the same allocation they must not overlap;
        an overlapping copy has an undefined result even though the dataplane
        reports done.

        On success the destination window is complete. On GpuCopyUntouched the
        dataplane did not modify the destination, so falling back to
        ``read_into_gpu`` or retrying is safe. On GpuCopyUnknown the copy may
        have run: the destination window contents are unknown and the buffer
        must be retired, not reused or trusted.

        A connection failure before the request is sent (a missing socket or a
        refused connection) raises the usual OSError and leaves the
        destination untouched. A failure while sending the request raises
        GpuCopyUntouched, because the dataplane acts only on a complete head.
        A failure after the head is sent raises GpuCopyUnknown.
        """
        source_fd = _copy_fd("source_fd", source_fd)
        source_size = _copy_integer("source_size", source_size)
        source_offset = _copy_integer("source_offset", source_offset)
        destination_fd = _copy_fd("destination_fd", destination_fd)
        destination_size = _copy_integer("destination_size", destination_size)
        destination_offset = _copy_integer("destination_offset", destination_offset)
        length = _copy_integer("length", length)
        if length == 0:
            raise ValueError("length must be positive")
        if source_offset + length > source_size:
            raise ValueError("source window does not fit the source allocation")
        if destination_offset + length > destination_size:
            raise ValueError("destination window does not fit the destination allocation")

        head = (
            f"POST {wire.GPU_COPY_PATH} HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\n"
            f"Racer-Source-Allocation-Size: {source_size}\r\n"
            f"Racer-Source-Offset: {source_offset}\r\n"
            f"Racer-Destination-Allocation-Size: {destination_size}\r\n"
            f"Racer-Destination-Offset: {destination_offset}\r\n"
            f"Racer-Copy-Length: {length}\r\n"
            "\r\n"
        )
        raw = self._head_bytes(head)
        conn = self._connect()
        try:
            try:
                conn.send_head(raw, [source_fd, destination_fd])
            except (OSError, RacerError) as exc:
                # The dataplane acts only on a complete head, so a partial or
                # failed send submits nothing and leaves the destination as is.
                raise GpuCopyUntouched(
                    0, "racer: gpu-copy request was not sent; the destination is untouched"
                ) from exc
            try:
                h = wire.parse_response_head(conn.read_head())
            except (OSError, RacerError) as exc:
                # The head was sent, so the copy may have run and the
                # destination may be partly written.
                raise GpuCopyUnknown(
                    0, "racer: gpu-copy outcome is unknown; the connection failed after sending the request"
                ) from exc
            self._gpu_copy_result(h)
        finally:
            conn.close()

    def gpu_copy_allocations(
        self,
        source,
        destination,
        length: int,
        *,
        source_offset: int = 0,
        destination_offset: int = 0,
    ) -> None:
        """Copy between objects that expose ``export_fd()`` and ``size``.

        Exported descriptors are new fds, and this method closes them in all
        paths. See ``gpu_copy`` for the window rules and errors. Windows in the
        same allocation must not overlap; an overlapping copy has an undefined
        result even though the dataplane reports done.
        """
        source_fd = source.export_fd()
        try:
            destination_fd = destination.export_fd()
            try:
                self.gpu_copy(
                    source_fd,
                    source.size,
                    destination_fd,
                    destination.size,
                    length,
                    source_offset=source_offset,
                    destination_offset=destination_offset,
                )
            finally:
                os.close(destination_fd)
        finally:
            os.close(source_fd)

    @staticmethod
    def _gpu_copy_result(h: wire.ResponseHead) -> None:
        """Map a gpu-copy response head to success or the matching error."""
        value = h.get("racer-gpu-copy")
        if value is None:
            # A dataplane without the route answers 400 without this header.
            raise GpuCopyUnsupported(0, "racer: dataplane does not implement gpu-copy")
        if value == "unknown":
            raise GpuCopyUnknown(h.status, "racer: gpu-copy outcome is unknown; retire the destination window")
        if value == "done":
            if h.status != 200:
                raise GpuCopyUnknown(h.status, "racer: gpu-copy reported done with an unexpected status")
            try:
                body = wire.decimal(h.get("content-length"))
            except RacerError as exc:
                raise GpuCopyUnknown(h.status, "racer: gpu-copy reported done without an empty body") from exc
            if body != 0:
                raise GpuCopyUnknown(h.status, "racer: gpu-copy reported done with a non-empty body")
            return
        if value == "untouched":
            if h.status == 501:
                raise GpuCopyUnsupported(h.status, "racer: gpu-copy is not available")
            if h.status == 503:
                raise GpuCopyBusy(h.status, "racer: gpu-copy is busy")
            if 400 <= h.status < 500:
                raise GpuCopyRejected(h.status, "racer: gpu-copy request was rejected")
            raise GpuCopyUnknown(h.status, "racer: gpu-copy reported untouched with an unexpected status")
        raise GpuCopyUnknown(h.status, f"racer: gpu-copy returned an unknown state {value!r}")
