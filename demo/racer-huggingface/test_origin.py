# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Run the adapter on a real Unix socket. Only the outbound TLS dial is simulated."""

import asyncio
import ssl as tls
from contextlib import closing

import pytest
import racer

import origin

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
def exchange(tmp_path, monkeypatch):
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
            path = tmp_path / "socket"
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


def test_socket_refuses_replacement(tmp_path):
    async def run():
        adapter = origin.Origin(UID, REPO, "main")
        path = tmp_path / "socket"
        async with origin.listen(path, adapter):
            inode = path.stat().st_ino
            with pytest.raises(OSError):
                async with origin.listen(path, adapter):
                    pytest.fail("replaced a live origin")
            assert path.stat().st_ino == inode
        link = tmp_path / "link"
        link.symlink_to(tmp_path)
        with pytest.raises(ValueError):
            async with origin.listen(link / "socket", adapter):
                pytest.fail("followed a symlink")

    asyncio.run(run())
