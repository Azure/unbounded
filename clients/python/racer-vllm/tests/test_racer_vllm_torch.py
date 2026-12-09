# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""The weight pipeline and loader with real CPU torch, against the fake server.

These tests skip when torch is not installed, and fail instead when
RACER_TORCH_TESTS=require. The fake server writes host-read pages into the
loader's staging memfd, as the dataplane does.
"""

import copy
import ctypes
import gc
import json
import os
import types

import pytest
from conftest import import_torch, make_safetensors
from test_racer_vllm import Model, make_loader, model_config, put, spec_config

import racer
import racer_vllm as rv

torch = import_torch(allow_module_level=True)

STAGING = 4096  # loader staging; smaller than a.big
CLIENT_STAGING = 8192  # larger than the loader staging, so a.big gets its own buffer
PLAN_PAGE = 1536  # chunk ends fall on these, so tensors split across chunks

# (name, safetensors dtype, shape), stored in this order. The odd sizes leave
# later tensors at offsets that are not a multiple of their element size.
FILES = {
    "a.safetensors": [
        ("embed.i8", "I8", (37,)),
        ("layers.0.bf16", "BF16", (3, 5)),
        ("layers.0.f32", "F32", (7,)),
        ("layers.0.scalar", "F32", ()),
        ("layers.0.empty", "F16", (0, 4)),
        ("layers.0.f16", "F16", (301,)),
        ("layers.0.u8", "U8", (999,)),
        ("layers.0.i64", "I64", (9,)),
        ("layers.0.big", "F32", (3001,)),
        ("layers.0.wide", "BF16", (1700,)),
        ("layers.0.i32", "I32", (3, 333)),
    ],
    "b.safetensors": [
        ("mtp.0.f16", "F16", (2, 511)),
        ("layers.1.bf16", "BF16", (1999,)),
        ("mtp.0.i8", "I8", (3,)),
        ("mtp.0.big", "BF16", (4097,)),
        ("layers.1.f32", "F32", (5,)),
        ("mtp.0.f32", "F32", (1023,)),
        ("mtp.0.f8", "F8_E4M3", (13,)),
        ("layers.1.bool", "BOOL", (9,)),
        ("layers.1.f64", "F64", (5,)),
    ],
}
SHARDS = {"a.safetensors": "model-rank-0-part-0.safetensors", "b.safetensors": "model-rank-0-part-1.safetensors"}
MODES = (racer.HOST, racer.STREAM)
ZERO = {racer.HOST: 0, racer.STREAM: 0}


@pytest.fixture
def uri():
    return rv.parse_uri("racer://cache1/models/org/cpu")


@pytest.fixture
def plan_pages(monkeypatch):
    monkeypatch.setattr(racer, "PAGE_SIZE", PLAN_PAGE)


def raw(t):
    """The bytes of a tensor, as safetensors stores them."""
    t = t.detach().to("cpu").contiguous()
    n = t.numel() * t.element_size()
    return ctypes.string_at(t.data_ptr(), n) if n else b""


def put_checkpoint(server, uri, sharded=False):
    """Store FILES (or the same tensors as a sharded_state rank) with an index. Returns {name: tensor}."""
    gen = torch.Generator().manual_seed(1234)
    want = {}
    weight_map = {}
    for f, specs in FILES.items():
        name = SHARDS[f] if sharded else f
        items = []
        for tensor, dtype, shape in specs:
            dt = getattr(torch, rv.DTYPES[dtype][1])
            if dt.is_floating_point:
                t = torch.randn(shape, generator=gen).to(dt)
            elif dt == torch.bool:
                t = torch.randint(0, 2, shape, generator=gen) == 1
            elif dt == torch.uint8:
                t = torch.randint(0, 256, shape, generator=gen, dtype=dt)
            else:
                bound = min(torch.iinfo(dt).max, 1 << 40)
                t = torch.randint(-bound, bound, shape, generator=gen, dtype=dt)
            want[tensor] = t
            weight_map[tensor] = name
            items.append((tensor, dtype, shape, raw(t)))
        put(server, uri, name, make_safetensors(items))
    put(server, uri, "config.json", b"{}")
    if not sharded:
        put(server, uri, rv.INDEX, json.dumps({"weight_map": weight_map}).encode())
    return want


def deliver(server, mode):
    """Make the fake server's reads end in delivery mode."""
    if mode == racer.STREAM:
        server.host_status = 501


def check(got, want):
    assert sorted(got) == sorted(want)
    for name, t in got.items():
        w = want[name]
        assert (t.dtype, tuple(t.shape), t.device.type) == (w.dtype, tuple(w.shape), "cpu"), name
        assert raw(t) == raw(w), name


def nbytes(tensors):
    return sum(t.numel() * t.element_size() for t in tensors)


