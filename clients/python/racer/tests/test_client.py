# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import os

import pytest
from conftest import FakeGpu
from fakeserver import Obj

import racer
import racer._wire as wire
import racer.client

DATA = bytes(range(256)) * 50  # 12800 bytes: 4 pages of 4096 (last partial)


def add(server, data=DATA, etag='"v1"', name="obj"):
    req = racer.Request(racer.object_request("bucket", name).key)
    server.objects[req.hex] = Obj(data, etag, "text/plain")
    return req


def client(server, **kw):
    kw.setdefault("staging_bytes", 3 * 4096)
    return racer.Client(socket_path=server.path, **kw)


def test_socket_path(monkeypatch):
    monkeypatch.delenv("RACER_SOCKET", raising=False)
    assert racer.socket_path_for("c1") == "/run/racer/c1/client/socket"
    assert racer.socket_path_for("c1", "/x") == "/x"
    monkeypatch.setenv("RACER_SOCKET", "/env")
    assert racer.socket_path_for("c1") == "/env"
    monkeypatch.delenv("RACER_SOCKET")
    with pytest.raises(racer.RacerError):
        racer.socket_path_for(None)
    with pytest.raises(racer.RacerError):
        racer.socket_path_for("a/b")


def test_stat(server):
    req = add(server)
    m = client(server).stat(req)
    assert (m.etag, m.size, m.content_type, m.expires_at_ms) == ('"v1"', len(DATA), "text/plain", 1_700_000_000_000)
    seen = server.seen[-1]
    assert seen.method == "HEAD" and seen.headers["host"] == "racer"
    assert seen.headers["racer-metadata"] == req.metadata if req.metadata else True
    with pytest.raises(racer.VersionUnavailable):
        client(server).stat(req, if_match='"v2"')
    with pytest.raises(racer.NotFound):
        client(server).stat(racer.Request(b"\0" * 32))


def test_stream_read_full_and_range(server):
    req = add(server)
    c = client(server)
    assert c.read(req) == DATA
    seen = server.seen[-1]
    assert seen.method == "GET"
    assert "range" not in seen.headers and "content-length" not in seen.headers
    assert not any("credits" in name for name in seen.headers)
    assert c.read(req, offset=100, length=5000) == DATA[100:5100]
    assert server.seen[-1].headers["range"] == "bytes=100-5099"
    assert c.read(req, offset=5000) == DATA[5000:]
    assert server.seen[-1].headers["range"] == "bytes=5000-"


def test_stream_empty_object(server):
    req = add(server, data=b"")
    assert client(server).read(req) == b""


def test_stream_short_object_is_unsatisfiable(server):
    req = add(server)
    with pytest.raises(racer.UnsatisfiableRange):
        client(server).read(req, offset=len(DATA) - 10, length=100)
    with pytest.raises(racer.UnsatisfiableRange):
        client(server).read(req, offset=len(DATA) + 1)


def test_stream_reports_each_page(server):
    req = add(server)
    pages = []
    out = bytearray()
    c = client(server)
    r = c._stream(
        req, 100, None, None, memoryview(bytearray(1000)), lambda o, piece: out.extend(piece), lambda o, n: pages.append((o, n))
    )
    assert bytes(out) == DATA[100:] and (r.first, r.end, r.pages) == (100, len(DATA), 4)
    assert pages == [(100, 3996), (4096, 4096), (8192, 4096), (12288, 512)]


def test_stream_truncated(server):
    req = add(server)
    server.truncate = True
    with pytest.raises(racer.TruncatedError):
        client(server).read(req)


def test_if_match_sent(server):
    req = add(server)
    assert client(server).read(req, if_match='"v1"') == DATA
    assert server.seen[-1].headers["if-match"] == '"v1"'
    with pytest.raises(racer.VersionUnavailable):
        client(server).read(req, if_match='"v0"')
    with pytest.raises(racer.RacerError):
        client(server).read(req, if_match="unquoted")


