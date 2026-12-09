# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""vLLM plugin that loads model weights from a Racer cache.

Adds the load format "racer" (vLLM v0.30.0 and v0.33.0 or later) and the
racer-vllm-fetch command. See README.md for the options.
"""

from __future__ import annotations

import array
import collections
import hashlib
import json
import logging
import math
import os
import re
import shutil
import socket
import string
import struct
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass

import racer

# Under "vllm." so messages use vLLM's log handler and format.
log = logging.getLogger("vllm.racer_vllm.loader")

LOAD_FORMAT = "racer"
SCHEME = "racer://"
MARKER = "racer-model.json"
INDEX = "model.safetensors.index.json"
SINGLE = "model.safetensors"
DEFAULT_STAGING_BYTES = 256 * 1024 * 1024
DEFAULT_CONCURRENCY = 4
DEFAULT_PREFETCH = True
DEFAULT_PREFETCH_TTL_SECONDS = 3600
DEFAULT_SHARE_WAIT_SECONDS = 60.0
SHARE_AUTO = "auto"
SHARE_TRUE = "true"
SHARE_FALSE = "false"
SHARE_MODES = (SHARE_AUTO, SHARE_TRUE, SHARE_FALSE)
MAX_SHARE_FRAME_BYTES = 4 * 1024 * 1024
SHARE_FRAME_LENGTH = struct.Struct("!I")
PREFETCH_ID_PREFIX = "racer-vllm-"
MAX_PREFETCH_COUNTER = (1 << 53) - 1
MAX_HEADER_BYTES = 100 * 1024 * 1024
MAX_PARTS = 100_000
TP_ONLY_PATTERN = "model-rank-{rank}-part-{part}.safetensors"
PP_AND_TP_PATTERN = "model-pp-{pp_rank}-tp-{tp_rank}-part-{part}.safetensors"
TENSOR_DEVICES = ("cuda", "cpu")
SHARDED_STATE_SCRIPT = "examples/features/sharded_state/save_sharded_state_offline.py"

# Small files vLLM and transformers read to build the model and tokenizer.
CONFIG_FILES = (
    "config.json",
    "generation_config.json",
    "tokenizer.json",
    "tokenizer_config.json",
    "special_tokens_map.json",
    "tokenizer.model",
    "vocab.json",
    "vocab.txt",
    "merges.txt",
    "added_tokens.json",
    "chat_template.jinja",
    "chat_template.json",
    "preprocessor_config.json",
    "processor_config.json",
    "params.json",
    "tekken.json",
    INDEX,
)
SMALL_SUFFIXES = (".json", ".txt", ".model", ".jinja", ".py", ".tiktoken")

# safetensors dtype: (bytes per element, torch dtype name).
DTYPES = {
    "BOOL": (1, "bool"),
    "U8": (1, "uint8"),
    "I8": (1, "int8"),
    "F8_E4M3": (1, "float8_e4m3fn"),
    "F8_E5M2": (1, "float8_e5m2"),
    "F8_E8M0": (1, "float8_e8m0fnu"),
    "I16": (2, "int16"),
    "U16": (2, "uint16"),
    "F16": (2, "float16"),
    "BF16": (2, "bfloat16"),
    "I32": (4, "int32"),
    "U32": (4, "uint32"),
    "F32": (4, "float32"),
    "I64": (8, "int64"),
    "U64": (8, "uint64"),
    "F64": (8, "float64"),
}

_registered = False
_tp_warned = False


class ModelChangedError(RuntimeError):
    """A model file no longer has the version the load started with."""


@dataclass(frozen=True)
class ModelURI:
    """A parsed racer://<cache>/<bucket>/<prefix>."""

    cache: str
    bucket: str
    prefix: str  # no leading or trailing slash; may be empty

    def key(self, name: str) -> str:
        return f"{self.prefix}/{name}" if self.prefix else name

    def request(self, name: str) -> racer.Request:
        return racer.object_request(self.bucket, self.key(name))

    def __str__(self) -> str:
        return f"{SCHEME}{self.cache}/{self.bucket}/{self.prefix}".rstrip("/")


def parse_uri(uri: str) -> ModelURI:
    """Parse racer://<cache>/<bucket>/<prefix>."""
    if not uri.startswith(SCHEME):
        raise ValueError(f"not a racer:// URI: {uri!r}")
    parts = uri[len(SCHEME) :].split("/", 2)
    if len(parts) < 2 or not parts[0] or not parts[1]:
        raise ValueError(f"racer URI needs a cache and a bucket: {uri!r}")
    prefix = parts[2].strip("/") if len(parts) == 3 else ""
    return ModelURI(parts[0], parts[1], prefix)


def _unsafe(name: str) -> bool:
    return name.startswith("/") or ".." in name.split("/")


def _changed(uri: ModelURI, name: str, etag: str) -> ModelChangedError:
    return ModelChangedError(
        f"racer: {uri.key(name)} in {uri} changed during the load (expected ETag {etag}); "
        "restart the load, and rerun racer-vllm-fetch if the model was replaced"
    )


def _unpinned(uri: ModelURI, name: str) -> ModelChangedError:
    return ModelChangedError(
        f"racer: {uri.key(name)} in {uri} is not pinned in {MARKER}; the checkpoint layout changed "
        "since racer-vllm-fetch ran, so rerun racer-vllm-fetch"
    )


def check_pinned(uri: ModelURI, files: list, pins: dict) -> None:
    """With pins, every weight file must have one, so the load uses the layout fetch saw."""
    for name in files:
        if pins and name not in pins:
            raise _unpinned(uri, name)


def stat_pinned(client, uri: ModelURI, name: str, etag: str | None = None):
    """Stat a file, at version etag when given."""
    try:
        return client.stat(uri.request(name), if_match=etag)
    except (racer.VersionUnavailable, racer.NotFound):
        if etag is None:
            raise
        raise _changed(uri, name, etag) from None


def read_pinned(client, uri: ModelURI, name: str, etag: str | None = None):
    """Read a whole small file as (bytes, etag), or None when it does not exist.

    The bytes are read at the ETag of the stat, so they match. With etag
    set, any other version raises ModelChangedError.
    """
    try:
        meta = stat_pinned(client, uri, name, etag)
    except racer.NotFound:
        return None
    try:
        return client.read(uri.request(name), if_match=meta.etag), meta.etag
    except (racer.VersionUnavailable, racer.NotFound):
        raise _changed(uri, name, meta.etag) from None


def weight_files(client, uri: ModelURI, pins: dict | None = None) -> list:
    """Safetensors files named by the index, else model.safetensors."""
    pins = pins or {}
    got = read_pinned(client, uri, INDEX, pins.get(INDEX))
    if got is not None and pins and INDEX not in pins:
        raise _unpinned(uri, INDEX)  # fetch saw no index; one was uploaded since
    if got is None:
        stat_pinned(client, uri, SINGLE, pins.get(SINGLE))  # raises NotFound when absent
        return [SINGLE]
    files = sorted(set((json.loads(got[0]).get("weight_map") or {}).values()))
    if not files:
        raise ValueError(f"{INDEX} has an empty weight_map")
    for f in files:
        if _unsafe(f):
            raise ValueError(f"unsafe file name in {INDEX}: {f!r}")
    return files


def fetch(uri, dest: str, client=None, pattern=None, info=None) -> list:
    """Copy the small model files to dest and write racer-model.json.

    racer-model.json records the URI and the ETag of every fetched file and
    every weight file, so the loader reads the same model version. Without
    safetensors weights, it records the files of a sharded_state checkpoint
    (pattern, else vLLM's default patterns) for every rank. info, a dict,
    gets the weight layout ("regular", "sharded_state" or "none"), the
    number of weight files and their total bytes.
    """
    u = parse_uri(uri) if isinstance(uri, str) else uri
    client = client or racer.Client(cache=u.cache)
    os.makedirs(dest, exist_ok=True)
    names = list(CONFIG_FILES)
    fetched = []
    etags = {}
    i = 0
    while i < len(names):
        name = names[i]
        i += 1
        if name in etags:
            continue
        got = read_pinned(client, u, name)
        if got is None:
            if name == "config.json":
                raise FileNotFoundError(f"{u.key(name)} not found in {u}")
            continue
        data, etags[name] = got
        _write(os.path.join(dest, name), data)
        fetched.append(name)
        if name == INDEX:
            # Small files named in the index metadata, such as a chat template.
            for v in (json.loads(data).get("metadata") or {}).values():
                if isinstance(v, str) and v.endswith(SMALL_SUFFIXES) and not v.startswith("/") and ".." not in v:
                    names.append(v)
    try:
        weights = weight_files(client, u, etags)
        layout = "regular"
    except racer.NotFound:
        weights = sharded_files(client, u, pattern)
        layout = "sharded_state" if weights else "none"
    total = 0
    for name in weights:
        meta = stat_pinned(client, u, name)
        etags[name] = meta.etag
        total += meta.size
    _write(os.path.join(dest, MARKER), json.dumps({"uri": str(u), "etags": etags}, sort_keys=True).encode())
    if info is not None:
        info.update(layout=layout, files=len(weights), bytes=total)
    return fetched


def _write(path: str, data: bytes) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + ".tmp", "wb") as f:
        f.write(data)
    os.replace(path + ".tmp", path)


def _read_marker(model_path: str):
    path = os.path.join(model_path, MARKER)
    if not os.path.exists(path):
        return None
    with open(path) as f:
        return json.load(f)