def messages(caplog, text):
    return [r.getMessage() for r in caplog.records if text in r.getMessage()]


def plan(c, uri, select=None):
    pinned = [(f, c.stat(uri.request(f))) for f in FILES]
    return rv.read_chunks(c, uri, pinned, STAGING, select)


def memfds():
    """Open memfds named by the loader's staging buffers."""
    n = 0
    for fd in os.listdir("/proc/self/fd"):
        try:
            if "racer-staging" in os.readlink(f"/proc/self/fd/{fd}"):
                n += 1
        except OSError:
            # The descriptor may close between listing and readlink, including the
            # listdir descriptor itself, so skip it.
            continue
    return n


def mappings():
    """Mapped regions of the loader's staging buffers."""
    with open("/proc/self/maps") as f:
        return sum("racer-staging" in line for line in f)


def test_layout_covers_the_cases(server, uri, plan_pages):
    # The other tests rely on FILES producing each of these.
    put_checkpoint(server, uri)
    with racer.Client(socket_path=server.path) as c:
        chunks = plan(c, uri)
    size = {t: rv.DTYPES[d][0] for specs in FILES.values() for t, d, _ in specs}
    assert any(c.dedicated and c.end - c.start > CLIENT_STAGING for c in chunks)
    assert any((t.start - c.start) % size[t.name] for c in chunks for t in c.tensors)
    split = [t.name for c in chunks for t, _, _ in c.parts]
    assert split and any(split.count(n) > 2 for n in split)
    assert any(t.end == t.start for c in chunks for t in c.tensors)


@pytest.mark.parametrize("clone", [True, False])
@pytest.mark.parametrize("mode", MODES)
def test_iter_weights(server, uri, plan_pages, caplog, mode, clone):
    want = put_checkpoint(server, uri)
    deliver(server, mode)
    stats = {"reads": dict(ZERO), "bytes": dict(ZERO)}
    got = {}
    with racer.Client(socket_path=server.path) as c:
        chunks = plan(c, uri)
        weights = rv.iter_weights(c, uri, chunks, STAGING, 2, clone, stats)
        for name, t in weights:
            # Without clone a tensor may view a staging buffer that a later chunk reuses.
            got[name] = t if clone else t.clone()
    check(got, want)
    data = [c for c in chunks if c.end > c.start]
    assert stats["reads"] == {**ZERO, mode: len(data)}
    assert stats["bytes"] == {**ZERO, mode: nbytes(want.values())}


class TorchModel(Model):
    """Copies each weight as it arrives, as vLLM models do."""

    def load_weights(self, weights):
        for name, t in weights:
            self.got[name] = t.clone()
        return set(self.got)


class DSparkDeepseekV4Torch(TorchModel):
    """Named as vLLM's DeepSeek-V4 DSpark drafter, which loads only mtp.* tensors."""


class StateDict:
    def __init__(self, params):
        self.params = params

    def state_dict(self):
        return self.params


@pytest.fixture
def summaries(monkeypatch):
    """The stats of every load summary."""
    out = []
    real = rv.summary

    def summary(stats, seconds, uri):
        out.append(copy.deepcopy(stats))
        return real(stats, seconds, uri)

    monkeypatch.setattr(rv, "summary", summary)
    return out


@pytest.mark.parametrize("sharded,clone", [(False, True), (False, False), (True, True)])
@pytest.mark.parametrize("mode", MODES)
def test_load_weights(server, uri, monkeypatch, plan_pages, summaries, mode, sharded, clone):
    want = put_checkpoint(server, uri, sharded)
    deliver(server, mode)
    inst = make_loader(
        monkeypatch,
        server,
        uri=str(uri),
        staging_bytes=STAGING,
        clone=clone,
        sharded_state=sharded,
    )
    mc = types.SimpleNamespace(model="/unused", quantization=None)
    if sharded:
        params = {n: torch.zeros_like(t) for n, t in want.items()}
        inst.load_weights(StateDict(params), mc)
        got = params
    else:
        model = TorchModel(tuple(want))
        inst.load_weights(model, mc)
        got = model.got
    check(got, want)
    (stats,) = summaries
    assert stats["files"] == 2
    assert stats["bytes"] == {**ZERO, mode: nbytes(want.values())}
    assert stats["reads"][mode] > 0 and sum(stats["reads"].values()) == stats["reads"][mode]


