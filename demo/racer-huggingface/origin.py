# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""A standalone Racer origin for one public Hugging Face model revision."""

import argparse
import asyncio
import json
import os
import re
import signal
import socket
import ssl
import stat
import time
import uuid
from contextlib import asynccontextmanager, closing
from pathlib import Path
from urllib.parse import urljoin, urlsplit

from racer import RacerError, object_request
from racer import _wire as wire

HUB = "huggingface.co"
HOSTS = {
    HUB,
    "cas-bridge.xethub.hf.co",
    "us.aws.cdn.hf.co",
    "cdn-lfs.huggingface.co",
    "cdn-lfs.hf.co",
    "cdn-lfs-us-1.hf.co",
    "cdn-lfs-eu-1.hf.co",
}
MAX_REDIRECTS = 5
REQUEST_FIELDS = {"host", "content-length", "racer-cache", "racer-metadata", "authorization", "if-match", "range"}
RESPONSE_FIELDS = {
    "location", "content-length", "content-range", "etag", "content-encoding", "content-type",
    "transfer-encoding", "trailer", "upgrade",
}


class Failure(Exception):
    def __init__(self, status=502):
        self.status = status


def valid_cache(name):
    # Linux allows 107 bytes for the complete socket path.
    return len(f"/run/racer/{name}/origin/socket") <= 107 and all(
        re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", label) for label in name.split(".")
    )


def segment(value):
    return value not in (".", "..") and re.fullmatch(r"[a-zA-Z0-9._-]+", value)


def redirect(host, path, location):
    # Resolve only the path. Signed queries must not be parsed, re-encoded,
    # inherited by the next hop, or retained in urllib's URL parsing cache.
    if (
        not re.fullmatch(r"[!-~]+", location)
        or "#" in location or "\\" in location
        or re.search(r"%(?![0-9a-fA-F]{2})", location)
    ):
        raise Failure()
    ref, sep, query = location.partition("?")
    parsed = urlsplit(ref)
    if (parsed.scheme or ref.startswith("//")) and not parsed.netloc:
        raise Failure()
    url = urlsplit(urljoin(f"https://{host}{path.partition('?')[0]}", ref))
    # Compare the entire authority, not a suffix or a hostname stripped of userinfo/port.
    if url.scheme != "https" or url.netloc.lower() not in HOSTS or url.path.startswith("//"):
        raise Failure()
    return url.netloc.lower(), (url.path or "/") + sep + query


async def read_head(reader, *, upstream=False):
    error_status = 502 if upstream else 400
    raw = await reader.readuntil(b"\r\n\r\n")
    if len(raw) > wire.MAX_HEAD_BYTES:
        raise Failure(error_status)
    start, *lines = raw[:-4].split(b"\r\n")
    headers = {}
    for line in lines:
        name, sep, value = line.partition(b":")
        if (
            not sep or not re.fullmatch(rb"[!#$%&'*+.^_`|~0-9a-zA-Z-]+", name)
            or re.search(rb"[\x00-\x08\x0a-\x1f\x7f]", value)
        ):
            raise Failure(error_status)
        key = name.decode().lower()
        if upstream and key not in RESPONSE_FIELDS:
            continue
        if key in headers:
            raise Failure(error_status)
        value = value.strip(b" \t") if upstream else value.removeprefix(b" ")
        if not upstream and key == "authorization":
            # Opaque bytes are valid, but never retain or forward this field.
            if not 0 < len(value) <= wire.MAX_FIELD_BYTES or value.strip() != value or b"\t" in value:
                raise Failure(400)
            headers[key] = None
        else:
            headers[key] = value.decode("latin1")
    return start.decode("latin1" if upstream else "ascii"), headers


def response(status, fields=None, body=b""):
    headers = {"Connection": "close", "Content-Length": len(body)}
    if fields:
        headers.update(fields)
    lines = [f"HTTP/1.1 {status} Racer"] + [f"{k}: {v}" for k, v in headers.items()]
    return ("\r\n".join(lines) + "\r\n\r\n").encode("ascii"), body