def test_host_read_passes_memfd(server):
    req = add(server)
    pages = []
    with racer.HostBuffer(len(DATA) + 10) as buf:
        r = client(server).read_into_host(req, buf, 10, on_page=lambda o, n: pages.append((o, n)))
        assert r.delivery == racer.HOST and r.pages == 4
        assert bytes(buf.view[10:]) == DATA
    seen = server.seen[-1]
    assert seen.target.endswith("/host-read")
    assert seen.fds == 1 and seen.fd_kind == "regular"
    assert seen.headers["racer-destination-offset"] == "10"
    assert seen.headers["racer-destination-length"] == str(len(DATA))
    assert "racer-allocation-size" not in seen.headers
    assert pages == [(0, 4096), (4096, 4096), (8192, 4096), (12288, 512)]


def test_host_buffer_is_sealed_against_shrinking():
    import fcntl

    with racer.HostBuffer(4096) as buf:
        seals = fcntl.fcntl(buf.fileno(), getattr(fcntl, "F_GET_SEALS", 1034))
        assert seals & getattr(fcntl, "F_SEAL_SHRINK", 0x0002)
        with pytest.raises(OSError):
            os.ftruncate(buf.fileno(), 1)
        os.pwrite(buf.fileno(), b"x", 0)
        assert bytes(buf.view[:1]) == b"x"


def test_host_read_range(server):
    req = add(server)
    with racer.HostBuffer(5000) as buf:
        r = client(server).read_into_host(req, buf, offset=4000, length=5000)
        assert (r.first, r.end) == (4000, 9000)
        assert bytes(buf.view) == DATA[4000:9000]


def test_old_dataplane_falls_back_to_stream_and_remembers(server):
    req = add(server)
    server.old = True
    c = client(server)
    with racer.HostBuffer(len(DATA)) as buf:
        r = c.read_into_host(req, buf)
        assert r.delivery == racer.STREAM
        assert bytes(buf.view) == DATA
        assert c.mode_state(racer.HOST) == "unsupported"
        n = len(server.seen)
        r = c.read_into_host(req, buf)
        assert r.delivery == racer.STREAM
        # The second read goes straight to stream mode.
        assert len(server.seen) == n + 1 and "/host-read" not in server.seen[-1].target


def test_missing_object_does_not_disable_mode(server):
    c = client(server)
    with racer.HostBuffer(10) as buf:
        with pytest.raises(racer.NotFound):
            c.read_into_host(racer.Request(b"\1" * 32), buf)
    assert c.mode_state(racer.HOST) is None


def test_supported_mode_errors_are_not_fallbacks(server):
    req = add(server)
    c = client(server)
    with racer.HostBuffer(len(DATA)) as buf:
        c.read_into_host(req, buf)
        assert c.mode_state(racer.HOST) == "supported"
        server.host_status = 400
        with pytest.raises(racer.StatusError):
            c.read_into_host(req, buf)


def test_plain_buffer_uses_stream(server):
    req = add(server)
    out = bytearray(len(DATA))
    r = client(server).read_into_host(req, out)
    assert r.delivery == racer.STREAM and bytes(out) == DATA
    assert server.seen[-1].fds == 0


def test_destination_too_small(server):
    req = add(server)
    with racer.HostBuffer(100) as buf:
        # host-read rejects this destination with 400. That is a request
        # error, not a statement about mode support, so it is raised.
        c = client(server)
        with pytest.raises(racer.StatusError) as exc:
            c.read_into_host(req, buf)
        assert exc.value.status == 400
        assert c.mode_state(racer.HOST) is None
    out = bytearray(100)
    with pytest.raises(racer.RacerError):
        client(server).read_into_host(req, out)


def test_read_into_gpu_uses_host_read_without_gpu_probe(server):
    # The destination exports a descriptor, but the client must not send a
    # gpu-read request: the dataplane removed that route.
    req = add(server)
    g = FakeGpu(len(DATA))
    pages = []
    try:
        c = client(server)
        r = c.read_into_gpu(req, g, on_page=lambda o, n: pages.append((o, n)))
        assert r.delivery == racer.HOST and (r.first, r.end, r.pages) == (0, len(DATA), 4)
        assert g.read(0, len(DATA)) == DATA
        assert g.copies == 4 and g.exports == 0
        assert c.mode_state(racer.HOST) == "supported"
        assert pages == [(0, 4096), (4096, 4096), (8192, 4096), (12288, 512)]
        reads = [s for s in server.seen if s.target.endswith("/host-read")]
        # Staging holds 3 pages, so the object takes two host-reads.
        assert len(reads) == 2 and reads[1].headers["if-match"] == '"v1"'
        assert not any("/gpu-read" in s.target for s in server.seen)
    finally:
        g.close()