def resolve_uri(model_path: str, extra: dict) -> ModelURI:
    """The model URI from the extra config, the model name, or racer-model.json."""
    if extra.get("uri"):
        return parse_uri(extra["uri"])
    if model_path.startswith(SCHEME):
        return parse_uri(model_path)
    doc = _read_marker(model_path)
    if doc is not None:
        return parse_uri(doc["uri"])
    raise ValueError(
        "racer loader: no model URI; set model_loader_extra_config.uri or run racer-vllm-fetch into the model directory"
    )


def resolve_pins(model_path: str, uri: ModelURI) -> dict:
    """ETags that racer-vllm-fetch recorded for uri, or {}."""
    doc = _read_marker(model_path)
    if not doc or doc.get("uri") is None or parse_uri(doc["uri"]) != uri:
        return {}
    pins = doc.get("etags") or {}
    if not isinstance(pins, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in pins.items()):
        raise ValueError(f"bad etags in {os.path.join(model_path, MARKER)}")
    return pins


# safetensors: an 8-byte little-endian header length N, N bytes of JSON, then
# the data. Each entry has dtype, shape and data_offsets relative to the data.


@dataclass(frozen=True)
class Tensor:
    name: str
    dtype: str
    shape: tuple
    start: int  # absolute file offset
    end: int


def header_length(prefix: bytes) -> int:
    if len(prefix) != 8:
        raise ValueError("short safetensors prefix")
    (n,) = struct.unpack("<Q", prefix)
    if n < 2 or n > MAX_HEADER_BYTES:
        raise ValueError(f"bad safetensors header length {n}")
    return n


def _uints(v) -> bool:
    # JSON integers only; bool is an int subclass, so check the exact type.
    return isinstance(v, list) and all(type(x) is int and x >= 0 for x in v)


def parse_header(raw: bytes, file_size: int | None = None) -> list:
    """Parse the header JSON (after the 8-byte length) into Tensors sorted by offset."""
    try:
        doc = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        raise ValueError("bad safetensors header JSON") from exc
    if not isinstance(doc, dict):
        raise ValueError("safetensors header is not an object")
    base = 8 + len(raw)
    doc.pop("__metadata__", None)
    tensors = []
    for name, spec in doc.items():
        if not isinstance(spec, dict) or spec.get("dtype") not in DTYPES:
            raise ValueError(f"bad entry for {name!r}")
        shape, offsets = spec.get("shape"), spec.get("data_offsets")
        if not _uints(shape) or not _uints(offsets) or len(offsets) != 2 or offsets[1] < offsets[0]:
            raise ValueError(f"bad shape or offsets for {name!r}")
        if offsets[1] - offsets[0] != math.prod(shape) * DTYPES[spec["dtype"]][0]:
            raise ValueError(f"size mismatch for {name!r}")
        tensors.append(Tensor(name, spec["dtype"], tuple(shape), base + offsets[0], base + offsets[1]))
    tensors.sort(key=lambda t: (t.start, t.end))
    prev = base
    for t in tensors:
        if t.start < prev:
            raise ValueError(f"overlapping tensor {t.name!r}")
        prev = t.end
    if file_size is not None and prev > file_size:
        raise ValueError("tensor data past end of file")
    return tensors


@dataclass
class Chunk:
    """A file range read with one request.

    tensors lie wholly inside it. parts are (tensor, offset, length) pieces of
    tensors split across chunks. A dedicated chunk holds one tensor bigger
    than a staging buffer.
    """

    file: str
    etag: str
    start: int
    end: int
    tensors: list
    parts: list
    dedicated: bool = False


def plan_chunks(file: str, etag: str, tensors: list, staging_bytes: int, page_bytes: int = 0) -> list:
    """Group sorted tensors into chunks of at most staging_bytes.

    With page_bytes no larger than staging_bytes, a chunk ends on a page
    boundary, and a tensor across the boundary is split into parts, so no
    page is read twice.
    """
    paged = 0 < page_bytes <= staging_bytes
    chunks = []
    cur = None
    limit = 0
    for t in tensors:
        size = t.end - t.start
        if size > staging_bytes:
            if cur is not None:
                chunks.append(cur)
                cur = None
            chunks.append(Chunk(file, etag, t.start, t.end, [t], [], dedicated=True))
            continue
        if cur is not None and t.end > limit and (t.start >= limit or not paged):
            chunks.append(cur)
            cur = None
        if cur is None:
            cur = Chunk(file, etag, t.start, t.start, [], [])
            limit = _limit(t.start, staging_bytes, page_bytes if paged else 0)
        if t.end <= limit:
            cur.tensors.append(t)
            cur.end = max(cur.end, t.end)
            continue
        pos = t.start
        while t.end > limit:
            cur.parts.append((t, pos - t.start, limit - pos))
            cur.end = pos = limit
            chunks.append(cur)
            cur = Chunk(file, etag, pos, pos, [], [])
            limit = _limit(pos, staging_bytes, page_bytes)
        cur.parts.append((t, pos - t.start, t.end - pos))
        cur.end = t.end
    if cur is not None:
        chunks.append(cur)
    return chunks


def _limit(start: int, staging_bytes: int, page_bytes: int) -> int:
    end = start + staging_bytes
    return end - end % page_bytes if page_bytes else end


def read_chunks(client, uri: ModelURI, files: list, staging_bytes: int, select=None, stats=None) -> list:
    """Read every file's header and plan its chunks. files holds (name, Metadata).

    With select, only tensors whose name it accepts are read. Each run of
    accepted tensors is planned on its own, so no skipped byte is read, and
    a file with no accepted tensor gets no chunks. stats, a dict, gets the
    count and bytes of skipped tensors and the count of skipped files.
    """
    chunks = []
    for name, meta in files:
        req = uri.request(name)
        try:
            n = header_length(client.read(req, 0, 8, if_match=meta.etag))
            tensors = parse_header(client.read(req, 8, n, if_match=meta.etag), meta.size)
        except (racer.VersionUnavailable, racer.NotFound):
            raise _changed(uri, name, meta.etag) from None
        runs = [[]]
        for t in tensors:
            if select is None or select(t.name):
                runs[-1].append(t)
                continue
            if runs[-1]:
                runs.append([])
            if stats is not None:
                stats["skipped_tensors"] += 1
                stats["skipped_bytes"] += t.end - t.start
        if stats is not None and tensors and not runs[0]:
            stats["skipped_files"] += 1
        for run in runs:
            chunks += plan_chunks(name, meta.etag, run, staging_bytes, racer.PAGE_SIZE)
    return chunks


def tensor_filter(include: list, exclude: list, model, draft: bool):
    """A function that says whether to read a checkpoint tensor, or None to read every tensor.

    include and exclude are compiled regular expressions (re.search). The
    model's is_unused_checkpoint_weight (vLLM 0.33 and later) returns True
    for tensors the model does not load.
    """
    rules = []
    if include:
        rules.append(lambda name: any(p.search(name) for p in include))
    if exclude:
        rules.append(lambda name: not any(p.search(name) for p in exclude))
    unused = getattr(model, "is_unused_checkpoint_weight", None)
    if callable(unused):
        rules.append(lambda name: not unused(name))
    if draft and type(model).__name__.startswith("DSparkDeepseekV4"):
        # Stopgap until upstream DSpark (DeepSeek-V4) drafters define
        # is_unused_checkpoint_weight: they load only the mtp.* tensors of the
        # target checkpoint, as _remap_dspark_name in
        # vllm/models/deepseek_v4/*/dspark.py does.
        rules.append(lambda name: name.startswith("mtp."))
    if not rules:
        return None
    return lambda name: all(rule(name) for rule in rules)


@dataclass
class _Delivered:
    """One chunk's data and the staging buffer that now holds it.

    retired marks buf as no longer usable, so the caller must not put it back
    in the free list.
    """

    result: object
    buf: dict
    retired: bool = False


def _aliases_staging(chunk, clone: bool) -> bool:
    """Whether this chunk yields a tensor that shares the staging buffer.

    Such a tensor lets a weight loader write into the staging buffer, so the
    producer must not hand it out until every consumer has copied the chunk.
    """
    if not chunk.dedicated and clone:
        return False
    return any(
        t.end > t.start and (t.start - chunk.start) % DTYPES[t.dtype][0] == 0 for t in chunk.tensors
    )


