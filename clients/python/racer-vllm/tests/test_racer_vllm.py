# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import json
import logging
import os
import struct
import sys
import threading
import types

import pytest
from conftest import FakeTensor, make_safetensors
from fakeserver import Obj

import racer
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
    return racer.Client(socket_path=server.path)


class TrackingClient:
    """Counts reads that started and finished, so a test can show none is in flight."""

    def __init__(self, inner):
        self.inner = inner
        self.started = 0
        self.finished = 0

    def read_into_host(self, *args, **kwargs):
        self.started += 1
        try:
            return self.inner.read_into_host(*args, **kwargs)
        finally:
            self.finished += 1


def chunks_for(c, uri, staging=400, pins=None):
    files = rv.weight_files(c, uri, pins)
    pinned = [(n, rv.stat_pinned(c, uri, n, (pins or {}).get(n))) for n in files]
    return rv.read_chunks(c, uri, pinned, staging)


def weights(c, uri, depth=2, **kw):
    return rv.iter_weights(c, uri, chunks_for(c, uri), 400, depth, **kw)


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
    assert all(t.device.type == "cpu" for t in got.values())
    # w3 is larger than staging, so it was read on its own.
    assert 900 in [last + 1 - first for _, first, last in range_reads(server)]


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
    got = dict(rv.iter_weights(c, uri, chunks_for(c, uri), 400, 1, clone=False))
    # w1 and w2 share one staging buffer; with clone=True they would not.
    assert got["w1"].buf is got["w2"].buf


