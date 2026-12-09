# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Host memory backed by a memfd, the destination for host-read."""

from __future__ import annotations

import ctypes
import fcntl
import functools
import mmap
import os
import weakref

from .errors import RacerError


# fcntl constants from <linux/fcntl.h>; the fcntl module has them only on
# Python 3.8+ builds against recent headers.
_F_ADD_SEALS = getattr(fcntl, "F_ADD_SEALS", 1033)
_F_SEAL_SHRINK = getattr(fcntl, "F_SEAL_SHRINK", 0x0002)


# mmap(2) through libc, because the mmap module duplicates the descriptor and
# keeps the copy for the life of the mapping. A mapping made this way owns no
# descriptor, so it survives close_descriptor().
_MAP_FAILED = ctypes.c_void_p(-1).value


@functools.cache
def _libc() -> ctypes.CDLL:
    """Return libc, loading it on first use so importing the client does not dlopen."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_long,
    ]
    libc.munmap.restype = ctypes.c_int
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    return libc


def _seal_shrink(fd: int) -> None:
    """Seal ``fd`` against shrinking. Best effort: an unsealed memfd still works."""
    try:
        fcntl.fcntl(fd, _F_ADD_SEALS, _F_SEAL_SHRINK)
    except OSError:
        # Older kernels or filesystems may refuse the seal. The dataplane then
        # falls back to positional writes, so a failed seal is not an error.
        pass


class _Mapping:
    """A mapped region that unmaps once and owns no descriptor."""

    def __init__(self, addr: int, size: int) -> None:
        self.addr = addr
        self._size = size

    def close(self) -> None:
        if self.addr is None:
            return
        addr, self.addr = self.addr, None
        if _libc().munmap(addr, self._size) != 0:
            err = ctypes.get_errno()
            raise OSError(err, os.strerror(err))


def _map(fd: int, size: int) -> _Mapping:
    """Map ``fd`` read-write, shared, at offset 0. The mapping holds no descriptor of its own."""
    addr = _libc().mmap(None, size, mmap.PROT_READ | mmap.PROT_WRITE, mmap.MAP_SHARED, fd, 0)
    if addr == _MAP_FAILED or not addr:
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err))
    return _Mapping(addr, size)


class HostBuffer:
    """A memfd of a fixed size, mapped read-write into this process.

    The memfd is sealed against shrinking (``F_SEAL_SHRINK``), so the
    dataplane may map it and decrypt pages straight into it instead of using
    positional writes. Writes are not sealed. ``view`` is a writable memoryview over the mapping, so the
    buffer also works as a stream-mode destination. The mapping owns no
    descriptor, so ``close_descriptor`` can release the memfd while a consumer
    keeps using the mapping. A buffer dropped without ``close()`` closes its
    memfd when it is garbage collected. ``close()`` also closes the memfd, but
    the mapping stays valid and is unmapped only once the last reference to
    ``view``, a tensor over it, or an export of it goes.
    """

    def __init__(self, size: int, name: str = "racer-host") -> None:
        if size <= 0:
            raise RacerError("size must be positive")
        self.size = size
        self._descriptor_closed = False
        self._fd = os.memfd_create(name, os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
        try:
            os.ftruncate(self._fd, size)
            _seal_shrink(self._fd)
            self._mapping = _map(self._fd, size)
        except BaseException:
            os.close(self._fd)
            raise
        self._array = (ctypes.c_char * size).from_address(self._mapping.addr)
        self.view = memoryview(self._array).cast("B")
        self._finalizer = weakref.finalize(self, _collect, self._fd, self._mapping, self._array)

    def fileno(self) -> int:
        if self._fd >= 0:
            return self._fd
        if self._descriptor_closed:
            raise RacerError("descriptor closed")
        raise RacerError("buffer closed")

    def close_descriptor(self) -> None:
        """Close the memfd, keeping the mapping readable and writable.

        Host-read needs the descriptor only while the read runs. A shared
        mapping stays valid after its memfd closes, so a consumer that keeps
        the mapping does not also hold a descriptor. Safe to call more than
        once. ``fileno`` raises after this, and ``close`` and collection still
        unmap once references to the mapping go, without closing the descriptor
        a second time.
        """
        if self._fd < 0:
            return
        os.close(self._fd)
        self._fd = -1
        self._descriptor_closed = True
        # The finalizer captured the old descriptor number, so replace it with
        # one that only unmaps. Otherwise reuse of the number could close an
        # unrelated file.
        self._finalizer.detach()
        self._finalizer = weakref.finalize(self, _collect, -1, self._mapping, self._array)

    def close(self) -> None:
        """Release the memfd and the buffer's own reference to the mapping.

        The mapping stays readable and writable through references that are
        already out, and is unmapped once the last reference to the view, a
        tensor over it, or an export of it goes. Safe to call more than once.
        """
        if self._finalizer.detach() is None:
            return
        owner = self._array
        self.view = None
        self._array = None
        if owner is not None:
            # Unmap when the last reference to the buffer goes. A consumer may
            # still hold the view, a tensor over it, or an export of it.
            # Register the unmap before closing the descriptor, so a close
            # error cannot leak the mapping.
            finalizer = weakref.finalize(owner, self._mapping.close)
            # The OS unmaps at exit. An atexit unmap could run while a handler
            # or a daemon thread still reads a tensor over the mapping.
            finalizer.atexit = False
        if self._fd >= 0:
            os.close(self._fd)
            self._fd = -1

    def __enter__(self) -> "HostBuffer":
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()


def _collect(fd: int, mapping: _Mapping, owner: ctypes.Array) -> None:
    """Release a HostBuffer that was garbage collected without close().

    The memfd closes now. Unmapping waits until the last reference to the
    buffer goes: torch.frombuffer and ctypes exports keep it alive, so a
    tensor may still read the mapping or copy from it.
    """
    try:
        if fd >= 0:
            os.close(fd)
    finally:
        finalizer = weakref.finalize(owner, mapping.close)
        # The OS unmaps at exit; an atexit unmap could race a retained tensor.
        finalizer.atexit = False