def iter_weights(
    client,
    uri: ModelURI,
    chunks: list,
    staging_bytes: int,
    concurrency: int,
    clone=True,
    use_vmm=True,
    stats=None,
    tensor_device="cuda",
    share=None,
):
    """Yield (name, tensor) for every tensor in chunks.

    Up to concurrency chunks are read ahead, each into its own staging
    buffer. A buffer is reused only after the consumer has moved past its
    tensors and the GPU work queued on it has finished (a CUDA event). Every
    buffer is fenced before it is dropped, also on early close or error.
    stats, a dict, gets counts and bytes of reads per delivery mode.
    With tensor_device "cpu", staging buffers and tensors are in host memory,
    reads use host-read, and no CUDA event is needed.

    With share a producer session, this rank reads each chunk once and offers
    it to the session's local ranks. With a consumer session, it receives the
    chunk through the dataplane's GPU copy route instead of reading it. The
    session owns its own cleanup; pass it to share.finish() after the
    iteration, or finish it in the caller's finally block.
    """
    import torch
    import racer.cuda as rcuda
    import racer.tensors as rtensors

    if concurrency < 1:
        raise ValueError("concurrency must be at least 1")
    role = getattr(share, "role", None)
    producer = share if role == "producer" else None
    consumer = share if role == "consumer" else None
    cpu = tensor_device == "cpu"
    device = None if cpu else torch.cuda.current_device()
    where = "cpu" if cpu else f"cuda:{device}"

    def new_buffer(size):
        # Stage in exportable cuMemCreate memory when allowed, else in torch
        # memory of the same device.
        nonlocal use_vmm
        if use_vmm and not cpu:
            try:
                alloc = rcuda.GpuAllocation(size, device)
                return {"target": alloc, "flat": rtensors.as_tensor(alloc), "event": None}
            except racer.RacerError as exc:
                log.warning(
                    "racer: exportable GPU memory unavailable (%s: %s); staging in torch memory",
                    type(exc).__name__,
                    exc,
                )
                use_vmm = False
        flat = torch.empty(size, dtype=torch.uint8, device=where)
        return {"target": rtensors.TensorTarget(flat), "flat": flat, "event": None}

    def done(buf):
        if cpu:
            return  # host copies are done when they return
        # Record on the target device's stream; this thread's device may differ.
        with torch.cuda.device(device):
            buf["event"] = torch.cuda.Event()
            buf["event"].record(torch.cuda.current_stream(device))

    def wait(buf):
        if buf["event"] is not None:
            buf["event"].synchronize()
            buf["event"] = None

    def read(chunk, buf):
        wait(buf)
        if chunk.end == chunk.start:
            return None
        try:
            return client.read_into_gpu(
                uri.request(chunk.file),
                buf["target"],
                0,
                offset=chunk.start,
                length=chunk.end - chunk.start,
                if_match=chunk.etag,
            )
        except (racer.VersionUnavailable, racer.NotFound):
            raise _changed(uri, chunk.file, chunk.etag) from None

    def tensor(t, raw):
        dtype = getattr(torch, DTYPES[t.dtype][1])
        return raw.view(dtype).view(t.shape)

    def fresh_buffer(chunk):
        return new_buffer(chunk.end - chunk.start if chunk.dedicated else staging_bytes)

    def deliver(chunk, buf):
        if consumer is not None:
            return consumer.consume(chunk, buf, read, wait, lambda: fresh_buffer(chunk), stats)
        return _Delivered(read(chunk, buf), buf)

    free = [new_buffer(staging_bytes) for _ in range(concurrency)]
    todo = collections.deque(chunks)
    inflight = collections.deque()
    joined = {}
    active = None
    outstanding = None
    pool = ThreadPoolExecutor(max_workers=concurrency, thread_name_prefix="racer-read")
    try:
        while todo or inflight:
            while todo and len(inflight) < concurrency:
                chunk = todo.popleft()
                buf = new_buffer(chunk.end - chunk.start) if chunk.dedicated else free.pop()
                inflight.append((pool.submit(deliver, chunk, buf), chunk, buf))
            fut, chunk, buf = inflight.popleft()
            delivered = fut.result()
            if delivered.retired:
                # The consumer replaced a poisoned destination buffer.
                buf = delivered.buf
            result = delivered.result
            if result is not None and stats is not None:
                stats["reads"][result.delivery] += 1
                stats["bytes"][result.delivery] += result.length
            # A synchronous cuMemcpyHtoD from pageable memory may return before
            # its DMA completes, so fence the staging writes before offering.
            # Skip it when no consumer can receive the offer.
            if producer is not None and producer.has_active() and not cpu:
                with torch.cuda.device(device):
                    torch.cuda.synchronize(device)
            # Offer the finished chunk before yielding its tensors, so local
            # ranks copy it while this rank hands it to vLLM.
            token = producer.offer(chunk, buf) if producer is not None else None
            outstanding = token
            active = buf
            flat = buf["flat"]
            reuse = None
            clone_tensors = False
            if producer is not None and _aliases_staging(chunk, clone):
                # Yielded tensors alias staging, so a weight loader could write
                # into bytes a consumer is copying. Wait for every ack first.
                reuse = producer.release(token)
                outstanding = None
                token = None
                # A stalled consumer may still read the source, so the yielded
                # tensors must not alias it when the buffer is retired.
                clone_tensors = not reuse
            for t in chunk.tensors:
                size = t.end - t.start
                if size == 0:
                    yield t.name, torch.empty(t.shape, dtype=getattr(torch, DTYPES[t.dtype][1]), device=where)
                    continue
                rel = t.start - chunk.start
                raw = flat[rel : rel + size]
                # Realign odd offsets; copy out of staging unless clone is off.
                if rel % DTYPES[t.dtype][0] or clone_tensors or (clone and not chunk.dedicated):
                    raw = raw.clone()
                yield t.name, tensor(t, raw)
            for t, offset, length in chunk.parts:
                if offset == 0:
                    joined[t.name] = torch.empty(t.end - t.start, dtype=torch.uint8, device=where)
                rel = t.start + offset - chunk.start
                joined[t.name][offset : offset + length].copy_(flat[rel : rel + length])
                if offset + length == t.end - t.start:
                    yield t.name, tensor(t, joined.pop(t.name))
            active = None
            done(buf)
            # A producer may reuse a staging buffer only after every local
            # rank it offered the chunk to has released it.
            if reuse is None:
                reuse = producer.release(token) if producer is not None else True
            outstanding = None
            if chunk.dedicated:
                wait(buf)  # then drop it; tensors handed out keep their own reference
                if not reuse:
                    producer.retire(buf)
            elif reuse:
                free.append(buf)
            else:
                producer.retire(buf)
                free.append(new_buffer(staging_bytes))
    finally:
        for fut, _, _ in inflight:
            fut.cancel()
        pool.shutdown(wait=True)
        if outstanding is not None:
            producer.release(outstanding)
        if active is not None:
            done(active)
        # Reads have stopped; wait for queued GPU work before buffers are dropped.
        for buf in free + [b for _, _, b in inflight] + ([active] if active else []):
            wait(buf)


# Local chunk sharing -----------------------------------------------------
#
# A regular checkpoint makes every local rank read the same bytes. When
# share_chunks allows it, the lowest local rank reads each chunk once into
# exportable staging memory and sends the other local ranks a descriptor for
# that allocation over a Unix socket. Those ranks copy the chunk into their
# own exportable staging memory through the dataplane's GPU copy route.
#
# The rendezvous calls one CPU collective group and three all_gather_object
# calls, in the same order on every rank. After that no rank calls a
# collective while loading. Weight loading is assumed to run no cross-rank
# collective between chunks; every wait for a peer is bounded by
# share_wait_seconds, so a stalled peer cannot hang the load indefinitely.


def _init_share_stats(stats) -> None:
    stats.setdefault("share_role", None)
    stats.setdefault("share_copied", 0)
    stats.setdefault("share_bytes", 0)
    stats.setdefault("share_served", 0)
    stats.setdefault("share_served_bytes", 0)
    stats.setdefault("share_fallbacks", {})
    stats.setdefault("share_retired", 0)


def _chunk_identity(chunk) -> tuple:
    return (chunk.file, chunk.etag, chunk.start, chunk.end - chunk.start)


def chunk_fingerprint(chunks) -> str:
    """A stable digest of a chunk sequence, to find ranks that plan the same reads."""
    digest = hashlib.sha256()
    for chunk in chunks:
        digest.update(json.dumps(list(_chunk_identity(chunk))).encode())
        digest.update(b"\0")
    return digest.hexdigest()


def _boot_id() -> str:
    try:
        with open("/proc/sys/kernel/random/boot_id") as f:
            return f.read().strip()
    except OSError:
        return ""


def _torch_distributed():
    """torch.distributed when it is available and initialized, else None."""
    try:
        import torch
    except ImportError:
        return None
    dist = getattr(torch, "distributed", None)
    if dist is None:
        return None
    try:
        if not dist.is_available() or not dist.is_initialized():
            return None
    except (AttributeError, RuntimeError):
        return None
    return dist


def _share_ineligible(opts, dist):
    """Why sharing cannot be attempted, or None when it can."""
    if opts["sharded_state"]:
        return "sharded_state checkpoints are already split per rank"
    if opts["tensor_device"] != "cuda":
        return "tensor_device is not cuda"
    if not opts["use_vmm"]:
        return "use_vmm is false, so staging memory cannot be exported"
    if dist is None:
        return "torch.distributed is not available and initialized"
    try:
        world = dist.get_world_size()
    except (AttributeError, RuntimeError):
        return "torch.distributed has no world size"
    if world <= 1:
        return f"torch.distributed world size is {world}"
    return None


def _share_cpu_group(dist):
    """A CPU process group and whether this call created it."""
    try:
        from vllm.distributed.parallel_state import get_world_group

        group = getattr(get_world_group(), "cpu_group", None)
        if group is not None:
            return group, False
    except Exception:  # noqa: BLE001 - no world group means fall back to a new one
        pass
    available = getattr(dist, "is_gloo_available", None)
    if callable(available) and not available():
        return None, False
    try:
        return dist.new_group(backend="gloo"), True
    except Exception:  # noqa: BLE001 - a backend without Gloo cannot share
        return None, False


def _recv_exact(sock, size: int) -> bytes:
    out = bytearray()
    while len(out) < size:
        data = sock.recv(size - len(out))
        if not data:
            raise EOFError("share connection closed")
        out += data
    return bytes(out)


