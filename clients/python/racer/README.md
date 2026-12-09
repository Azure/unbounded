# racer-client

Python client for Racer, the node-local object cache in Unbounded. It talks
to the Racer dataplane over its Unix socket. It has no required dependencies.

```python
import racer

client = racer.Client(cache="models")  # /run/racer/models/client/socket
request = racer.object_request("my-bucket", "llama/config.json")
data = client.read(request)
meta = client.stat(request)
```

The socket path is, in order: `socket_path=...`, the `RACER_SOCKET`
environment variable, then `/run/racer/<cache>/client/socket`.

## Reading into host memory

```python
with racer.HostBuffer(meta.size) as buf:
    client.read_into_host(request, buf)
```

`HostBuffer` is a `memfd`. The client passes it to the dataplane with
`SCM_RIGHTS` (`host-read`), and the dataplane writes straight into it. Older
dataplanes do not know `host-read`; the client then uses the normal stream.

## Reading into GPU memory

```python
from racer import cuda, tensors

alloc = cuda.GpuAllocation(meta.size, device=0)
client.read_into_gpu(request, alloc)
t = tensors.as_tensor(alloc)  # uint8 CUDA tensor, no copy
```

Modes are tried in order: `host-read` into a pinned staging buffer plus a copy
to the GPU, then the stream plus a copy. HTTP 501 means the dataplane does not
support the mode: the client remembers that on this `Client`, logs one warning
(logger `racer.client`), and falls back. Other statuses are request or object
errors and are raised. The mode is tried again after `mode_retry_seconds`
(default 300; `None` never retries on that client). A new `Client` probes the
dataplane again.

`GpuAllocation` uses the CUDA driver API (`libcuda.so.1`, through ctypes).
Set `RACER_LIBCUDA` to load a different library. torch is needed only for
`racer.tensors`. A tensor from `as_tensor` keeps the allocation alive.

## Copying between GPU allocations

`Client.gpu_copy` asks the dataplane to copy between two exported GPU
allocations without staging through host memory:

```python
source = cuda.GpuAllocation(1 << 20)
destination = cuda.GpuAllocation(1 << 20)
client.gpu_copy_allocations(source, destination, 4096, source_offset=0, destination_offset=8192)
```

`gpu_copy_allocations` calls `export_fd()` on each object and closes the
exported descriptors when it returns, including on failure. To manage the
descriptors yourself, call `gpu_copy(source_fd, source_size, destination_fd,
destination_size, length, source_offset=0, destination_offset=0)`. Both
descriptors must be POSIX fds for client-exported CUDA VMM allocations. The
caller owns them, and `gpu_copy` never closes them. The windows must fit the
allocations, and bad arguments raise `ValueError` before the client connects.
When both windows are in the same allocation, they must not overlap: an
overlapping copy has an undefined result even though the dataplane reports
done.

The dataplane answers success, a rejection, or an unknown outcome:

- `GpuCopyUntouched` means the destination window was not modified, so falling
  back or retrying is safe. `GpuCopyUnsupported` (501, or an older dataplane
  without the route), `GpuCopyBusy` (503), and `GpuCopyRejected` (any other 4xx,
  such as 400, 405, or 431) are subclasses, so one clause catches every safe
  case. After `GpuCopyUnsupported`, fall back to `read_into_gpu`.
- `GpuCopyUnknown` means the copy may have run. The destination window contents
  are unknown: retire the destination buffer instead of reading or reusing it.
  This covers a 500 response, a dropped or timed-out connection after the
  request was sent, and inconsistent responses.

A connection failure before the request is sent, such as a missing socket or a
refused connection, raises the usual `OSError` and leaves the destination
untouched. A failure while sending the request raises `GpuCopyUntouched`,
because the dataplane acts only on a complete head.

## Prefetching

```python
spec = racer.PrefetchSpec(refs=[racer.PrefetchRef(request.hex, metadata=request.metadata)])
status = client.prefetch("epoch-17", spec)
status = client.prefetch_status("epoch-17", wait=30, refs="failed")
```

`prefetch` submits a ticket of object ranges for Racer to load in the
background. Pages are filled on their owners in the cache cluster and evicted
like any other page; nothing is pinned. Tickets are local to the node and kept
in memory, so after a dataplane restart resubmit the same id and only missing
pages are loaded. Resubmitting the same spec is idempotent.

`prefetch_status` reports progress, optionally waiting for the ticket to
settle (`wait`), probing resident bytes (`coverage=True`), and paging through
per-ref outcomes (`refs="failed"` or `"all"`, then `cursor=status.next_cursor`).
`cancel_prefetch` releases a ticket and `list_prefetches` lists this cache's
tickets. `PrefetchWindow` replaces a ticket's desired set as a reader moves
forward: `update(refs)` advances the sequence and `reset(refs)` the
generation. `split_prefetch` divides a spec that exceeds Racer's per-ticket
limits into tickets `<id>.0`, `<id>.1`, and so on. Rejections raise
`PrefetchError` with `status`, `code` (for example `stale_sequence`),
`message`, and `retry_after`.

## Object keys

`object_key(bucket, key, version_id)` gives the same 64-hex key as the
racer-object sidecar's Rust identity implementation.

## Tests

```
make racer-python-test
```