def test_read_into_gpu_falls_back_to_stream_on_old_dataplane(server):
    req = add(server)
    server.old = True
    g = FakeGpu(len(DATA))
    try:
        c = client(server)
        r = c.read_into_gpu(req, g, offset=10, length=9000)
        assert r.delivery == racer.STREAM
        assert g.read(0, 9000) == DATA[10:9010]
        assert c.mode_state(racer.HOST) == "unsupported"
        assert not any("/gpu-read" in s.target for s in server.seen)
    finally:
        g.close()


def test_gpu_read_api_is_removed():
    assert not hasattr(racer, "GPU")
    assert not hasattr(racer.Client, "gpu_read")


def test_modes_remembered_per_client(server):
    req = add(server)
    server.old = True
    first, second = client(server), client(server)
    with racer.HostBuffer(len(DATA)) as buf:
        assert first.read_into_host(req, buf).delivery == racer.STREAM
        assert first.mode_state(racer.HOST) == "unsupported"
        # A second Client on the same socket probes independently.
        assert second.mode_state(racer.HOST) is None
        assert second.read_into_host(req, buf).delivery == racer.STREAM
        assert second.mode_state(racer.HOST) == "unsupported"
        # Each Client goes straight to stream once it knows.
        n = len(server.seen)
        assert first.read_into_host(req, buf).delivery == racer.STREAM
        assert len(server.seen) == n + 1


def test_send_fd_with_head(server):
    """The descriptor arrives with the head even when nothing else is sent."""
    req = add(server)
    with racer.HostBuffer(len(DATA)) as buf:
        c = client(server)
        c.host_read(req, buf.fileno(), 0, len(DATA))
        assert server.seen[-1].fds == 1
        assert bytes(buf.view) == DATA
    # Our copy of the descriptor is still open and owned by the caller.
    fd = os.memfd_create("x")
    c.host_read(req, fd, 0, len(DATA))
    os.fstat(fd)
    os.close(fd)


def test_read_into_gpu_window_check(server):
    req = add(server)
    g = FakeGpu(100)
    try:
        with pytest.raises(racer.RacerError):
            client(server).read_into_gpu(req, g, 50, length=60)
    finally:
        g.close()


def test_frame_sequence_rules(small_pages):
    s = wire.Sequence(100, 9000)
    with pytest.raises(racer.ProtocolError):
        s.accept(wire.Frame(1, 0, 0, 4096))  # starts before range
    s = wire.Sequence(100, 9000)
    s.accept(wire.Frame(1, 0, 100, 3996))
    with pytest.raises(racer.ProtocolError):
        s.accept(wire.Frame(1, 2, 8192, 808))  # skipped a page
    s = wire.Sequence(100, 9000)
    s.accept(wire.Frame(1, 0, 100, 3996))
    s.accept(wire.Frame(1, 1, 4096, 4096))
    with pytest.raises(racer.ProtocolError):
        s.accept(wire.Frame(2, 3, 8900, 0))  # completion too early
    s.accept(wire.Frame(1, 2, 8192, 808))
    with pytest.raises(racer.ProtocolError):
        s.accept(wire.Frame(2, 3, 8900, 1))  # nonzero length
    s.accept(wire.Frame(2, 3, 8900, 0))
    with pytest.raises(racer.ProtocolError):
        s.accept(wire.Frame(2, 3, 8900, 0))  # after completion
    assert wire.decode_frame(wire.encode_frame(1, 2, 3, 4)) == wire.Frame(1, 2, 3, 4)


def test_decimal():
    assert wire.decimal("0") == 0
    for bad in ["", "01", "-1", "1a", "9" * 20, str(1 << 63)]:
        with pytest.raises(racer.ProtocolError):
            wire.decimal(bad)