def _recv_frame(sock):
    (size,) = SHARE_FRAME_LENGTH.unpack(_recv_exact(sock, SHARE_FRAME_LENGTH.size))
    if size > MAX_SHARE_FRAME_BYTES:
        raise ValueError("share frame too large")
    return json.loads(_recv_exact(sock, size))


def _send_frame(sock, message: dict, fd: int | None = None) -> None:
    body = json.dumps(message, sort_keys=True).encode()
    if len(body) > MAX_SHARE_FRAME_BYTES:
        raise ValueError("share frame too large")
    frame = SHARE_FRAME_LENGTH.pack(len(body)) + body
    if fd is None:
        sock.sendall(frame)
        return
    sent = socket.send_fds(sock, [frame], [fd])
    if sent < len(frame):
        sock.sendall(frame[sent:])


class _OfferReader:
    """Reads framed messages from the producer, keeping received descriptors in order."""

    def __init__(self, sock) -> None:
        self.sock = sock
        self.buf = bytearray()
        self.fds = collections.deque()

    def _fill(self) -> None:
        flags = getattr(socket, "MSG_CMSG_CLOEXEC", 0)
        data, ancillary, _, _ = self.sock.recvmsg(1 << 16, socket.CMSG_SPACE(16 * 4), flags)
        for level, kind, payload in ancillary:
            if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
                values = array.array("i")
                values.frombytes(payload[: len(payload) - len(payload) % 4])
                self.fds.extend(values)
        if not data:
            raise EOFError("share connection closed")
        self.buf += data

    def read(self) -> dict:
        while len(self.buf) < SHARE_FRAME_LENGTH.size:
            self._fill()
        (size,) = SHARE_FRAME_LENGTH.unpack_from(self.buf)
        if size > MAX_SHARE_FRAME_BYTES:
            raise ValueError("share frame too large")
        while len(self.buf) < SHARE_FRAME_LENGTH.size + size:
            self._fill()
        body = bytes(self.buf[SHARE_FRAME_LENGTH.size : SHARE_FRAME_LENGTH.size + size])
        del self.buf[: SHARE_FRAME_LENGTH.size + size]
        return json.loads(body)

    def take_fd(self) -> int:
        if not self.fds:
            raise ValueError("share offer arrived without a descriptor")
        return self.fds.popleft()

    def close(self) -> None:
        while self.fds:
            try:
                os.close(self.fds.popleft())
            except OSError:
                pass


class _ProducerConn:
    """One consumer connection on the producer, with its acknowledgments."""

    def __init__(self, sock) -> None:
        self.sock = sock
        self._cond = threading.Condition()
        self._acks = {}
        self.closed = False
        self.closed_locally = False
        self.stop = False
        self.malformed = False
        self._thread = threading.Thread(target=self._read_acks, daemon=True)
        self._thread.start()

    def _read_acks(self) -> None:
        try:
            while True:
                message = _recv_frame(self.sock)
                if not isinstance(message, dict) or message.get("type") != "ack":
                    raise ValueError("bad share acknowledgment")
                seq = message.get("seq")
                with self._cond:
                    self._acks[seq] = message
                    if message.get("stop"):
                        self.stop = True
                    self._cond.notify_all()
        except (OSError, EOFError):
            pass
        except ValueError:
            # A malformed acknowledgment is not proof that the copy finished,
            # so count it as a protocol fallback and retire the buffer.
            with self._cond:
                self.malformed = True
        finally:
            with self._cond:
                self.closed = True
                self._cond.notify_all()

    def send(self, message: dict, fd: int) -> None:
        _send_frame(self.sock, message, fd)

    def wait_ack(self, seq, deadline: float) -> str:
        """Wait for one acknowledgment and report how the wait ended.

        "released" means the consumer acknowledged and the source may be
        reused. "timeout" and "protocol" mean no usable acknowledgment arrived.
        "retired" means this producer closed the connection before the
        acknowledgment; a consumer may still hold the source descriptor, so the
        buffer must be retired. "unknown" means the consumer reported that the
        copy may have run, so the buffer must also be retired. A connection the
        consumer closed still counts as released.
        """
        with self._cond:
            while seq not in self._acks and not self.closed:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return "timeout"
                self._cond.wait(remaining)
            message = self._acks.pop(seq, None)
            if self.malformed:
                return "protocol"
            if message is None:
                return "retired" if self.closed_locally else "released"
            if message.get("status") == "unknown":
                return "unknown"
            return "released"

    def close(self) -> None:
        with self._cond:
            self.closed_locally = True
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass
        with self._cond:
            self.closed = True
            self._cond.notify_all()


class _ShareProducer:
    """Reads each chunk once and offers its allocation to local ranks."""

    role = "producer"

    def __init__(self, wait_seconds: float, stats: dict) -> None:
        self.wait_seconds = float(wait_seconds)
        self.stats = stats
        self.dir = tempfile.mkdtemp(prefix="racer-vllm-share-")
        self._listener = None
        try:
            os.chmod(self.dir, 0o700)
            self.path = os.path.join(self.dir, "chunks.sock")
            self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self._listener.bind(self.path)
            self._listener.listen(16)
            self._listener.settimeout(0.2)
        except BaseException:
            if self._listener is not None:
                try:
                    self._listener.close()
                except OSError:
                    pass
            shutil.rmtree(self.dir, ignore_errors=True)
            raise
        self._cond = threading.Condition()
        self._conns = []
        self._stop = False
        self._seq = 0
        self._retired = []
        self._finished = False
        self._accept = threading.Thread(target=self._accept_loop, daemon=True)
        self._accept.start()

    def _accept_loop(self) -> None:
        while True:
            with self._cond:
                if self._stop:
                    return
            try:
                sock, _ = self._listener.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            conn = _ProducerConn(sock)
            with self._cond:
                if self._stop:
                    conn.close()
                    return
                self._conns.append(conn)
                self._cond.notify_all()

    def wait_for_consumers(self, expected: int, timeout: float) -> None:
        """Wait a bounded time for the ranks that should share this plan."""
        deadline = time.monotonic() + max(0.0, timeout)
        with self._cond:
            while len(self._conns) < expected and not self._stop:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._cond.wait(remaining)
            got = len(self._conns)
        if got < expected:
            log.warning(
                "racer: chunk sharing: %d of %d local ranks connected; offering chunks to the ranks that did",
                got,
                expected,
            )

    def _active_conns(self):
        with self._cond:
            self._conns = [c for c in self._conns if not c.closed and not c.stop]
            return list(self._conns)

    def has_active(self) -> bool:
        """Whether any consumer can still receive an offer."""
        return bool(self._active_conns())

    def offer(self, chunk, buf):
        """Send one chunk to every active consumer. Returns a release token or None."""
        length = chunk.end - chunk.start
        if length <= 0:
            return None
        conns = self._active_conns()
        if not conns:
            return None
        target = buf["target"]
        export = getattr(target, "export_fd", None)
        size = getattr(target, "size", None)
        if not callable(export) or not isinstance(size, int):
            self._abort("staging memory cannot be exported")
            return None
        try:
            fd = export()
        except (NotImplementedError, OSError, racer.RacerError) as exc:
            self._abort(f"staging memory cannot be exported ({exc})")
            return None
        try:
            with self._cond:
                self._seq += 1
                seq = self._seq
            message = {
                "type": "offer",
                "seq": seq,
                "file": chunk.file,
                "etag": chunk.etag,
                "start": chunk.start,
                "length": length,
                "source_size": size,
                "source_offset": 0,
            }
            sent = []
            for conn in conns:
                try:
                    conn.send(message, fd)
                except (OSError, ValueError):
                    conn.close()
                    continue
                sent.append(conn)
        finally:
            os.close(fd)
        if not sent:
            return None
        self.stats["share_served"] += 1
        self.stats["share_served_bytes"] += length
        return (seq, sent)

    def release(self, token) -> bool:
        """Wait for acknowledgments.

        False means a buffer must be retired: a peer stalled, sent a malformed
        acknowledgment or reported an unknown copy outcome, or this producer
        closed the connection before an acknowledgment.
        """
        if token is None:
            return True
        seq, conns = token
        deadline = time.monotonic() + self.wait_seconds
        timed_out = protocol = unknown = retired = False
        for conn in conns:
            outcome = conn.wait_ack(seq, deadline)
            if outcome == "released":
                continue
            if outcome == "timeout":
                timed_out = True
            elif outcome == "protocol":
                protocol = True
            elif outcome == "unknown":
                unknown = True
            else:
                retired = True
            if outcome != "unknown":
                # An unknown outcome retires this chunk's source, but the
                # consumer keeps sharing its later chunks on the same socket.
                conn.close()
        fallbacks = self.stats["share_fallbacks"]
        if timed_out:
            fallbacks["timeout"] = fallbacks.get("timeout", 0) + 1
            log.warning(
                "racer: chunk sharing: a local rank did not acknowledge a chunk within %.1fs; "
                "no longer offering chunks to it and retiring the staging buffer",
                self.wait_seconds,
            )
        if protocol:
            fallbacks["protocol"] = fallbacks.get("protocol", 0) + 1
            log.warning(
                "racer: chunk sharing: a local rank sent a malformed acknowledgment; "
                "no longer offering chunks to it and retiring the staging buffer"
            )
        if unknown:
            log.warning(
                "racer: chunk sharing: a local rank reported an unknown copy outcome; retiring the staging buffer"
            )
        return not (timed_out or protocol or unknown or retired)

    def retire(self, buf) -> None:
        with self._cond:
            self._retired.append(buf)
        self.stats["share_retired"] += 1

    def _abort(self, reason: str) -> None:
        log.warning("racer: chunk sharing stopped: %s; reading independently on this rank", reason)
        with self._cond:
            conns = list(self._conns)
        for conn in conns:
            conn.close()

    def finish(self) -> None:
        """Close the socket and free retired buffers.

        The dataplane's imports and exported descriptors keep physical memory
        alive for any copy still running, so freeing a retired buffer here
        without waiting for consumers is safe. A retired buffer is never reused.
        """
        if self._finished:
            return
        self._finished = True
        with self._cond:
            self._stop = True
            conns = list(self._conns)
            self._conns = []
        try:
            self._listener.close()
        except OSError:
            pass
        self._accept.join(1.0)
        for conn in conns:
            conn.close()
        with self._cond:
            self._retired.clear()
        shutil.rmtree(self.dir, ignore_errors=True)
        if os.path.exists(self.dir):
            log.warning("racer: chunk sharing: could not remove %s", self.dir)


