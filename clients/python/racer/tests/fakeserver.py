# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""A small fake Racer client-socket server for tests."""

from __future__ import annotations

import array
import fcntl
import os
import socket
import stat
import threading
from dataclasses import dataclass

import racer
import racer._wire as wire
from fakeprefetch import PATH as PREFETCH_PATH
from fakeprefetch import FakePrefetches


@dataclass
class Obj:
    data: bytes
    etag: str = '"v1"'
    content_type: str | None = None
    expires_ms: int = 1_700_000_000_000


@dataclass
class Seen:
    method: str
    target: str
    headers: dict
    fds: int
    fd_kind: str | None = None
    body: bytes = b""


def _wire_integer(value: str | None) -> int:
    """Parse a canonical i64 header value like the dataplane's header parser."""
    if value is None or not value.isascii() or not value.isdigit() or (len(value) > 1 and value[0] == "0"):
        raise ValueError("invalid wire integer")
    n = int(value)
    if n > wire.MAX_WIRE_INTEGER:
        raise ValueError("invalid wire integer")
    return n


class FakeRacer:
    """Serves HEAD, stream Get, host-read, gpu-copy, and prefetch on a Unix socket.

    Prefetch tickets live in self.prefetches (see fakeprefetch.FakePrefetches).

    old=True mimics a dataplane that predates host-read and gpu-copy: host-read
    gets 501 and gpu-copy gets 400 without the Racer-Gpu-Copy header, as the
    object-wire parser rejects paths outside /v1/objects/.

    gpu_copy_outcome forces a copy result: "unsupported" (501), "busy" (503),
    "rejected" (400), "unknown" (500 after writing part of the copy), or
    "disconnect" (close without a response). None copies for real.

    gpu_copy_fn replaces the default pread/pwrite copy with a callback of
    (source_fd, source_offset, destination_fd, destination_offset, length), so
    a real-GPU test can import the exported allocations and copy on device.

    Every gpu-copy request is recorded in self.gpu_copies in arrival order.
    """

    def __init__(self, path: str) -> None:
        self.path = path
        self.objects: dict[str, Obj] = {}
        self.old = False
        self.host_status: int | None = None
        self.truncate = False
        self.gpu_copy_outcome: str | None = None
        self.gpu_copy_fn = None
        self.gpu_copies: list[dict] = []
        self.seen: list[Seen] = []
        self.prefetches = FakePrefetches()
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.bind(path)
        self.sock.listen(16)
        self._stop = False
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._stop = True
        try:
            c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            c.connect(self.path)
            c.close()
        except OSError:
            # The connect only wakes the accept loop; if it fails, the
            # server is already gone or stopping, so there is nothing to do.
            pass
        self._thread.join(5)
        self.sock.close()

    def _serve(self) -> None:
        while not self._stop:
            conn, _ = self.sock.accept()
            if self._stop:
                conn.close()
                return
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    # ------------------------------------------------------------------

    def _recv_head(self, conn):
        buf = b""
        fds: list[int] = []
        while b"\r\n\r\n" not in buf:
            data, anc, flags, _ = conn.recvmsg(65536, socket.CMSG_SPACE(4 * 8), socket.MSG_CMSG_CLOEXEC)
            for level, typ, cdata in anc:
                if level == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                    a = array.array("i")
                    a.frombytes(cdata[: len(cdata) - len(cdata) % 4])
                    fds.extend(a)
            if not data:
                return None, None, fds
            buf += data
        head, _, rest = buf.partition(b"\r\n\r\n")
        return head.decode("utf-8", "surrogateescape"), rest, fds

    @staticmethod
    def _send(conn, status, headers, body=b""):
        lines = [f"HTTP/1.1 {status} X"] + [f"{k}: {v}" for k, v in headers]
        conn.sendall(("\r\n".join(lines) + "\r\n\r\n").encode() + body)

    def _error(self, conn, status, size=None):
        h = [("Content-Length", "0")]
        if status == 405:
            h.append(("Allow", "GET, HEAD, POST"))
        if status == 416:
            h.append(("Content-Range", f"bytes */{size}"))
        self._send(conn, status, h)

    def _handle(self, conn) -> None:
        fds: list[int] = []
        try:
            head, rest, fds = self._recv_head(conn)
            if head is None:
                return
            lines = head.split("\r\n")
            method, target, _ = lines[0].split(" ")
            headers = {}
            for line in lines[1:]:
                k, _, v = line.partition(":")
                headers[k.strip().lower()] = v.strip()
            kind = None
            if len(fds) == 1:
                kind = "regular" if stat.S_ISREG(os.fstat(fds[0]).st_mode) else "other"
            seen = Seen(method, target, headers, len(fds), kind)
            self.seen.append(seen)
            self._dispatch(conn, method, target, headers, fds, seen, rest)
        except OSError:
            pass  # the client went away, as tests for bad frames expect
        finally:
            for fd in fds:
                os.close(fd)
            conn.close()

    def _dispatch(self, conn, method, target, headers, fds, seen, rest):
        path = target.partition("?")[0]
        if headers.get("host") == "racer" and (path == PREFETCH_PATH or path.startswith(PREFETCH_PATH + "/")):
            early = self.prefetches.check_head(method, target, headers)
            if early is not None:
                self._send(conn, *early)
                return
            body = rest or b""
            try:
                want = int(headers.get("content-length", "0"))
            except ValueError:
                want = 0
            want = min(want, self.prefetches.max_body)
            while len(body) < want:
                got = conn.recv(65536)
                if not got:
                    return
                body += got
            seen.body = body
            status, h, payload = self.prefetches.handle(method, target, headers, body)
            self._send(conn, status, h, payload)
            return
        if headers.get("host") == "racer" and path == wire.GPU_COPY_PATH:
            self._gpu_copy(conn, method, headers, fds)
            return
        if headers.get("host") != "racer" or not target.startswith(wire.OBJECT_PREFIX):
            self._error(conn, 400)
            return
        tail = target[len(wire.OBJECT_PREFIX) :]
        key, _, mode = tail.partition("/")
        if mode and mode != "host-read":
            self._error(conn, 400)
            return
        if mode and self.old:
            self._error(conn, 501)
            return
        # Order follows the dataplane: RequestParser::parse
        # (wire/src/object/client.rs), then direct::open_sink and
        # HostSink::open (src/client/direct.rs), then the object read.
        if mode and method != "POST":
            self._error(conn, 405)
            return
        if mode:
            if headers.get("content-length") != "0":
                self._error(conn, 400)
                return
            try:
                off = wire.decimal(headers.get("racer-destination-offset"))
                length = wire.decimal(headers.get("racer-destination-length"))
            except racer.RacerError:
                self._error(conn, 400)
                return
            if length == 0 or off + length > wire.MAX_WIRE_INTEGER:
                self._error(conn, 400)
                return
        if fds and not mode:
            self._error(conn, 400)
            return
        if mode and len(fds) != 1:
            self._error(conn, 400)
            return
        if mode == "host-read" and self.host_status:
            self._error(conn, self.host_status)
            return
        if mode == "host-read":
            flags = fcntl.fcntl(fds[0], fcntl.F_GETFL)
            if seen.fd_kind != "regular" or flags & os.O_ACCMODE == os.O_RDONLY or flags & os.O_APPEND:
                self._error(conn, 400)
                return
        obj = self.objects.get(key)
        if obj is None:
            self._error(conn, 404)
            return
        if "if-match" in headers and headers["if-match"] != obj.etag:
            self._error(conn, 412)
            return
        meta = [("ETag", obj.etag), ("Racer-Expires-At", str(obj.expires_ms))]
        if obj.content_type:
            meta.append(("Racer-Content-Type", obj.content_type))
        size = len(obj.data)
        if method == "HEAD":
            self._send(
                conn, 200, meta + [("Content-Length", str(size)), ("Content-Type", "application/octet-stream")]
            )
            return
        if method != ("POST" if mode else "GET"):
            self._error(conn, 405)
            return
        if not mode and headers.get("content-length", "0") != "0":
            self._error(conn, 400)
            return
        first, end = 0, size
        if "range" in headers:
            spec = headers["range"][len("bytes=") :]
            a, _, b = spec.partition("-")
            first = int(a)
            end = min(size, int(b) + 1) if b else size
            if first >= size and (size > 0 or not mode) or first > size:
                self._error(conn, 416, size)
                return
        pages = wire.page_count(first, end)
        sel = meta + [("Content-Type", "application/octet-stream"), ("Connection", "close")]
        if not mode:
            # A plain GET: the raw range, 206 with Content-Range when ranged.
            h = sel + [("Content-Length", str(end - first))]
            if "range" in headers:
                h.append(("Content-Range", f"bytes {first}-{end - 1}/{size}"))
            self._send(conn, 206 if "range" in headers else 200, h)
            body = obj.data[first:end]
            conn.sendall(body[: len(body) // 2] if self.truncate else body)
            return
        sel += [
            ("Racer-Object-Length", str(size)),
            ("Racer-Range-Start", str(first)),
            ("Racer-Range-End", str(end)),
        ]
        if mode:
            if length < end - first:
                self._error(conn, 400)
                return
            self._send(
                conn,
                200,
                sel
                + [
                    ("Racer-Delivery", "host"),
                    ("Content-Length", str(wire.FRAME_SIZE * (pages + 1))),
                ],
            )
            for f in self._page_frames(first, end):
                chunk = obj.data[f.offset : f.offset + f.length]
                os.pwrite(fds[0], chunk, off + f.offset - first)
                conn.sendall(wire.encode_frame(f.kind, f.number, f.offset, f.length))
            if self.truncate:
                return
            conn.sendall(wire.encode_frame(wire.COMPLETE_FRAME, pages, end - first, 0))
            return

    # GPU copies -----------------------------------------------------------

    def _gpu_copy(self, conn, method, headers, fds) -> None:
        record = {
            "method": method,
            "headers": dict(headers),
            "fds": len(fds),
            "fd_ids": [],
            "status": None,
            "result": None,
        }
        for fd in fds:
            try:
                st = os.fstat(fd)
                record["fd_ids"].append((st.st_dev, st.st_ino))
            except OSError:
                record["fd_ids"].append(None)
        self.gpu_copies.append(record)
        if self.old:
            # The object-wire parser rejects the path before reading headers,
            # so an old dataplane answers 400 without Racer-Gpu-Copy.
            record["status"] = 400
            self._error(conn, 400)
            return
        if self.gpu_copy_outcome == "disconnect":
            return
        try:
            if method != "POST":
                raise ValueError("method")
            if headers.get("content-length") != "0":
                raise ValueError("content-length")
            source_size = _wire_integer(headers.get("racer-source-allocation-size"))
            source_offset = _wire_integer(headers.get("racer-source-offset"))
            destination_size = _wire_integer(headers.get("racer-destination-allocation-size"))
            destination_offset = _wire_integer(headers.get("racer-destination-offset"))
            length = _wire_integer(headers.get("racer-copy-length"))
            if (
                length == 0
                or source_offset + length > source_size
                or destination_offset + length > destination_size
            ):
                raise ValueError("window")
            if len(fds) != 2:
                raise ValueError("fds")
            for fd in fds:
                os.fstat(fd)
        except (OSError, ValueError):
            self._send_gpu_copy(conn, record, 400, "untouched")
            return
        record["length"] = length
        record["source_offset"] = source_offset
        record["destination_offset"] = destination_offset
        outcome = self.gpu_copy_outcome
        if outcome == "unsupported":
            self._send_gpu_copy(conn, record, 501, "untouched")
            return
        if outcome == "busy":
            self._send_gpu_copy(conn, record, 503, "untouched")
            return
        if outcome == "rejected":
            self._send_gpu_copy(conn, record, 400, "untouched")
            return
        if outcome == "unknown":
            try:
                # A partial write makes the outcome observable as unknown.
                self._copy_gpu_bytes(fds[0], source_offset, fds[1], destination_offset, max(1, length // 2))
            except (OSError, ValueError):
                pass
            self._send_gpu_copy(conn, record, 500, "unknown")
            return
        try:
            self._copy_gpu_bytes(fds[0], source_offset, fds[1], destination_offset, length)
        except (OSError, ValueError):
            self._send_gpu_copy(conn, record, 400, "untouched")
            return
        self._send_gpu_copy(conn, record, 200, "done")

    def _copy_gpu_bytes(self, source_fd, source_offset, destination_fd, destination_offset, length) -> None:
        if self.gpu_copy_fn is not None:
            self.gpu_copy_fn(source_fd, source_offset, destination_fd, destination_offset, length)
            return
        data = os.pread(source_fd, length, source_offset)
        if len(data) != length:
            raise ValueError("short read")
        written = os.pwrite(destination_fd, data, destination_offset)
        if written != length:
            raise ValueError("short write")

    def _send_gpu_copy(self, conn, record, status, value) -> None:
        record["status"] = status
        record["result"] = value
        self._send(conn, status, [("Content-Length", "0"), ("Racer-Gpu-Copy", value)])

    @staticmethod
    def _page_frames(first, end):
        if end <= first:
            return
        n = first // wire.PAGE_SIZE
        o = first
        while o < end:
            e = min(end, (n + 1) * wire.PAGE_SIZE)
            yield wire.Frame(wire.PAGE_FRAME, n, o, e - o)
            n += 1
            o = e
