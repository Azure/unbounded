# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Run the adapter on a real Unix socket. Only the outbound TLS dial is simulated."""

import asyncio
import socket
import ssl as tls
import sys
from contextlib import ExitStack, closing
from pathlib import Path
from tempfile import TemporaryDirectory

import pytest
import racer

import origin

pytestmark = pytest.mark.skipif(sys.version_info < (3, 11), reason="the adapter requires Python 3.11")

UID = "11111111-1111-4111-8111-111111111111"
REPO = "deepseek-ai/DeepSeek-V3"
OBJ = racer.object_request("deepseek-ai", "DeepSeek-V3/resolve/main/model.safetensors")
CDN = "cas-bridge.xethub.hf.co"
AWS_CDN = "us.aws.cdn.hf.co"
TARGET = "/xet-bridge-us/blob?Policy=a%2Fb%3D&x=1+2&x=%2b"
PAGE = racer.PAGE_SIZE
TAIL = f"bytes={PAGE}-{2 * PAGE - 1}"
PART = f"bytes {PAGE}-{PAGE + 2}/{PAGE + 3}"


def request(method="HEAD", *, obj=OBJ, uid=UID, pin=None, span=None):
    fields = [
        "Host: racer", "Content-Length: 0", f"Racer-Cache: {uid}",
        f"Racer-Metadata: {obj.metadata}", "Authorization: synthetic-context",
    ]
    if pin:
        fields.append(f"If-Match: {pin}")
    if span:
        fields.append(f"Range: {span}")
    return (f"{method} /v1/objects/{obj.hex} HTTP/1.1\r\n" + "\r\n".join(fields) + "\r\n\r\n").encode()


def reply(status, *fields, body=b""):
    return (f"HTTP/1.1 {status} Test\r\n" + "\r\n".join(fields) + "\r\n\r\n").encode() + body


def redirect(location, status=302):
    return reply(status, "Location: " + location, "Set-Cookie: not-for-forwarding", "Content-Length: 1", body=b"!")


def chain(cdn):
    return [redirect("../next", 307), redirect("https://" + cdn + TARGET)]


def page(span=PART, tag='"v1"', body=b"xyz", extra=()):
    return reply(206, "Content-Length: 3", "ETag: " + tag, "Content-Range: " + span, *extra, body=body)


HEAD = reply(200, f"Content-Length: {PAGE + 3}", 'ETag: "v1"')
CHAIN = chain(CDN)


@pytest.fixture
def socket_dir():
    # Keep the socket path short and the directory private regardless of pytest defaults.
    with TemporaryDirectory() as directory:
        yield Path(directory).resolve()


@pytest.fixture
def exchange(socket_dir, monkeypatch):
    connect = asyncio.open_connection

    async def run(raw, replies):
        seen = []
        dialed = []

        async def upstream(reader, writer):
            with closing(writer):
                head = await reader.readuntil(b"\r\n\r\n")
                seen.append(head.decode().split("\r\n"))
                if len(seen) <= len(replies):
                    writer.write(replies[len(seen) - 1])
                    await writer.drain()

        async with await asyncio.start_server(upstream, "127.0.0.1", 0) as server:
            async def dial(host, port, *, ssl, **kwargs):
                assert port == 443 and ssl.check_hostname and ssl.verify_mode == tls.CERT_REQUIRED
                assert host in {"huggingface.co", CDN, AWS_CDN}
                dialed.append(host)
                return await connect(*server.sockets[0].getsockname())

            monkeypatch.setattr(asyncio, "open_connection", dial)
            path = socket_dir / "socket"
            adapter = origin.Origin(UID, REPO, "main")
            async with origin.listen(path, adapter):
                assert path.stat().st_mode & 0o777 == 0o600
                reader, writer = await asyncio.open_unix_connection(path)
                with closing(writer):
                    writer.write(raw)
                    data = await reader.read()
            assert not path.exists()
        assert len(seen) <= len(replies)
        for host, lines in zip(dialed, seen, strict=True):
            assert f"Host: {host}" in lines
        assert b"Policy=" not in data and b"synthetic-context" not in data and b"Location:" not in data
        head, body = data.split(b"\r\n\r\n", 1)
        return racer._wire.parse_response_head(head + b"\r\n\r\n"), body, seen

    return lambda raw, *replies: asyncio.run(asyncio.wait_for(run(raw, replies), 4))