def test_response_head_parsing():
    h = wire.parse_response_head(b"HTTP/1.1 200 OK\r\nETag: \"a\"\r\nConnection: keep-alive, close\r\n\r\n")
    assert h.status == 200 and h.get("ETag") == '"a"' and wire.connection_close(h)
    with pytest.raises(racer.ProtocolError):
        wire.parse_response_head(b"HTTP/1.1 200 OK\r\nETag: a\r\nETag: b\r\n\r\n")
    with pytest.raises(racer.ProtocolError):
        wire.parse_response_head(b"HTTP/1.0 200 OK\r\n\r\n")
    with pytest.raises(racer.ProtocolError):
        wire.check_error_status(wire.parse_response_head(b"HTTP/1.1 404 N\r\nContent-Length: 3\r\n\r\n"))
    with pytest.raises(racer.ProtocolError):
        wire.check_error_status(wire.parse_response_head(b"HTTP/1.1 416 N\r\nContent-Length: 0\r\n\r\n"))


class FakeClock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now


def test_unsupported_mode_expires_after_retry_interval(server):
    req = add(server)
    server.old = True
    clock = FakeClock()
    c = client(server, mode_retry_seconds=60, clock=clock)
    with racer.HostBuffer(len(DATA)) as buf:
        assert c.read_into_host(req, buf).delivery == racer.STREAM
        assert c.mode_state(racer.HOST) == "unsupported"
        clock.now += 59
        assert c.mode_state(racer.HOST) == "unsupported"
        # The dataplane is upgraded; after the interval host-read is retried.
        server.old = False
        clock.now += 1
        assert c.mode_state(racer.HOST) is None
        assert c.read_into_host(req, buf).delivery == racer.HOST
        assert c.mode_state(racer.HOST) == "supported"


def test_unsupported_mode_without_expiry(server):
    req = add(server)
    server.old = True
    clock = FakeClock()
    c = client(server, mode_retry_seconds=None, clock=clock)
    with racer.HostBuffer(len(DATA)) as buf:
        c.read_into_host(req, buf)
    clock.now += 1e9
    assert c.mode_state(racer.HOST) == "unsupported"


def test_negative_retry_rejected(server):
    with pytest.raises(racer.RacerError):
        client(server, mode_retry_seconds=-1)


def test_fallback_warns_once_per_transition(server, caplog):
    req = add(server)
    server.old = True
    g = FakeGpu(len(DATA))
    clock = FakeClock()
    try:
        c = client(server, mode_retry_seconds=10, clock=clock)
        with caplog.at_level("WARNING", logger="racer.client"):
            for _ in range(3):
                assert c.read_into_gpu(req, g).delivery == racer.STREAM
        warns = [r for r in caplog.records if r.levelname == "WARNING"]
        assert len(warns) == 1
        msg = warns[0].getMessage()
        assert "host-read" in msg and "status 501" in msg and "stream mode" in msg
        # After expiry the mode is retried; a second refusal warns again.
        clock.now += 10
        caplog.clear()
        with caplog.at_level("WARNING", logger="racer.client"):
            c.read_into_gpu(req, g)
            c.read_into_gpu(req, g)
        assert len([r for r in caplog.records if r.levelname == "WARNING"]) == 1
    finally:
        g.close()


def gpu_memfd(size, data=b""):
    fd = os.memfd_create("racer-test-gpu-copy")
    os.ftruncate(fd, size)
    if data:
        os.pwrite(fd, data, 0)
    return fd


