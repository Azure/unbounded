# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import gc
import json
import logging
import mmap
import os
import socket
import struct
import sys
import threading
import time
import types

import pytest
from conftest import FakeTensor, make_safetensors
from fakeserver import Obj

import racer
import racer.cuda
import racer.tensors
import racer_vllm as rv

ALL = {"w1": b"\1" * 300, "w2": b"\2" * 50, "w3": b"\3" * 900, "w4": b"\0" * 8}
HERE = os.path.dirname(__file__)


@pytest.fixture
def uri():
    return rv.parse_uri("racer://cache1/models/org/llama")


def put(server, uri, name, data, etag='"v1"'):
    server.objects[uri.request(name).hex] = Obj(data, etag)


def replace(server, uri, name, etag='"v2"'):
    """Swap in a new version of an object, as the origin would."""
    put(server, uri, name, server.objects[uri.request(name).hex].data, etag)


def setup_model(server, uri, index=True):
    s1 = make_safetensors([("w1", "U8", (300,), ALL["w1"]), ("w2", "U8", (50,), ALL["w2"])])
    s2 = make_safetensors([("w3", "U8", (900,), ALL["w3"]), ("w4", "F32", (2,), ALL["w4"])])
    put(server, uri, "config.json", b'{"model_type":"llama"}')
    put(server, uri, "tokenizer.json", b"{}")
    if not index:
        put(server, uri, rv.SINGLE, s1)
        return
    idx = {
        "metadata": {"total_size": 1258, "extra": "chat_template.jinja", "bad": "../x.json"},
        "weight_map": {"w1": "a.safetensors", "w2": "a.safetensors", "w3": "b.safetensors", "w4": "b.safetensors"},
    }
    put(server, uri, rv.INDEX, json.dumps(idx).encode())
    put(server, uri, "chat_template.jinja", b"{{x}}")
    put(server, uri, "a.safetensors", s1)
    put(server, uri, "b.safetensors", s2)


def client(server):
    return racer.Client(socket_path=server.path, staging_bytes=4096)


def chunks_for(c, uri, staging=400, pins=None):
    files = rv.weight_files(c, uri, pins)
    pinned = [(n, rv.stat_pinned(c, uri, n, (pins or {}).get(n))) for n in files]
    return rv.read_chunks(c, uri, pinned, staging)


def weights(c, uri, depth=2, **kw):
    return rv.iter_weights(c, uri, chunks_for(c, uri), 400, depth, use_vmm=False, **kw)


# Stream reads are GET; host-read is POST.
DATA_METHODS = ("GET", "POST")


def range_reads(server):
    out = []
    for s in server.seen:
        if s.method in DATA_METHODS and "range" in s.headers:
            first, last = (int(x) for x in s.headers["range"][len("bytes=") :].split("-"))
            out.append((s, first, last))
    return out


def object_key(seen):
    """The object key hex of a request, such as /v1/objects/<key>/host-read."""
    return seen.target.removeprefix("/v1/objects/").partition("/")[0]


def prefetch_puts(server):
    out = []
    for s in server.seen:
        if s.method == "PUT" and s.target.startswith("/v1/prefetches/"):
            out.append((s, json.loads(s.body)))
    return out


# URIs and racer-model.json


def test_parse_uri():
    u = rv.parse_uri("racer://c/b/a/b/c/")
    assert (u.cache, u.bucket, u.prefix) == ("c", "b", "a/b/c")
    assert u.key("config.json") == "a/b/c/config.json"
    assert str(u) == "racer://c/b/a/b/c"
    assert rv.parse_uri("racer://c/b").key("x") == "x"
    for bad in ["s3://c/b", "racer://c", "racer:///b", "racer://c/"]:
        with pytest.raises(ValueError):
            rv.parse_uri(bad)


def test_fetch_and_marker(server, uri, tmp_path):
    setup_model(server, uri)
    replace(server, uri, "b.safetensors", '"vb"')
    dest = tmp_path / "m"
    got = rv.fetch(uri, str(dest), client=client(server))
    assert set(got) == {"config.json", "tokenizer.json", rv.INDEX, "chat_template.jinja"}
    assert (dest / "chat_template.jinja").read_bytes() == b"{{x}}"
    assert not (tmp_path / "x.json").exists()
    doc = json.loads((dest / rv.MARKER).read_text())
    assert doc["uri"] == str(uri)
    assert doc["etags"]["config.json"] == '"v1"' and doc["etags"]["a.safetensors"] == '"v1"'
    assert doc["etags"]["b.safetensors"] == '"vb"'
    assert rv.resolve_uri(str(dest), {}) == uri
    assert rv.resolve_pins(str(dest), uri) == doc["etags"]
    # Pins belong to the fetched URI only.
    assert rv.resolve_pins(str(dest), rv.parse_uri("racer://x/y/z")) == {}
    assert rv.resolve_pins(str(tmp_path / "nowhere"), uri) == {}


def test_resolve_uri_order(tmp_path):
    assert rv.resolve_uri("/nowhere", {"uri": "racer://x/y/z"}) == rv.parse_uri("racer://x/y/z")
    assert rv.resolve_uri("racer://a/b/c", {}) == rv.parse_uri("racer://a/b/c")
    with pytest.raises(ValueError, match="no model URI"):
        rv.resolve_uri(str(tmp_path), {})


def test_fetch_single_file(server, uri, tmp_path):
    setup_model(server, uri, index=False)
    rv.fetch(uri, str(tmp_path), client=client(server))
    assert json.loads((tmp_path / rv.MARKER).read_text())["etags"][rv.SINGLE] == '"v1"'


def test_fetch_without_weights_still_writes_marker(server, uri, tmp_path):
    put(server, uri, "config.json", b"{}")
    rv.fetch(uri, str(tmp_path), client=client(server))
    assert json.loads((tmp_path / rv.MARKER).read_text())["etags"] == {"config.json": '"v1"'}


def test_fetch_requires_config(server, uri, tmp_path):
    with pytest.raises(FileNotFoundError):
        rv.fetch(uri, str(tmp_path), client=client(server))


def test_main(server, uri, tmp_path, monkeypatch, capsys):
    setup_model(server, uri)
    monkeypatch.setenv("RACER_SOCKET", server.path)
    assert rv.main([str(uri), str(tmp_path)]) == 0
    out, err = capsys.readouterr()
    assert "config.json" in out.split()
    assert "weights:" not in out
    assert "weights: regular layout, 2 files, 0.00 GiB" in err.splitlines()
    assert (tmp_path / rv.MARKER).exists()
    with pytest.raises(SystemExit):
        rv.main([str(uri)])


def test_fetch_reports_layout(server, uri, tmp_path):
    put(server, uri, "config.json", b"{}")
    info = {}
    rv.fetch(uri, str(tmp_path / "none"), client=client(server), info=info)
    assert info == {"layout": "none", "files": 0, "bytes": 0}
    put_sharded(server, uri)
    rv.fetch(uri, str(tmp_path / "sharded"), client=client(server), info=info)
    size = len(server.objects[uri.request("model-rank-0-part-0.safetensors").hex].data)
    assert info == {"layout": "sharded_state", "files": 4, "bytes": 4 * size}
    setup_model(server, uri)
    rv.fetch(uri, str(tmp_path / "regular"), client=client(server), info=info)
    sizes = [len(server.objects[uri.request(f).hex].data) for f in ("a.safetensors", "b.safetensors")]
    assert info == {"layout": "regular", "files": 2, "bytes": sum(sizes)}


def test_bad_pins_rejected(uri, tmp_path):
    (tmp_path / rv.MARKER).write_text(json.dumps({"uri": str(uri), "etags": {"a": 1}}))
    with pytest.raises(ValueError, match="bad etags"):
        rv.resolve_pins(str(tmp_path), uri)


def test_read_pinned(server, uri):
    setup_model(server, uri)
    c = client(server)
    assert rv.read_pinned(c, uri, "config.json") == (b'{"model_type":"llama"}', '"v1"')
    assert rv.read_pinned(c, uri, "config.json", '"v1"')[1] == '"v1"'
    assert rv.read_pinned(c, uri, "missing.json") is None
    with pytest.raises(rv.ModelChangedError, match="config.json"):
        rv.read_pinned(c, uri, "config.json", '"v0"')
    # A pinned file that was deleted also counts as a change.
    with pytest.raises(rv.ModelChangedError):
        rv.read_pinned(c, uri, "missing.json", '"v1"')


def test_weight_files(server, uri):
    c = client(server)
    with pytest.raises(racer.NotFound):
        rv.weight_files(c, uri)
    setup_model(server, uri, index=False)
    assert rv.weight_files(c, uri) == [rv.SINGLE]
    setup_model(server, uri)
    assert rv.weight_files(c, uri) == ["a.safetensors", "b.safetensors"]
    replace(server, uri, rv.INDEX)
    with pytest.raises(rv.ModelChangedError, match="index"):
        rv.weight_files(c, uri, {rv.INDEX: '"v1"'})


@pytest.mark.parametrize("weight_map", [{}, {"w": "../x.safetensors"}, {"w": "/x.safetensors"}])
def test_weight_files_rejects_bad_index(server, uri, weight_map):
    put(server, uri, rv.INDEX, json.dumps({"weight_map": weight_map}).encode())
    with pytest.raises(ValueError):
        rv.weight_files(client(server), uri)


# safetensors headers and chunk planning


def test_parse_header():
    f = make_safetensors(
        [
            ("a", "F32", (2, 3), struct.pack("<6f", *range(6))),
            ("b", "BF16", (4,), b"\1\2" * 4),
            ("c", "U8", (0,), b""),
            ("d", "I64", (), struct.pack("<q", -7)),
        ],
        metadata={"format": "pt"},
        pad=3,
    )
    n = rv.header_length(f[:8])
    tensors = rv.parse_header(f[8 : 8 + n], len(f))
    assert [(t.name, t.dtype, t.shape) for t in tensors] == [
        ("a", "F32", (2, 3)),
        ("b", "BF16", (4,)),
        ("c", "U8", (0,)),
        ("d", "I64", ()),
    ]
    assert tensors[0].start == 8 + n and tensors[0].end == 8 + n + 24
    assert f[tensors[3].start : tensors[3].end] == struct.pack("<q", -7)
    with pytest.raises(ValueError, match="past end"):
        rv.parse_header(f[8 : 8 + n], len(f) - 1)


