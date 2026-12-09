# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import importlib.util
import json
import math
import os
import struct
import sys
import threading
import types

import pytest

HERE = os.path.dirname(__file__)
sys.path.insert(0, os.path.join(HERE, "..", "..", "racer", "tests"))

# Reuse the racer client's fake server fixtures without a module name clash.
_spec = importlib.util.spec_from_file_location(
    "racer_test_fixtures", os.path.join(HERE, "..", "..", "racer", "tests", "conftest.py")
)
_fixtures = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_fixtures)
server = _fixtures.server
small_pages = _fixtures.small_pages
gpu = _fixtures.gpu
real_torch = _fixtures.real_torch
cuda_torch = _fixtures.cuda_torch


def make_safetensors(tensors, metadata=None, pad=0):
    """tensors: list of (name, dtype, shape, bytes). Returns file bytes."""
    header = {}
    data = b""
    for name, dtype, shape, raw in tensors:
        header[name] = {"dtype": dtype, "shape": list(shape), "data_offsets": [len(data), len(data) + len(raw)]}
        data += raw
    if metadata:
        header["__metadata__"] = metadata
    h = json.dumps(header).encode() + b" " * pad
    return struct.pack("<Q", len(h)) + h + data


class FakeTensor:
    """Just enough of a torch tensor: bytes in a shared bytearray, a dtype, a shape and a device."""

    def __init__(self, buf, off=0, n=None, dtype="uint8", shape=None, device="cuda:0"):
        self.buf = buf
        self.off = off
        self.n = len(buf) - off if n is None else n
        self.dtype = dtype
        self.shape = (self.n,) if shape is None else tuple(shape)
        self.where = device
        cpu = device in (None, "cpu")
        self.device = types.SimpleNamespace(type="cpu" if cpu else "cuda", index=None if cpu else 0)

    def bytes(self):
        return bytes(self.buf[self.off : self.off + self.n])

    def __getitem__(self, s):
        return FakeTensor(self.buf, self.off + s.start, s.stop - s.start, device=self.where)

    def clone(self):
        return FakeTensor(bytearray(self.bytes()), 0, self.n, self.dtype, self.shape, self.where)

    def view(self, arg):
        if isinstance(arg, str):
            return FakeTensor(self.buf, self.off, self.n, arg, self.shape, self.where)
        return FakeTensor(self.buf, self.off, self.n, self.dtype, arg, self.where)

    def copy_(self, src):
        if tuple(src.shape) != self.shape:
            raise RuntimeError("shape mismatch")
        self.buf[self.off : self.off + self.n] = src.bytes()

    @property
    def data(self):
        return self

    def narrow(self, dim, start, size):  # 1-D uint8 only
        return FakeTensor(self.buf, self.off + start, size, self.dtype, device=self.where)

    def dim(self):
        return len(self.shape)

    def is_contiguous(self):
        return True

    def numel(self):
        return self.n


class FakeProcessGroup:
    def __init__(self, backend):
        self.backend = backend


class FakeDistributed:
    """Just enough torch.distributed for local ranks that are threads in one process.

    Each thread sets its rank before it calls the plugin. all_gather_object
    blocks until every rank has contributed, like a real collective.
    """

    def __init__(self):
        self.world_size = 1
        self.initialized = False
        self.groups = 0
        self.gathers = 0
        self.destroys = 0
        self.orders = {}
        self._local = threading.local()
        self._cond = threading.Condition()
        self._generation = 0
        self._pending = {}
        self._results = {}
        self._fail = False

    # Test controls --------------------------------------------------------

    def initialize(self, world_size):
        with self._cond:
            self.world_size = world_size
            self.initialized = True
            self.groups = 0
            self.gathers = 0
            self.destroys = 0
            self.orders = {}
            self._generation = 0
            self._pending.clear()
            self._results.clear()
            self._fail = False
            self._cond.notify_all()

    def shutdown(self):
        with self._cond:
            self.initialized = False
            self.world_size = 1
            self._cond.notify_all()

    def set_rank(self, rank):
        self._local.rank = rank

    # torch.distributed surface --------------------------------------------

    def is_available(self):
        return True

    def is_initialized(self):
        return self.initialized

    def get_world_size(self, group=None):
        return self.world_size

    def get_rank(self, group=None):
        return getattr(self._local, "rank", 0)

    def new_group(self, backend=None, **kwargs):
        rank = self.get_rank()
        with self._cond:
            self.groups += 1
            self.orders.setdefault(rank, []).append("group")
        return FakeProcessGroup(backend)

    def destroy_process_group(self, group=None):
        rank = self.get_rank()
        with self._cond:
            self.destroys += 1
            self.orders.setdefault(rank, []).append("destroy")
        return None

    def all_gather_object(self, out, obj, group=None):
        rank = self.get_rank()
        with self._cond:
            self.gathers += 1
            self.orders.setdefault(rank, []).append("gather")
            generation = self._generation
            bucket = self._pending.setdefault(generation, {})
            bucket[rank] = obj
            if len(bucket) == self.world_size:
                self._results[generation] = [bucket.get(r) for r in range(self.world_size)]
                self._generation += 1
                self._cond.notify_all()
            else:
                finished = self._cond.wait_for(lambda: self._generation > generation, timeout=10)
                if not finished:
                    raise RuntimeError("fake torch.distributed all_gather_object timed out")
            result = self._results[generation]
        out[:] = result


class FakeTorch(types.ModuleType):
    """A torch module with fake tensors and CUDA events that record their use."""

    def __init__(self):
        super().__init__("torch")
        self.distributed = FakeDistributed()
        for name in ("bool", "uint8", "int8", "int16", "uint16", "int32", "uint32", "int64", "uint64"):
            setattr(self, name, name)
        for name in ("float16", "bfloat16", "float32", "float64", "float8_e4m3fn", "float8_e5m2", "float8_e8m0fnu"):
            setattr(self, name, name)
        self.events = []
        events = self.events

        class Event:
            def __init__(self):
                self.recorded = self.synced = False
                events.append(self)

            def record(self, stream=None):
                self.recorded = True

            def synchronize(self):
                self.synced = True

        class Device:
            def __init__(self, dev):
                pass

            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

        self.syncs = []

        def synchronize(dev=None):
            self.syncs.append(dev)

        self.cuda = types.SimpleNamespace(
            current_device=lambda: 0,
            device=Device,
            Event=Event,
            current_stream=lambda dev=None: None,
            synchronize=synchronize,
        )

    def empty(self, size, dtype="uint8", device=None):
        if isinstance(size, int):
            return FakeTensor(bytearray(size), 0, size, dtype, device=device)
        return FakeTensor(bytearray(), 0, 0, dtype, size if math.prod(size) == 0 else (0,), device)

    def frombuffer(self, mv, dtype="uint8"):
        return FakeTensor(bytearray(mv), device="cpu")


@pytest.fixture
def torch(monkeypatch):
    t = FakeTorch()
    monkeypatch.setitem(sys.modules, "torch", t)
    return t