def test_gpu_copy_copies_exact_window_and_keeps_fds(server):
    src_data = bytes(range(256)) * 40
    source = gpu_memfd(16384, src_data)
    destination = gpu_memfd(32768, bytes([0xAA]) * 32768)
    try:
        client(server).gpu_copy(
            source,
            16384,
            destination,
            32768,
            5000,
            source_offset=100,
            destination_offset=4096,
        )
        got = os.pread(destination, 32768, 0)
        assert got[:4096] == bytes([0xAA]) * 4096
        assert got[4096:9096] == src_data[100:5100]
        assert got[9096:] == bytes([0xAA]) * (32768 - 9096)
        # The caller's descriptors are still open and owned by the caller.
        os.fstat(source)
        os.fstat(destination)
        seen = server.seen[-1]
        assert seen.method == "POST" and seen.target == "/v1/gpu-copies"
        assert seen.fds == 2
        assert seen.headers["content-length"] == "0"
        assert seen.headers["racer-source-allocation-size"] == "16384"
        assert seen.headers["racer-source-offset"] == "100"
        assert seen.headers["racer-destination-allocation-size"] == "32768"
        assert seen.headers["racer-destination-offset"] == "4096"
        assert seen.headers["racer-copy-length"] == "5000"
        (record,) = server.gpu_copies
        assert record["result"] == "done" and record["status"] == 200
        assert record["fd_ids"] == [
            (os.fstat(source).st_dev, os.fstat(source).st_ino),
            (os.fstat(destination).st_dev, os.fstat(destination).st_ino),
        ]
    finally:
        os.close(source)
        os.close(destination)


@pytest.mark.parametrize(
    "outcome, exc_type, status",
    [
        ("unsupported", racer.GpuCopyUnsupported, 501),
        ("busy", racer.GpuCopyBusy, 503),
        ("rejected", racer.GpuCopyRejected, 400),
    ],
)
def test_gpu_copy_untouched_errors(server, outcome, exc_type, status):
    source = gpu_memfd(4096, bytes(range(256)) * 16)
    destination = gpu_memfd(8192, bytes([0xBB]) * 8192)
    server.gpu_copy_outcome = outcome
    try:
        with pytest.raises(exc_type) as info:
            client(server).gpu_copy(source, 4096, destination, 8192, 1000, source_offset=10, destination_offset=100)
        assert isinstance(info.value, racer.GpuCopyUntouched)
        assert not isinstance(info.value, racer.GpuCopyUnknown)
        assert info.value.status == status
        assert os.pread(destination, 8192, 0) == bytes([0xBB]) * 8192
        os.fstat(source)
        os.fstat(destination)
    finally:
        os.close(source)
        os.close(destination)


def test_gpu_copy_old_dataplane_without_header_is_unsupported(server):
    source = gpu_memfd(4096, bytes(range(256)) * 16)
    destination = gpu_memfd(8192, bytes([0xCC]) * 8192)
    server.old = True
    try:
        with pytest.raises(racer.GpuCopyUnsupported) as info:
            client(server).gpu_copy(source, 4096, destination, 8192, 1000)
        assert isinstance(info.value, racer.GpuCopyUntouched)
        assert info.value.status == 0
        assert os.pread(destination, 8192, 0) == bytes([0xCC]) * 8192
        assert server.gpu_copies[-1]["status"] == 400
        assert server.gpu_copies[-1]["result"] is None
        os.fstat(source)
        os.fstat(destination)
    finally:
        os.close(source)
        os.close(destination)


def test_gpu_copy_unknown_reports_a_partial_write(server):
    source_data = bytes(range(256)) * 16
    source = gpu_memfd(4096, source_data)
    destination = gpu_memfd(8192, bytes([0xDD]) * 8192)
    server.gpu_copy_outcome = "unknown"
    try:
        with pytest.raises(racer.GpuCopyUnknown) as info:
            client(server).gpu_copy(source, 4096, destination, 8192, 1000, source_offset=100, destination_offset=200)
        assert not isinstance(info.value, racer.GpuCopyUntouched)
        assert isinstance(info.value, racer.GpuCopyError)
        assert info.value.status == 500
        got = os.pread(destination, 8192, 0)
        # The fake server wrote the first half of the window before failing.
        assert got[200:700] == source_data[100:600]
        assert got[700:1200] == bytes([0xDD]) * 500
        os.fstat(source)
        os.fstat(destination)
    finally:
        os.close(source)
        os.close(destination)


