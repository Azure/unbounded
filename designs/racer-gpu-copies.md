# Racer GPU copies

Status: implemented. This design covers the request-scoped GPU copy route and
the vLLM chunk sharing that uses it. The removed `gpu-read` design and the GPU
helper it left behind are described in [Racer GPU reads](racer-gpudirect.md).

## Problem

A vLLM regular checkpoint stores the same weights for every tensor-parallel
rank. Each local rank asks Racer for the same bytes, so the node reads one
checkpoint once per local rank. The dataplane cache makes these repeat reads
cheap at the origin, but they still cost client socket bandwidth, dataplane
worker time, and a host-to-device copy per rank.

The dataplane already imports client CUDA VMM allocations for the removed
`gpu-read` route. Those imports can instead serve a smaller, composable
operation: copy bytes between two client allocations the client already owns.
The client keeps reading through the existing `host-read` path, and local ranks
share the staged result with a device-to-device copy.

## Goals and non-goals

Goals:

- Let a client on the node copy between two exported CUDA VMM allocations
  without staging through host memory.
- Support the same GPU and a source and destination GPU that can reach each
  other on one node.
- Report whether the destination is complete, untouched, or unknown, so a
  client can fall back safely and retire a buffer when it cannot know.
- Let local tensor-parallel ranks read each chunk from Racer once and share it.
- Keep the dataplane free of object semantics: a copy has no cache key, no
  ETag, no page, and no decryption.

Non-goals:

- No cross-node GPU copies. The route is for allocations on GPUs the local
  dataplane can import.
- No catalog, pinning, or lifetime management of model weights. A copy is
  request-scoped and ends when its fence completes.
- No GPU decryption. Cached pages stay ciphertext on disk and are decrypted on
  the CPU before any `host-read` or stream delivery.
- No general remote memory service. A client can only name descriptors it
  holds; the dataplane does not look up another client's allocation.

## Protocol

`POST /v1/gpu-copies` on the per-cache client Unix socket. The request has an
empty body, `Host: racer`, `Content-Length: 0`, and these fields once each as
canonical decimals:

```
Racer-Source-Allocation-Size
Racer-Source-Offset
Racer-Destination-Allocation-Size
Racer-Destination-Offset
Racer-Copy-Length
```

Each allocation size is the size the client passed to `cuMemCreate`. The copy
length is at least 1, and `offset + length` must fit each allocation. Values
are wire integers, at most `i64::MAX`.

Both descriptors may refer to the same allocation. Overlapping source and
destination windows within one allocation give undefined bytes even though the
response reports `done`; callers must not overlap them. Two descriptors for one
allocation cannot always be detected, so the route does not reject overlap.

The request carries exactly two `SCM_RIGHTS` descriptors on the head, source
then destination. Each is a CUDA VMM allocation exported as a POSIX fd with
`cuMemExportToShareableHandle`. A missing, extra, or truncated descriptor is
`400`. Any declared body framing, `Expect`, or `Upgrade` is `400`; a method
other than `POST` is `405` with `Allow: POST`; a target under the path or with
a query string is `400`. `Authorization` and `Racer-Metadata` are validated as
on object reads and then ignored.

Every response has an empty body, `Content-Length: 0`, `Connection: close`,
and `Racer-Gpu-Copy`:

| Status | State | Meaning |
|--------|-------|---------|
| 200 | `done` | The destination fence completed after the copy |
| 400, 405, 431 | `untouched` | No device work was submitted |
| 501 | `untouched` | Helper off or unavailable, allocation on an unmanaged GPU, or peer access was refused or the read grant failed |
| 503 | `untouched` | Open-copy cap or executor queue full, or the request ended before the copy ran |
| 500 | `unknown` | The copy was submitted and failed |

A request that fails before the route is selected has no state header. A
dataplane without the route answers `400` without the header, as for an
unparseable object path. Clients treat a missing header as an unsupported
route and an untouched destination.

## Ownership and lifetime