class _ShareConsumer:
    """Copies chunks offered by the local producer instead of reading them."""

    role = "consumer"

    def __init__(self, path: str, producer_rank: int, chunks: list, wait_seconds: float, stats: dict, client) -> None:
        self.producer_rank = producer_rank
        self.wait_seconds = float(wait_seconds)
        self.stats = stats
        self.client = client
        self._expected = {_chunk_identity(c) for c in chunks if c.end > c.start}
        self._offers = {}
        self._cond = threading.Condition()
        self._independent = False
        self._closed = False
        self._serial = 0
        self._warned = set()
        self._stats_lock = threading.Lock()
        self._send_lock = threading.Lock()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            self._sock.connect(path)
        except OSError:
            self._sock.close()
            raise
        self._reader = _OfferReader(self._sock)
        self._thread = threading.Thread(target=self._listen, daemon=True)
        self._thread.start()

    def _listen(self) -> None:
        error = None
        try:
            while True:
                message = self._reader.read()
                if not isinstance(message, dict) or message.get("type") != "offer":
                    raise ValueError("bad share offer")
                fd = self._reader.take_fd()
                seq = message.get("seq")
                try:
                    key = (
                        str(message["file"]),
                        str(message["etag"]),
                        int(message["start"]),
                        int(message["length"]),
                    )
                    offer = (int(message["seq"]), fd, int(message["source_size"]), int(message.get("source_offset", 0)))
                except (KeyError, TypeError, ValueError):
                    os.close(fd)
                    self._ack(seq, "untouched", stop=True)
                    raise ValueError("bad share offer fields") from None
                with self._cond:
                    abandon = self._closed or self._independent
                    bad = key not in self._expected or key in self._offers
                    if not abandon and not bad:
                        self._offers[key] = offer
                        self._serial += 1
                        self._cond.notify_all()
                if abandon:
                    # No copy was submitted for this offer, so acknowledging it
                    # untouched lets the producer reuse its staging buffer.
                    os.close(fd)
                    self._ack(offer[0], "untouched", stop=True)
                    return
                if bad:
                    os.close(fd)
                    self._ack(offer[0], "untouched", stop=True)
                    raise ValueError("share offer does not match this rank's chunk plan")
        except (OSError, EOFError) as exc:
            error = exc
        except ValueError as exc:
            error = exc
            log.warning("racer: chunk sharing: %s; reading independently", exc)
        finally:
            with self._cond:
                normal_close = self._closed
                if not normal_close:
                    self._independent = True
                self._cond.notify_all()
            if error is not None and not normal_close:
                reason = "protocol" if isinstance(error, ValueError) else "eof"
                self._bump_fallback(reason)
                log.debug("racer: chunk sharing: consumer stopped (%s)", error)

    def _set_independent(self) -> None:
        with self._cond:
            if not self._independent:
                self._independent = True
                self._cond.notify_all()

    def _bump_fallback(self, reason: str) -> None:
        with self._stats_lock:
            fallbacks = self.stats["share_fallbacks"]
            fallbacks[reason] = fallbacks.get(reason, 0) + 1

    def _fallback(self, reason: str, detail: str) -> None:
        self._bump_fallback(reason)
        with self._stats_lock:
            first = reason not in self._warned
            self._warned.add(reason)
        if first:
            log.warning("racer: chunk sharing: %s; reading the affected chunks independently", detail)

    def _abandon(self, offers, stop: bool = True) -> None:
        """Close abandoned offers and acknowledge them untouched, so the producer can reuse the buffer."""
        for offer in offers:
            try:
                os.close(offer[1])
            except OSError:
                pass
            self._ack(offer[0], "untouched", stop=stop)

    def _take(self, chunk):
        key = _chunk_identity(chunk)
        reason = None
        abandoned = []
        offer = None
        with self._cond:
            deadline = time.monotonic() + self.wait_seconds
            while key not in self._offers:
                if self._independent or self._closed:
                    reason = "stopped"
                    break
                serial = self._serial
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    self._independent = True
                    self._cond.notify_all()
                    reason = "timeout"
                    break
                self._cond.wait(remaining)
                if self._serial != serial:
                    # An offer arrived, so restart the wait for this chunk.
                    deadline = time.monotonic() + self.wait_seconds
            if reason is None:
                offer = self._offers.pop(key)
                if self._independent or self._closed:
                    abandoned = [offer] + list(self._offers.values())
                    self._offers.clear()
                    offer = None
                    reason = "stopped"
            if reason is not None and not abandoned:
                abandoned = list(self._offers.values())
                self._offers.clear()
        if reason == "timeout":
            self._fallback(
                "timeout",
                "no chunk offer from local rank %d within %.1fs" % (self.producer_rank, self.wait_seconds),
            )
        self._abandon(abandoned, stop=True)
        return offer

    def _ack(self, seq: int, status: str, stop: bool = False) -> None:
        with self._send_lock:
            try:
                _send_frame(self._sock, {"type": "ack", "seq": seq, "status": status, "stop": bool(stop)})
            except OSError:
                self._set_independent()

    def consume(self, chunk, buf, read, wait, new_buffer, stats):
        """Copy the offered chunk into buf, or read it independently on any fallback."""
        if chunk.end == chunk.start:
            return _Delivered(read(chunk, buf), buf)
        offer = self._take(chunk)
        if offer is None:
            return _Delivered(read(chunk, buf), buf)
        seq, source_fd, source_size, source_offset = offer
        dest = buf["target"]
        dest_fd = None
        acked = False
        copy_started = False
        try:
            wait(buf)
            try:
                dest_fd = dest.export_fd()
            except (AttributeError, NotImplementedError, OSError, racer.RacerError) as exc:
                self._ack(seq, "untouched", stop=True)
                acked = True
                self._set_independent()
                self._fallback("unsupported", f"staging memory cannot be exported ({exc})")
                return _Delivered(read(chunk, buf), buf)
            try:
                copy_started = True
                self.client.gpu_copy(
                    source_fd,
                    source_size,
                    dest_fd,
                    dest.size,
                    chunk.end - chunk.start,
                    source_offset=source_offset,
                    destination_offset=0,
                )
            except racer.GpuCopyUnsupported as exc:
                self._ack(seq, "untouched", stop=True)
                acked = True
                self._set_independent()
                self._fallback("unsupported", f"the dataplane has no GPU copy route ({exc})")
                return _Delivered(read(chunk, buf), buf)
            except racer.GpuCopyBusy as exc:
                self._ack(seq, "untouched")
                acked = True
                self._fallback("busy", f"the dataplane is busy ({exc})")
                return _Delivered(read(chunk, buf), buf)
            except racer.GpuCopyRejected as exc:
                self._ack(seq, "untouched")
                acked = True
                self._fallback("rejected", f"the dataplane rejected a chunk copy ({exc})")
                return _Delivered(read(chunk, buf), buf)
            except racer.GpuCopyUntouched as exc:
                self._ack(seq, "untouched")
                acked = True
                self._fallback("untouched", f"the chunk copy did not run ({exc})")
                return _Delivered(read(chunk, buf), buf)
            except racer.GpuCopyUnknown as exc:
                self._ack(seq, "unknown")
                acked = True
                with self._stats_lock:
                    self.stats["share_retired"] += 1
                self._fallback("unknown", f"the chunk copy outcome is unknown ({exc})")
                fresh = new_buffer()
                return _Delivered(read(chunk, fresh), fresh, retired=True)
            except (OSError, ValueError) as exc:
                self._ack(seq, "untouched")
                acked = True
                self._fallback("transport", f"the chunk copy could not be sent ({exc})")
                return _Delivered(read(chunk, buf), buf)
            self._ack(seq, "done")
            acked = True
            with self._stats_lock:
                self.stats["share_copied"] += 1
                self.stats["share_bytes"] += chunk.end - chunk.start
            return _Delivered(None, buf)
        finally:
            if not acked:
                # Before the copy call the destination is untouched. Once the
                # request may have been sent, the outcome is unknown, so the
                # producer must not reuse the source either.
                self._ack(seq, "unknown" if copy_started else "untouched", stop=True)
            try:
                os.close(source_fd)
            except OSError:
                pass
            if dest_fd is not None:
                try:
                    os.close(dest_fd)
                except OSError:
                    pass

    def finish(self) -> None:
        with self._cond:
            if self._closed:
                return
            self._closed = True
            self._independent = True
            offers = list(self._offers.values())
            self._offers.clear()
            self._cond.notify_all()
        self._abandon(offers, stop=True)
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(1.0)
        self._reader.close()


