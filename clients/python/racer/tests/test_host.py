# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import ctypes
import gc
import os

import pytest

from conftest import import_torch
from racer import HostBuffer, RacerError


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
    with pytest.raises(RacerError, match="closed"):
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
    with pytest.raises(RacerError, match="closed"):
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
    # torch.frombuffer holds an export of the view, as this ctypes array does.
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
    # The mapping (and the fd mmap keeps for it) lives as long as the export.
    assert export.raw[:3] == b"abc" and mapped("racer-test-export")
    del export
    gc.collect()
    assert memfds("racer-test-export") == []
    assert not mapped("racer-test-export")