A copy is request-scoped. The client owns both descriptors and transfers them
for the request; the dataplane closes them on every path. The dataplane
imports each allocation on the GPU that owns it, maps it, and lets the copy use
only the declared window.

The request is destination-initiated: the copy runs on the destination GPU's
executor and stream. Its imports stay mapped until the stream and then the
fence release them, so a client that disconnects after submission does not
unmap memory the GPU may still read or write. A release that arrives before
the copy starts cancels it and submits no device work. A release that arrives
after submission waits for the fence and then releases both imports.

The outcome describes the destination, not just the request:

- `done` means the copy and its destination fence completed.
- `untouched` means no device work was submitted, so the destination bytes are
  unchanged and the client may retry or use another path.
- `unknown` means the copy was submitted and its result could not be proved.
  The destination window holds unknown bytes, so the client must retire the
  buffer rather than read, reuse, or copy into it again.

A lost answer, an internal failure after submission, or a timeout while
waiting for the fence after the request expired is `unknown`, never
`untouched`. A copy that expires before it starts is `untouched`.

The helper leaks any stream, fence, or import whose free or synchronize fails,
and counts the leak. Memory a GPU may still use is never unmapped.

## Cross-GPU access

Each import is mapped on its own GPU's context. CUDA VMM mappings live in one
process address space, so after the source GPU grants access, a copy queued on
the destination GPU can read the source mapping directly.

For a cross-GPU copy the coordinator:

1. Imports the source on the source GPU and the destination on the destination
   GPU.
2. Asks `cuDeviceCanAccessPeer` whether the destination GPU can access the
   source GPU.
3. If it can, calls `cuMemSetAccess` on the source mapping with the source
   device read-write and the destination device read-only.
4. Queues `cuMemcpyDtoDAsync` from the source window to the destination window
   on the destination GPU's executor stream.

If the query says no, or the grant fails, the copy is `501 untouched` before
any device work. The same-GPU case skips the query and grant.

The read-only grant uses `CU_MEM_ACCESS_FLAGS_PROT_READ`, which needs a CUDA
12.0 or later driver. On an older driver the grant fails and the copy is `501
untouched` before any device work. The helper is built against CUDA 12.0.

The grant is per mapping. The source's owner keeps read-write access, the
destination gets read access, and the extra access ends with the import.

`cuMemcpyPeerAsync` is not used. It can choose a path through host memory when
the driver does not have a direct peer route, which would hide a host bounce
behind a call that looks like a device copy. The design wants to know before
submission whether a direct copy is possible and to refuse the request when it
is not. After the mapping grant, both imports are already addressable by the
destination stream, so `cuMemcpyDtoDAsync` is the direct path.

Context-wide peer access (`cuCtxEnablePeerAccess`) is not used either. It
enables access for every allocation in a context, not for the one mapping a
request named, and it changes state outside the request's lifetime. The
per-mapping `cuMemSetAccess` grant is narrower and is released with the import.

## Descriptor ownership

The import path used to `dup` the received descriptor and never close the
duplicate, leaking one descriptor per import. The driver does not take
ownership of a POSIX descriptor: `cuMemImportFromShareableHandle` returns an
allocation handle, and the caller closes its descriptor as NVIDIA's
memMapIPCDrv sample does after importing. The import now passes the received
descriptor to the driver and closes it immediately, whether the import
succeeds or fails. The client listener owns the descriptors from the head and
drops them on every response path.

## Security model

The client socket mount is the trust boundary. Any workload that mounts the
cache's client directory can open the socket and ask for a copy, under the same
admission as other client requests.

Possession of an exported descriptor is the authorization. The dataplane does
not know which process owns the allocation; the kernel descriptor rights do.
A client can only ask the dataplane to read or write memory it could already
access through a descriptor it holds. A producer that sends its descriptor to
a local rank grants that rank the same access the descriptor carries.

The dataplane confines device work to the declared windows: it reads only the
source window and writes only the destination window. It maps the whole
allocation because CUDA imports are allocation-sized, but every copy checks
both ranges before submission. A client cannot use the route to write outside
its destination window.