def test_gpu_copy_disconnect_is_unknown(server):
    source = gpu_memfd(4096, bytes(range(256)) * 16)
    destination = gpu_memfd(8192, bytes([0xEE]) * 8192)
    server.gpu_copy_outcome = "disconnect"
    try:
        with pytest.raises(racer.GpuCopyUnknown) as info:
            client(server).gpu_copy(source, 4096, destination, 8192, 1000)
        assert not isinstance(info.value, racer.GpuCopyUntouched)
        assert info.value.status == 0
        assert os.pread(destination, 8192, 0) == bytes([0xEE]) * 8192
        os.fstat(source)
        os.fstat(destination)
    finally:
        os.close(source)
        os.close(destination)


def test_gpu_copy_exception_hierarchy():
    assert issubclass(racer.GpuCopyError, racer.RacerError)
    assert issubclass(racer.GpuCopyUntouched, racer.GpuCopyError)
    for cls in (racer.GpuCopyUnsupported, racer.GpuCopyBusy, racer.GpuCopyRejected):
        assert issubclass(cls, racer.GpuCopyUntouched)
        assert not issubclass(cls, racer.GpuCopyUnknown)
    assert issubclass(racer.GpuCopyUnknown, racer.GpuCopyError)
    assert not issubclass(racer.GpuCopyUnknown, racer.GpuCopyUntouched)


@pytest.mark.parametrize(
    "status, headers",
    [
        (200, {"racer-gpu-copy": "untouched", "content-length": "0"}),
        (500, {"racer-gpu-copy": "untouched", "content-length": "0"}),
        (400, {"racer-gpu-copy": "done", "content-length": "0"}),
        (200, {"racer-gpu-copy": "done", "content-length": "3"}),
        (200, {"racer-gpu-copy": "done"}),
        (200, {"racer-gpu-copy": "wat", "content-length": "0"}),
        (400, {"racer-gpu-copy": "unknown", "content-length": "0"}),
    ],
)
def test_gpu_copy_inconsistent_responses_are_unknown(status, headers):
    with pytest.raises(racer.GpuCopyUnknown):
        racer.client.Client._gpu_copy_result(wire.ResponseHead(status, headers))


def test_gpu_copy_result_mapping():
    done = wire.ResponseHead(200, {"racer-gpu-copy": "done", "content-length": "0"})
    assert racer.client.Client._gpu_copy_result(done) is None
    with pytest.raises(racer.GpuCopyUnsupported):
        racer.client.Client._gpu_copy_result(wire.ResponseHead(400, {"content-length": "0"}))
    with pytest.raises(racer.GpuCopyUnsupported) as info:
        racer.client.Client._gpu_copy_result(
            wire.ResponseHead(501, {"racer-gpu-copy": "untouched", "content-length": "0"})
        )
    assert info.value.status == 501
    with pytest.raises(racer.GpuCopyBusy) as info:
        racer.client.Client._gpu_copy_result(
            wire.ResponseHead(503, {"racer-gpu-copy": "untouched", "content-length": "0"})
        )
    assert info.value.status == 503
    for status in (400, 404, 405, 431):
        with pytest.raises(racer.GpuCopyRejected) as info:
            racer.client.Client._gpu_copy_result(
                wire.ResponseHead(status, {"racer-gpu-copy": "untouched", "content-length": "0"})
            )
        assert info.value.status == status


@pytest.mark.parametrize(
    "changes",
    [
        {"source_fd": -1},
        {"source_fd": "3"},
        {"source_fd": True},
        {"source_fd": 1 << 40},
        {"source_size": -1},
        {"source_size": "4096"},
        {"destination_fd": None},
        {"destination_size": -1},
        {"length": 0},
        {"length": -1},
        {"length": 1.5},
        {"source_offset": -1},
        {"destination_offset": -1},
        {"source_offset": 100, "length": 901},
        {"destination_offset": 100, "length": 901},
        {"source_size": (1 << 63) - 1, "length": 1 << 63},
        {"source_size": 1 << 63},
        {"source_size": 1 << 64},
    ],
)
def test_gpu_copy_validation_raises_before_connecting(server, changes):
    source = gpu_memfd(4096)
    destination = gpu_memfd(4096)
    args = {
        "source_fd": source,
        "source_size": 1000,
        "destination_fd": destination,
        "destination_size": 1000,
        "length": 900,
        "source_offset": 100,
        "destination_offset": 100,
    }
    args.update(changes)
    before = len(server.seen)
    try:
        with pytest.raises(ValueError):
            client(server).gpu_copy(**args)
        assert len(server.seen) == before
        os.fstat(source)
        os.fstat(destination)
    finally:
        os.close(source)
        os.close(destination)