@pytest.mark.parametrize("cdn", [CDN, AWS_CDN])
@pytest.mark.parametrize("method,pin", [("HEAD", None), ("HEAD", '"v1"'), ("GET", '"v1"')])
def test_resolve(exchange, method, pin, cdn):
    get = method == "GET"
    raw = request(method, pin=pin, span=TAIL if get else None)
    head, body, seen = exchange(raw, *chain(cdn), page() if get else HEAD)
    assert head.status == (206 if get else 200)
    assert head.get("ETag") == '"v1"' and int(head.get("Racer-Expires-At")) > 0
    assert int(head.get("Content-Length")) == (3 if get else PAGE + 3)
    assert head.get("Content-Type") == "application/octet-stream"
    assert head.get("Content-Range") == (PART if get else None)
    assert body == (b"xyz" if get else b"")
    assert len(seen) == 3
    paths = [f"/{REPO}/resolve/main/model.safetensors", f"/{REPO}/resolve/next", TARGET]
    for lines, host, path in zip(seen, ["huggingface.co", "huggingface.co", cdn], paths):
        assert lines[0] == f"{method} {path} HTTP/1.1"
        allowed = {f"Host: {host}", "Accept-Encoding: identity", "Connection: close"}
        if pin:
            allowed.add(f"If-Match: {pin}")
        if get:
            allowed.add("Range: " + TAIL)
        assert sorted(lines[1:-2]) == sorted(allowed)


def test_upstream_etag_whitespace(exchange):
    head, body, _ = exchange(request(), HEAD.replace(b'ETag: "v1"', b'ETag:\t  "v1" \t'))
    assert head.status == 200 and not body and head.get("ETag") == '"v1"'


def test_upstream_page_whitespace(exchange):
    raw = request("GET", pin='"v1"', span=TAIL)
    hop = reply(302, f"Location:\t https://{CDN}{TARGET} \t", "Content-Length:  0 ")
    data = reply(206, "Content-Length:\t3\t", 'ETag:  "v1"  ', f"Content-Range: \t{PART}\t ",
                 "Content-Encoding:\tidentity ", body=b"xyz")
    head, body, seen = exchange(raw, hop, data)
    assert head.status == 206 and body == b"xyz"
    assert head.get("ETag") == '"v1"' and head.get("Content-Range") == PART
    assert seen[1][0] == f"GET {TARGET} HTTP/1.1"


def test_racer_whitespace_stays_strict(exchange):
    head, body, seen = exchange(request(pin='\t"v1" '))
    assert head.status == 400 and not body and not seen


@pytest.mark.parametrize("location", [
    "http://huggingface.co/a", "https://huggingface.co.example.org/a",
    "https://us.aws.cdn.hf.co.example.org/a", "https://other.us.aws.cdn.hf.co/a",
    "https://eu.aws.cdn.hf.co/a", "https://cas-bridge.xethub.hf.co.example.org/a",
    "//localhost/path", "https://127.0.0.1/", "https://user@huggingface.co/x", "https://huggingface.co:444/x",
    "file:///a", "/foo#frag", "", "/bad path", "https://[bad/?Policy=private", "https://huggingface.co\\@evil.org/",
    "https:///missing", "/bad%zz", "///invalid",
])
def test_refuse_redirect(exchange, location):
    head, body, seen = exchange(request(), redirect(location))
    assert head.status == 502 and not body and len(seen) == 1


def test_bounded_chain(exchange, capsys, caplog):
    for hops in ([redirect("/loop")] * 2, [redirect(f"/{n}") for n in range(6)],
                 [reply(302, "Content-Length: 0")], [reply(302, "Location: /a", "Location: /b")],
                 [*CHAIN, reply(302, "Location: http://bad.invalid/?Policy=private")]):
        head, body, seen = exchange(request(), *hops)
        assert head.status == 502 and not body and len(seen) == len(hops)
    assert capsys.readouterr() == ("", "") and "Policy=" not in caplog.text