For a cross-GPU copy the dataplane adds the destination GPU as a reader of the
source mapping. It does not enable context-wide peer access, does not map the
allocation into another process, and does not copy the bytes to host memory.
The source's owner stays read-write.

## Failure modes and fallbacks

- Invalid request, descriptor, or window: `400 untouched`.
- Wrong method, oversized head: `405` or `431`, both `untouched`.
- Helper off, helper unavailable, allocation on a GPU the helper skipped, or
  no peer access: `501 untouched`. Removing peer access is a capability limit,
  not a partial copy.
- Open-copy limit, executor queue full, or expiry and cancellation before the
  copy starts: `503 untouched`.
- Failure after submission, including a failed copy call, a failed fence, or a
  lost answer: `500 unknown`.
- Disconnect after submission: the copy finishes and releases its imports; the
  client sees no answer and must treat the outcome as unknown.
- Cancellation before submission: nothing runs, descriptors close, and the
  client can stop without retiring anything.

The vLLM loader maps these to per-chunk fallbacks so one unsupported or busy
copy does not fail a model load.

## vLLM chunk sharing

Sharing is per model load and applies only to regular checkpoints. It needs
`tensor_device` `cuda`, `use_vmm` true so staging memory can be exported,
`torch.distributed` initialized with a world size above 1, and a dataplane with
the GPU copy route and a usable helper. All ranks must make the same
eligibility decision from their loader settings.

Rendezvous uses one CPU process group, preferring vLLM's world CPU group and
otherwise creating a Gloo group, and three `all_gather_object` calls in the
same order on every rank. The first record carries the host name, boot ID,
rank, and a digest of the rank's planned chunk sequence. Ranks with the same
host name and boot ID form a node group. Within it, the lowest global rank is
the producer, and ranks whose digest matches the producer's are consumers. A
different plan reads independently. The second call publishes the producer's
socket path. The third reports whether each consumer connected, so the
producer waits only for consumers that did. When none connect, the producer
finishes the session and reads independently, so it does not synchronize the
GPU before each chunk. Rank-local failures between the calls are caught and
reported as a not-sharing value, so every rank reaches every collective.

The producer creates a `0700` temporary directory with a job-private Unix
socket, publishes its path in the second collective, and accepts consumer
connections. It reads each chunk through Racer into exportable staging memory,
exports the allocation, and sends the descriptor and chunk identity to each
consumer with `SCM_RIGHTS`. A consumer copies the chunk into its own exported
staging allocation with `gpu_copy`, acknowledges `done`, and hands the buffer
to vLLM. The producer recycles its staging buffer only after every consumer
acknowledges. When a chunk's tensors alias the producer's staging buffer (a
dedicated chunk, or `clone` off), the producer waits for those acknowledgments
before yielding the tensors, so a weight loader cannot write into bytes a
consumer is still copying. At the end, consumers close, and the producer
closes the socket and frees its buffers without waiting: the dataplane's
imports and exported descriptors keep physical memory alive for any copy still
running, and a retired buffer is never reused.

Fallbacks are per chunk unless noted:

- Unsupported route or unexportable staging memory: the consumer acknowledges
  the offer untouched, stops sharing, and reads the rest independently.
- Busy, rejected, another untouched outcome, or a transport failure before the
  copy runs: the consumer acknowledges the offer untouched, reads that chunk,
  and keeps sharing.
- Unknown: the consumer acknowledges `unknown`, retires the destination
  buffer, reads into a fresh buffer, and keeps sharing.
- Offer timeout, ended connection, or protocol error: the consumer
  acknowledges any outstanding offer untouched with `stop`, reads
  independently, and stops sharing. A consumer that cannot connect does the
  same without a session, counted as a `connect` fallback.
- A producer that does not get an acknowledgment within the configured wait,
  gets a malformed one, or closes the connection itself before an
  acknowledgment stops offering chunks to that rank and retires the buffer. A
  consumer acknowledgment of `unknown` also retires the producer's source
  buffer. A retired buffer is freed, never reused.