class Origin:
    def __init__(self, uid, repo, revision):
        owner, _, model = repo.partition("/")
        if str(uuid.UUID(uid)) != uid or not all(segment(s) for s in (owner, model, revision)):
            raise ValueError("expected a cache UID, owner/model and a single revision")
        self.uid = uid
        self.bucket = owner
        self.prefix = f"{model}/resolve/{revision}/"
        self.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        self.tls.load_default_certs()
        self.connections = asyncio.Semaphore(32)
        self.pages = asyncio.Semaphore(16)
        self.heads = asyncio.Semaphore(4)

    def request(self, start, fields):
        match = re.fullmatch(r"(HEAD|GET) /v1/objects/([0-9a-f]{64}) HTTP/1\.1", start)
        if (
            not match or fields.get("host") != "racer" or fields.get("content-length") != "0"
            or fields.keys() - REQUEST_FIELDS
        ):
            raise Failure(400)
        if fields.get("racer-cache") != self.uid:
            raise Failure(503)
        method, digest = match.groups()
        raw = fields["racer-metadata"]
        wire.validate_opaque(raw)
        key = json.loads(raw)["key"]
        if not isinstance(key, str) or not key.startswith(self.prefix) or not all(segment(s) for s in key.split("/")):
            raise Failure(400)
        expected = object_request(self.bucket, key)
        if expected.metadata != raw or expected.hex != digest:
            raise Failure(403)
        pin = fields.get("if-match")
        if pin is not None:
            wire.validate_etag(pin)
        first = None
        if method == "GET":
            span = re.fullmatch(r"bytes=(\d+)-(\d+)", fields["range"])
            if not span:
                raise Failure(400)
            first, last = map(wire.decimal, span.groups())
            if first % wire.PAGE_SIZE or last != first + wire.PAGE_SIZE - 1 or (first and not pin):
                raise Failure(400)
        elif "range" in fields:
            raise Failure(400)
        return f"/{self.bucket}/{key}", first, pin

    async def fetch(self, path, first, pin):
        host = HUB
        seen = set()
        initial_path = path
        bootstrap = first == 0 and not pin
        method = "HEAD" if first is None else "GET"
        # Each method gets its initial request plus at most MAX_REDIRECTS hops.
        while len(seen) <= MAX_REDIRECTS:
            target = (host, path)
            if target in seen:
                raise Failure()
            seen.add(target)
            reader, writer = await asyncio.open_connection(host, 443, ssl=self.tls, limit=wire.MAX_HEAD_BYTES)
            with closing(writer):
                # Build a fresh anonymous request, never copy Racer or redirect headers.
                lines = [
                    f"{method} {path} HTTP/1.1", f"Host: {host}",
                    "Accept-Encoding: identity", "Connection: close",
                ]
                if first is not None:
                    lines.append(f"Range: bytes={first}-{first + wire.PAGE_SIZE - 1}")
                if pin:
                    lines.append(f"If-Match: {pin}")
                writer.write(("\r\n".join(lines) + "\r\n\r\n").encode("ascii"))
                await writer.drain()
                start, fields = await read_head(reader, upstream=True)
                status = re.fullmatch(r"HTTP/1\.[01] ([1-5][0-9]{2})(?: [\t\x20-\x7e\x80-\xff]*)?", start)
                if not status:
                    raise Failure()
                code = int(status[1])
                if "content-length" in fields:
                    if "transfer-encoding" in fields:
                        raise Failure()
                    fields["content-length"] = wire.decimal(fields["content-length"])
                if code in (301, 302, 303, 307, 308):
                    host, path = redirect(host, path, fields["location"])
                    continue
                if code == 404:
                    raise Failure(412 if pin else 404)
                if code in (401, 403, 412):
                    raise Failure(code)
                if code == 429 or code >= 500:
                    raise Failure(503)
                # A zero-length object can answer the bootstrap range with 416.
                # Confirm with HEAD, never infer its version from the error.
                if code == 416 and bootstrap and method == "GET" and fields.get("content-range") == "bytes */0":
                    method, first, host, path = "HEAD", None, HUB, initial_path
                    seen.clear()
                    continue
                if bootstrap and code == 200 and fields.get("content-length") == 0:
                    first = None
                if code != (200 if first is None else 206):
                    raise Failure()
                return await self.validated(reader, fields, first, pin, bootstrap)
        raise Failure()

    @staticmethod
    async def validated(reader, fields, first, pin, bootstrap):
        if (
            fields.keys() & {"transfer-encoding", "trailer", "upgrade"}
            or fields.get("content-encoding", "identity").lower() != "identity"
            or fields.get("content-type", "").strip().lower().startswith("multipart/")
        ):
            raise Failure()
        length = fields["content-length"]
        tag = fields["etag"]
        wire.validate_etag(tag)
        if pin and tag != pin:
            raise Failure(412)
        headers = {
            "ETag": tag,
            "Content-Length": length,
            "Content-Type": "application/octet-stream",
            "Racer-Expires-At": time.time_ns() // 1_000_000 + 60_000,
        }
        if first is None:
            if "content-range" in fields or (bootstrap and length != 0) or await reader.read(1):
                raise Failure()
            return response(200, headers)
        start, last, size = wire.parse_content_range(fields["content-range"])
        if start != first or length != last - first + 1 or length != min(size - first, wire.PAGE_SIZE):
            raise Failure()
        headers["Content-Range"] = fields["content-range"]
        body = await reader.readexactly(length)
        # We requested Connection: close. Reject extra bytes before publishing a page.
        if await reader.read(1):
            raise Failure()
        return response(206, headers, body)

    async def exchange(self, reader, path, first, pin):
        # Racer sends one bodyless request. EOF or another byte ends the exchange.
        fetch = asyncio.create_task(self.fetch(path, first, pin))
        peer = asyncio.create_task(reader.read(1))
        peer.add_done_callback(lambda _: fetch.cancel())
        try:
            return await fetch
        finally:
            peer.cancel()
            await asyncio.gather(peer, return_exceptions=True)

    async def handle(self, reader, writer):
        with closing(writer):
            if self.connections.locked():
                writer.write(response(503)[0])
                # Let the transport consume queued input before close to avoid a Unix socket reset.
                await asyncio.sleep(0)
                return
            async with self.connections:
                status = 400
                committed = False
                try:
                    async with asyncio.timeout(5):
                        path, first, pin = self.request(*await read_head(reader))
                    slots = self.heads if first is None else self.pages
                    if slots.locked():
                        raise Failure(503)
                    status = 502
                    # Hold the page slot through the write, not just the fetch.
                    async with slots, asyncio.timeout(60):
                        head, body = await self.exchange(reader, path, first, pin)
                        committed = True
                        writer.write(head)
                        writer.write(body)
                        await writer.drain()
                        return
                except TimeoutError:
                    status = 503
                except Failure as error:
                    status = error.status
                except (ValueError, TypeError, KeyError, RecursionError, RacerError, asyncio.LimitOverrunError,
                        asyncio.IncompleteReadError, OSError):
                    pass  # Transport and URL errors can contain a signed target.
                if committed:
                    writer.transport.abort()  # Never append an error to a partial response.
                else:
                    writer.write(response(status)[0])