@pytest.mark.parametrize(
    "header",
    [
        b"[]",
        b"{not json",
        b"\xff",
        b'{"a":{"dtype":"F4","shape":[1],"data_offsets":[0,1]}}',
        b'{"a":{"dtype":"F32","shape":[2],"data_offsets":[0,4]}}',
        b'{"a":{"dtype":"U8","shape":[2],"data_offsets":[0,2]},"b":{"dtype":"U8","shape":[2],"data_offsets":[1,3]}}',
        b'{"a":{"dtype":"U8","shape":[-1],"data_offsets":[0,0]}}',
        b'{"a":{"dtype":"U8"}}',
        b'{"a":{"dtype":"U8","shape":[1.9],"data_offsets":[0.9,1.9]}}',
        b'{"a":{"dtype":"U8","shape":["1"],"data_offsets":[0,1]}}',
        b'{"a":{"dtype":"U8","shape":[true],"data_offsets":[0,1]}}',
        b'{"a":{"dtype":"U8","shape":[1],"data_offsets":[1,0]}}',
        b'{"a":{"dtype":"U8","shape":[1],"data_offsets":[0,1,2]}}',
        b'{"a":[]}',
    ],
)
def test_bad_headers(header):
    with pytest.raises(ValueError):
        rv.parse_header(header)


def test_bad_header_length():
    for prefix in (struct.pack("<Q", 1 << 40), struct.pack("<Q", 1), b"abc"):
        with pytest.raises(ValueError):
            rv.header_length(prefix)


def plan(sizes, staging, page=0):
    f = make_safetensors([(f"t{i}", "U8", (n,), bytes([i]) * n) for i, n in enumerate(sizes)])
    tensors = rv.parse_header(f[8 : 8 + rv.header_length(f[:8])])
    return tensors, rv.plan_chunks("f", '"e"', tensors, staging, page)


def test_plan_chunks_split_and_dedicated():
    _, chunks = plan([100] * 5 + [500], 250)
    assert [[t.name for t in c.tensors] for c in chunks] == [["t0", "t1"], ["t2", "t3"], ["t4"], ["t5"]]
    assert [c.dedicated for c in chunks] == [False, False, False, True]
    assert all(c.end - c.start <= 250 and not c.parts for c in chunks[:3])