Sharded checkpoints stay independent because each rank already has its own
files. Loading is assumed to run no cross-rank collective between chunks; every
peer wait after the rendezvous is bounded.

The loader's summary separates consumer and producer progress, lists fallback
reasons and counts, and reports retired staging buffers. Statistics are the
`share_*` fields: role, copied chunks and bytes, served chunks and bytes,
fallbacks, and retired buffers.

## Testing

Hardware-free tests cover:

- Request parsing: required fields, canonical decimals, windows, methods,
  paths, body framing, descriptor counts, and the response state mapping.
- The socket route on simulated GPUs: exact window copies, guard bytes,
  same-GPU and peer-capable cross-GPU copies, peer refusal, unmanaged GPUs,
  missing or failed helpers, bad descriptors, the open-copy cap, queue limits,
  failures after submission, cancellation, disconnect, lazy start, descriptor
  release, imports held until the fence, and metrics.
- The vLLM rendezvous, producer and consumer protocol, acknowledgments,
  fallbacks, summary fields, and buffer retirement against a fake dataplane.

Real GPU tests use `make racer-gpu-test` and run only when `RACER_GPU_TESTS` is
set. They cover import descriptor ownership, device-to-device copies between
imports, and the route over the client socket against exported allocations.
Cross-GPU cases run only when two usable GPUs can reach each other; otherwise
the tests print a note and cover same-GPU copies only. Run them on a machine
with two peer-capable GPUs to exercise the cross-GPU path. Python tests marked
`gpu` cover the client API and the end-to-end route when pointed at a live
dataplane.

## Open risks

- CUDA behavior is not verified on all hardware and driver versions. The
  design assumes that `cuMemSetAccess` can add a read-only reader to a mapping
  owned by another context, that a device-to-device copy can read peer VMM
  memory without context-wide peer access, and that the driver does not keep a
  received POSIX descriptor. Hardware tests cover these on the runner, but a
  driver that behaves differently would most likely fail the query, grant,
  copy, or fence, which the route reports as `501` or `500`. The tests cannot
  prove that no driver has a silent bad path.
- The coordinator finds each allocation's GPU by trying an import on each GPU
  in turn, so one copy can cost up to 2N import attempts on the single
  coordinator thread. A follow-up could import once and read the allocation's
  location from its properties instead of probing every GPU.
- The copy pulls: it runs on the destination GPU and reads peer memory from the
  source GPU. PCIe peer reads can be slower than writes, so a follow-up could
  measure the tradeoff and consider pushing from the source GPU's stream.
  Hardware runs should log cross-GPU throughput so a silent host bounce is
  visible.
- A rank that fails before or during the rendezvous can block the other ranks
  in the collective. The peer waits after the rendezvous are bounded by the
  sharing wait, but the collectives themselves are not.
- Each rank still submits its own prefetch ticket for the same weight files.
  Sharing reduces data reads but does not deduplicate prefetch work, and
  concurrent ticket updates can race.
- Ranks group by host name and boot ID. Two containers on one host that do not
  share the producer's temporary directory cannot reach the socket. The
  consumer then reads independently, with only a warning and a fallback count
  to say why.
- The GPU helper and its 256 open-copy limit are process-wide. A pod that
  floods the local dataplane with copies can make another pod's sharing
  requests `503`, which that pod handles by reading independently.
- A plan digest mismatch sends a rank down the independent path without
  checking whether its data was already read or prefetched.

## Alternatives

- Keep `gpu-read`: rejected. It coupled object reads to GPU imports and could
  not share one read across ranks.
- Copy through host staging: already the `host-read` path. It costs a host copy
  per rank and does not remove repeat reads.
- Use NCCL or another collective: rejected for the dataplane. The sharing is a
  producer-consumer copy between local processes, not a collective, and NCCL is
  a client dependency the dataplane does not need.
- Enable context-wide peer access: rejected as broader than the request and
  harder to revoke. The per-mapping grant covers exactly the source a copy
  names.
