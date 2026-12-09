# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import ctypes
import gc
import os
import subprocess
import sys

import pytest

import racer
from conftest import import_torch
from racer import Client, HostBuffer, RacerError, Request


# Runs in a fresh interpreter. The handler is registered before the buffer
# exists, so its unmap finalizer would run first and free a mapping the
# handler still reads.
ATEXIT_SCRIPT = """
import atexit
import sys

import racer

retained = None


def read():
    sys.stdout.buffer.write(bytes(retained[:3]) + b"\\n")


atexit.register(read)
buf = racer.HostBuffer(4096, "racer-test-atexit")
retained = buf.view
retained[:3] = b"abc"
buf.close()
"""


def memfds(name):
    """This process's open fds for memfds called name."""
    out = []
    for fd in os.listdir("/proc/self/fd"):
        try:
            if os.readlink(f"/proc/self/fd/{fd}").startswith(f"/memfd:{name} "):
                out.append(int(fd))
        except OSError:
            # The fd closed between listdir and readlink.
            pass
    return out


def mapped(name):
    with open("/proc/self/maps") as f:
        return f"/memfd:{name} " in f.read()


def test_unclosed_buffer_is_released_when_collected():
    b = HostBuffer(4096, "racer-test-gc")
    assert memfds("racer-test-gc")
    del b
    gc.collect()
    assert memfds("racer-test-gc") == []
    assert not mapped("racer-test-gc")


def test_retained_view_outlives_collection():
    # torch.frombuffer keeps a reference to the view without a buffer export.
    b = HostBuffer(4096, "racer-test-keep")
    fd = b.fileno()
    view = b.view
    view[:3] = b"abc"
    del b
    gc.collect()
    assert fd not in memfds("racer-test-keep")
    assert bytes(view[:3]) == b"abc" and mapped("racer-test-keep")
    del view
    gc.collect()
    assert not mapped("racer-test-keep")


def test_torch_tensor_outlives_collection():
    torch = import_torch()
    b = HostBuffer(4096, "racer-test-torch")
    fd = b.fileno()
    t = torch.frombuffer(b.view, dtype=torch.uint8)
    t[:3] = torch.tensor([1, 2, 3], dtype=torch.uint8)
    del b
    gc.collect()
    assert fd not in memfds("racer-test-torch")
    assert t[:3].tolist() == [1, 2, 3] and mapped("racer-test-torch")
    del t
    gc.collect()
    assert not mapped("racer-test-torch")


def test_close_twice():
    b = HostBuffer(4096, "racer-test-close")
    b.close()
    b.close()
    assert memfds("racer-test-close") == []
    assert not mapped("racer-test-close")
    with pytest.raises(RacerError, match="buffer closed"):
        b.fileno()
    with HostBuffer(4096, "racer-test-close") as b:
        pass
    b.close()
    assert memfds("racer-test-close") == []
    assert not mapped("racer-test-close")


def test_close_descriptor_keeps_the_mapping():
    b = HostBuffer(4096, "racer-test-descriptor")
    fd = b.fileno()
    b.view[:3] = b"abc"
    b.close_descriptor()
    assert fd not in memfds("racer-test-descriptor")
    assert memfds("racer-test-descriptor") == []
    assert mapped("racer-test-descriptor")
    assert bytes(b.view[:3]) == b"abc"
    b.view[3:6] = b"def"
    assert bytes(b.view[3:6]) == b"def"
    with pytest.raises(RacerError, match="descriptor closed"):
        b.fileno()
    # Closing the descriptor again leaves the mapping alone.
    b.close_descriptor()
    assert memfds("racer-test-descriptor") == []
    assert mapped("racer-test-descriptor")
    b.close()
    assert not mapped("racer-test-descriptor")
    b.close()