def setup_share(opts: dict, chunks: list, stats: dict, client):
    """Rendezvous with local ranks and return a producer or consumer session, or None.

    Every rank whose settings allow sharing calls the same three collectives in
    the same order, whether or not it ends up as a participant. A failure
    after the rendezvous makes every rank read independently.
    """
    _init_share_stats(stats)
    mode = opts["share_chunks"]
    if mode == SHARE_FALSE:
        return None
    dist = _torch_distributed()
    reason = _share_ineligible(opts, dist)
    if reason is not None:
        if mode == SHARE_TRUE:
            log.warning(
                "racer: share_chunks=true, but chunk sharing is not available: %s; reading independently", reason
            )
        else:
            log.debug("racer: chunk sharing is not available: %s; reading independently", reason)
        return None
    group, created = _share_cpu_group(dist)
    if group is None:
        if mode == SHARE_TRUE:
            log.warning("racer: share_chunks=true, but no CPU process group is available; reading independently")
        return None
    try:
        return _share_rendezvous(opts, chunks, stats, client, dist, group)
    except Exception as exc:
        log.warning("racer: chunk sharing setup failed (%s: %s); reading independently", type(exc).__name__, exc)
        return None
    finally:
        if created:
            try:
                dist.destroy_process_group(group)
            except Exception as exc:  # noqa: BLE001 - cleanup must not hide the result
                log.warning("racer: destroying the chunk-sharing process group failed (%s: %s)", type(exc).__name__, exc)


def _bump_setup_fallback(stats, reason: str) -> None:
    fallbacks = stats["share_fallbacks"]
    fallbacks[reason] = fallbacks.get(reason, 0) + 1


def _share_rendezvous(opts, chunks, stats, client, dist, group):
    wait_seconds = opts["share_wait_seconds"]
    hostname = socket.gethostname()
    boot_id = _boot_id()
    rank = dist.get_rank()
    world = dist.get_world_size(group=group)
    facts = {
        "hostname": hostname,
        "boot_id": boot_id,
        "rank": rank,
        "fingerprint": chunk_fingerprint(chunks),
    }
    gathered = [None] * world
    dist.all_gather_object(gathered, facts, group=group)
    if any(not isinstance(g, dict) for g in gathered):
        log.warning("racer: chunk sharing: a rank sent an invalid rendezvous record; reading independently")
        return None
    node = [g for g in gathered if g["hostname"] == hostname and g["boot_id"] == boot_id]
    if not node:
        return None
    node.sort(key=lambda g: g["rank"])
    producer_record = node[0]
    producer_rank = producer_record["rank"]
    producer_fingerprint = producer_record["fingerprint"]
    consumers = sorted(
        g["rank"] for g in node if g["rank"] != producer_rank and g["fingerprint"] == producer_fingerprint
    )
    is_producer = rank == producer_rank

    producer = None
    payload = {"path": None}
    if is_producer and consumers:
        try:
            producer = _ShareProducer(wait_seconds, stats)
            payload = {"path": producer.path}
        except Exception as exc:  # noqa: BLE001 - every rank must reach the next collective
            log.warning("racer: chunk sharing: cannot create the sharing socket (%s); reading independently", exc)
            payload = {"error": str(exc)}
    paths = [None] * world
    try:
        dist.all_gather_object(paths, payload, group=group)
    except BaseException:
        if producer is not None:
            producer.finish()
        raise

    path_by_rank = {record["rank"]: record_payload for record, record_payload in zip(gathered, paths)}
    entry = path_by_rank.get(producer_rank)

    consumer = None
    connected = False
    if not is_producer and rank in consumers:
        if not isinstance(entry, dict) or not entry.get("path"):
            log.warning("racer: chunk sharing: the local producer has no sharing socket; reading independently")
            _bump_setup_fallback(stats, "connect")
        else:
            try:
                consumer = _ShareConsumer(entry["path"], producer_rank, chunks, wait_seconds, stats, client)
            except Exception as exc:  # noqa: BLE001 - every rank must reach the next collective
                log.warning("racer: chunk sharing: cannot connect to the local producer (%s); reading independently", exc)
                _bump_setup_fallback(stats, "connect")
            else:
                connected = True
    # Gather connect results so the producer waits only for ranks that
    # connected. Every rank reaches this collective, even after a failure.
    results = [None] * world
    try:
        dist.all_gather_object(results, {"connected": bool(connected)}, group=group)
    except BaseException:
        if consumer is not None:
            consumer.finish()
        if producer is not None:
            producer.finish()
        raise

    connected_by_rank = {record["rank"]: result for record, result in zip(gathered, results)}
    try:
        if is_producer:
            if producer is None:
                return None
            expected = [
                rank
                for rank in consumers
                if isinstance(connected_by_rank.get(rank), dict) and connected_by_rank[rank].get("connected")
            ]
            producer.wait_for_consumers(len(expected), wait_seconds)
            if not producer.has_active():
                # No local rank connected, so there is nothing to offer and no
                # reason to keep a sharing session or synchronize for it.
                producer.finish()
                return None
            stats["share_role"] = "producer"
            return producer
        if consumer is not None:
            stats["share_role"] = "consumer"
            return consumer
        if facts["fingerprint"] != producer_fingerprint:
            log.info("racer: this rank's chunk plan differs from the local producer; reading independently")
        return None
    except BaseException:
        if consumer is not None:
            consumer.finish()
        if producer is not None:
            producer.finish()
        raise


def prefetch_id(uri: ModelURI, pinned: list) -> str:
    """A stable ticket id for this model version and set of files.

    The entries are sorted first, so the id depends only on the set of
    files, not the order they were collected in.
    """
    digest = hashlib.sha256(str(uri).encode())
    for name, meta in sorted(pinned, key=lambda entry: (entry[0], entry[1].etag)):
        digest.update(b"\0")
        digest.update(name.encode())
        digest.update(b"\0")
        digest.update(meta.etag.encode())
    return PREFETCH_ID_PREFIX + digest.hexdigest()[:32]


def next_prefetch_position(status) -> tuple:
    """The (generation, sequence) that restarts or updates an existing ticket.

    Racer replays a retained status, including a terminal one, for the same
    (generation, sequence) and payload; only a higher position restarts it.
    Roll over at the counter maximum, and fail when both counters are spent.
    """
    generation, sequence = status.generation, status.sequence
    if sequence < MAX_PREFETCH_COUNTER:
        return generation, sequence + 1
    if generation < MAX_PREFETCH_COUNTER:
        return generation + 1, 0
    raise racer.RacerError("racer: prefetch ticket counters exhausted")


def prefetch_weights(client, uri: ModelURI, pinned: list, ttl_seconds: int):
    """Ask the dataplane to fill the weight pages in the background.

    A read that needs a page a prefetch is filling joins that fill, so this
    raises the number of origin requests in flight without more staging
    memory. The loader still reads every page. The ticket is best effort: a
    dataplane without prefetch, or a passthrough cache, rejects it.

    An existing ticket is resubmitted one position higher, so a repeated load
    restarts a terminal ticket and revalidates any pages evicted since. An
    absent ticket (404) starts at (0, 0). The id stays stable for the model
    version, so the status read and the PUT always address the same ticket.
    """
    refs = []
    for name, meta in pinned:
        req = uri.request(name)
        refs.append(racer.PrefetchRef(key=req.hex, etag=meta.etag, metadata=req.metadata))
    ticket = prefetch_id(uri, pinned)
    try:
        status = client.prefetch_status(ticket)
    except racer.PrefetchError as exc:
        if exc.status != 404:
            raise
        generation, sequence = 0, 0
    else:
        generation, sequence = next_prefetch_position(status)
    spec = racer.PrefetchSpec(
        refs=refs,
        priority="high",
        ttl_seconds=ttl_seconds,
        generation=generation,
        sequence=sequence,
    )
    return client.prefetch(ticket, spec)


def summary(stats: dict, seconds: float, uri) -> str:
    """The one-line load summary."""
    # Shared bytes were not read from Racer but are still part of the loaded model.
    total = (sum(stats["bytes"].values()) + stats.get("share_bytes", 0)) / (1 << 30)
    rate = total / seconds if seconds > 0 else 0.0
    modes = " ".join(
        f"{m}={stats['reads'][m]} ({stats['bytes'][m] / (1 << 30):.2f} GiB)"
        for m in (racer.HOST, racer.STREAM)
    )
    text = (
        f"racer: loaded {stats['files']} files, {total:.2f} GiB in {seconds:.2f}s ({rate:.2f} GiB/s) "
        f"from {uri}; reads by delivery mode: {modes}"
    )
    if stats.get("skipped_tensors"):
        text += (
            f"; skipped {stats['skipped_tensors']} tensors ({stats['skipped_bytes'] / (1 << 30):.2f} GiB) "
            f"and {stats['skipped_files']} whole files by tensor selection"
        )
    role = stats.get("share_role")
    if role == "consumer" and stats.get("share_copied"):
        text += (
            f"; shared {stats['share_copied']} chunks ({stats['share_bytes'] / (1 << 30):.2f} GiB) from a local "
            "rank, avoiding those Racer reads"
        )
    elif role == "producer" and stats.get("share_served"):
        text += (
            f"; served {stats['share_served']} chunks ({stats['share_served_bytes'] / (1 << 30):.2f} GiB) to "
            "local ranks"
        )
    fallbacks = stats.get("share_fallbacks") or {}
    if fallbacks:
        text += "; share fallbacks: " + ", ".join(f"{reason}={count}" for reason, count in sorted(fallbacks.items()))
    if stats.get("share_retired"):
        text += f"; retired {stats['share_retired']} staging buffers"
    return text