def test_iter_weights_copies_out_of_staging(server, uri, torch):
    setup_model(server, uri)
    stats = {"reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
    stats["bytes"] = dict(stats["reads"])
    c = client(server)
    got = dict(rv.iter_weights(c, uri, chunks_for(c, uri), 400, 2, stats=stats))
    assert {n: t.bytes() for n, t in got.items()} == ALL
    assert all(t.device.type == "cpu" for t in got.values())
    # Each tensor is a copy, so none keeps a staging buffer.
    assert got["w1"].buf is not got["w2"].buf
    assert stats["reads"][racer.HOST] >= 2 and stats["reads"][racer.STREAM] == 0


def test_iter_weights_counts_reads(server, uri, torch):
    setup_model(server, uri)
    stats = {"reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
    stats["bytes"] = dict(stats["reads"])
    assert {n: t.bytes() for n, t in weights(client(server), uri, stats=stats)} == ALL
    assert sum(stats["bytes"].values()) == sum(len(v) for v in ALL.values())
    assert stats["reads"][racer.HOST] >= 2 and stats["reads"][racer.STREAM] == 0


def test_iter_weights_falls_back_to_stream(server, uri, torch):
    setup_model(server, uri)
    server.old = True
    stats = {"reads": dict.fromkeys((racer.HOST, racer.STREAM), 0)}
    stats["bytes"] = dict(stats["reads"])
    c = client(server)
    got = dict(rv.iter_weights(c, uri, chunks_for(c, uri), 400, 2, stats=stats))
    assert {n: t.bytes() for n, t in got.items()} == ALL
    assert c.mode_state(racer.HOST) == "unsupported"
    assert stats["reads"][racer.STREAM] > 0 and sum(stats["reads"].values()) == stats["reads"][racer.STREAM]
    assert stats["bytes"][racer.STREAM] == sum(len(v) for v in ALL.values())


@pytest.mark.parametrize("stop", ["w1", "w3", None])
def test_iter_weights_stops_on_early_close_and_error(server, uri, torch, stop):
    setup_model(server, uri)
    c = client(server)
    tracked = TrackingClient(c)
    gen = rv.iter_weights(tracked, uri, chunks_for(c, uri), 400, 2)
    if stop is None:
        next(gen)
        with pytest.raises(RuntimeError):
            gen.throw(RuntimeError("consumer failed"))
    else:
        for name, _ in gen:
            if name == stop:
                break
        gen.close()
    # The generator was closed or raised, so every read it started has finished
    # and its worker threads have stopped.
    assert tracked.started > 0
    assert tracked.started == tracked.finished
    assert gen.gi_frame is None
    assert not [t for t in threading.enumerate() if t.name.startswith("racer-read")]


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
    extra = {"staging_bytes": 400, "concurrency": 2, **extra}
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


def test_loader_falls_back_to_stream(server, uri, torch, monkeypatch, caplog):
    setup_model(server, uri)
    server.old = True
    inst = make_loader(monkeypatch, server, uri=str(uri))
    m = Model()
    with caplog.at_level(logging.INFO, logger="vllm.racer_vllm.loader"):
        inst.load_weights(m, types.SimpleNamespace(model="/unused", quantization=None))
    assert m.got == ALL
    (summary,) = loader_messages(caplog, "racer: loaded")
    assert "host=0 (0.00 GiB) stream=" in summary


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
    # load_state copies each view out of staging before the next one, so nothing is cloned.
    assert clones == []


def test_loader_hands_vllm_host_tensors(server, uri, torch, monkeypatch, caplog):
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

    inst = make_loader(monkeypatch, server, uri=str(uri))
    m = Recorder()
    with caplog.at_level(logging.INFO, logger="vllm.racer_vllm.loader"):
        inst.load_weights(m, types.SimpleNamespace(model="/unused", quantization=None))
    assert m.got == ALL and set(devices.values()) == {"cpu"}
    loaded = [r.getMessage() for r in caplog.records if "loaded 2 files" in r.getMessage()]
    assert "host=" in loaded[0] and "stream=0 (0.00 GiB)" in loaded[0]
    # The client needs no GPU staging options.
    assert "pin_staging" not in made[0] and "staging_bytes" not in made[0]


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


def test_settings():
    s = rv.settings({})
    assert (s["staging_bytes"], s["concurrency"], s["clone"], s["sharded_state"]) == (
        256 << 20,
        4,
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
    assert s["tensor_include"] == [] and s["tensor_exclude"] == []
    s = rv.settings({"tensor_include": ["^mtp\\.", "norm"], "tensor_exclude": "bias$"})
    assert [p.pattern for p in s["tensor_include"]] == ["^mtp\\.", "norm"]
    assert [p.pattern for p in s["tensor_exclude"]] == ["bias$"]
    for bad in ("(", ["ok", "["], [1], {"a": 1}):
        with pytest.raises(ValueError, match="tensor_include"):
            rv.settings({"tensor_include": bad})


# Retired GPU staging options


@pytest.mark.parametrize(
    "key,value",
    [("tensor_device", "cpu"), ("use_vmm", False), ("use_vmm", "false")],
)
def test_settings_accepts_retired_option_defaults(caplog, key, value):
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        s = rv.settings({key: value})
    assert key not in s
    assert not caplog.records


@pytest.mark.parametrize(
    "key,value",
    [("tensor_device", "cuda"), ("use_vmm", True), ("use_vmm", "true")],
)
def test_settings_warns_for_retired_option_changes(caplog, key, value):
    with caplog.at_level(logging.WARNING, logger="vllm.racer_vllm.loader"):
        s = rv.settings({key: value})
    assert key not in s
    (record,) = [r for r in caplog.records if r.name == "vllm.racer_vllm.loader"]
    assert record.levelno == logging.WARNING
    message = record.getMessage()
    assert key in message and "removed" in message and "ignored" in message
    assert "host memory" in message


@pytest.mark.parametrize(
    "extra",
    [{"tensor_device": 1}, {"tensor_device": None}, {"use_vmm": "yes"}, {"use_vmm": 1}],
)
def test_settings_rejects_bad_retired_option_types(extra):
    with pytest.raises(ValueError, match=next(iter(extra))):
        rv.settings(extra)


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
    major_minor = ".".join(client_proj["version"].split(".")[:2])
    assert [d for d in vllm_proj["dependencies"] if d.startswith("racer-client")] == [
        f"racer-client>={major_minor},<0.4"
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
