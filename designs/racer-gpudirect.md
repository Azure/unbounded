> Historical note: this design describes the removed `gpu-read` route and its
> host-to-device staging. The route, its request headers, its metrics, and the
> client `gpu-read` mode are gone, and the dataplane answers that path with
> 400. What remains is the GPU helper: driver loading, device discovery,
> contexts, and CUDA VMM import of exported client allocations. The helper now
> serves the request-scoped GPU copy route described in
> [Racer GPU copies](racer-gpu-copies.md), with `RACER_ENABLE_GPU` and
> `RACER_NVIDIA` as settings. Clients read objects through `host-read` and copy
> the bytes into GPU memory themselves; local ranks may then share staging
> buffers through GPU copies.

# Racer GPU reads

Let a client on a node read a Racer object straight into its own GPU memory.
The dataplane verifies and decrypts every page on the CPU, then copies the
plaintext into the client's exported GPU allocation. The GPU never sees
ciphertext and there is no direct disk-to-GPU path.

This document describes the removed design. The code is authoritative.

## Protocol

`gpu-read` uses the same request and response framing as the other direct
reads:

| Mode | Request | Result |
|---|---|---|
| GPU | `POST /v1/objects/<key>/gpu-read` | The dataplane writes the plaintext into a client GPU allocation. |
| Host | `POST /v1/objects/<key>/host-read` | The dataplane writes the plaintext into a client memfd. The client copies it to the GPU. |

The request carries one exported POSIX file descriptor for the destination
allocation, the allocation size, and the destination window:

```
Racer-Destination-Offset: <bytes>
Racer-Destination-Length: <bytes>
Racer-Allocation-Size: <bytes>
Racer-Gpu-Uuid: GPU-<uuid>              optional, gpu-read only
```

`Racer-Gpu-Uuid` is the UUID of the GPU that holds the allocation, from
`cuDeviceGetUuid`, in the `GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` form
`nvidia-smi` prints. Device numbers can differ between the client's container
and the dataplane (a pod with one GPU sees it as device 0), but UUIDs do not,
so the dataplane uses the UUID to pick its own context for that GPU. Without it
(older clients), the dataplane tries each usable GPU in turn. A UUID the
dataplane does not know is a 501, so the client can fall back to a host read.

The response head says `Racer-Delivery: gpu`. A page frame is sent only after
the copy into the GPU is visible. A success ends with a kind-2 frame. When the
read ends for any reason, the dataplane waits for its GPU work, then releases
the imported allocation.

`gpu-read` returns 501 when GPU mode is off or the memory is on a GPU the
dataplane cannot use. It returns 503 when 256 requests are already open or an
executor queue is full.

## The read path

The read path treats `gpu-read` like any other read:

1. Find the page in memory, on local disk, on a peer, or at the origin.
2. Authenticate and decrypt it on the CPU. Origin fills encrypt once, then
   decrypt as usual; nothing is special about the GPU destination.
3. Publish or invalidate the ciphertext exactly as a plain `GET` would.
4. Hand the verified plaintext to the GPU helper, which copies it into the
   client allocation at the destination offset.

A direct sink asks for sealed pages with
`DirectSink::sealed_target`; the GPU sink does not ask for them, so
it only ever receives `DirectPage::Plaintext`. Host reads into a sealed memfd
use the sealed-page path to decrypt on a crypto helper straight into the
client's mapping; that path is unchanged.

This removes the old GPU decrypt kernels, the GCM/PTX build, GPUDirect
Storage (cuFile), GPUDirect RDMA landing, GPU staging, peer access and
GPU-to-GPU copies. The settings `RACER_GPU_STAGING_BYTES`,
`RACER_GPU_LANDING_BYTES`, `RACER_GPU_PCI_P2PDMA`, and `RACER_GPU_PEER` are
retired and ignored like other removed settings. The Python client and vLLM
plugin no longer send an exported allocation to `gpu-read`; they use the GPU
copy route for local sharing.

## CUDA backend

The `racer-gpu` crate uses `cudarc` with the `driver` and `dynamic-loading`
features. There is no C shim and no CUDA toolkit at build time:

- Building needs no CUDA headers or `nvcc`, on any architecture.
- At runtime `cudarc` loads `libcuda.so.1`. A missing library or driver is an
  ordinary [`Error::Unavailable`]; the dataplane then behaves as if it has no
  GPU, and `RACER_ENABLE_GPU=auto` never retries that process.