def _size(n: int) -> str:
    return f"{n / (1 << 40):.2f} TiB" if n >= 1 << 40 else f"{n / (1 << 30):.2f} GiB"


def warn_tp(tp_size: int, nbytes: int, sharing: bool = False) -> None:
    """Warn once per process about the cost a regular checkpoint has across ranks."""
    global _tp_warned
    if tp_size <= 1 or _tp_warned:
        return
    _tp_warned = True
    if sharing:
        log.warning(
            "racer: regular checkpoint with tensor_parallel_size=%d: local ranks share chunks through GPU copies, "
            "so the node reads about %s instead of %s. The copies still cost dataplane and PCIe work. Save a "
            "sharded_state checkpoint (vLLM %s) and load it with sharded_state=true, so each rank reads only its "
            "own shard",
            tp_size,
            _size(nbytes),
            _size(nbytes * tp_size),
            SHARDED_STATE_SCRIPT,
        )
        return
    log.warning(
        "racer: regular checkpoint with tensor_parallel_size=%d: every rank reads all %s, so the node reads %s. "
        "Repeat reads are cache hits but still cost client, dataplane and PCIe work. Save a sharded_state "
        "checkpoint (vLLM %s) and load it with sharded_state=true, so each rank reads only its own shard",
        tp_size,
        _size(nbytes),
        _size(nbytes * tp_size),
        SHARDED_STATE_SCRIPT,
    )


# vLLM sharded_state checkpoints, as written by ShardedStateLoader.save_model:
# each tensor/pipeline parallel rank has its own files, already split.


def pattern_fields(pattern) -> set:
    """Placeholder names in a pattern, ignoring format specs such as {rank:02d}."""
    return {f for _, f, _, _ in string.Formatter().parse(pattern) if f is not None}


def render_pattern(pattern, part: int, tp_rank=0, tp_size=1, pp_rank=0, pp_size=1) -> str:
    """File name of one part, with vLLM's pattern checks."""
    if pattern is None:
        pattern = PP_AND_TP_PATTERN if pp_size > 1 else TP_ONLY_PATTERN
    fields = pattern_fields(pattern)
    unsupported = fields - {"pp_rank", "tp_rank", "rank", "part"}
    if unsupported:
        raise ValueError(f"pattern {pattern!r} uses unsupported placeholders {sorted(unsupported)}")
    if "part" not in fields:
        raise ValueError(f"pattern {pattern!r} needs a {{part}} placeholder")
    if pp_size > 1 and "pp_rank" not in fields:
        raise ValueError(f"pattern {pattern!r} does not embed the pipeline parallel rank")
    if pp_size == 1 and "pp_rank" in fields:
        raise ValueError(f"pattern {pattern!r} requires pipeline parallelism, but the pipeline parallel size is 1")
    if tp_size > 1 and not fields & {"tp_rank", "rank"}:
        raise ValueError(f"pattern {pattern!r} does not embed the tensor parallel rank")
    name = pattern.format(pp_rank=pp_rank, tp_rank=tp_rank, rank=tp_rank, part=part)
    if _unsafe(name):
        raise ValueError(f"unsafe file name from pattern: {name!r}")
    return name


def rank_files(client, uri: ModelURI, pattern, ranks: dict) -> list:
    """This rank's files: part 0, 1, ... until one is missing (Racer has no listing)."""
    files = []
    for part in range(MAX_PARTS):
        name = render_pattern(pattern, part, **ranks)
        try:
            client.stat(uri.request(name))
        except racer.NotFound:
            break
        files.append(name)
    if not files:
        first = render_pattern(pattern, 0, **ranks)
        raise ValueError(f"racer loader: no sharded_state files for this rank in {uri} (looked for {uri.key(first)})")
    return files


def sharded_files(client, uri: ModelURI, pattern=None) -> list:
    """Every rank's sharded_state files, probing rank 0, 1, ... until one has no part 0."""
    for pat in [pattern] if pattern else [TP_ONLY_PATTERN, PP_AND_TP_PATTERN]:
        fields = pattern_fields(pat)
        pp = "pp_rank" in fields
        tp = bool(fields & {"tp_rank", "rank"})
        files = []
        for pp_rank in range(MAX_PARTS if pp else 1):
            n = len(files)
            for tp_rank in range(MAX_PARTS if tp else 1):
                ranks = {"tp_rank": tp_rank, "tp_size": 2 if tp else 1, "pp_rank": pp_rank, "pp_size": 2 if pp else 1}
                try:
                    files += rank_files(client, uri, pat, ranks)
                except ValueError:
                    break
            if len(files) == n:
                break
        if files:
            return files
    return []


def vllm_ranks() -> dict:
    from vllm.distributed import (
        get_pipeline_model_parallel_rank,
        get_pp_group,
        get_tensor_model_parallel_rank,
        get_tp_group,
    )

    return {
        "tp_rank": get_tensor_model_parallel_rank(),
        "tp_size": get_tp_group().world_size,
        "pp_rank": get_pipeline_model_parallel_rank(),
        "pp_size": get_pp_group().world_size,
    }


def _tp_size() -> int:
    """This process's tensor parallel size, or 1 outside a vLLM worker."""
    try:
        return vllm_ranks()["tp_size"]
    except (ImportError, AssertionError):
        return 1


def load_state(state_dict: dict, weights) -> None:
    """Copy (name, tensor) pairs into the parameters, as vLLM's ShardedStateLoader does.

    A tensor smaller than its parameter (for example LoRA padding) goes into
    a narrowed view. Every key must be loaded exactly once.
    """
    remaining = dict(state_dict)
    for key, tensor in weights:
        param = remaining.pop(key, None)
        if param is None:
            what = "appears twice in" if key in state_dict else "is unexpected in"
            raise ValueError(f"racer loader: tensor {key!r} {what} the sharded checkpoint")
        if param.dtype != tensor.dtype:
            log.warning(
                "racer: loading weight %s with dtype %s into parameter with dtype %s", key, tensor.dtype, param.dtype
            )
        shape = tuple(param.shape)
        if len(tensor.shape) != len(shape):
            raise ValueError(f"racer loader: tensor {key!r} has shape {tuple(tensor.shape)}, parameter has {shape}")
        data = param.data
        for dim, size in enumerate(tensor.shape):
            if size < shape[dim]:
                data = data.narrow(dim, 0, size)
        if tuple(tensor.shape) != shape:
            log.warning(
                "racer: loading tensor of shape %s into parameter %r of shape %s", tuple(tensor.shape), key, shape
            )
        data.copy_(tensor)
    if remaining:
        raise ValueError(f"racer loader: missing keys {tuple(sorted(remaining))[:10]} in the sharded checkpoint")


def _bool_option(extra: dict, key: str, default: bool) -> bool:
    """A boolean option, also accepting the strings "true" and "false"."""
    value = extra.get(key, default)
    if isinstance(value, bool):
        return value
    if isinstance(value, str) and value.strip().lower() in ("true", "false"):
        return value.strip().lower() == "true"
    raise ValueError(f"{key} must be a boolean or 'true' or 'false', not {value!r}")


def _int_option(extra: dict, key: str, default: int) -> int:
    """An integer option, also accepting numeric strings."""
    value = extra.get(key, default)
    if isinstance(value, bool):
        raise ValueError(f"{key} must be an integer, not {value!r}")
    try:
        return int(value)
    except (TypeError, ValueError):
        raise ValueError(f"{key} must be an integer, not {value!r}") from None


def _seconds_option(extra: dict, key: str, default: float) -> float:
    """A positive number of seconds, also accepting numeric strings."""
    value = extra.get(key, default)
    if isinstance(value, bool):
        raise ValueError(f"{key} must be a number of seconds, not {value!r}")
    try:
        seconds = float(value)
    except (TypeError, ValueError):
        raise ValueError(f"{key} must be a number of seconds, not {value!r}") from None
    if not math.isfinite(seconds) or seconds <= 0:
        raise ValueError(f"{key} must be a finite number of seconds greater than 0, not {value!r}")
    return seconds


def _share_option(extra: dict) -> str:
    """share_chunks as "auto", "true" or "false"."""
    value = extra.get("share_chunks", SHARE_AUTO)
    if isinstance(value, bool):
        return SHARE_TRUE if value else SHARE_FALSE
    if isinstance(value, str) and value.strip().lower() in SHARE_MODES:
        return value.strip().lower()
    raise ValueError(f"share_chunks must be 'auto', 'true' or 'false', not {value!r}")


def _patterns(extra: dict, key: str) -> list:
    """A list of regular expressions; a single string is one expression."""
    value = extra.get(key) or []
    if isinstance(value, str):
        value = [value]
    if not isinstance(value, list) or not all(isinstance(v, str) for v in value):
        raise ValueError(f"{key} must be a list of regular expressions, not {value!r}")
    try:
        return [re.compile(v) for v in value]
    except re.error as exc:
        raise ValueError(f"{key}: bad regular expression: {exc}") from None