def test_plan_chunks_on_page_boundaries():
    tensors, chunks = plan([90] * 8 + [0], 250, 64)
    assert all(c.end % 64 == 0 for c in chunks[:-1])
    assert all(c.end - c.start <= 250 for c in chunks)
    seen = set()
    for c in chunks:
        pages = set(range(c.start // 64, (c.end - 1) // 64 + 1)) if c.end > c.start else set()
        assert not pages & seen
        seen |= pages
    # Each tensor is whole in one chunk, or covered exactly once by its parts.
    covered = {t.name: [] for t in tensors}
    for c in chunks:
        for t in c.tensors:
            assert c.start <= t.start and t.end <= c.end
            covered[t.name].append((0, t.end - t.start))
        for t, off, n in c.parts:
            assert c.start <= t.start + off and t.start + off + n <= c.end
            covered[t.name].append((off, off + n))
    for t in tensors:
        spans = sorted(covered[t.name])
        assert spans[0][0] == 0 and spans[-1][1] == t.end - t.start
        assert all(a[1] == b[0] for a, b in zip(spans, spans[1:]))
    assert any(c.parts for c in chunks)


def test_plan_chunks_splits_across_several_chunks():
    _, chunks = plan([100, 127], 127, 64)
    parts = [(off, n) for c in chunks for t, off, n in c.parts if t.name == "t1"]
    assert len(parts) >= 3 and parts[0][0] == 0
    assert all(a[0] + a[1] == b[0] for a, b in zip(parts, parts[1:]))
    assert sum(n for _, n in parts) == 127
    assert all(c.end - c.start <= 127 for c in chunks)


def test_plan_chunks_ignores_pages_larger_than_staging():
    _, paged = plan([100] * 5, 250, 1024)
    _, plain = plan([100] * 5, 250)
    assert paged == plain


# The weight pipeline, with a fake torch


@pytest.mark.parametrize("depth", [1, 2, 3, 4])
def test_iter_weights(server, uri, torch, depth):
    setup_model(server, uri)
    c = client(server)
    got = {n: t for n, t in weights(c, uri, depth)}
    assert {n: t.bytes() for n, t in got.items()} == ALL
    assert got["w4"].dtype == "float32" and got["w4"].shape == (2,)
    # w3 is larger than staging, so it was read on its own.
    assert 900 in [last + 1 - first for _, first, last in range_reads(server)]
    # Every recorded event was waited on before its buffer was reused or dropped.
    assert torch.events and all(e.synced for e in torch.events)


def test_iter_weights_reads_each_page_once(server, uri, torch, monkeypatch):
    monkeypatch.setattr(racer, "PAGE_SIZE", 64)
    setup_model(server, uri)
    c = client(server)
    assert {n: t.bytes() for n, t in weights(c, uri)} == ALL
    pages = {}
    reads = 0
    for s, first, last in range_reads(server):
        if first in (0, 8) or last + 1 - first == 900:
            continue  # header reads and the dedicated w3 read
        reads += 1
        mine = set(range(first // 64, last // 64 + 1))
        assert not mine & pages.setdefault(s.target, set())
        pages[s.target] |= mine
    assert reads >= 2


def test_iter_weights_clone_off_gives_staging_views(server, uri, torch):
    setup_model(server, uri)
    c = client(server)
    got = dict(rv.iter_weights(c, uri, chunks_for(c, uri), 400, 1, clone=False, use_vmm=False))
    # w1 and w2 share one staging buffer; with clone=True they would not.
    assert got["w1"].buf is got["w2"].buf


def test_iter_weights_falls_back_from_vmm(server, uri, torch, monkeypatch, caplog):
    def no_vmm(size, device):
        raise racer.RacerError("no VMM")

    monkeypatch.setattr("racer.cuda.GpuAllocation", no_vmm)
    setup_model(server, uri)
    c = client(server)
    with caplog.at_level(logging.INFO, logger="vllm.racer_vllm.loader"):
        got = {n: t.bytes() for n, t in rv.iter_weights(c, uri, chunks_for(c, uri), 400, 2)}
    assert got == ALL
    fallback = [r for r in caplog.records if "exportable GPU memory unavailable" in r.getMessage()]
    assert len(fallback) == 1 and fallback[0].levelno == logging.WARNING
    # The underlying error is in the message.
    assert "RacerError: no VMM" in fallback[0].getMessage()


def test_iter_weights_on_cpu(server, uri, torch):
    setup_model(server, uri)
    stats = {"reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
    stats["bytes"] = dict(stats["reads"])
    c = client(server)
    got = dict(rv.iter_weights(c, uri, chunks_for(c, uri), 400, 2, stats=stats, tensor_device="cpu"))
    assert {n: t.bytes() for n, t in got.items()} == ALL
    assert all(t.device.type == "cpu" for t in got.values())
    # Each tensor is a copy, so none keeps a staging buffer.
    assert got["w1"].buf is not got["w2"].buf
    assert stats["reads"][racer.HOST] >= 2 and stats["reads"][racer.STREAM] == 0
    assert not torch.events


def test_iter_weights_counts_reads(server, uri, torch):
    setup_model(server, uri)
    stats = {"reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
    stats["bytes"] = dict(stats["reads"])
    assert {n: t.bytes() for n, t in weights(client(server), uri, stats=stats)} == ALL
    assert sum(stats["bytes"].values()) == sum(len(v) for v in ALL.values())
    # Fake torch memory is staged through host-read.
    assert stats["reads"][racer.HOST] >= 2 and stats["reads"][racer.STREAM] == 0


@pytest.mark.parametrize("stop", ["w1", "w3", None])
def test_iter_weights_fences_on_early_close_and_error(server, uri, torch, stop):
    setup_model(server, uri)
    gen = weights(client(server), uri)
    if stop is None:
        next(gen)
        with pytest.raises(RuntimeError):
            gen.throw(RuntimeError("consumer failed"))
    else:
        for name, _ in gen:
            if name == stop:
                break
        gen.close()
    assert torch.events and all(e.synced for e in torch.events)


def test_iter_weights_rejects_zero_concurrency(server, uri, torch):
    setup_model(server, uri)
    with pytest.raises(ValueError):
        list(weights(client(server), uri, depth=0))


@pytest.mark.parametrize("stop", ["w1", "w3"])
def test_model_changes_mid_load(server, uri, torch, stop):
    setup_model(server, uri)
    gen = weights(client(server), uri, depth=1)
    for name, _ in gen:
        if name == stop:
            break
    replace(server, uri, "b.safetensors")
    with pytest.raises(rv.ModelChangedError, match="b.safetensors"):
        for _ in gen:
            pass


def test_summary():
    stats = {"files": 2, "reads": {racer.HOST: 1, racer.STREAM: 1}}
    stats["bytes"] = {racer.HOST: 1 << 30, racer.STREAM: 1 << 29}
    text = rv.summary(stats, 2.0, "racer://c/b/p")
    assert "loaded 2 files, 1.50 GiB in 2.00s (0.75 GiB/s) from racer://c/b/p" in text
    assert "host=1 (1.00 GiB) stream=1 (0.50 GiB)" in text
    assert "skipped" not in text
    assert "(0.00 GiB/s)" in rv.summary(stats, 0.0, "x")
    stats.update(skipped_tensors=3, skipped_bytes=1 << 31, skipped_files=1)
    assert rv.summary(stats, 2.0, "x").endswith("; skipped 3 tensors (2.00 GiB) and 1 whole files by tensor selection")


# sharded_state


def test_render_pattern():
    assert rv.render_pattern(None, 0) == "model-rank-0-part-0.safetensors"
    assert rv.render_pattern(None, 3, tp_rank=1, tp_size=2) == "model-rank-1-part-3.safetensors"
    assert rv.render_pattern(None, 0, 1, 2, 1, 2) == "model-pp-1-tp-1-part-0.safetensors"
    assert rv.render_pattern("w/{tp_rank}-{part}.st", 0, 1, 2) == "w/1-0.st"


@pytest.mark.parametrize(
    "pattern,ranks,match",
    [
        ("m-{x}-{part}", {}, "unsupported"),
        ("m-{rank}", {}, "part"),
        ("m-{rank}-{part}", {"pp_size": 2}, "pipeline parallel rank"),
        ("m-{pp_rank}-{rank}-{part}", {}, "pipeline parallel size is 1"),
        ("m-{part}", {"tp_size": 2}, "tensor parallel rank"),
        ("../m-{rank}-{part}", {}, "unsafe"),
        ("/m-{rank}-{part}", {}, "unsafe"),
    ],
)
def test_render_pattern_rejects(pattern, ranks, match):
    with pytest.raises(ValueError, match=match):
        rv.render_pattern(pattern, 0, **ranks)


def test_rank_files(server, uri):
    for name in (
        "model-rank-0-part-0.safetensors",
        "model-rank-0-part-1.safetensors",
        "model-rank-1-part-0.safetensors",
    ):
        put(server, uri, name, b"x")
    c = client(server)
    assert rv.rank_files(c, uri, None, {"tp_rank": 0, "tp_size": 2}) == [
        "model-rank-0-part-0.safetensors",
        "model-rank-0-part-1.safetensors",
    ]
    assert rv.rank_files(c, uri, None, {"tp_rank": 1, "tp_size": 2}) == ["model-rank-1-part-0.safetensors"]
    with pytest.raises(ValueError, match="model-rank-2-part-0"):
        rv.rank_files(c, uri, None, {"tp_rank": 2, "tp_size": 4})


def ft(data, dtype="uint8"):
    return FakeTensor(bytearray(data), dtype=dtype)


def test_load_state_copies_and_narrows(caplog):
    params = {"a": ft(b"\0" * 3), "b": ft(b"\0" * 4)}
    with caplog.at_level(logging.WARNING):
        rv.load_state(params, [("a", ft(b"abc")), ("b", ft(b"xyz"))])
    assert params["a"].bytes() == b"abc"
    # b is padded (as with LoRA): only the first 3 bytes are written.
    assert params["b"].bytes() == b"xyz\0"
    assert any("shape" in r.getMessage() for r in caplog.records)


def test_load_state_errors(caplog):
    with pytest.raises(ValueError, match="missing keys"):
        rv.load_state({"a": ft(b"1"), "b": ft(b"1")}, [("a", ft(b"1"))])
    with pytest.raises(ValueError, match="unexpected"):
        rv.load_state({"a": ft(b"1")}, [("z", ft(b"1"))])
    with pytest.raises(ValueError, match="twice"):
        rv.load_state({"a": ft(b"1")}, [("a", ft(b"1")), ("a", ft(b"1"))])
    with pytest.raises(ValueError, match="shape"):
        rv.load_state({"a": ft(b"1")}, [("a", ft(b"1").view((1, 1)))])
    with caplog.at_level(logging.WARNING):
        rv.load_state({"a": ft(b"1", "bfloat16")}, [("a", ft(b"2", "float32"))])
    assert any("dtype" in r.getMessage() for r in caplog.records)


# The vLLM loader


def install_fake_vllm(monkeypatch, tp_rank=0, tp_size=1):
    registry = {}
    mods = {
        n: types.ModuleType(n)
        for n in (
            "vllm",
            "vllm.distributed",
            "vllm.model_executor",
            "vllm.model_executor.model_loader",
            "vllm.model_executor.model_loader.base_loader",
            "vllm.model_executor.model_loader.sharded_state_loader",
        )
    }

    class BaseModelLoader:
        def __init__(self, load_config):
            self.load_config = load_config

        def load_model(self, vllm_config, model_config, prefix=""):
            # As vLLM 0.30 and 0.33: create the model, then load_weights.
            model = model_config.model_cls()
            self.load_weights(model, model_config)
            return model

    def register_model_loader(name):
        def wrap(cls):
            assert issubclass(cls, BaseModelLoader)
            registry.setdefault("calls", []).append(name)
            registry[name] = cls
            return cls

        return wrap

    mods["vllm.model_executor.model_loader"].register_model_loader = register_model_loader
    mods["vllm.model_executor.model_loader.base_loader"].BaseModelLoader = BaseModelLoader
    mods["vllm.model_executor.model_loader.sharded_state_loader"].ShardedStateLoader = types.SimpleNamespace(
        _filter_subtensors=lambda sd: sd
    )
    dist = mods["vllm.distributed"]
    dist.get_tensor_model_parallel_rank = lambda: tp_rank
    dist.get_pipeline_model_parallel_rank = lambda: 0
    dist.get_tp_group = lambda: types.SimpleNamespace(world_size=tp_size)
    dist.get_pp_group = lambda: types.SimpleNamespace(world_size=1)
    for name, mod in mods.items():
        monkeypatch.setitem(sys.modules, name, mod)
    monkeypatch.setattr(rv, "_registered", False)
    return registry


class Model:
    def __init__(self, names=tuple(ALL)):
        self.names = names
        self.got = {}

    def load_weights(self, weights):
        for name, t in weights:
            self.got[name] = t.bytes()
        return set(self.got)

    def named_parameters(self):
        return [(n, None) for n in self.names]


def make_loader(monkeypatch, server, **extra):
    registry = install_fake_vllm(monkeypatch)
    rv.register()
    rv.register()
    assert registry["calls"] == ["racer"]
    monkeypatch.setenv("RACER_SOCKET", server.path)
    extra = {"staging_bytes": 400, "concurrency": 2, "use_vmm": False, **extra}
    return registry["racer"](types.SimpleNamespace(model_loader_extra_config=extra))


def test_loader_loads_logs_and_uses_pins(server, uri, torch, monkeypatch, tmp_path, caplog):
    setup_model(server, uri)
    rv.fetch(uri, str(tmp_path), client=client(server))
    inst = make_loader(monkeypatch, server)
    mc = types.SimpleNamespace(model=str(tmp_path), quantization=None)
    inst.download_model(mc)
    m = Model()
    with caplog.at_level(logging.DEBUG, logger="vllm.racer_vllm.loader"):
        inst.load_weights(m, mc)
    assert m.got == ALL
    recs = [r for r in caplog.records if r.name == "vllm.racer_vllm.loader"]
    loaded = [r for r in recs if "loaded 2 files" in r.getMessage()]
    assert len(loaded) == 1
    assert "host=" in loaded[0].getMessage() and str(uri) in loaded[0].getMessage()
    assert loaded[0].levelno == logging.INFO
    prefetch = [r for r in recs if r.getMessage().startswith("racer: prefetch ")]
    assert prefetch and all(r.levelno == logging.DEBUG for r in prefetch)

    with pytest.raises(ValueError, match="w5"):
        inst.load_weights(Model(tuple(ALL) + ("w5",)), mc)
    # Quantized models skip the check.
    inst.load_weights(Model(tuple(ALL) + ("w5",)), types.SimpleNamespace(model=str(tmp_path), quantization="fp8"))

    # The model was replaced after racer-vllm-fetch: the load fails before reading data.
    replace(server, uri, "a.safetensors")
    before = len(range_reads(server))
    with pytest.raises(rv.ModelChangedError, match="racer-vllm-fetch"):
        inst.load_weights(Model(), mc)
    assert len(range_reads(server)) == before


def test_loader_stats_every_file_before_data_reads(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    inst.load_weights(Model(), types.SimpleNamespace(model="/unused", quantization=None))
    a, b = uri.request("a.safetensors").hex, uri.request("b.safetensors").hex
    heads = [i for i, s in enumerate(server.seen) if s.method == "HEAD" and s.target.endswith((a, b))]
    posts = [i for i, s in enumerate(server.seen) if s.method in DATA_METHODS and (a in s.target or b in s.target)]
    assert len(heads) == 2 and max(heads) < min(posts)
    assert all(server.seen[i].headers.get("if-match") == '"v1"' for i in posts)


def test_loader_prefetches_weight_pages(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    inst.load_weights(Model(), types.SimpleNamespace(model="/unused", quantization=None))
    puts = prefetch_puts(server)
    assert len(puts) == 1
    seen, body = puts[0]
    assert seen.target.startswith("/v1/prefetches/racer-vllm-")
    assert body["priority"] == "high" and body["ttl_seconds"] == 3600
    # A new ticket starts at (0, 0).
    assert (body["generation"], body["sequence"]) == (0, 0)
    refs = {r["key"]: r for r in body["refs"]}
    assert set(refs) == {uri.request("a.safetensors").hex, uri.request("b.safetensors").hex}
    for name in ("a.safetensors", "b.safetensors"):
        req = uri.request(name)
        assert refs[req.hex]["etag"] == '"v1"'
        assert refs[req.hex]["metadata"] == req.metadata
        assert "offset" not in refs[req.hex] and "length" not in refs[req.hex]
    # The ticket is accepted before the loader reads any weight data.
    first_read = min(i for i, s in enumerate(server.seen) if s.method in DATA_METHODS and "range" in s.headers)
    assert server.seen.index(seen) < first_read


def test_loader_prefetch_messages_are_not_info(server, uri, torch, monkeypatch, caplog):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    with caplog.at_level(logging.INFO, logger="vllm.racer_vllm.loader"):
        inst.load_weights(Model(), types.SimpleNamespace(model="/unused", quantization=None))
    msgs = [r.getMessage() for r in caplog.records if r.name == "vllm.racer_vllm.loader"]
    assert any("loaded 2 files" in m for m in msgs)
    assert not any(m.startswith("racer: prefetch ") for m in msgs)


def test_loader_prefetch_restarts_completed_ticket(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    mc = types.SimpleNamespace(model="/unused", quantization=None)
    inst.load_weights(Model(), mc)
    first, _ = prefetch_puts(server)[0]
    ticket = first.target.rsplit("/", 1)[1]
    # Make the retained ticket terminal, so a replay would show up as CANCELLED.
    c = client(server)
    assert c.cancel_prefetch(ticket).state == "CANCELLED"
    inst.load_weights(Model(), mc)
    puts = prefetch_puts(server)
    assert len(puts) == 2
    second, body = puts[1]
    assert second.target == first.target
    assert (body["generation"], body["sequence"]) == (0, 1)
    status = c.prefetch_status(ticket)
    assert status.state == "SUCCEEDED" and status.sequence == 1 and status.reason is None
    c.close()


def test_loader_prefetch_ttl_change_updates_ticket(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    mc = types.SimpleNamespace(model="/unused", quantization=None)
    make_loader(monkeypatch, server, uri=str(uri)).load_weights(Model(), mc)
    inst = make_loader(monkeypatch, server, uri=str(uri), prefetch_ttl_seconds=60)
    inst.load_weights(Model(), mc)
    puts = prefetch_puts(server)
    assert len(puts) == 2
    assert puts[0][0].target == puts[1][0].target
    assert [(b["generation"], b["sequence"]) for _, b in puts] == [(0, 0), (0, 1)]
    assert [b["ttl_seconds"] for _, b in puts] == [3600, 60]
    assert server.prefetches.tickets[puts[1][0].target.rsplit("/", 1)[1]].ttl == 60


def test_next_prefetch_position_rolls_over_at_the_maximum():
    def status(generation, sequence):
        return racer.PrefetchStatus(id="t", state="SUCCEEDED", generation=generation, sequence=sequence)

    assert rv.next_prefetch_position(status(0, 0)) == (0, 1)
    assert rv.next_prefetch_position(status(3, rv.MAX_PREFETCH_COUNTER)) == (4, 0)
    with pytest.raises(racer.RacerError, match="exhausted"):
        rv.next_prefetch_position(status(rv.MAX_PREFETCH_COUNTER, rv.MAX_PREFETCH_COUNTER))


def test_loader_prefetch_is_best_effort(server, uri, torch, monkeypatch, caplog):
    setup_model(server, uri)
    server.prefetches.passthrough = True
    inst = make_loader(monkeypatch, server, uri=str(uri))
    m = Model()
    with caplog.at_level(logging.DEBUG, logger="vllm.racer_vllm.loader"):
        inst.load_weights(m, types.SimpleNamespace(model="/unused", quantization=None))
    assert m.got == ALL
    assert any("prefetch unavailable" in r.getMessage() for r in caplog.records)
    assert not any("prefetch unavailable" in r.getMessage() and r.levelno == logging.INFO for r in caplog.records)


@pytest.mark.parametrize("error", [ConnectionResetError, TimeoutError])
def test_loader_prefetch_transport_error_is_best_effort(server, uri, torch, monkeypatch, caplog, error):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))

    def fails(*a, **kw):
        raise error("prefetch transport failed")

    monkeypatch.setattr(rv, "prefetch_weights", fails)
    m = Model()
    with caplog.at_level(logging.DEBUG, logger="vllm.racer_vllm.loader"):
        inst.load_weights(m, types.SimpleNamespace(model="/unused", quantization=None))
    assert m.got == ALL
    assert any("prefetch unavailable" in r.getMessage() for r in caplog.records)
    assert not any("prefetch unavailable" in r.getMessage() and r.levelno == logging.INFO for r in caplog.records)


def test_loader_prefetch_can_be_disabled(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri), prefetch=False)
    inst.load_weights(Model(), types.SimpleNamespace(model="/unused", quantization=None))
    assert not prefetch_puts(server)


def test_prefetch_id_is_stable_per_version(uri):
    a = types.SimpleNamespace(etag='"v1"')
    b = types.SimpleNamespace(etag='"v2"')
    assert rv.prefetch_id(uri, [("a", a)]) == rv.prefetch_id(uri, [("a", a)])
    assert rv.prefetch_id(uri, [("a", a)]) != rv.prefetch_id(uri, [("a", types.SimpleNamespace(etag='"v2"'))])
    # The same set of files gives the same id whatever order it is in.
    forward = rv.prefetch_id(uri, [("a", a), ("b", b)])
    assert forward == rv.prefetch_id(uri, [("b", b), ("a", a)])
    assert forward != rv.prefetch_id(uri, [("a", b), ("b", a)])


@pytest.mark.parametrize("fail", [True, False])
def test_loader_closes_weights_before_client(server, uri, torch, monkeypatch, fail):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    events = []
    real_iter = rv.iter_weights

    def tracking_iter(*a, **kw):
        try:
            yield from real_iter(*a, **kw)
        finally:
            events.append("weights closed")

    real_close = racer.Client.close
    monkeypatch.setattr(rv, "iter_weights", tracking_iter)
    monkeypatch.setattr(racer.Client, "close", lambda self: (events.append("client closed"), real_close(self)))

    class Partial:
        def load_weights(self, weights):
            next(weights)
            if fail:
                raise RuntimeError("boom")

    mc = types.SimpleNamespace(model="/unused", quantization=None)
    if fail:
        with pytest.raises(RuntimeError, match="boom"):
            inst.load_weights(Partial(), mc)
    else:
        inst.load_weights(Partial(), mc)
    assert events[:2] == ["weights closed", "client closed"]


def test_loader_without_uri_fails(server, monkeypatch, tmp_path):
    inst = make_loader(monkeypatch, server)
    with pytest.raises(ValueError, match="no model URI"):
        inst.download_model(types.SimpleNamespace(model=str(tmp_path)))


@pytest.mark.parametrize("rank", [0, 1])
def test_loader_sharded_state_reads_only_own_rank(server, uri, torch, monkeypatch, rank):
    for r in (0, 1):
        put(server, uri, f"model-rank-{r}-part-0.safetensors", make_safetensors([("w", "U8", (4,), bytes([r]) * 4)]))
        put(
            server,
            uri,
            f"model-rank-{r}-part-1.safetensors",
            make_safetensors([("v", "U8", (2,), bytes([r + 10]) * 2)]),
        )
    inst = make_loader(monkeypatch, server, uri=str(uri), sharded_state=True)
    install_fake_vllm(monkeypatch, tp_rank=rank, tp_size=2)
    params = {"w": ft(b"\0" * 4), "v": ft(b"\0" * 2)}

    class Sharded:
        def state_dict(self):
            return params

    mc = types.SimpleNamespace(model="/unused", quantization=None)
    inst.download_model(mc)
    inst.load_weights(Sharded(), mc)
    assert params["w"].bytes() == bytes([rank]) * 4
    assert params["v"].bytes() == bytes([rank + 10]) * 2
    other = {uri.request(f"model-rank-{1 - rank}-part-{p}.safetensors").hex for p in (0, 1)}
    assert not [s for s in server.seen if s.method == "POST" and object_key(s) in other]


class StateDict:
    def __init__(self, params):
        self.params = params

    def state_dict(self):
        return self.params


@pytest.mark.parametrize("sharded", [True, False])
def test_loader_clones_only_regular_checkpoints(server, uri, torch, monkeypatch, sharded):
    clones = []
    real_clone = FakeTensor.clone
    monkeypatch.setattr(FakeTensor, "clone", lambda self: clones.append(self) or real_clone(self))
    mc = types.SimpleNamespace(model="/unused", quantization=None)
    if not sharded:
        setup_model(server, uri)
        make_loader(monkeypatch, server, uri=str(uri)).load_weights(Model(), mc)
        assert clones
        return
    put_sharded(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri), sharded_state=True)
    install_fake_vllm(monkeypatch, tp_rank=1, tp_size=2)
    params = {"w0": ft(b"\0" * 2), "w1": ft(b"\0" * 2)}
    inst.load_weights(StateDict(params), mc)
    assert params["w0"].bytes() == b"\x0a\x0a" and params["w1"].bytes() == b"\x0b\x0b"
    # load_state copies each view out of staging before the next one, so nothing is cloned,
    # and every buffer was fenced after those copies before its reuse or release.
    assert clones == []
    assert torch.events and all(e.synced for e in torch.events)


def test_loader_tensor_device_cpu(server, uri, torch, monkeypatch, caplog):
    setup_model(server, uri)
    made = []
    real_client = racer.Client
    monkeypatch.setattr(racer, "Client", lambda **kw: made.append(kw) or real_client(**kw))
    devices = {}

    class Recorder(Model):
        def load_weights(self, weights):
            for name, t in weights:
                devices[name] = t.device.type
                self.got[name] = t.bytes()
            return set(self.got)

    inst = make_loader(monkeypatch, server, uri=str(uri), tensor_device="cpu")
    m = Recorder()
    with caplog.at_level(logging.INFO, logger="vllm.racer_vllm.loader"):
        inst.load_weights(m, types.SimpleNamespace(model="/unused", quantization=None))
    assert m.got == ALL and set(devices.values()) == {"cpu"}
    loaded = [r.getMessage() for r in caplog.records if "loaded 2 files" in r.getMessage()]
    assert "host=" in loaded[0] and "stream=0 (0.00 GiB)" in loaded[0] and "gpu=" not in loaded[0]
    assert not torch.events
    # Copies into CPU tensors need no page-locked staging on a GPU.
    assert made[0]["pin_staging"] is False


# Tensor selection and speculative decoding drafts

MTP = {
    "a.safetensors": [("embed", 300), ("layers.0.w", 50)],
    "b.safetensors": [("layers.1.w", 200), ("mtp.0.w", 100), ("layers.2.w", 60), ("mtp.0.b", 40)],
}


def setup_mtp(server, uri):
    """A checkpoint with draft (mtp.*) tensors among the target's. Returns {name: bytes}."""
    data = {}
    weight_map = {}
    for f, tensors in MTP.items():
        items = []
        for name, n in tensors:
            data[name] = bytes([len(data) + 1]) * n
            weight_map[name] = f
            items.append((name, "U8", (n,), data[name]))
        put(server, uri, f, make_safetensors(items))
    put(server, uri, "config.json", b"{}")
    put(server, uri, rv.INDEX, json.dumps({"weight_map": weight_map}).encode())
    return data


def tensor_spans(server, uri, f, select):
    """[start, end) of the tensors in file f that select accepts."""
    raw = server.objects[uri.request(f).hex].data
    return [(t.start, t.end) for t in rv.parse_header(raw[8 : 8 + rv.header_length(raw[:8])]) if select(t.name)]


def data_reads(server, since=0):
    """Range reads after the safetensors header reads, as (object key hex, start, end)."""
    out = []
    for s, first, last in range_reads(server)[since:]:
        if first not in (0, 8):
            out.append((object_key(s), first, last + 1))
    return out


class DSparkDeepseekV4ForCausalLM(Model):
    """Named as vLLM's DeepSeek-V4 DSpark drafter, which loads only mtp.* tensors."""


def model_config(path, cls, names, quantization=None):
    return types.SimpleNamespace(model=path, quantization=quantization, model_cls=lambda: cls(names))


def spec_config(target, draft, **spec):
    """A VllmConfig with speculative decoding. vLLM 0.30 has no draft_load_config here."""
    return types.SimpleNamespace(
        model_config=target, speculative_config=types.SimpleNamespace(draft_model_config=draft, **spec)
    )


def loader_messages(caplog, text):
    return [r.getMessage() for r in caplog.records if r.name == "vllm.racer_vllm.loader" and text in r.getMessage()]


@pytest.mark.parametrize("spec", [{"draft_load_config": None}, {}], ids=["v0.33", "v0.30"])
def test_dspark_draft_reads_only_mtp_tensors(server, uri, torch, monkeypatch, caplog, spec):
    data = setup_mtp(server, uri)
    target_loader = make_loader(monkeypatch, server, uri=str(uri))
    # vLLM makes a new loader for each model, with the target's load config for the draft.
    draft_loader = type(target_loader)(target_loader.load_config)
    target = model_config("/models/m", Model, tuple(data))
    draft = model_config("/models/m", DSparkDeepseekV4ForCausalLM, ("mtp.0.w", "mtp.0.b"))
    vc = spec_config(target, draft, **spec)
    assert target_loader.load_model(vllm_config=vc, model_config=target).got == data
    before = len(range_reads(server))
    with caplog.at_level(logging.INFO, logger="vllm.racer_vllm.loader"):
        m = draft_loader.load_model(vllm_config=vc, model_config=draft)
    assert m.got == {n: data[n] for n in ("mtp.0.w", "mtp.0.b")}
    # One read per mtp.* tensor (layers.2.w lies between them), none in a.safetensors.
    b = uri.request("b.safetensors").hex
    mtp = tensor_spans(server, uri, "b.safetensors", lambda n: n.startswith("mtp."))
    assert sorted(data_reads(server, before)) == [(b, start, end) for start, end in mtp]
    (summary,) = loader_messages(caplog, "racer: loaded")
    assert "loaded 1 files" in summary
    assert summary.endswith("; skipped 4 tensors (0.00 GiB) and 1 whole files by tensor selection")
    assert not loader_messages(caplog, "draft model reads all")
    # The draft's prefetch ticket covers only the file with draft tensors.
    _, body = prefetch_puts(server)[-1]
    assert [r["key"] for r in body["refs"]] == [b]


def test_loader_honors_is_unused_checkpoint_weight(server, uri, torch, monkeypatch, caplog):
    setup_model(server, uri)

    class SkipsW3(Model):
        def is_unused_checkpoint_weight(self, name):
            return name == "w3"

    m = SkipsW3(("w1", "w2", "w4"))
    with caplog.at_level(logging.INFO, logger="vllm.racer_vllm.loader"):
        make_loader(monkeypatch, server, uri=str(uri)).load_weights(m, model_config("/unused", Model, ()))
    assert m.got == {n: ALL[n] for n in ("w1", "w2", "w4")}
    assert not [r for r in data_reads(server) if r[2] - r[1] == len(ALL["w3"])]
    (summary,) = loader_messages(caplog, "racer: loaded")
    assert "loaded 2 files" in summary and "skipped 1 tensors (0.00 GiB) and 0 whole files" in summary


@pytest.mark.parametrize(
    "extra,names",
    [
        ({"tensor_include": ["^w[12]$"]}, ("w1", "w2")),
        ({"tensor_exclude": ["^w[34]$"]}, ("w1", "w2")),
        ({"tensor_include": "w", "tensor_exclude": ["1", "4"]}, ("w2", "w3")),
        ({"tensor_include": ["w4"]}, ("w4",)),
    ],
)
def test_loader_tensor_include_and_exclude(server, uri, torch, monkeypatch, extra, names):
    setup_model(server, uri)
    m = Model(names)
    make_loader(monkeypatch, server, uri=str(uri), **extra).load_weights(m, model_config("/unused", Model, ()))
    assert m.got == {n: ALL[n] for n in names}
    read = sum(end - start for _, start, end in data_reads(server))
    assert read == sum(len(ALL[n]) for n in names)
    if not {"w1", "w2"} & set(names):
        assert not [r for r in data_reads(server) if r[0] == uri.request("a.safetensors").hex]


def test_loader_rejects_selection_that_skips_everything(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri), tensor_include=["^nothing$"])
    with pytest.raises(ValueError, match="skips every tensor"):
        inst.load_weights(Model(), model_config("/unused", Model, ()))
    assert not data_reads(server)


def test_tensor_filter_without_rules_reads_everything():
    assert rv.tensor_filter([], [], Model(), draft=False) is None
    assert rv.tensor_filter([], [], Model(), draft=True) is None
    # The DSpark rule is for drafts only.
    assert rv.tensor_filter([], [], DSparkDeepseekV4ForCausalLM(()), draft=False) is None
    select = rv.tensor_filter([], [], DSparkDeepseekV4ForCausalLM(()), draft=True)
    assert select("mtp.0.attn.wkv.weight") and not select("model.layers.0.attn.wkv.weight")


def test_draft_without_a_rule_warns_about_duplicate_reads(server, uri, torch, monkeypatch, caplog):
    data = setup_mtp(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    target = model_config("/models/m", Model, tuple(data))
    draft = model_config("/models/m", Model, tuple(data))
    vc = spec_config(target, draft, draft_load_config=None)
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        type(inst)(inst.load_config).load_model(vllm_config=vc, model_config=target)
        assert not loader_messages(caplog, "draft")
        type(inst)(inst.load_config).load_model(vllm_config=vc, model_config=draft)
    (warning,) = loader_messages(caplog, "draft model reads all")
    size = sum(len(server.objects[uri.request(f).hex].data) for f in MTP)
    assert f"all {size / (1 << 30):.2f} GiB of {uri}" in warning
    assert "tensor_include or tensor_exclude" in warning and "draft_load_config in --speculative-config" in warning
    # A selection for the draft silences it.
    caplog.clear()
    picky = make_loader(monkeypatch, server, uri=str(uri), tensor_include=["^mtp\\."])
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        m = picky.load_model(vllm_config=vc, model_config=model_config("/models/m", Model, ("mtp.0.w", "mtp.0.b")))
    assert set(m.got) == {"mtp.0.w", "mtp.0.b"}
    assert not loader_messages(caplog, "draft model reads all")


@pytest.mark.parametrize("spec", [{}, {"draft_load_config": "set"}], ids=["inherited", "own"])
def test_draft_uri(server, uri, torch, monkeypatch, tmp_path, caplog, spec):
    setup_model(server, uri)
    draft_uri = rv.parse_uri("racer://cache1/models/org/draft")
    put(server, draft_uri, "config.json", b"{}")
    put(server, draft_uri, rv.SINGLE, make_safetensors([("d", "U8", (4,), b"dddd")]))
    target = model_config("/models/target", Model, tuple(ALL))
    if spec:
        # draft_load_config is set, so its uri is the draft's own.
        inst = make_loader(monkeypatch, server, uri=str(draft_uri))
        draft = model_config("/models/draft", Model, ("d",))
    else:
        # The inherited uri is the target's; the draft directory has its own marker.
        rv.fetch(draft_uri, str(tmp_path), client=client(server))
        inst = make_loader(monkeypatch, server, uri=str(uri))
        draft = model_config(str(tmp_path), Model, ("d",))
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        m = inst.load_model(vllm_config=spec_config(target, draft, **spec), model_config=draft)
    assert m.got == {"d": b"dddd"}
    target_keys = {uri.request(f).hex for f in ("a.safetensors", "b.safetensors", rv.INDEX)}
    assert not [s for s in server.seen if object_key(s) in target_keys]
    assert not loader_messages(caplog, "draft model reads all")


@pytest.mark.parametrize("spec", [{"draft_load_config": None}, {}], ids=["v0.33", "v0.30"])
def test_sharded_state_draft_needs_its_own_load_config(server, uri, torch, monkeypatch, spec):
    put_sharded(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri), sharded_state=True)
    install_fake_vllm(monkeypatch, tp_rank=0, tp_size=2)
    target = model_config("/models/m", Model, ())
    draft = model_config("/models/m", Model, ())
    with pytest.raises(ValueError, match="draft_load_config in --speculative-config.*sharded_state"):
        inst.load_model(vllm_config=spec_config(target, draft, **spec), model_config=draft)
    assert not range_reads(server)


def test_load_model_without_speculative_config(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    target = model_config("/models/m", Model, tuple(ALL))
    assert inst.load_model(vllm_config=types.SimpleNamespace(model_config=target), model_config=target).got == ALL
    assert not inst.draft


# Tensor parallelism


@pytest.mark.parametrize("tp_size,sharded,warns", [(2, False, True), (1, False, False), (2, True, False)])
def test_loader_warns_about_tp_read_amplification(server, uri, torch, monkeypatch, caplog, tp_size, sharded, warns):
    monkeypatch.setattr(rv, "_tp_warned", False)
    if sharded:
        put_sharded(server, uri)
    else:
        setup_model(server, uri)
    inst = make_loader(monkeypatch, server, uri=str(uri), sharded_state=sharded)
    install_fake_vllm(monkeypatch, tp_rank=0, tp_size=tp_size)
    mc = types.SimpleNamespace(model="/unused", quantization=None)
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        for _ in range(2):
            inst.load_weights(StateDict({"w0": ft(b"\0" * 2), "w1": ft(b"\0" * 2)}) if sharded else Model(), mc)
    messages = loader_messages(caplog, "regular checkpoint")
    if not warns:
        assert messages == []
        return
    # Once per process.
    (message,) = messages
    assert "tensor_parallel_size=2" in message and "sharded_state" in message and rv.SHARDED_STATE_SCRIPT in message


def test_warn_tp_sizes(monkeypatch, caplog):
    monkeypatch.setattr(rv, "_tp_warned", False)
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        rv.warn_tp(4, round(475.24 * (1 << 30)))
    (message,) = loader_messages(caplog, "regular checkpoint")
    assert "every rank reads all 475.24 GiB, so the node reads 1.86 TiB" in message
    assert "cache hits but still cost client, dataplane and PCIe work" in message


def test_tp_size_outside_vllm(monkeypatch):
    monkeypatch.setitem(sys.modules, "vllm.distributed", None)
    assert rv._tp_size() == 1


# Chunk sharing between local ranks


class FakeAlloc:
    """An exportable staging allocation backed by a memfd."""

    def __init__(self, size, device=0):
        self.size = size
        self.device = device
        self.fd = os.memfd_create("racer-fake-gpu")
        os.ftruncate(self.fd, size)
        self.mm = mmap.mmap(self.fd, size)
        self.closed = False

    def export_fd(self):
        return os.dup(self.fd)

    def copy_from_host(self, offset, data):
        self.mm[offset : offset + len(data)] = bytes(data)

    def close(self):
        if self.closed:
            return
        self.closed = True
        try:
            self.mm.close()
        finally:
            os.close(self.fd)

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass


def install_exportable(monkeypatch):
    """Use memfd-backed exportable staging for racer GpuAllocation and as_tensor."""
    allocs = []

    def make(size, device=0):
        alloc = FakeAlloc(size, device)
        allocs.append(alloc)
        return alloc

    def as_tensor(alloc, device=None):
        return FakeTensor(alloc.mm, 0, alloc.size, device="cuda:0")

    monkeypatch.setattr(racer.cuda, "GpuAllocation", make)
    monkeypatch.setattr(racer.tensors, "as_tensor", as_tensor)
    return allocs


def share_opts(**extra):
    values = {
        "staging_bytes": 400,
        "concurrency": 2,
        "clone": True,
        "use_vmm": True,
        "tensor_device": "cuda",
        "sharded_state": False,
        "share_chunks": True,
        "share_wait_seconds": 2.0,
    }
    values.update(extra)
    return rv.settings(values)


def share_stats():
    stats = {"files": 2, "reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
    stats["bytes"] = dict(stats["reads"])
    stats.update(skipped_tensors=0, skipped_bytes=0, skipped_files=0)
    rv._init_share_stats(stats)
    return stats


def run_shared(torch, server, uri, opts, world, chunks_for_rank=None, timeout=30):
    """Run one load per local rank as threads and return (got, stats) in rank order."""
    torch.distributed.initialize(world)
    results = [None] * world
    errors = []

    def worker(rank):
        torch.distributed.set_rank(rank)
        c = racer.Client(socket_path=server.path, staging_bytes=4096, pin_staging=True)
        stats = share_stats()
        share = None
        try:
            chunks = chunks_for_rank(rank, c) if chunks_for_rank else chunks_for(c, uri)
            share = rv.setup_share(opts, chunks, stats, c)
            weights = rv.iter_weights(c, uri, chunks, 400, 2, True, True, stats, "cuda", share=share)
            got = {}
            try:
                for name, t in weights:
                    got[name] = t.bytes()
            finally:
                weights.close()
                if share is not None:
                    share.finish()
            results[rank] = (got, stats)
        except BaseException as exc:  # noqa: BLE001 - report the first rank failure
            errors.append((rank, exc))
        finally:
            c.close()

    threads = [threading.Thread(target=worker, args=(rank,)) for rank in range(world)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout)
    assert not any(thread.is_alive() for thread in threads), "a local rank did not finish"
    assert errors == []
    return results


def nonempty_chunks(c, uri):
    return [chunk for chunk in chunks_for(c, uri) if chunk.end > chunk.start]


@pytest.mark.parametrize("world", [2, 3])
def test_share_chunks_between_local_ranks(server, uri, torch, monkeypatch, world):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    results = run_shared(torch, server, uri, share_opts(), world)
    c = client(server)
    chunks = nonempty_chunks(c, uri)
    c.close()
    assert len(chunks) >= 2
    for rank, (got, stats) in enumerate(results):
        assert got == ALL
        assert stats["share_role"] == ("producer" if rank == 0 else "consumer")
    assert results[0][1]["share_served"] == len(chunks)
    for _, stats in results[1:]:
        assert stats["share_copied"] == len(chunks)
        assert stats["share_bytes"] == sum(chunk.end - chunk.start for chunk in chunks)
        assert stats["share_retired"] == 0
    # Only the producer reads chunk data from Racer.
    assert len(data_reads(server)) == len(chunks)


@pytest.mark.parametrize(
    "outcome,reason",
    [("unsupported", "unsupported"), ("busy", "busy"), ("rejected", "rejected"), ("unknown", "unknown")],
)
def test_share_consumer_falls_back(server, uri, torch, monkeypatch, outcome, reason):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    server.gpu_copy_outcome = outcome
    results = run_shared(torch, server, uri, share_opts(), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    consumer = results[1][1]
    assert consumer["share_fallbacks"].get(reason, 0) >= 1
    if reason == "unsupported":
        assert consumer["share_copied"] == 0
    if reason == "unknown":
        c = client(server)
        assert consumer["share_retired"] == len(nonempty_chunks(c, uri))
        c.close()


def test_share_continues_after_a_single_busy_copy(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    real_copy = server._gpu_copy
    calls = [0]
    lock = threading.Lock()

    def first_busy(conn, method, headers, fds):
        # Serialize the wrapper so the first copy sees "busy" and later ones do
        # not, even with concurrent consumers.
        with lock:
            busy = calls[0] == 0
            calls[0] += 1
            server.gpu_copy_outcome = "busy" if busy else None
            return real_copy(conn, method, headers, fds)

    monkeypatch.setattr(server, "_gpu_copy", first_busy)
    results = run_shared(torch, server, uri, share_opts(), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    consumer = results[1][1]
    assert consumer["share_fallbacks"].get("busy", 0) >= 1
    assert consumer["share_copied"] >= 1
    assert consumer["share_retired"] == 0
    assert [record["result"] for record in server.gpu_copies].count("done") >= 1


def test_share_old_dataplane_is_unsupported(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    server.old = True
    results = run_shared(torch, server, uri, share_opts(), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    assert results[1][1]["share_fallbacks"].get("unsupported", 0) >= 1


def test_share_consumer_falls_back_after_producer_eof(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    real_offer = rv._ShareProducer.offer
    aborted = []

    def offer(self, chunk, buf):
        token = real_offer(self, chunk, buf)
        if token is not None and not aborted:
            aborted.append(token)
            self._abort("test abort")
        return token

    monkeypatch.setattr(rv._ShareProducer, "offer", offer)
    results = run_shared(torch, server, uri, share_opts(), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    assert results[1][1]["share_fallbacks"].get("eof", 0) >= 1


def test_loader_shares_chunks_between_local_ranks(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    torch.distributed.initialize(2)
    inst = make_loader(
        monkeypatch,
        server,
        uri=str(uri),
        use_vmm=True,
        share_chunks=True,
        share_wait_seconds=2,
    )
    mc = types.SimpleNamespace(model="/unused", quantization=None)
    results = [None, None]
    errors = []

    def worker(rank):
        torch.distributed.set_rank(rank)
        try:
            model = Model()
            inst.load_weights(model, mc)
            results[rank] = model.got
        except BaseException as exc:  # noqa: BLE001 - report the first rank failure
            errors.append((rank, exc))

    threads = [threading.Thread(target=worker, args=(rank,)) for rank in range(2)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(30)
    assert not any(thread.is_alive() for thread in threads)
    assert errors == []
    assert results[0] == ALL and results[1] == ALL
    c = client(server)
    chunks = nonempty_chunks(c, uri)
    c.close()
    # The producer may split a dedicated chunk into several client staging
    # reads, but only one rank reads the bytes.
    assert sum(end - first for _, first, end in data_reads(server)) == sum(c.end - c.start for c in chunks)


def test_share_prefers_vllm_world_cpu_group(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    modules = {
        name: types.ModuleType(name)
        for name in ("vllm", "vllm.distributed", "vllm.distributed.parallel_state")
    }
    cpu_group = types.SimpleNamespace(name="world-cpu")
    modules["vllm.distributed.parallel_state"].get_world_group = lambda: types.SimpleNamespace(cpu_group=cpu_group)
    for name, module in modules.items():
        monkeypatch.setitem(sys.modules, name, module)
    run_shared(torch, server, uri, share_opts(), 2)
    assert torch.distributed.gathers > 0
    assert torch.distributed.groups == 0


def test_share_fingerprint_mismatch_reads_independently(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)

    def chunks_for_rank(rank, c):
        return chunks_for(c, uri, staging=200 if rank == 1 else 400)

    results = run_shared(torch, server, uri, share_opts(), 3, chunks_for_rank=chunks_for_rank)
    assert all(got == ALL for got, _ in results)
    assert results[0][1]["share_role"] == "producer"
    assert results[1][1]["share_role"] is None and results[1][1]["share_copied"] == 0
    assert results[2][1]["share_role"] == "consumer" and results[2][1]["share_copied"] > 0


def test_share_offer_with_a_different_identity_falls_back(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    real_offer = rv._ShareProducer.offer

    def offer(self, chunk, buf):
        wrong = types.SimpleNamespace(file=chunk.file + ".other", etag=chunk.etag, start=chunk.start, end=chunk.end)
        return real_offer(self, wrong, buf)

    monkeypatch.setattr(rv._ShareProducer, "offer", offer)
    results = run_shared(torch, server, uri, share_opts(share_wait_seconds=1.0), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    assert results[1][1]["share_fallbacks"].get("protocol", 0) >= 1


def test_share_producer_ack_timeout_retires_buffer(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    monkeypatch.setattr(rv._ShareConsumer, "_ack", lambda *args, **kwargs: None)
    real_finish = rv._ShareConsumer.finish

    def slow_finish(self):
        # Keep the connection open past the producer's acknowledgment deadline.
        time.sleep(1.0)
        real_finish(self)

    monkeypatch.setattr(rv._ShareConsumer, "finish", slow_finish)
    results = run_shared(torch, server, uri, share_opts(share_wait_seconds=0.3), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    producer = results[0][1]
    assert producer["share_retired"] >= 1
    assert producer["share_fallbacks"].get("timeout", 0) >= 1


def test_share_consumer_timeout_acks_late_offer(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    real_offer = rv._ShareProducer.offer
    stalled = []

    def offer(self, chunk, buf):
        if not stalled:
            stalled.append(True)
            # Offer the first chunk after the consumers' wait has expired.
            time.sleep(0.5)
        return real_offer(self, chunk, buf)

    real_finish = rv._ShareConsumer.finish

    def slow_finish(self):
        # Keep the listener open until the producer offers a late chunk.
        time.sleep(0.8)
        real_finish(self)

    monkeypatch.setattr(rv._ShareProducer, "offer", offer)
    monkeypatch.setattr(rv._ShareConsumer, "finish", slow_finish)
    results = run_shared(torch, server, uri, share_opts(share_wait_seconds=0.2), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    producer, consumer = results[0][1], results[1][1]
    assert consumer["share_fallbacks"].get("timeout", 0) >= 1
    # The consumer acknowledges the late offer untouched, so the producer does
    # not stall until its own acknowledgment deadline.
    assert producer["share_fallbacks"].get("timeout", 0) == 0
    assert producer["share_retired"] == 0


def test_share_producer_failure_still_reaches_every_collective(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)

    class BrokenProducer:
        def __init__(self, *args, **kwargs):
            raise RuntimeError("no sharing socket")

    monkeypatch.setattr(rv, "_ShareProducer", BrokenProducer)
    results = run_shared(torch, server, uri, share_opts(), 3)
    assert all(got == ALL for got, _ in results)
    assert all(stats["share_role"] is None for _, stats in results)
    # Every rank reaches the plan, path, and connect collectives, then
    # destroys the Gloo group it created.
    for rank in range(3):
        assert torch.distributed.orders[rank].count("gather") == 3
    assert torch.distributed.groups == 3 and torch.distributed.destroys == 3


class RecordingProducer:
    """A share producer that records when it offers, releases and is asked to yield."""

    role = "producer"

    def __init__(self, active=True, release_result=True):
        self.events = []
        self.active = active
        self.release_result = release_result

    def has_active(self):
        return self.active

    def offer(self, chunk, buf):
        self.events.append(("offer", chunk))
        return ("token", chunk)

    def release(self, token):
        self.events.append(("release", token[1]))
        return self.release_result

    def retire(self, buf):
        self.events.append(("retire", buf))


@pytest.mark.parametrize("clone,aliases", [(False, True), (True, False)])
def test_share_waits_for_acks_before_yielding_aliasing_tensors(server, uri, torch, clone, aliases):
    setup_model(server, uri)
    producer = RecordingProducer()
    c = client(server)
    got = {}
    try:
        weights = rv.iter_weights(c, uri, chunks_for(c, uri), 400, 2, clone, False, None, "cuda", share=producer)
        try:
            for name, tensor in weights:
                producer.events.append(("yield", name))
                got[name] = tensor.bytes()
        finally:
            weights.close()
    finally:
        c.close()
    assert got == ALL
    first_yield = next(i for i, event in enumerate(producer.events) if event[0] == "yield")
    first_release = next(i for i, event in enumerate(producer.events) if event[0] == "release")
    assert (first_release < first_yield) is aliases


@pytest.mark.parametrize("active", [False, True])
def test_share_synchronizes_only_with_active_consumers(server, uri, torch, active):
    setup_model(server, uri)
    producer = RecordingProducer(active=active)
    c = client(server)
    try:
        got = dict(rv.iter_weights(c, uri, chunks_for(c, uri), 400, 2, True, False, None, "cuda", share=producer))
    finally:
        c.close()
    assert {name: tensor.bytes() for name, tensor in got.items()} == ALL
    offers = [event for event in producer.events if event[0] == "offer"]
    assert len(torch.syncs) == (len(offers) if active else 0)


def test_share_failed_release_clones_aliasing_tensors(server, uri, torch):
    setup_model(server, uri)
    producer = RecordingProducer(release_result=False)
    c = client(server)
    try:
        got = dict(rv.iter_weights(c, uri, chunks_for(c, uri), 400, 2, False, False, None, "cuda", share=producer))
    finally:
        c.close()
    assert {name: tensor.bytes() for name, tensor in got.items()} == ALL
    # The stalled consumer may still read the source, so no yielded tensor may
    # alias the retired staging buffer.
    assert all(not isinstance(tensor.buf, mmap.mmap) for tensor in got.values())
    assert any(event[0] == "retire" for event in producer.events)


def test_share_malformed_ack_retires_buffer(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)

    def malformed_ack(self, seq, status, stop=False):
        with self._send_lock:
            try:
                rv._send_frame(self._sock, {"type": "not-an-ack"})
            except OSError:
                self._set_independent()

    monkeypatch.setattr(rv._ShareConsumer, "_ack", malformed_ack)
    results = run_shared(torch, server, uri, share_opts(share_wait_seconds=0.3), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    producer = results[0][1]
    assert producer["share_retired"] >= 1
    assert producer["share_fallbacks"].get("protocol", 0) >= 1
    assert producer["share_fallbacks"].get("timeout", 0) == 0


def test_share_setup_failure_after_the_last_gather_finishes_the_session(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)

    def wait(self, expected, timeout):
        raise RuntimeError("the session tail failed")

    monkeypatch.setattr(rv._ShareProducer, "wait_for_consumers", wait)
    finished = []
    real_finish = rv._ShareProducer.finish

    def finish(self):
        finished.append(self)
        return real_finish(self)

    monkeypatch.setattr(rv._ShareProducer, "finish", finish)
    results = run_shared(torch, server, uri, share_opts(), 2)
    assert all(got == ALL for got, _ in results)
    assert results[0][1]["share_role"] is None
    assert len(finished) == 1
    # Every rank still reached the three collectives.
    for rank in range(2):
        assert torch.distributed.orders[rank].count("gather") == 3


def test_share_producer_waits_only_for_connected_consumers(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)

    def cannot_connect(self, *args, **kwargs):
        raise OSError("no route to the sharing socket")

    monkeypatch.setattr(rv._ShareConsumer, "__init__", cannot_connect)
    real_wait = rv._ShareProducer.wait_for_consumers
    expected_counts = []

    def wait(self, expected, timeout):
        expected_counts.append(expected)
        return real_wait(self, expected, timeout)

    monkeypatch.setattr(rv._ShareProducer, "wait_for_consumers", wait)
    finished = []
    real_finish = rv._ShareProducer.finish

    def finish(self):
        finished.append(self)
        return real_finish(self)

    monkeypatch.setattr(rv._ShareProducer, "finish", finish)
    results = run_shared(torch, server, uri, share_opts(share_wait_seconds=5.0), 2)
    assert results[0][0] == ALL and results[1][0] == ALL
    assert expected_counts == [0]
    # With no connected consumer there is no sharing session to keep.
    assert len(finished) == 1
    assert results[0][1]["share_role"] is None
    assert results[1][1]["share_role"] is None
    assert results[1][1]["share_fallbacks"].get("connect", 0) >= 1


def test_share_producer_local_close_retires_unacknowledged_buffer():
    local, remote = socket.socketpair()
    conn = rv._ProducerConn(local)
    try:
        conn.close()
        assert conn.wait_ack(1, time.monotonic() + 1) == "retired"
    finally:
        remote.close()


def test_share_producer_consumer_close_counts_as_released():
    local, remote = socket.socketpair()
    conn = rv._ProducerConn(local)
    try:
        remote.close()
        assert conn.wait_ack(1, time.monotonic() + 1) == "released"
    finally:
        conn.close()


def test_share_producer_unknown_ack_retires_buffer():
    local, remote = socket.socketpair()
    conn = rv._ProducerConn(local)
    try:
        rv._send_frame(remote, {"type": "ack", "seq": 1, "status": "unknown"})
        assert conn.wait_ack(1, time.monotonic() + 1) == "unknown"
    finally:
        conn.close()
        remote.close()


def fake_share_consumer(stats):
    """A consumer with just enough state to call consume() directly."""
    consumer = rv._ShareConsumer.__new__(rv._ShareConsumer)
    consumer.producer_rank = 0
    consumer.wait_seconds = 1.0
    consumer.stats = stats
    consumer.client = None
    consumer._offers = {}
    consumer._cond = threading.Condition()
    consumer._independent = False
    consumer._closed = False
    consumer._serial = 0
    consumer._warned = set()
    consumer._stats_lock = threading.Lock()
    consumer._send_lock = threading.Lock()
    consumer.acks = []
    consumer._ack = lambda seq, status, stop=False: consumer.acks.append((seq, status, stop))
    return consumer


def consume_copy_case(error):
    """A consumer whose gpu_copy raises error, with one offer ready."""
    chunk = types.SimpleNamespace(file="a.safetensors", etag='"v1"', start=0, end=10)
    consumer = fake_share_consumer(share_stats())
    source_fd = os.memfd_create("racer-share-source")
    os.ftruncate(source_fd, 10)
    destination_fd = os.memfd_create("racer-share-destination")
    os.ftruncate(destination_fd, 10)
    consumer._offers[rv._chunk_identity(chunk)] = (7, source_fd, 10, 0)

    class Destination:
        size = 10

        def export_fd(self):
            return os.dup(destination_fd)

    class FailingClient:
        def gpu_copy(self, *args, **kwargs):
            raise error

    consumer.client = FailingClient()

    def run():
        try:
            return consumer.consume(
                chunk, {"target": Destination()}, lambda chunk, buf: "read", lambda buf: None, lambda: None, consumer.stats
            )
        finally:
            os.close(destination_fd)

    return consumer, consumer.stats, run


def test_share_consume_transport_error_falls_back():
    consumer, stats, run = consume_copy_case(OSError("connection refused"))
    delivered = run()
    assert delivered.result == "read"
    assert stats["share_fallbacks"].get("transport") == 1
    assert consumer.acks == [(7, "untouched", False)]
    assert not consumer._independent


def test_share_consume_untouched_error_falls_back():
    consumer, stats, run = consume_copy_case(racer.GpuCopyUntouched(0, "the copy did not run"))
    delivered = run()
    assert delivered.result == "read"
    assert stats["share_fallbacks"].get("untouched") == 1
    assert consumer.acks == [(7, "untouched", False)]
    assert not consumer._independent


def test_share_consume_unexpected_copy_error_acks_unknown():
    consumer, _, run = consume_copy_case(RuntimeError("the head may have been sent"))
    with pytest.raises(RuntimeError, match="head"):
        run()
    assert consumer.acks == [(7, "unknown", True)]


def test_share_consume_wait_failure_closes_fd_and_acks():
    chunk = types.SimpleNamespace(file="a.safetensors", etag='"v1"', start=0, end=10)
    consumer = fake_share_consumer(share_stats())
    source_fd = os.memfd_create("racer-share-source")
    os.ftruncate(source_fd, 10)
    consumer._offers[rv._chunk_identity(chunk)] = (7, source_fd, 10, 0)

    def wait(buf):
        raise RuntimeError("the staging fence failed")

    with pytest.raises(RuntimeError, match="fence"):
        consumer.consume(chunk, {"target": object()}, None, wait, None, None)
    assert consumer.acks == [(7, "untouched", True)]
    with pytest.raises(OSError):
        os.fstat(source_fd)


def test_share_consume_with_stats_none_uses_own_stats():
    chunk = types.SimpleNamespace(file="a.safetensors", etag='"v1"', start=0, end=10)
    stats = share_stats()
    consumer = fake_share_consumer(stats)
    source_fd = os.memfd_create("racer-share-source")
    os.ftruncate(source_fd, 10)
    destination_fd = os.memfd_create("racer-share-destination")
    os.ftruncate(destination_fd, 10)
    consumer._offers[rv._chunk_identity(chunk)] = (3, source_fd, 10, 0)

    class Destination:
        size = 10

        def export_fd(self):
            return os.dup(destination_fd)

    class CopyingClient:
        def gpu_copy(self, *args, **kwargs):
            return None

    consumer.client = CopyingClient()
    try:
        delivered = consumer.consume(chunk, {"target": Destination()}, None, lambda buf: None, None, None)
        assert delivered.result is None
        assert stats["share_copied"] == 1 and stats["share_bytes"] == 10
        assert consumer.acks == [(3, "done", False)]
        with pytest.raises(OSError):
            os.fstat(source_fd)
    finally:
        os.close(destination_fd)


def test_share_removes_socket_directory(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    install_exportable(monkeypatch)
    made = []
    real_mkdtemp = rv.tempfile.mkdtemp

    def record(*args, **kwargs):
        path = real_mkdtemp(*args, **kwargs)
        made.append(path)
        return path

    monkeypatch.setattr(rv.tempfile, "mkdtemp", record)
    run_shared(torch, server, uri, share_opts(), 2)
    assert made and all(not os.path.exists(path) for path in made)


def test_share_leaves_no_descriptors(server, uri, torch, monkeypatch):
    setup_model(server, uri)
    allocs = install_exportable(monkeypatch)
    baseline = len(os.listdir("/proc/self/fd"))
    run_shared(torch, server, uri, share_opts(), 3)
    for alloc in allocs:
        alloc.close()
    gc.collect()
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and len(os.listdir("/proc/self/fd")) > baseline + 2:
        time.sleep(0.01)
    assert len(os.listdir("/proc/self/fd")) <= baseline + 2


@pytest.mark.parametrize("case", ["sharded", "cpu", "no_vmm", "false", "uninitialized", "world1"])
def test_share_ineligible_never_touches_collectives_or_sockets(server, uri, torch, monkeypatch, case):
    setup_model(server, uri)
    made = []

    def no_directory(*args, **kwargs):
        made.append(args)
        raise AssertionError("sharing created a socket directory")

    monkeypatch.setattr(rv.tempfile, "mkdtemp", no_directory)
    extra = {}
    if case == "sharded":
        extra["sharded_state"] = True
    elif case == "cpu":
        extra["tensor_device"] = "cpu"
    elif case == "no_vmm":
        extra["use_vmm"] = False
    elif case == "false":
        extra["share_chunks"] = False
    if case in ("false", "world1"):
        torch.distributed.initialize(1 if case == "world1" else 2)
    torch.distributed.set_rank(0)
    opts = share_opts(**extra)
    c = client(server)
    stats = share_stats()
    assert rv.setup_share(opts, chunks_for(c, uri), stats, c) is None
    assert torch.distributed.gathers == 0 and torch.distributed.groups == 0
    assert made == []
    c.close()


def test_share_true_warns_when_ineligible(server, uri, torch, monkeypatch, caplog):
    setup_model(server, uri)
    opts = share_opts(tensor_device="cpu")
    c = client(server)
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        assert rv.setup_share(opts, chunks_for(c, uri), share_stats(), c) is None
    assert any("share_chunks=true" in record.getMessage() for record in caplog.records)
    c.close()


def test_summary_reports_sharing():
    stats = {"files": 2, "reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
    stats["bytes"] = dict(stats["reads"])
    stats.update(share_role="consumer", share_copied=2, share_bytes=1 << 30, share_retired=1)
    stats["share_fallbacks"] = {"busy": 1}
    text = rv.summary(stats, 1.0, "racer://c/b/p")
    assert "shared 2 chunks (1.00 GiB) from a local rank, avoiding those Racer reads" in text
    assert "share fallbacks: busy=1" in text
    assert "retired 1 staging buffers" in text
    stats.update(share_role="producer", share_served=3, share_served_bytes=1 << 29)
    assert "served 3 chunks (0.50 GiB) to local ranks" in rv.summary(stats, 1.0, "x")


def test_settings():
    s = rv.settings({})
    assert (s["staging_bytes"], s["concurrency"], s["clone"], s["use_vmm"], s["sharded_state"]) == (
        256 << 20,
        4,
        True,
        True,
        False,
    )
    assert s["prefetch"] is True and s["prefetch_ttl_seconds"] == 3600
    assert s["mode_retry_seconds"] == racer.DEFAULT_MODE_RETRY_SECONDS
    assert rv.settings({"mode_retry_seconds": None})["mode_retry_seconds"] is None
    assert rv.settings({"mode_retry_seconds": "30"})["mode_retry_seconds"] == 30.0
    assert rv.settings({"prefetch": False, "prefetch_ttl_seconds": 0})["prefetch"] is False
    assert rv.settings({"prefetch": "false"})["prefetch"] is False
    assert rv.settings({"prefetch": " TRUE "})["prefetch"] is True
    with pytest.raises(ValueError, match="prefetch"):
        rv.settings({"prefetch": "yes"})
    assert rv.settings({"prefetch_ttl_seconds": "60"})["prefetch_ttl_seconds"] == 60
    for bad in (None, "abc", True):
        with pytest.raises(ValueError, match="prefetch_ttl_seconds"):
            rv.settings({"prefetch_ttl_seconds": bad})
    with pytest.raises(ValueError, match="prefetch_ttl_seconds"):
        rv.settings({"prefetch_ttl_seconds": -1})
    assert s["tensor_device"] == "cuda" and s["tensor_include"] == [] and s["tensor_exclude"] == []
    assert s["share_chunks"] == rv.SHARE_AUTO and s["share_wait_seconds"] == 60.0
    assert rv.settings({"share_chunks": True})["share_chunks"] == rv.SHARE_TRUE
    assert rv.settings({"share_chunks": " FALSE "})["share_chunks"] == rv.SHARE_FALSE
    assert rv.settings({"share_chunks": "auto"})["share_chunks"] == rv.SHARE_AUTO
    for bad in ("yes", "on", 1, None):
        with pytest.raises(ValueError, match="share_chunks"):
            rv.settings({"share_chunks": bad})
    for bad in (0, "0", -1, "abc", True, float("nan")):
        with pytest.raises(ValueError, match="share_wait_seconds"):
            rv.settings({"share_wait_seconds": bad})
    assert rv.settings({"tensor_device": "cpu"})["tensor_device"] == "cpu"
    for bad in ("gpu", "CUDA", "cuda:0", None):
        with pytest.raises(ValueError, match="tensor_device"):
            rv.settings({"tensor_device": bad})
    s = rv.settings({"tensor_include": ["^mtp\\.", "norm"], "tensor_exclude": "bias$"})
    assert [p.pattern for p in s["tensor_include"]] == ["^mtp\\.", "norm"]
    assert [p.pattern for p in s["tensor_exclude"]] == ["bias$"]
    for bad in ("(", ["ok", "["], [1], {"a": 1}):
        with pytest.raises(ValueError, match="tensor_include"):
            rv.settings({"tensor_include": bad})


# Packaging


def test_pyproject():
    tomllib = pytest.importorskip("tomllib")
    with open(os.path.join(HERE, "..", "pyproject.toml"), "rb") as f:
        proj = tomllib.load(f)
    with open(os.path.join(HERE, "..", "..", "racer", "pyproject.toml"), "rb") as f:
        client_proj = tomllib.load(f)["project"]
    vllm_proj = proj["project"]
    assert vllm_proj["entry-points"]["vllm.general_plugins"] == {"racer": "racer_vllm:register"}
    assert vllm_proj["scripts"] == {"racer-vllm-fetch": "racer_vllm:main"}
    assert proj["tool"]["setuptools"]["py-modules"] == ["racer_vllm"]
    # racer-vllm needs the racer-client release built from the same tree.
    assert [d for d in vllm_proj["dependencies"] if d.startswith("racer-client")] == [
        f"racer-client>={client_proj['version']},<0.3"
    ]
    for p in (vllm_proj, client_proj):
        assert p["license"] == "Apache-2.0" and p["license-files"] == ["LICENSE"]
        assert p["urls"]["Source"].startswith("https://github.com/Azure/unbounded")
    for d in ("racer", "racer-vllm"):
        assert os.path.exists(os.path.join(HERE, "..", "..", d, "LICENSE"))


def test_loader_rejects_index_added_after_single_file_fetch(server, uri, torch, monkeypatch, tmp_path):
    setup_model(server, uri, index=False)
    rv.fetch(uri, str(tmp_path), client=client(server))
    setup_model(server, uri)  # an index and shards are uploaded later
    inst = make_loader(monkeypatch, server)
    mc = types.SimpleNamespace(model=str(tmp_path), quantization=None)
    with pytest.raises(rv.ModelChangedError, match=f"{rv.INDEX}.*not pinned.*racer-vllm-fetch"):
        inst.download_model(mc)
    assert not range_reads(server)


def test_loader_rejects_unpinned_weight_file(server, uri, torch, monkeypatch, tmp_path):
    # Fetch found no weights, so the marker pins none; a single file appears later.
    put(server, uri, "config.json", b"{}")
    rv.fetch(uri, str(tmp_path), client=client(server))
    setup_model(server, uri, index=False)
    inst = make_loader(monkeypatch, server)
    with pytest.raises(rv.ModelChangedError, match=f"{rv.SINGLE}.*not pinned"):
        inst.download_model(types.SimpleNamespace(model=str(tmp_path), quantization=None))


def test_loader_without_marker_is_unpinned(server, uri, torch, monkeypatch, tmp_path):
    setup_model(server, uri, index=False)
    inst = make_loader(monkeypatch, server, uri=str(uri))
    mc = types.SimpleNamespace(model=str(tmp_path), quantization=None)
    setup_model(server, uri)  # layout changes, but nothing was pinned
    inst.load_weights(Model(), mc)
    # A marker for another URI is ignored too.
    (tmp_path / rv.MARKER).write_text(json.dumps({"uri": "racer://cache1/models/other", "etags": {}}))
    inst.load_weights(Model(), mc)


def put_sharded(server, uri, ranks=2, parts=2, etag='"v1"'):
    for r in range(ranks):
        for p in range(parts):
            data = make_safetensors([(f"w{p}", "U8", (2,), bytes([r * 10 + p]) * 2)])
            put(server, uri, f"model-rank-{r}-part-{p}.safetensors", data, etag)


def test_fetch_pins_sharded_state_files(server, uri, tmp_path):
    put(server, uri, "config.json", b"{}")
    put_sharded(server, uri)
    rv.fetch(uri, str(tmp_path), client=client(server))
    etags = json.loads((tmp_path / rv.MARKER).read_text())["etags"]
    shards = [f"model-rank-{r}-part-{p}.safetensors" for r in (0, 1) for p in (0, 1)]
    assert sorted(etags) == sorted(["config.json", *shards])

    pp = tmp_path / "pp"
    put(server, uri, "model-pp-0-tp-0-part-0.safetensors", b"x")
    put(server, uri, "model-pp-1-tp-0-part-0.safetensors", b"x")
    pattern = "model-pp-{pp_rank}-tp-{tp_rank}-part-{part}.safetensors"
    rv.fetch(uri, str(pp), client=client(server), pattern=pattern)
    etags = json.loads((pp / rv.MARKER).read_text())["etags"]
    assert sorted(etags) == ["config.json", "model-pp-0-tp-0-part-0.safetensors", "model-pp-1-tp-0-part-0.safetensors"]


@pytest.mark.parametrize(
    "pattern",
    [
        "model-rank-{rank:02d}-part-{part:02d}.safetensors",
        "model-pp-{pp_rank:02d}-tp-{tp_rank:02d}-part-{part}.safetensors",
    ],
)
def test_fetch_pins_sharded_state_files_with_format_specs(server, uri, tmp_path, pattern):
    put(server, uri, "config.json", b"{}")
    pp = "pp_rank" in pattern
    names = []
    for pp_rank in (0, 1) if pp else (0,):
        for tp_rank in (0, 1):
            ranks = {"pp_rank": pp_rank, "tp_rank": tp_rank, "rank": tp_rank}
            name = pattern.format(part=0, **ranks)
            put(server, uri, name, b"x")
            names.append(name)
    rv.fetch(uri, str(tmp_path), client=client(server), pattern=pattern)
    etags = json.loads((tmp_path / rv.MARKER).read_text())["etags"]
    assert sorted(etags) == sorted(["config.json", *names])


@pytest.mark.parametrize("change", ["none", "new part", "deleted part", "replaced"])
def test_loader_sharded_state_uses_pins(server, uri, torch, monkeypatch, tmp_path, change):
    put(server, uri, "config.json", b"{}")
    put_sharded(server, uri)
    rv.fetch(uri, str(tmp_path), client=client(server))
    if change == "new part":
        put(server, uri, "model-rank-1-part-2.safetensors", make_safetensors([("w2", "U8", (2,), b"zz")]))
    elif change == "deleted part":
        del server.objects[uri.request("model-rank-1-part-1.safetensors").hex]
    elif change == "replaced":
        replace(server, uri, "model-rank-1-part-0.safetensors")
    inst = make_loader(monkeypatch, server, sharded_state=True)
    install_fake_vllm(monkeypatch, tp_rank=1, tp_size=2)
    params = {"w0": ft(b"\0" * 2), "w1": ft(b"\0" * 2)}

    class Sharded:
        def state_dict(self):
            return params

    mc = types.SimpleNamespace(model=str(tmp_path), quantization=None)
    if change == "none":
        inst.load_weights(Sharded(), mc)
        assert params["w0"].bytes() == b"\x0a\x0a" and params["w1"].bytes() == b"\x0b\x0b"
        return
    match = {"new part": "part-2.*not pinned", "deleted part": "part-1", "replaced": "part-0"}[change]
    with pytest.raises(rv.ModelChangedError, match=match):
        inst.load_weights(Sharded(), mc)