def test_gpu_copy_connect_failure_is_a_normal_error(tmp_path):
    source = gpu_memfd(4096)
    destination = gpu_memfd(4096)
    try:
        c = racer.Client(socket_path=str(tmp_path / "missing"))
        with pytest.raises(OSError):
            c.gpu_copy(source, 4096, destination, 4096, 100)
        os.fstat(source)
        os.fstat(destination)
    finally:
        os.close(source)
        os.close(destination)


def test_gpu_copy_send_failure_is_untouched(server, monkeypatch):
    def send_head(self, head, fds=None):
        raise OSError("send failed")

    monkeypatch.setattr(racer.client._Conn, "send_head", send_head)
    source = gpu_memfd(4096, bytes([0x11]) * 4096)
    destination = gpu_memfd(4096, bytes([0x22]) * 4096)
    try:
        with pytest.raises(racer.GpuCopyUntouched) as info:
            client(server).gpu_copy(source, 4096, destination, 4096, 100)
        assert not isinstance(info.value, racer.GpuCopyUnknown)
        assert info.value.status == 0
        assert os.pread(destination, 4096, 0) == bytes([0x22]) * 4096
        assert server.gpu_copies == []
    finally:
        os.close(source)
        os.close(destination)


class TrackedGpu(FakeGpu):
    def __init__(self, size):
        super().__init__(size)
        self.exported = []

    def export_fd(self):
        fd = super().export_fd()
        self.exported.append(fd)
        return fd


@pytest.mark.parametrize("outcome", [None, "unsupported", "unknown"])
def test_gpu_copy_allocations_closes_exported_fds(server, outcome):
    payload = bytes(range(256)) * 8
    source = TrackedGpu(4096)
    destination = TrackedGpu(4096)
    source.copy_from_host(0, payload)
    destination.copy_from_host(0, bytes([0xF0]) * 4096)
    server.gpu_copy_outcome = outcome
    try:
        c = client(server)
        if outcome is None:
            c.gpu_copy_allocations(source, destination, 1000, source_offset=10, destination_offset=20)
            assert destination.read(20, 1000) == payload[10:1010]
        else:
            exc = racer.GpuCopyUnsupported if outcome == "unsupported" else racer.GpuCopyUnknown
            with pytest.raises(exc):
                c.gpu_copy_allocations(source, destination, 1000)
        assert source.exports == 1 and destination.exports == 1
        for allocation in (source, destination):
            for fd in allocation.exported:
                with pytest.raises(OSError):
                    os.fstat(fd)
            os.fstat(allocation.fd)
    finally:
        source.close()
        destination.close()


def test_gpu_copy_allocations_closes_source_when_destination_export_fails(server):
    class BadDestination:
        size = 4096

        def export_fd(self):
            raise RuntimeError("no export")

    source = TrackedGpu(4096)
    try:
        with pytest.raises(RuntimeError, match="no export"):
            client(server).gpu_copy_allocations(source, BadDestination(), 100)
        assert source.exports == 1
        for fd in source.exported:
            with pytest.raises(OSError):
                os.fstat(fd)
        os.fstat(source.fd)
        assert server.gpu_copies == []
    finally:
        source.close()


def test_host_to_stream_fallback_warns_with_reason(server, caplog):
    req = add(server)
    server.old = True
    c = client(server)
    with racer.HostBuffer(len(DATA)) as buf, caplog.at_level("WARNING", logger="racer.client"):
        c.read_into_host(req, buf)
        c.read_into_host(req, buf)
    warns = [r.getMessage() for r in caplog.records if r.levelname == "WARNING"]
    assert len(warns) == 1
    assert "host-read" in warns[0] and "status 501" in warns[0] and "stream mode" in warns[0]