def settings(extra: dict) -> dict:
    """Loader options from model_loader_extra_config, with defaults."""
    retry = extra.get("mode_retry_seconds", racer.DEFAULT_MODE_RETRY_SECONDS)
    prefetch_ttl = _int_option(extra, "prefetch_ttl_seconds", DEFAULT_PREFETCH_TTL_SECONDS)
    if prefetch_ttl < 0:
        raise ValueError("prefetch_ttl_seconds must be at least 0")
    device = extra.get("tensor_device", TENSOR_DEVICES[0])
    if device not in TENSOR_DEVICES:
        raise ValueError(f"tensor_device must be one of {', '.join(TENSOR_DEVICES)}, not {device!r}")
    return {
        "uri": extra.get("uri"),
        "staging_bytes": int(extra.get("staging_bytes", DEFAULT_STAGING_BYTES)),
        "concurrency": int(extra.get("concurrency", DEFAULT_CONCURRENCY)),
        "clone": bool(extra.get("clone", True)),
        "socket": extra.get("socket"),
        "use_vmm": bool(extra.get("use_vmm", True)),
        "mode_retry_seconds": None if retry is None else float(retry),
        "sharded_state": bool(extra.get("sharded_state", False)),
        "pattern": extra.get("pattern"),
        "prefetch": _bool_option(extra, "prefetch", DEFAULT_PREFETCH),
        "prefetch_ttl_seconds": prefetch_ttl,
        "tensor_device": device,
        "tensor_include": _patterns(extra, "tensor_include"),
        "tensor_exclude": _patterns(extra, "tensor_exclude"),
        "share_chunks": _share_option(extra),
        "share_wait_seconds": _seconds_option(extra, "share_wait_seconds", DEFAULT_SHARE_WAIT_SECONDS),
    }


def register() -> None:
    """vllm.general_plugins entry point: add --load-format racer. Safe to call twice."""
    global _registered
    if _registered:
        return
    from vllm.model_executor.model_loader import register_model_loader
    from vllm.model_executor.model_loader.base_loader import BaseModelLoader

    class RacerModelLoader(BaseModelLoader):
        """Loads safetensors weights from a Racer cache."""

        def __init__(self, load_config):
            super().__init__(load_config)
            self.opts = settings(dict(getattr(load_config, "model_loader_extra_config", None) or {}))
            self.draft = self.inherited = False
            self.target = None

        def load_model(self, vllm_config, model_config, *args, **kwargs):
            # A speculative decoding drafter gets the target's load config
            # unless draft_load_config is set. Tell the loads apart as vLLM
            # 0.33's IpcModelLoader does; the base load_model calls load_weights.
            spec = getattr(vllm_config, "speculative_config", None)
            self.draft = spec is not None and model_config is getattr(spec, "draft_model_config", None)
            self.inherited = self.draft and getattr(spec, "draft_load_config", None) is None
            self.target = getattr(vllm_config, "model_config", None)
            return super().load_model(vllm_config, model_config, *args, **kwargs)

        def _target_uri(self):
            """The target model's URI, or None when it is unknown."""
            if self.target is None:
                return None
            try:
                return resolve_uri(str(self.target.model), self.opts if self.inherited else {})
            except (ValueError, OSError):
                return None

        def _open(self, model_config):
            """Return (uri, client, file names, pins)."""
            o = self.opts
            path = str(model_config.model)
            if o["sharded_state"] and self.inherited:
                raise ValueError(
                    "racer loader: the draft model inherited the target's load config with sharded_state, so it "
                    "would read the target's rank files; set draft_load_config in --speculative-config, for example "
                    '{"load_format": "racer", "model_loader_extra_config": {"sharded_state": false}}, '
                    "or point it at a sharded_state checkpoint of the draft model"
                )
            extra = o
            if self.inherited and self.target is not None and path != str(self.target.model):
                extra = {**o, "uri": None}  # the inherited uri names the target's checkpoint
            uri = resolve_uri(path, extra)
            pins = resolve_pins(path, uri)
            client = racer.Client(
                cache=uri.cache,
                socket_path=o["socket"],
                staging_bytes=o["staging_bytes"],
                mode_retry_seconds=o["mode_retry_seconds"],
                pin_staging=o["tensor_device"] == "cuda",
            )
            try:
                if o["sharded_state"]:
                    ranks = vllm_ranks()
                    files = rank_files(client, uri, o["pattern"], ranks)
                    # A pinned part past the last one found was deleted at the origin.
                    after = render_pattern(o["pattern"], len(files), **ranks)
                    if after in pins:
                        raise _changed(uri, after, pins[after])
                else:
                    files = weight_files(client, uri, pins)
                check_pinned(uri, files, pins)
            except BaseException:
                client.close()
                raise
            return uri, client, files, pins

        def download_model(self, model_config) -> None:
            # Nothing to download; check that the weights are there.
            _, client, _, _ = self._open(model_config)
            client.close()

        def load_weights(self, model, model_config) -> None:
            o = self.opts
            started = time.monotonic()
            uri, client, files, pins = self._open(model_config)
            select = None
            if not o["sharded_state"]:
                select = tensor_filter(o["tensor_include"], o["tensor_exclude"], model, self.draft)
            stats = {"files": len(files), "reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
            stats["bytes"] = dict(stats["reads"])
            stats.update(skipped_tensors=0, skipped_bytes=0, skipped_files=0)
            with client:
                # Stat every file before any data read, so the model is read at one version.
                pinned = [(name, stat_pinned(client, uri, name, pins.get(name))) for name in files]
                if self.draft and select is None and uri == self._target_uri():
                    log.warning(
                        "racer: the draft model reads all %s of %s again after the target model; set "
                        "tensor_include or tensor_exclude in model_loader_extra_config to read only the draft's "
                        "tensors, or set draft_load_config in --speculative-config",
                        _size(sum(meta.size for _, meta in pinned)),
                        uri,
                    )
                if o["prefetch"] and select is None:
                    _prefetch(client, uri, pinned, o["prefetch_ttl_seconds"])
                chunks = read_chunks(client, uri, pinned, o["staging_bytes"], select, stats)
                if select is not None:
                    if not chunks and stats["skipped_tensors"]:
                        raise ValueError(f"racer loader: the tensor selection skips every tensor in {uri}")
                    if o["prefetch"]:
                        # Tickets cover whole files, so leave out the files with nothing to read.
                        used = {c.file for c in chunks}
                        _prefetch(client, uri, [p for p in pinned if p[0] in used], o["prefetch_ttl_seconds"])
                stats["files"] -= stats["skipped_files"]
                share = setup_share(o, chunks, stats, client)
                try:
                    if not o["sharded_state"]:
                        warn_tp(_tp_size(), sum(c.end - c.start for c in chunks), sharing=share is not None)
                    # load_state copies each tensor before it asks for the next one, so it needs no clone.
                    clone = o["clone"] and not o["sharded_state"]
                    weights = iter_weights(
                        client,
                        uri,
                        chunks,
                        o["staging_bytes"],
                        o["concurrency"],
                        clone,
                        o["use_vmm"],
                        stats,
                        o["tensor_device"],
                        share,
                    )
                    try:
                        if o["sharded_state"]:
                            load_state(_filter_subtensors(model.state_dict()), weights)
                            loaded = None
                        else:
                            loaded = model.load_weights(weights)
                    finally:
                        # Fence and stop reads before the client closes.
                        weights.close()
                finally:
                    if share is not None:
                        try:
                            share.finish()
                        except Exception as exc:  # noqa: BLE001 - cleanup must not hide the load result
                            log.warning("racer: closing chunk sharing failed (%s: %s)", type(exc).__name__, exc)
            log.info("%s", summary(stats, time.monotonic() - started, uri))
            if loaded is not None and getattr(model_config, "quantization", None) is None:
                missing = {n for n, _ in model.named_parameters()} - set(loaded)
                if missing:
                    raise ValueError(f"racer loader: weights not loaded: {sorted(missing)[:10]}")

    register_model_loader(LOAD_FORMAT)(RacerModelLoader)
    _registered = True


def _prefetch(client, uri: ModelURI, pinned: list, ttl_seconds: int) -> None:
    """Submit a prefetch ticket for pinned, best effort."""
    if not pinned:
        return
    try:
        queued = prefetch_weights(client, uri, pinned, ttl_seconds)
        log.debug("racer: prefetch %s queued %d files (%s)", queued.id, len(pinned), queued.state)
    except (racer.RacerError, OSError) as exc:
        # A socket timeout or reset is not a RacerError; prefetch
        # is best effort, so load without it either way.
        log.debug("racer: prefetch unavailable (%s); loading without it", exc)


def _filter_subtensors(state_dict: dict) -> dict:
    """vLLM's filter for tensors that share memory."""
    from vllm.model_executor.model_loader.sharded_state_loader import ShardedStateLoader

    return ShardedStateLoader._filter_subtensors(state_dict)


def main(argv=None) -> int:
    """racer-vllm-fetch: copy a model's config and tokenizer files from Racer."""
    import argparse

    p = argparse.ArgumentParser(prog="racer-vllm-fetch", description="Fetch model config files from Racer.")
    p.add_argument("uri", help="racer://<cache>/<bucket>/<prefix>")
    p.add_argument("dest", help="local directory")
    p.add_argument("--pattern", help="sharded_state file name pattern, as the loader's pattern option")
    a = p.parse_args(argv)
    info = {}
    for name in fetch(a.uri, a.dest, pattern=a.pattern, info=info):
        print(name)
    print(f"weights: {info['layout']} layout, {info['files']} files, {_size(info['bytes'])}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