@pytest.mark.parametrize("bad,status", [
    (HEAD, 502), (page(tag='"v2"'), 412), (page(tag='W/"v1"'), 502),
    (page(span="bytes 0-2/3"), 502), (page(span=f"bytes {PAGE}-{PAGE+2}/{PAGE+4}"), 502),
    (page(body=b"xy"), 502), (page(body=b"xyz!"), 502), (page(extra=("Content-Encoding: gzip",)), 502),
    (page(extra=("Content-Type: multipart/byteranges",)), 502),
    (page(extra=("Transfer-Encoding: chunked",)), 502), (page(extra=('ETag: "v1"',)), 502),
    (page(extra=("Content-Length: 3",)), 502), (reply(404, "Content-Length: 0"), 412),
])
def test_bad_page(exchange, bad, status):
    head, body, seen = exchange(request("GET", pin='"v1"', span=TAIL), *CHAIN, bad)
    assert head.status == status and not body and len(seen) == 3


@pytest.mark.parametrize("extra", ["host: racer", "Content-Length: 0", f"Racer-Cache: {UID}", "missing-colon"])
def test_malformed_request_headers(exchange, extra):
    raw = request().replace(b"\r\n\r\n", f"\r\n{extra}\r\n\r\n".encode())
    head, body, seen = exchange(raw)
    assert head.status == 400 and not body and not seen


def test_refuse_connection_header(exchange):
    raw = request().replace(b"\r\n\r\n", b"\r\nConnection: close\r\n\r\n")
    head, body, seen = exchange(raw)
    assert head.status == 400 and not body and not seen


def test_identity_before_io(exchange):
    for raw in [request(uid="other"), request().replace(OBJ.hex.encode(), b"0" * 64),
                request(obj=racer.object_request("other", "DeepSeek-V3/resolve/main/file")),
                request("GET", span=TAIL), request("GET", pin='"v1"', span="bytes=1-2"),
                request(pin='W/"v1"'), request().replace(b"Host: racer", b"Host: other")]:
        head, body, seen = exchange(raw)
        assert head.status in (400, 403, 503) and not body and not seen
    for suffix in ("../file", "a//b", "file?query", "%2e%2e/file", "file#frag"):
        obj = racer.object_request("deepseek-ai", "DeepSeek-V3/resolve/main/" + suffix)
        assert exchange(request(obj=obj))[0].status == 400


def test_bootstrap_and_empty_object(exchange):
    raw = request("GET", span=f"bytes=0-{PAGE - 1}")
    head, body, seen = exchange(raw, redirect("/api/resolve-cache/file"), page(span="bytes 0-2/3"))
    assert head.status == 206 and body == b"xyz"
    assert seen[1][0] == "GET /api/resolve-cache/file HTTP/1.1"
    assert f"Range: bytes=0-{PAGE - 1}" in seen[1]
    empty = reply(416, "Content-Range: bytes */0", "Content-Length: 0")
    head, body, seen = exchange(raw, *CHAIN, empty, reply(200, "Content-Length: 0", 'ETag: "empty"'))
    assert head.status == 200 and not body and head.get("ETag") == '"empty"'
    assert seen[-1][0] == f"HEAD /{REPO}/resolve/main/model.safetensors HTTP/1.1"
    assert exchange(raw, empty, HEAD)[0].status == 502
    assert exchange(raw, reply(200, "Content-Length: 0", 'ETag: "empty"'))[0].status == 200


def test_empty_object_redirect_budget_per_method(exchange):
    raw = request("GET", span=f"bytes=0-{PAGE - 1}")
    hops = [redirect(f"/{n}") for n in range(4)] + [redirect("https://" + CDN + TARGET)]
    empty = reply(416, "Content-Range: bytes */0", "Content-Length: 0")
    confirmed = reply(200, "Content-Length: 0", 'ETag: "empty"')
    head, body, seen = exchange(raw, *hops, empty, *hops, confirmed)
    assert head.status == 200 and not body and head.get("Content-Length") == "0"
    assert head.get("ETag") == '"empty"' and len(seen) == 12
    for get, check in zip(seen[:6], seen[6:]):
        assert get[0].startswith("GET ") and check[0] == "HEAD " + get[0][4:]
        assert get[1] == check[1] and f"Range: bytes=0-{PAGE - 1}" in get
        assert not any(line.startswith("Range:") for line in check)


def test_empty_object_head_is_bounded(exchange):
    raw = request("GET", span=f"bytes=0-{PAGE - 1}")
    empty = reply(416, "Content-Range: bytes */0", "Content-Length: 0")
    for hops in ([empty], [redirect("/loop")] * 2, [redirect(f"/{n}") for n in range(6)]):
        head, body, seen = exchange(raw, empty, *hops)
        assert head.status == 502 and not body and len(seen) == 1 + len(hops)


