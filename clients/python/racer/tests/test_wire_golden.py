# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Golden bytes shared with the dataplane.

Sources: the dataplane's client wire module (RequestParser::parse,
get_head, direct_head, frame) and its tests.
"""

import array
import fcntl
import os
import socket

import pytest

import racer
import racer._wire as wire

KEY = "ab" * 32


def test_frame_layout_matches_rust_frame():
    # frame(kind, number, offset, length): u8, u64 BE, u64 BE, u32 BE.
    raw = wire.encode_frame(1, 0x0102030405060708, 0x1112131415161718, 0x21222324)
    assert raw == bytes([1, 1, 2, 3, 4, 5, 6, 7, 8, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x21, 0x22, 0x23, 0x24])
    # Direct completion is frame(2, pages, sent, 0).
    assert wire.decode_frame(wire.encode_frame(2, 3, 2 * wire.PAGE_SIZE + 5, 0)) == wire.Frame(2, 3, 2 * wire.PAGE_SIZE + 5, 0)


def _capture(mode, call):
    """Run one RPC against a socketpair-like listener and return head bytes and fds."""
    import tempfile
    import threading

    d = tempfile.mkdtemp(dir=os.environ.get("TMPDIR"))
    path = os.path.join(d, "s")
    lst = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    lst.bind(path)
    lst.listen(1)
    got = {}

    def serve():
        conn, _ = lst.accept()
        # The first recvmsg must carry the descriptor with the first head bytes.
        data, anc, _, _ = conn.recvmsg(65536, socket.CMSG_SPACE(4 * 8))
        fds = array.array("i")
        for level, typ, cdata in anc:
            if level == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                fds.frombytes(cdata[: len(cdata) - len(cdata) % 4])
        while b"\r\n\r\n" not in data:
            data += conn.recv(65536)
        got["head"] = data
        got["flags"] = [fcntl.fcntl(fd, fcntl.F_GETFL) for fd in fds]
        for fd in fds:
            os.close(fd)
        conn.sendall(b"HTTP/1.1 501 X\r\nContent-Length: 0\r\n\r\n")
        conn.close()

    t = threading.Thread(target=serve)
    t.start()
    c = racer.Client(socket_path=path)
    with pytest.raises(racer.StatusError):
        call(c)
    t.join(5)
    lst.close()
    os.unlink(path)
    os.rmdir(d)
    return got


def test_host_read_request_bytes():
    req = racer.Request(bytes.fromhex(KEY))
    with racer.HostBuffer(4196) as buf:
        got = _capture(
            "host",
            lambda c: c.host_read(req, buf.fileno(), 4096, 100, offset=1, length=3, if_match='"v1"'),
        )
    assert got["head"] == (
        f"POST /v1/objects/{KEY}/host-read HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\n"
        'Range: bytes=1-3\r\nIf-Match: "v1"\r\n'
        "Racer-Destination-Offset: 4096\r\nRacer-Destination-Length: 100\r\n\r\n"
    ).encode()
    # HostSink::open needs a writable, non-append descriptor.
    (flags,) = got["flags"]
    assert flags & os.O_ACCMODE == os.O_RDWR and not flags & os.O_APPEND


def test_direct_head_from_rust_is_accepted():
    # direct_head for a 3-byte range of an object of 2 pages + 5 bytes:
    # the Get head with Content-Length 21 * (pages + 1) and Racer-Delivery
    # inserted before Connection.
    length = 2 * wire.PAGE_SIZE + 5
    raw = (
        'HTTP/1.1 200 OK\r\nETag: "v1"\r\nRacer-Expires-At: 1700000000000\r\n'
        "Content-Type: application/octet-stream\r\nRacer-Object-Length: %d\r\n"
        "Racer-Range-Start: 3\r\nRacer-Range-End: 6\r\nContent-Length: 42\r\n"
        "Racer-Delivery: host\r\nConnection: close\r\n\r\n" % length
    ).encode()
    h = wire.parse_response_head(raw)
    import racer.client

    meta, first, end = racer.client.Client._check_selection(h, 3, 3, None)
    assert (meta.size, first, end) == (length, 3, 6)
    assert wire.decimal(h.get("content-length")) == wire.FRAME_SIZE * (wire.page_count(first, end) + 1)
    seq = wire.Sequence(first, end)
    seq.accept(wire.decode_frame(wire.encode_frame(1, 0, 3, 3)))
    seq.accept(wire.decode_frame(wire.encode_frame(2, 1, 3, 0)))
    assert seq.complete


def _capture_gpu_copy(tmp_path, call):
    """Run a gpu-copy against a listener and return its head bytes and fd data."""
    import threading

    path = str(tmp_path / "gpu-copy")
    lst = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    lst.bind(path)
    lst.listen(1)
    got = {}

    def serve():
        conn, _ = lst.accept()
        buf = b""
        fds = []
        while b"\r\n\r\n" not in buf:
            data, anc, _, _ = conn.recvmsg(65536, socket.CMSG_SPACE(4 * 8))
            for level, typ, cdata in anc:
                if level == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                    a = array.array("i")
                    a.frombytes(cdata[: len(cdata) - len(cdata) % 4])
                    fds.extend(a)
            if not data:
                break
            buf += data
        got["head"] = buf
        got["fd_data"] = [os.pread(fd, 8, 0) for fd in fds]
        for fd in fds:
            os.close(fd)
        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nRacer-Gpu-Copy: done\r\nConnection: close\r\n\r\n")
        conn.close()

    t = threading.Thread(target=serve)
    t.start()
    call(racer.Client(socket_path=path))
    t.join(5)
    lst.close()
    return got


def test_gpu_copy_request_bytes(tmp_path):
    source = os.memfd_create("golden-source")
    os.ftruncate(source, 64)
    os.pwrite(source, b"SOURCE!!", 0)
    destination = os.memfd_create("golden-destination")
    os.ftruncate(destination, 128)
    os.pwrite(destination, b"DESTINAT", 0)
    try:
        got = _capture_gpu_copy(
            tmp_path,
            lambda c: c.gpu_copy(source, 64, destination, 128, 16, source_offset=4, destination_offset=8),
        )
        assert got["head"] == (
            "POST /v1/gpu-copies HTTP/1.1\r\nHost: racer\r\nContent-Length: 0\r\n"
            "Racer-Source-Allocation-Size: 64\r\nRacer-Source-Offset: 4\r\n"
            "Racer-Destination-Allocation-Size: 128\r\nRacer-Destination-Offset: 8\r\n"
            "Racer-Copy-Length: 16\r\n\r\n"
        ).encode()
        # Both descriptors ride on the head in source, destination order.
        assert got["fd_data"] == [b"SOURCE!!", b"DESTINAT"]
        os.fstat(source)
        os.fstat(destination)
    finally:
        os.close(source)
        os.close(destination)


def test_get_request_bytes():
    req = racer.Request(bytes.fromhex(KEY))
    got = _capture("stream", lambda c: c.read(req, offset=1, length=3, if_match='"v1"'))
    assert got["head"] == (
        f"GET /v1/objects/{KEY} HTTP/1.1\r\nHost: racer\r\n" 'Range: bytes=1-3\r\nIf-Match: "v1"\r\n\r\n'
    ).encode()
    assert got["flags"] == []


def test_get_heads_from_rust_are_accepted():
    # get_head: 206 with Content-Range for a ranged read, 200 for the whole object.
    length = 2 * wire.PAGE_SIZE + 5
    ranged = (
        'HTTP/1.1 206 Partial Content\r\nETag: "v1"\r\nRacer-Expires-At: 1700000000000\r\n'
        "Content-Type: application/octet-stream\r\nContent-Range: bytes 3-5/%d\r\n"
        "Content-Length: 3\r\nConnection: close\r\n\r\n" % length
    ).encode()
    import racer.client

    meta, first, end = racer.client.Client._check_get(wire.parse_response_head(ranged), 3, 3, None)
    assert (meta.size, first, end) == (length, 3, 6)
    whole = (
        'HTTP/1.1 200 OK\r\nETag: "v1"\r\nRacer-Expires-At: 1700000000000\r\n'
        "Content-Type: application/octet-stream\r\nContent-Length: 7\r\nConnection: close\r\n\r\n"
    ).encode()
    meta, first, end = racer.client.Client._check_get(wire.parse_response_head(whole), 0, None, None)
    assert (meta.size, first, end) == (7, 0, 7)
    for bad, offset in [
        (whole, 3),  # a 200 answers only an unranged read
        (ranged, 0),  # a 206 answers only a ranged read
        (ranged.replace(b"Content-Length: 3", b"Content-Length: 4"), 3),
        (ranged.replace(b"bytes 3-5", b"bytes 2-5").replace(b"Length: 3", b"Length: 4"), 3),
        (ranged.replace(b"Connection: close", b"Connection: keep-alive"), 3),
        (ranged.replace(b"Connection: close", b"Racer-Delivery: host\r\nConnection: close"), 3),
    ]:
        with pytest.raises(racer.ProtocolError):
            racer.client.Client._check_get(wire.parse_response_head(bad), offset, 3 if offset else None, None)
