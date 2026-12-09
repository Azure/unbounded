# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Reads into GPU memory against a live dataplane on a real GPU.

Runs only when RACER_GPU_E2E_SOCKET names a running dataplane's client
socket, RACER_GPU_E2E_KEY is the 64-hex-digit key of an object it can serve
(RACER_GPU_E2E_METADATA and RACER_GPU_E2E_AUTHORIZATION are passed through),
and libcuda can allocate GPU memory. `make racer-gpu-test` runs this. Set RACER_GPU_E2E=require to fail instead of
skipping.
"""
import os

import pytest

from racer import Client, GpuCopyUnsupported, Request, cuda

SOCKET = os.environ.get("RACER_GPU_E2E_SOCKET")
KEY = os.environ.get("RACER_GPU_E2E_KEY")
REQUIRED = os.environ.get("RACER_GPU_E2E") == "require"


def _missing() -> str | None:
    if not SOCKET or not KEY:
        return "set RACER_GPU_E2E_SOCKET and RACER_GPU_E2E_KEY to run"
    if not cuda.available():
        return "libcuda is unavailable"
    return None


@pytest.fixture
def live():
    why = _missing()
    if why:
        if REQUIRED:
            pytest.fail(f"RACER_GPU_E2E=require but {why}")
        pytest.skip(why)
    request = Request.from_hex(
        KEY,
        os.environ.get("RACER_GPU_E2E_METADATA"),
        os.environ.get("RACER_GPU_E2E_AUTHORIZATION"),
    )
    return Client(socket_path=SOCKET), request


@pytest.mark.gpu
def test_read_into_gpu_matches_stream_read(live):
    client, request = live
    expected = client.read(request)
    assert expected, "the object is empty"
    offset = 4096
    with cuda.GpuAllocation(offset + len(expected)) as g:
        result = client.read_into_gpu(request, g, offset)
        assert result.length == len(expected)
        out = bytearray(len(expected))
        g.copy_to_host(offset, out)
        assert out == expected, "GPU bytes differ from the stream read"


@pytest.mark.gpu
def test_read_into_gpu_partial_range(live):
    client, request = live
    expected = client.read(request)
    start = len(expected) // 3
    length = max(1, len(expected) // 2)
    with cuda.GpuAllocation(length) as g:
        client.read_into_gpu(request, g, 0, offset=start, length=length)
        out = bytearray(length)
        g.copy_to_host(0, out)
        assert out == expected[start : start + length]


@pytest.mark.gpu
def test_gpu_copy_allocations(live):
    client, request = live
    payload = client.read(request)
    assert payload, "the object is empty"
    size = len(payload) + 4096
    fill = bytes([0xA5])
    with cuda.GpuAllocation(size) as source, cuda.GpuAllocation(size) as destination:
        source.copy_from_host(0, payload)
        baseline = len(os.listdir("/proc/self/fd"))
        for _ in range(3):
            destination.copy_from_host(0, fill * destination.size)
            try:
                client.gpu_copy_allocations(
                    source,
                    destination,
                    len(payload),
                    source_offset=0,
                    destination_offset=2048,
                )
            except GpuCopyUnsupported as exc:
                why = f"the dataplane does not implement gpu-copy: {exc}"
                if REQUIRED:
                    pytest.fail(f"RACER_GPU_E2E=require but {why}")
                pytest.skip(why)
            lo = 2048 - 16
            got = bytearray(len(payload) + 32)
            destination.copy_to_host(lo, got)
            assert bytes(got) == fill * 16 + payload + fill * 16
        # The convenience method closes its exported descriptors on every call.
        assert len(os.listdir("/proc/self/fd")) <= baseline