- The `cuda` Cargo feature only enables this backend. Without it, `gpu-read`
  is unavailable and the rest of the dataplane is identical.

The backend is intentionally small:

- **Discovery.** `cuDeviceGetCount`, `cuDeviceGet`, `cuDeviceGetUuid`,
  `cuDeviceGetPCIBusId`, `cuDeviceTotalMem`, and attributes for virtual
  address management, POSIX fd export, and compute mode. NUMA comes from
  sysfs (`/sys/bus/pci/devices/<pci>/numa_node`). NVML is not used.
- **Contexts.** Retain the primary context with
  `cuDevicePrimaryCtxRetain`, push it around each driver call, and release it
  on drop.
- **Import.** `cuMemImportFromShareableHandle` on a duplicate of the client's
  fd, verify the allocation's device by UUID (the exporter's device numbering
  can differ), reserve an address range, map it, and grant the context
  read-write access. A window limits which bytes copies may write.
- **Copies.** `cuMemcpyHtoDAsync` from pageable host memory or page-locked
  host memory into the import. Page-locked buffers are allocated with
  `cuMemHostAlloc` and reused per lane.
- **Streams and fences.** Non-blocking streams, events, `cuEventQuery` for
  polling, `cuStreamSynchronize` for teardown, and `cuLaunchHostFunc` to wake
  an executor when a fence completes. A stream retains every import and host
  source it used until a successful synchronize, so an import is never
  unmapped while queued work may write it.

If a free or synchronize fails, the resource is leaked on purpose and counted
in `racer_gpu_leaked_resources`, so memory a GPU may still write is never
freed.

## Threads

- The **coordinator** (`racer-gpu`) loads the driver, discovers GPUs, retains
  a context on each usable one, imports client allocations, and starts the
  executors.
- One **executor** per GPU (`racer-gpu-N`) copies verified plaintext into
  imports. It keeps up to four streams in flight, each with its own lane, and
  polls fences. It sleeps on crossbeam channels when idle and naps between
  polls (20 us doubling to 100 us) while work is in flight. A CUDA host
  callback wakes it at once.
- Each executor queue is bounded (128 page jobs by default). A full queue
  refuses the page with 503. A request has at most one page running at a time,
  so its pages land in order.
- Dropping a sink queues a release behind its pages. Once they are answered,
  the executor drops the import. A sink that ends without `finish` is handled
  the same way. When the helper is dropped, executors answer every queued
  page and release every import before exiting.

`RACER_ENABLE_GPU=auto` starts the helper on the first `gpu-read`, once per
process, on its own thread. Concurrent first requests share that start. A
failure or no usable GPU turns GPU mode off for the life of the process. The
request that started it may time out or be canceled without canceling the
shared start.

## Simulation and tests

The `simulation` feature provides fake GPUs backed by host memory. It
implements the same backend table as the native code. Client allocations are
memfds, copies run immediately, and tests can script one-shot failures and
inspect a call trace and live resource counts.

Tests cover:

- The wrapper: discovery, import validation and UUID checks, copies, windows,
  pinned memory, fences, host callbacks, faults, and leak accounting.
- `gpu-read` end to end over the client socket: destination offsets, UUID
  selection, memory and disk pages, multi-page reads, cancellation,
  disconnects, lazy start, and executor queues. The CPU decrypt count and the
  copy trace prove the CPU does the decryption.
- Real GPU hardware tests with `make racer-gpu-test`: the wrapper tests above
  on hardware, the dataplane helper, and a `gpu-read` from origin, memory, and
  disk through the client socket. These need an NVIDIA driver and are skipped
  unless `RACER_GPU_TESTS` is set.

## Removed behavior

The GPU feature set was narrowed to "CPU decrypts, GPU receives plaintext".
The following are gone and have no compatibility shims:

- GPU AES-GCM decryption kernels and their PTX/nvcc build.
- cuFile / GPUDirect Storage, including the container image's cuFile library,
  `cufile.json`, and log volume.
- GPU landing buffers and the RDMA dma-buf device pools.
- GPU staging slots and GPU ciphertext sharing across requests.
- GPU-to-GPU peer access, peer copies, and host bounce paths.
- NVML.
- `RACER_GPU_STAGING_BYTES`, `RACER_GPU_LANDING_BYTES`,
  `RACER_GPU_PCI_P2PDMA`, and `RACER_GPU_PEER`.
- The associated metrics, logs, docs, and CI steps.