def test_signed_target_is_scoped_to_one_hop(exchange):
    head, body, seen = exchange(request(), *CHAIN, redirect("other", 303), HEAD)
    assert head.status == 200 and not body
    assert seen[-1][0] == "HEAD /xet-bridge-us/other HTTP/1.1"
    assert f"Host: {CDN}" in seen[-1]
    assert all("Policy=" not in line for line in seen[-1])


@pytest.mark.parametrize("status", [301, 302, 303, 307, 308])
def test_redirect_status(exchange, status):
    head, body, seen = exchange(request(), redirect("//" + CDN + TARGET, status), HEAD)
    assert head.status == 200 and not body and len(seen) == 2
    assert seen[-1][0] == f"HEAD {TARGET} HTTP/1.1"


def test_final_metadata(exchange):
    assert exchange(request(), HEAD)[0].status == 200
    assert exchange(request(pin='"stale"'), *CHAIN, HEAD)[0].status == 412
    for bad in [reply(200, 'ETag: "v1"'), reply(200, "Content-Length: 5"),
                reply(200, "Content-Length: 05", 'ETag: "v1"'),
                reply(200, "Content-Length: 5", 'ETag: W/"v1"'), page()]:
        head, body, seen = exchange(request(), *CHAIN, bad)
        assert head.status == 502 and not body and len(seen) == 3