def test_close_descriptor_then_collection_keeps_the_mapping():
    b = HostBuffer(4096, "racer-test-descriptor-gc")
    view = b.view
    view[:3] = b"abc"
    b.close_descriptor()
    assert memfds("racer-test-descriptor-gc") == []
    del b
    gc.collect()
    assert bytes(view[:3]) == b"abc" and mapped("racer-test-descriptor-gc")
    del view
    gc.collect()
    assert not mapped("racer-test-descriptor-gc")


def test_close_keeps_the_mapping_for_a_retained_view():
    b = HostBuffer(4096, "racer-test-close-view")
    view = b.view
    view[:3] = b"abc"
    b.close()
    assert memfds("racer-test-close-view") == []
    assert bytes(view[:3]) == b"abc" and mapped("racer-test-close-view")
    del view
    gc.collect()
    assert not mapped("racer-test-close-view")


def test_atexit_handler_can_read_a_retained_view():
    src = os.path.dirname(os.path.dirname(os.path.abspath(racer.__file__)))
    env = dict(os.environ)
    env["PYTHONPATH"] = src + (os.pathsep + env["PYTHONPATH"] if env.get("PYTHONPATH") else "")
    result = subprocess.run(
        [sys.executable, "-c", ATEXIT_SCRIPT],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout == "abc\n"


def test_read_into_closed_buffer_raises_buffer_closed():
    b = HostBuffer(4096, "racer-test-closed-read")
    b.close()
    with pytest.raises(RacerError, match="buffer closed"):
        Client(socket_path="/nonexistent").read_into_host(Request(b"\1" * 32), b)


def test_fileno_after_close_descriptor_says_descriptor_closed():
    b = HostBuffer(4096, "racer-test-descriptor-message")
    b.close_descriptor()
    with pytest.raises(RacerError, match="descriptor closed"):
        b.fileno()
    # A later close keeps the descriptor message, because the descriptor is
    # what went away first.
    b.close()
    with pytest.raises(RacerError, match="descriptor closed"):
        b.fileno()


def test_close_registers_unmap_when_descriptor_close_fails():
    b = HostBuffer(4096, "racer-test-close-fail")
    view = b.view
    view[:3] = b"abc"
    # Close the descriptor behind the buffer's back, so its close() raises.
    os.close(b.fileno())
    with pytest.raises(OSError):
        b.close()
    assert bytes(view[:3]) == b"abc" and mapped("racer-test-close-fail")
    del view
    gc.collect()
    assert not mapped("racer-test-close-fail")


@pytest.mark.parametrize("release", ["close", "collect"])
def test_closed_descriptor_is_not_closed_twice(release):
    b = HostBuffer(4096, "racer-test-reuse")
    fd = b.fileno()
    b.close_descriptor()
    other = os.memfd_create("racer-test-reuse-other", os.MFD_CLOEXEC)
    try:
        # Put a descriptor back at the old number, so a second close hits it.
        os.dup2(other, fd)
        if release == "close":
            b.close()
        del b
        gc.collect()
        assert os.fstat(fd)
    finally:
        for x in {fd, other}:
            try:
                os.close(x)
            except OSError:
                # The descriptor may already be closed, or its number reused.
                # Cleanup is best-effort, so ignore the error and continue.
                pass


@pytest.mark.parametrize("collect", [False, True])
def test_exported_view_does_not_keep_the_fd(collect):
    # torch.frombuffer keeps a reference to the view, as this ctypes export does.
    b = HostBuffer(4096, "racer-test-export")
    fd = b.fileno()
    b.view[:3] = b"abc"
    export = (ctypes.c_char * 4096).from_buffer(b.view)
    if collect:
        del b
        gc.collect()
    else:
        b.close()
        del b
    assert fd not in memfds("racer-test-export")
    # The mapping lives as long as the export.
    assert export.raw[:3] == b"abc" and mapped("racer-test-export")
    del export
    gc.collect()
    assert memfds("racer-test-export") == []
    assert not mapped("racer-test-export")