@asynccontextmanager
async def listen(path, adapter):
    directory = path.parent.stat()
    if (
        not path.is_absolute() or path.resolve() != path or directory.st_uid != os.geteuid()
        or stat.S_IMODE(directory.st_mode) != 0o700
    ):
        raise ValueError("expected a private, owned origin directory without symlinks")
    # Pass a bound socket: start_unix_server(path=...) would unlink a live owner.
    with socket.socket(socket.AF_UNIX) as sock:
        sock.bind(str(path))
        identity = path.lstat()
        try:
            path.chmod(0o600)
            async with await asyncio.start_unix_server(adapter.handle, sock=sock, limit=wire.MAX_HEAD_BYTES) as server:
                yield server
        finally:
            if path.exists() and os.path.samestat(identity, path.lstat()):
                path.unlink()


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cache")
    parser.add_argument("uid")
    parser.add_argument("repo")
    parser.add_argument("revision")
    args = parser.parse_args()
    if not valid_cache(args.cache) or os.geteuid() != 65532:
        parser.error("use a Racer cache name and run as UID 65532")
    adapter = Origin(args.uid, args.repo, args.revision)
    stop = asyncio.Event()
    asyncio.get_running_loop().add_signal_handler(signal.SIGTERM, stop.set)
    async with listen(Path("/run/racer") / args.cache / "origin/socket", adapter):
        await stop.wait()


if __name__ == "__main__":
    asyncio.run(main())