def test_pinned_first_page_after_head(exchange):
    meta, _, _ = exchange(request(), *CHAIN, HEAD)
    assert meta.status == 200 and meta.get("ETag") == '"v1"'
    span = f"bytes=0-{PAGE - 1}"
    bounds = f"bytes 0-{PAGE - 1}/{meta.get('Content-Length')}"
    raw = request("GET", span=span, pin=meta.get("ETag"))
    fields = [f"Content-Length: {PAGE}", f"Content-Range: {bounds}"]
    data = bytes(range(256)) * (PAGE // 256)
    head, body, seen = exchange(raw, *CHAIN, reply(206, *fields, 'ETag: "v1"', body=data))
    assert head.status == 206 and head.get("ETag") == meta.get("ETag")
    assert head.get("Content-Range") == bounds and head.get("Content-Length") == str(PAGE)
    assert body == data
    for lines in seen:
        assert "Range: " + span in lines and 'If-Match: "v1"' in lines
    # A CDN may ignore If-Match. Reject the changed version before reading its body.
    head, body, _ = exchange(raw, *CHAIN, reply(206, *fields, 'ETag: "v2"'))
    assert head.status == 412 and not body


@pytest.mark.parametrize("status,control", [(404, b"\x00"), (302, b"\x7f"), (302, b"\x1f")])
def test_invalid_reason_before_status_or_redirect(exchange, status, control):
    bad = reply(status, "Location: /next", "Content-Length: 0").replace(b"Test", b"Bad" + control + b"Reason")
    head, body, seen = exchange(request(), bad, HEAD)
    assert head.status == 502 and head.get("Content-Length") == "0" and not body
    assert len(seen) == 1


def test_valid_reason_phrase(exchange):
    missing = b"HTTP/1.0 404 Not\tFound \x80\xff\r\nContent-Length: 0\r\n\r\n"
    head, body, seen = exchange(request(), missing)
    assert head.status == 404 and not body and len(seen) == 1


@pytest.mark.parametrize("bad", [
    reply(404, "Content-Length: -1"),
    reply(404, "Content-Length: 00"),
    reply(302, "Location: /next", "Content-Length: invalid"),
    reply(307, "Location: /next", f"Content-Length: {1 << 63}"),
])
def test_invalid_length_before_status_or_redirect(exchange, bad):
    head, body, seen = exchange(request(), bad, HEAD)
    assert head.status == 502 and not body and len(seen) == 1


@pytest.fixture
def stalled(socket_dir, monkeypatch):
    """Expose each upstream connection so the test controls when it replies."""
    connect = asyncio.open_connection
    path = socket_dir / "socket"

    async def run(scenario):
        peers = asyncio.Queue()
        adapter = origin.Origin(UID, REPO, "main")

        async def send(raw):
            reader, writer = await asyncio.open_unix_connection(path)
            stack.callback(writer.close)
            writer.write(raw)
            return reader, writer

        async def upstream():
            reader, writer = await peers.get()
            await reader.readuntil(b"\r\n\r\n")
            return reader, writer

        def accept(reader, writer):
            stack.callback(writer.close)
            peers.put_nowait((reader, writer))

        async def dial(*args, **kwargs):
            return await connect(*server.sockets[0].getsockname())

        monkeypatch.setattr(asyncio, "open_connection", dial)
        async with await asyncio.start_server(accept, "127.0.0.1", 0) as server:
            async with origin.listen(path, adapter):
                with ExitStack() as stack:
                    await scenario(send, upstream)

    return lambda scenario: asyncio.run(asyncio.wait_for(run(scenario), 4))


async def assert_unavailable(reader):
    head = racer._wire.parse_response_head(await reader.readuntil(b"\r\n\r\n"))
    assert head.status == 503 and head.get("Content-Length") == "0"
    assert await reader.read() == b""


def test_independent_metadata_capacity(stalled):
    async def run(send, upstream):
        get = request("GET", pin='"v1"', span=TAIL)
        for _ in range(16):
            await send(get)
            await upstream()
        heads = []
        for _ in range(4):
            reader, _ = await send(request())
            _, writer = await upstream()
            heads.append((reader, writer))
        for raw in (get, request()):
            excess, _ = await send(raw)
            await assert_unavailable(excess)
        for reader, writer in heads:
            writer.write(HEAD)
            writer.close()
            assert racer._wire.parse_response_head(await reader.read()).status == 200

    stalled(run)


def test_bounded_header_admission(stalled):
    async def run(send, upstream):
        pending = [await send(b"HEAD ") for _ in range(32)]
        for raw in (b"", request()):
            excess, _ = await send(raw)
            await assert_unavailable(excess)
        reader, writer = pending[-1]
        writer.write(request()[5:])
        _, peer = await upstream()
        peer.write(HEAD)
        peer.close()
        assert racer._wire.parse_response_head(await reader.read()).status == 200

    stalled(run)


@pytest.mark.parametrize("get", [False, True])
def test_disconnect_cancels_fetch(stalled, get):
    async def run(send, upstream):
        raw = request("GET", pin='"v1"', span=TAIL) if get else request()
        for _ in range(17 if get else 5):  # Exceed the limit to prove slots are returned.
            _, writer = await send(raw)
            peer, server = await upstream()
            if get:
                server.write(page(body=b"x"))  # Two bytes still outstanding.
            writer.close()
            assert await peer.read() == b""

    stalled(run)


@pytest.mark.parametrize("headers", [True, False])
def test_timeout_is_retryable(stalled, monkeypatch, headers):
    async def run(send, upstream):
        # Expire the actual deadline once the operation is blocked, without sleeping.
        timeout = asyncio.timeout
        deadline = asyncio.get_running_loop().create_future()

        def capture(delay):
            timer = timeout(delay)
            if delay == (5 if headers else 60):
                deadline.set_result(timer)
            return timer

        monkeypatch.setattr(asyncio, "timeout", capture)
        reader, _ = await send(b"" if headers else request())
        if not headers:
            peer, _ = await upstream()
        (await deadline).reschedule(0)
        await assert_unavailable(reader)
        if not headers:
            assert await peer.read() == b""

    stalled(run)


def test_cache_names():
    longest = "a" * 63 + "." + "b" * 18
    for name in ("a", "0", "a-b.c9", longest):
        assert origin.valid_cache(name)
    for name in ("a..b", "", ".a", "a.", "-a", "a-", "a.-b", "a-.b", "A", "a_b", "../a", "a" * 64, longest + "b"):
        assert not origin.valid_cache(name)


def test_socket_refuses_replacement(socket_dir):
    async def run():
        adapter = origin.Origin(UID, REPO, "main")
        path = socket_dir / "socket"
        async with origin.listen(path, adapter):
            inode = path.stat().st_ino
            with pytest.raises(OSError):
                async with origin.listen(path, adapter):
                    pytest.fail("replaced a live origin")
            assert path.stat().st_ino == inode
        with socket.socket(socket.AF_UNIX) as stale:
            stale.bind(str(path))
        inode = path.stat().st_ino
        with pytest.raises(OSError):
            async with origin.listen(path, adapter):
                pytest.fail("replaced a stale socket")
        assert path.stat().st_ino == inode
        link = socket_dir / "link"
        link.symlink_to(socket_dir)
        with pytest.raises(ValueError):
            async with origin.listen(link / "socket", adapter):
                pytest.fail("followed a symlink")

    asyncio.run(run())