@pytest.mark.parametrize(
    "extra,select",
    [
        ({"tensor_include": ["^mtp\\."]}, lambda n: n.startswith("mtp.")),
        ({"tensor_exclude": ["bf16$", "^mtp\\.0\\.big$"]}, lambda n: not n.endswith("bf16") and n != "mtp.0.big"),
        (
            {"tensor_include": ["big", "i8"], "tensor_exclude": ["^embed"]},
            lambda n: n.endswith(("big", "i8")) and n != "embed.i8",
        ),
    ],
)
@pytest.mark.parametrize("mode", MODES)
def test_tensor_selection(server, uri, monkeypatch, plan_pages, summaries, mode, extra, select):
    want = put_checkpoint(server, uri)
    deliver(server, mode)
    names = tuple(n for n in want if select(n))
    model = TorchModel(names)
    opts = {"staging_bytes": STAGING, **extra}
    make_loader(monkeypatch, server, uri=str(uri), **opts).load_weights(model, model_config("/unused", Model, ()))
    check(model.got, {n: want[n] for n in names})
    (stats,) = summaries
    skipped = [t for n, t in want.items() if n not in names]
    assert (stats["skipped_tensors"], stats["skipped_bytes"]) == (len(skipped), nbytes(skipped))
    files = {f for f, specs in FILES.items() if any(select(t) for t, _, _ in specs)}
    assert (stats["files"], stats["skipped_files"]) == (len(files), len(FILES) - len(files))
    assert sum(stats["bytes"].values()) == stats["bytes"][mode] == nbytes(want[n] for n in names)


@pytest.mark.parametrize("mode", MODES)
def test_dspark_draft_reads_only_mtp_tensors(server, uri, monkeypatch, plan_pages, summaries, mode):
    want = put_checkpoint(server, uri)
    deliver(server, mode)
    target_loader = make_loader(monkeypatch, server, uri=str(uri), staging_bytes=STAGING)
    draft_loader = type(target_loader)(target_loader.load_config)
    mtp = tuple(n for n in want if n.startswith("mtp."))
    target = model_config("/models/m", TorchModel, tuple(want))
    draft = model_config("/models/m", DSparkDeepseekV4Torch, mtp)
    vc = spec_config(target, draft, draft_load_config=None)
    check(target_loader.load_model(vllm_config=vc, model_config=target).got, want)
    check(draft_loader.load_model(vllm_config=vc, model_config=draft).got, {n: want[n] for n in mtp})
    stats = summaries[-1]
    assert stats["files"] == 1 and stats["skipped_files"] == 1
    assert sum(stats["bytes"].values()) == nbytes(want[n] for n in mtp)


@pytest.mark.parametrize("clone", [True, False])
def test_staging_lifetime(server, uri, plan_pages, clone):
    put_checkpoint(server, uri)
    base_fds, base_maps = memfds(), mappings()
    with racer.Client(socket_path=server.path) as c:
        chunks = plan(c, uri)
        got = {n: t for n, t in rv.iter_weights(c, uri, chunks, STAGING, 2, clone)}
        gc.collect()
        dedicated = sum(c.dedicated for c in chunks)
        assert dedicated
        if clone:
            # Cloned tensors copy out of the shared staging buffers, so live
            # dedicated tensors keep their mappings but no descriptors.
            assert memfds() - base_fds == 0
            assert mappings() - base_maps == dedicated
        else:
            # Views keep the reusable staging buffers mapped, but after the
            # generator is exhausted their descriptors are gone: the views
            # keep only the mappings.
            assert memfds() - base_fds == 0
            assert mappings() - base_maps == dedicated + 2
    del got
    gc.collect()
    assert memfds() == base_fds
    assert mappings() == base_maps


@pytest.mark.parametrize("clone", [True, False])
def test_dedicated_staging_closes_descriptor_before_yield(server, uri, plan_pages, clone):
    want = put_checkpoint(server, uri)
    base_fds, base_maps = memfds(), mappings()
    with racer.Client(socket_path=server.path) as c:
        chunks = plan(c, uri)
        dedicated = {t.name for chunk in chunks if chunk.dedicated for t in chunk.tensors}
        assert dedicated
        # One chunk at a time, so the only memfd that may be open while the
        # generator is suspended is the single reusable staging buffer.
        reusable = 1
        weights = rv.iter_weights(c, uri, chunks, STAGING, reusable, clone)
        seen = set()
        for name, t in weights:
            assert memfds() - base_fds == reusable, name
            if name in dedicated:
                # The generator is suspended at its yield and still references
                # the dedicated HostBuffer, so the read has completed and its
                # descriptor must already be closed. Only the mapping remains,
                # which keeps the tensor's bytes readable.
                buf = weights.gi_frame.f_locals["buf"]
                assert buf.size > STAGING, name
                with pytest.raises(racer.RacerError, match="closed"):
                    buf.fileno()
                assert mappings() - base_maps == reusable + 1, name
                assert raw(t) == raw(want[name]), name
            seen.add(name)
    assert seen == set(want)
    del buf, t
    gc.collect()
    assert memfds() == base_fds
    assert mappings() == base_maps
