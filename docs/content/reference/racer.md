---
title: "Racer Reference"
weight: 7
description: "Racer resources, configuration, diagnostics, Go SDK, and RDMA requirements."
---

{{< callout type="warning" >}}
Racer is pre-release. Its APIs, flags, and on-disk formats may change without a
migration path. Cached data is disposable; Racer is not durable storage. Start
with the [Azure Blob cache guide]({{< relref "guides/azure-blob-cache" >}}).
{{< /callout >}}

See [Racer concepts]({{< relref "concepts/racer" >}}) and the [Azure Blob cache guide]({{< relref "guides/azure-blob-cache" >}}).

## ClusterCache

| Property | Contract |
|----------|----------|
| API | `racer.unbounded-cloud.io/v1alpha1`, kind `ClusterCache` |
| Resource / short name | `clustercaches` / `ccache` |
| Scope | Cluster-scoped |
| Fields | Optional `spec.origin` for an Azure Blob origin that the dataplane reads directly; optional `spec.priority` for the cache's share of node capacity; optional `spec.passthrough` to proxy reads without caching; optional `spec.nodeSelector` to limit the cache to some nodes; no `status` |
| Name | DNS subdomain, at most 82 characters total and 63 per dot-separated label |
| Identity | Kubernetes UID, not name; deleting and recreating a cache creates a new identity |

```yaml
apiVersion: racer.unbounded-cloud.io/v1alpha1
kind: ClusterCache
metadata:
  name: artifacts
```

Any ClusterCache triggers installation by the Unbounded operator, not a Site
component flag. This resource is not a Kubernetes PersistentVolume or
PersistentVolumeClaim (PVC), does not set absolute capacity, and makes no
durability promise. `spec.priority` sets only its relative share of each node's
cache capacity (see [Priority](#priority)). It configures an origin only when `spec.origin` is set (see
[Azure origin](#azure-origin)). Cached data is disposable. A cache's Kubernetes UID is its
wire cache identity (`CacheID`).

| Path on the node | Owner and purpose |
|------------------|-------------------|
| `/run/racer/<name>/client/socket` | Dataplane; SDK clients connect here |
| `/run/racer/<name>/origin/socket` | Application origin adapter; dataplane calls it for upstream reads |

Pod mounts grant access: expose only the needed cache/role. Origins need existing trusted
parent directories. Clients do not automatically bypass Racer to connect directly to origins.

### Priority

`spec.priority` is a relative weight, 0 to 1000. Unset means 500. You can
change it on a live cache; the new value takes effect without a restart.

```yaml
apiVersion: racer.unbounded-cloud.io/v1alpha1
kind: ClusterCache
metadata:
  name: models
spec:
  priority: 900
```

Each cache's weighted share of a resource is `capacity * priority / sum of all
priorities`. Memory shares count active caches. If all counted priorities are
0, shares are equal. Shares apply to disk, the pending write queue, and memory:
plaintext (working memory held by readers) and ciphertext (the only data the
memory cache retains). Request-serving resources such as request context,
connections, and in-flight fetches are split equally between active caches
regardless of priority, so a priority 0 cache can still serve requests.
Plaintext and ciphertext also keep a per-cache working allowance of one range
window (four pages) plus one page, capped at an equal split.
Concurrent requests on that cache share this allowance. The cap can make it
smaller, so a read can still be rejected with Overloaded. Each I/O worker
computes shares on its own; pages are spread across workers by hash, so this
is close to a node-wide share.

A cache above its share is over share. Under pressure, eviction prefers data
from over-share caches. Scans are bounded, so this is a preference, not a
guarantee. Idle capacity is still used by any cache, so a cache can grow past
its share while others do not need the space. Priority is not a quota or a
reservation, and nodes do not coordinate.

Priority 0 has no weighted share when competing with positive-priority caches.
The cache keeps its working allowance, is preferred for eviction, and is still
cached while capacity is idle.

Memory-cache entries do not expire with time at normal memory pressure. An
entry leaves the memory cache only when its space is needed: a new read or
fill reclaims least recently used idle entries when the ciphertext budget is
full, publication keeps headroom for in-flight reads, and entries whose page
key leaves the keyring or whose cache turns on passthrough are dropped. When
cgroup v2 memory-pressure monitoring reports elevated or critical pressure, entries not
read or written for 30 seconds are also released, and critical pressure
reclaims idle entries directly.

### Passthrough

Set `spec.passthrough` to turn off caching for a cache. Racer still serves
reads through the client socket, but proxies them to the origin and keeps no
data:

```yaml
apiVersion: racer.unbounded-cloud.io/v1alpha1
kind: ClusterCache
metadata:
  name: artifacts
spec:
  passthrough:
    route: Peers
```

| `route` | Behavior |
|---------|----------|
| `Peers` (default) | Each page goes to its owner nodes through the mesh, as for a cached cache. The owner reads from its local origin. Concurrent reads of the same page anywhere in the cluster share one origin read, and many pages are in flight at once. |
| `Local` | The reading node reads from its own local origin and never asks peers. Concurrent reads of the same page on one node still share one origin read. Every node that reads needs an origin; with `spec.origin`, every dataplane node has one. |

- Pages are not written to disk and stay in memory only while concurrent
  readers share an in-flight origin read.
- Object metadata (ETag, size, expiry) is not reused across reads, so each read
  revalidates with the origin. One read still pins one object version for all
  of its pages.
- Prefetch is refused. A [prefetch](#prefetch) `PUT` returns
  `409 passthrough`, and owners refuse prefetch fills for the cache.
- `spec.priority` still weights in-flight memory use.
- With the `Local` route, `racer_passthrough_local_origin_fills_total` counts
  pages that a node read from its own origin.
- `spec.passthrough` can be added, changed, or removed at any time. When a cache
  switches to passthrough, data previously cached for it is dropped.

### Node selector

Set `spec.nodeSelector` to a label selector to choose which Racer nodes store,
serve, and read the cache, by Node labels. Unset or empty means every Racer
node.

```yaml
spec:
  nodeSelector:
    matchLabels:
      pool: gpu
```

- Client pods that use the cache can be scheduled only on matching nodes. The
  Racer admission webhook adds this restriction. A pod that sets
  `spec.nodeName` skips the scheduler, so the webhook rejects it unless that
  Node matches the selector.
- A managed `spec.origin` runs only on matching nodes.
- Changing the selector moves the cache to a new set of nodes. Cached data is
  not moved; pages are read from the origin again. Prefetch tickets on nodes
  that leave are canceled with `cache_removed`.

The controller and dataplane must run the same version. A mismatched pair
rejects the cache catalog.

### Azure origin

Set `spec.origin` to have the Racer dataplane read the cache's misses directly
from an Azure Blob container. No separate origin process runs. Leave it unset
to deploy your own origin with the [Go SDK](#go-sdk). Do not do both for one cache: when
`spec.origin` is set, the dataplane ignores the cache's origin socket. Set or
omit `spec.origin` when you create the cache: it cannot be added or removed
later. To change the origin, create a new ClusterCache, which starts with an
empty cache.

```yaml
apiVersion: racer.unbounded-cloud.io/v1alpha1
kind: ClusterCache
metadata:
  name: artifacts
spec:
  origin:
    azure:
      containerURL: https://account.blob.core.windows.net/models
      credential:
        workloadIdentity:
          clientID: 00000000-0000-0000-0000-000000000000
          tenantID: 00000000-0000-0000-0000-000000000000
```

| Field | Meaning |
|-------|---------|
| `metadataTTL` | Optional. How long object metadata is reused; not negative; rounded down to whole milliseconds. Ignored when `metadataImmutable` is set. Default `1h` |
| `metadataImmutable` | Optional. Reuse object metadata until the cache drops it instead of revalidating it every `metadataTTL`. Set it only when objects are immutable: pages are keyed by version, so metadata that outlives a content change keeps serving the old version and reads fail with a version mismatch rather than mixing versions. Upgrade every publication consumer (control seats and dataplanes) before enabling it; an older parser rejects the whole publication, so unrelated caches stop updating too. Default `false` |
| `requestTimeout` | Optional. Limit for each origin operation, including token acquisition and one retry after an authentication challenge; positive; rounded up to whole milliseconds. Default `1m` |
| `maxConcurrentRequests` | Optional. Upstream operations in flight for this cache on each node, 1 to 65536. Operations over the limit fail as overloaded rather than wait. Default `512` |
| `azure.containerURL` | Required. The one blob container the cache may read, as `<account URL>/<container>`, for example `https://account.blob.core.windows.net/models`. `http` or `https`, no credentials, query, fragment, or trailing slash. The container name follows Azure rules: 3 to 63 lowercase letters, digits, and single hyphens. Azurite-style URLs may include one account path segment. Immutable |
| `azure.credential` | Optional. Omit for anonymous reads. Set exactly one of `default` or `workloadIdentity`; either requires `https` |
| `azure.credential.default` | The node's managed identity, through the Azure Instance Metadata Service (IMDS). Optional `clientID` selects a user-assigned identity |
| `azure.credential.workloadIdentity` | Microsoft Entra Workload ID for the `racer` ServiceAccount. Requires `clientID` and `tenantID` |

`tenantID` is required to serve a workload-identity cache, and the dataplane
does not discover it. The CRD keeps it optional so a ClusterCache stored by an
older release without it stays readable and updatable. Such a cache is left out of the catalog on its own:
the operator reports `RacerReady=False` with reason `MissingTenantID`, and
other caches continue to publish. Add `tenantID` to the cache to serve it.

All caches on a node share one dataplane pod, so every credential runs as that
pod:

- `default` asks IMDS at `169.254.169.254` for a storage token. Each Racer node
  needs the identity attached.
- `workloadIdentity` uses a ServiceAccount token that the operator always
  projects into the dataplane, with audience `api://AzureADTokenExchange`, at
  `/var/run/secrets/azure/tokens/azure-identity-token`. The identity needs a federated credential
  with subject `system:serviceaccount:<Racer namespace>:racer`, for example
  `system:serviceaccount:unbounded-system:racer`. No webhook is needed.

Any ClusterCache can name any identity that trusts the `racer` ServiceAccount
or is attached to the nodes. Limit who can create ClusterCaches accordingly.
Tokens are cached per node and never appear in the cache catalog.

Every dataplane node needs network access to the storage account, and to IMDS
when you use `default`. With `hostNetwork` off, the pod network must allow it.

Each ClusterCache maps to one container. You cannot change
`azure.containerURL` after creation. To read a different source, create a new
ClusterCache. It gets a new UID, so it starts with an empty cache. A pod that
reads two containers needs two ClusterCaches and two sidecars.

Sidecars attach with `racer.unbounded-cloud.io/object-cache: <ClusterCache name>`.
They can read any blob in the cache's container. Racer rejects requests for any
other container with `403`.

If the spec is not valid, the operator reports `OriginInvalid`.

#### Upgrading from per-cache origin DaemonSets

Earlier versions ran a `racer-origin-<cache>` DaemonSet and ServiceAccount per
cache. The operator deletes them on upgrade, and the `racer` dataplane pod
reads the origin instead. Do these steps before you upgrade:

- **`workloadIdentity` caches.** The old federated credential trusts
  `system:serviceaccount:<Racer namespace>:racer-origin-<cache>`. That does not
  cover the new token, so reads fail until the identity also trusts the `racer`
  ServiceAccount. Add a federated credential to each identity with your cluster's
  OIDC issuer, subject `system:serviceaccount:<Racer namespace>:racer`, and
  audience `api://AzureADTokenExchange`. See
  [Private Containers]({{< relref "guides/azure-blob-cache" >}}#private-containers)
  for an `az` example. Remove the old `racer-origin-<cache>` credentials after
  the rollout.
- **`default` caches.** The dataplane gets tokens from IMDS on its own node. Attach
  the identity to every Racer node.
- **`default.secretRef` caches.** This field is no longer supported, and the API
  rejects new uses of it. Racer cannot read the
  Secret. If the authority service still sees the field, it rejects the
  whole catalog and keeps the last published one, so no cache changes take
  effect. Before you upgrade, change the cache's `credential` to
  `workloadIdentity` or `default` with an identity attached to the nodes. You
  can edit `credential` in place; only `containerURL` is immutable. Then delete
  the Secret if nothing else uses it.

## Node requirements

Run Racer on Linux nodes with working `io_uring` support and enough local disk.
Kernel and container security policy must not block `io_uring`. The dataplane
runs a privileged UID 0 container with these host paths:

| Host path | Use |
|-----------|-----|
| `/var/lib/racer/identity` | Node identity state; keep it across restarts and upgrades |
| `/var/lib/racer/slabs` | Slab files and checkpoints; must stay writable in device mode too |
| `/run/racer` | Client and origin sockets |
| `/dev`, mounted read-only at `/host/dev` | Optional [raw cache devices](#raw-device-storage) |

Every admitted connection is a file descriptor. At startup the
dataplane computes the descriptors its final budgets need: 1,024, plus its
client, peer, and outbound connection budgets, plus 64 per I/O worker.
With defaults, a 16-worker node needs about 37,000. The dataplane raises its soft
`RLIMIT_NOFILE` to that amount when needed. When the hard limit is lower, it lowers
those connection budgets, peer connections first, and logs the result
(`stage=fd-limit`). It refuses to start only when the hard limit cannot cover
even the smallest budgets that let each worker make progress. Raise the
container runtime's `nofile` limit.

Memory budgets are sized automatically to fit the node's memory: when their
per-worker defaults, multiplied by the planned I/O worker count, add up to more
than half of the tightest cgroup memory limit (or a quarter of host memory when
no limit applies), the dataplane lowers them proportionally, never below what
each worker needs (`stage=memory-sizing`). The plaintext, ciphertext, dirty,
and request-context budgets count, plus the registered pool when RDMA is
enabled. The effective sizing is logged once at
startup (`stage=sizing`) and served as JSON at `/debug/config` on the
diagnostics listener.

Do not turn off cluster-wide admission protections. Authorize these workloads
narrowly. RDMA is optional; see [RDMA](#rdma).

Origins that you deploy for caches without `spec.origin` run as the non-root
UID/GID 65532 and do not need privileged mode.
For each cache, the dataplane creates `/run/racer/<name>/origin` owned by
UID/GID 65532 with mode `0700`, and repairs its owner and mode on every cache
setup. Origins do not create this directory: mount it with hostPath type
`Directory`, so origin pods wait until the dataplane has created it. The origin
creates its socket with mode `0600`; the privileged dataplane can still connect.
When the dataplane takes over a directory left by an older root origin, it
re-owns that origin's leftover lock, socket, and staging entries to UID/GID 65532
instead of deleting them, so the new origin can recover them. Run exactly one origin owner per cache on every
eligible node that can supply origin reads, not only on nodes that read. A
DaemonSet with the same placement and tolerations as Racer does this. Every
origin must return the same bytes for the same key and version. Never delete a
live socket to take over from another owner.

## Node labels and annotations

Keys below use the `racer.unbounded-cloud.io/` prefix unless shown in full.

| Key | Meaning |
|-----|---------|
| Label `exclude` | Presence excludes the node from membership and dataplane placement, regardless of value |
| Label `unbounded-cloud.io/site` | Canonical Site boundary for RDMA; absent or empty means HTTP-only |
| Annotation `shares` | Positive decimal `uint32` placement weight, where 4 is one median node; overrides the weight from reported capacity |
| Annotation `rdma-nics` | Administrator NIC/rail policy; see [RDMA](#rdma); explicit `[]` disables eligibility |
| Annotation `block-devices` | Startup-only regex selecting raw cache devices by `disk/by-id` basename; see [raw-device storage](#raw-device-storage) |

Each dataplane writes its usable disk cache capacity and NIC report to its own
Pod's `racer.unbounded-cloud.io/report` annotation. When every member reports
capacity, the primary weighs members by capacity relative to the median, in
quarter octaves between a quarter and four times the median weight of 16, and
multiplies `shares` annotations by 4. Otherwise every member weighs 4, or its
`shares` annotation. Control seats do not write Node annotations. Old
`enrolled-shares`, `enrolled-rdma-nics`, and `last-admitted-member` annotations
are no longer runtime state.

Malformed membership annotations retain admitted attributes; invalid new nodes are omitted.
Site uses current labels. Invalid `block-devices` selectors instead fall back to slab files.

## Dataplane configuration

Set the settings below in `racer-settings` in the installation namespace
(normally `unbounded-system`). The operator preserves administrator data and
hashes edits into managed rollouts. Numeric values are unsigned decimal
strings: `8`, not `8.0`.

Everything else is sized or detected on each node: thread counts, memory and
connection budgets, disk layout, timeouts, and listener addresses. The
dataplane logs the effective sizing at startup (`stage=sizing`) and serves it
as JSON at `/debug/config` on the diagnostics listener.

The operator checks each value with the same per-key rules the dataplane uses at
startup, read from the same generated table: known names, enum and boolean
values, decimal syntax, and range limits. When a key is unknown or a value is
invalid, reconciliation fails with an error that names every bad key, and the
DaemonSet keeps its current configuration until the ConfigMap is fixed. Limits
that depend on the node, such as CPU count or memory, are still checked only by
the dataplane at startup. A `RACER_MAX_THREADS` below the managed floor is not
invalid: the operator warns and the dataplane raises it to the floor at startup,
so an old setting cannot stop the DaemonSet from rolling. The operator removes
keys that earlier releases accepted from `racer-settings`; a dataplane that
still sees a key the previous release accepted logs that it is ignoring it and
starts.

### Environment variables

The tables below are generated from the dataplane's configuration table
(`cmd/racer/src/config/table.rs`). Any other `RACER_*` variable fails startup,
which catches typos. A value outside its accepted range fails startup with an
error that names the variable, the value, and the rule.

<!-- BEGIN GENERATED: racer configuration table -->

#### Settings

| Variable | Default | Accepted | Description |
| --- | --- | --- | --- |
| `RACER_MAX_THREADS` | Unset: no cap | 3..2^64-1 | Total I/O, crypto, job, Azure token, RDMA owner (when RDMA is enabled), and managed control threads. The one job thread encodes checkpoints and the Azure token thread refreshes node-wide credentials. The table minimum is the lowest cap an earlier release accepted, so an old value passes validation; managed deployments raise a lower cap to 6, or 5 when `RACER_ENABLE_RDMA` is `false`, and log a warning. Kernel io_uring workers are not counted. |
| `RACER_DISK_PERCENT` | Unset: automatic | 1..95 % | Percentage of the slab directory's filesystem the file-mode cache may use, reduced so the filesystem stays at most 95% full. Unset sizes it automatically: a filesystem mounted at the slab directory itself may fill to 95%; on any other filesystem the cache takes at most 50% and keeps it at most 75% full, below the kubelet's default image garbage collection (85%) and eviction (90%) thresholds. A restart keeps the current slab size while it fits, unless the new size is at least 25% larger. Ignored in device mode. |
| `RACER_ENABLE_RDMA` | `auto` | `auto`, `true`, `false` | `auto` uses native RDMA when built in and ports exist at startup; `true` reserves RDMA resources even without ports; `false` turns it off. A device lost after startup stays disabled until the process restarts. |
| `RACER_ENABLE_GPU` | `auto` | `auto`, `true`, `false` | `auto` turns GPU reads on at the first `gpu-read` if a usable GPU is found; `true` sets GPUs up at startup and fails without one; `false` turns them off. |
| `RACER_CONTROL_SEATS` | `auto` | text | `auto` runs 2 seats up to 64 members, 3 up to 2,304, then `ceil(sqrt(members) / 16)` up to 16, and shrinks only once 25% more members would still need fewer; a decimal from 1 to 16 fixes the count. |
| `RACER_NVIDIA` | Unset: `env` | `off`, `env`, `cdi` | How the operator asks the container runtime for NVIDIA driver libraries. Read by the operator from `racer-settings`; the dataplane ignores it. |
| `RACER_LOG` | `info` | `off`, `error`, `warn`, `info`, `debug`, `trace` | Maximum level for diagnostic events on stderr. `debug` adds flight, candidate and admission forensics; `trace` also adds per-gate events. Operational logs are always written. |
| `RACER_PPROF_ENABLED` | `false` | `true`, `false` | Serve CPU profiles on the diagnostics listener. |

#### Set by the operator

| Variable | Description |
| --- | --- |
| `RACER_NAMESPACE` | Pod namespace. Setting it selects managed mode and starts embedded cluster control. |
| `RACER_POD_NAME` | Pod name. |
| `RACER_POD_UID` | Pod UID. |
| `RACER_NODE_NAME` | Kubernetes Node name. |
| `RACER_POD_IP` | Primary Pod IP (`status.podIP`). |
| `KUBERNETES_SERVICE_HOST` | Kubernetes API host, set by the kubelet. |
| `KUBERNETES_SERVICE_PORT` | Kubernetes API port, set by the kubelet. |

<!-- END GENERATED: racer configuration table -->

Each I/O worker submits crypto jobs to its assigned helper, but an idle helper
runs jobs queued for other helpers on the same NUMA node, so one busy I/O worker
does not leave its jobs waiting while other helpers on that node sit idle.
Results always return to the submitting I/O worker. Jobs move to a helper on
another NUMA node only when they ask for that node: a host-read decrypt into a
destination resident on the other node runs there (see host reads below).
`racer_crypto_stolen_jobs_total` counts crypto jobs run by a helper other than
the submitting I/O worker's own on the same node, and
`racer_crypto_numa_forwarded_jobs_total` counts jobs forwarded to a helper on
another node.

Automatic sizing considers CPU affinity, quota, NUMA locality, and progress reserves.
Without `RACER_MAX_THREADS`, one unpinned control thread, the checkpoint job
thread, and the Azure token refresher run alongside the automatically sized
I/O and crypto workers. With a cap, each consumes one slot. Node-wide budgets
divide by final I/O worker count, not crypto thread count.
File-backed storage is sized from the slab filesystem and, like raw-device
capacity, divided among them. Admission budgets are not RSS limits: allocator,
TLS, and filesystem cache are additional.

### File storage

Without raw devices, each I/O worker keeps its cache in one slab file,
`worker-<id>-slab-0.dat` in `/var/lib/racer/slabs`. Startup sizes the slabs
from the filesystem that holds the directory. Space other files use counts against the
budget; space Racer's own slab files already hold does not:

- When a filesystem's root is mounted at the slab directory itself, such as a
  disk an administrator mounted at the `/var/lib/racer/slabs` hostPath, the
  slabs may fill it to 95%.
- On any other filesystem, such as the node root filesystem, the slabs take at
  most 50% of it and keep it at most 75% full, below the kubelet's default image
  garbage collection (85%) and eviction (90%) thresholds.
- `RACER_DISK_PERCENT` replaces the automatic share, still keeping the
  filesystem at most 95% full.

The budget is divided evenly among workers and rounded down to whole segments.
The segment size follows the slab size:
64 MiB below 2 GiB per worker, 256 MiB below 32 GiB, and 1 GiB from 32 GiB. Each
slab holds at least three segments, and more than the free-segment reserve,
even when the budget is smaller; startup then logs a warning. Because resizing a
slab starts that worker cold, a restart keeps the current size while it still
fits the budget, unless the new size would be at least 25% larger. Startup logs
the filesystem size and free space, whether the filesystem is dedicated, the
budget, the chosen sizes, and the reason (`derived`, `override`, `sticky`,
`minimum`, or `configured`).

The disk page index and checkpoint budget are sized from the slabs as in
raw-device mode below.

New and resized slab files reserve their blocks with `fallocate`, so the space is
taken at startup rather than as the cache fills. On a filesystem without
`fallocate` support, or without room, the file stays sparse and startup logs
why. A write to a sparse slab that finds the filesystem full is discarded and
counted as `write_failed_no_space`.

### Raw-device storage

Set the Node annotation `racer.unbounded-cloud.io/block-devices` to a regex over
basenames in `/host/dev/disk/by-id`, not full paths. On nodes without udev, where
`/host/dev/disk/by-id` does not exist, the selector instead matches the kernel
names in `/sys/block` (such as `nvme1n1`) and, for NVMe devices, the name udev
would give them (`nvme-<model>_<serial>`, whitespace replaced by `_`), so the
same selector works on both. The selector is limited to
1 KiB (1,024 bytes) and compiled with Rust's `regex` crate. Invalid or oversized
values fall back to file-backed slabs. Matching is **unanchored**:
use `^` and `$` to avoid unintended substring and partition matches.

Discovery runs once after startup enrollment. Changing or removing the annotation
does not change a running layout or trigger a rollout; restart the affected
dataplane to apply it. An absent/empty selector, Rust compile failure, discovery
failure, no usable matches, or too few segments for all workers' reserves falls
back to file-backed slabs. Rejected candidates are skipped with diagnostics;
remaining usable devices can still be selected. Aliases for one device are
deduplicated.

**Selected devices are overwritten except for reserved guards. There is no
general filesystem or data-signature check, formatting step, or preservation of
cache-area contents.** Racer skips
devices with child partitions, active holders, read-only state, or visible mounts.
It opens devices with `O_RDWR | O_DIRECT | O_EXCL`. A device whose open fails
with `EBUSY`, for example while a replaced dataplane is still releasing its
claim, is retried every 250 ms for up to 120 seconds;
all busy devices share that one deadline. Devices still busy at the deadline
are skipped. Other rejections, including active holders, are not retried.
These checks are not proof that a device is safe to erase. A partition itself is
allowed: a broad selector can overwrite an unmounted OS or data partition.
Select only dedicated disposable cache devices after checking each match.

The first and last **1 MiB (1,048,576 bytes)** of each device are reserved and must
already be entirely zero. Startup reads each full guard through the same held
exclusive `O_DIRECT` descriptor, using one aligned 1 MiB buffer. Nonzero bytes,
short reads, I/O errors, or unsupported alignment reject that device. Racer never
zeros the guards or bypasses partition, holder, or mount checks. Clearing old
contents is a separate operator-approved operation, not an automatic repair.
Keeping cache records out of these ends prevents cache data from looking like a
partition table or filesystem signature; it is not proof against every partition parser.

The managed privileged container mounts host `/dev` read-only at `/host/dev`.
This protects directory entries, **not device contents**: raw writes are
intentional. `/var/lib/racer/slabs` still holds `checkpoint.0` and `checkpoint.1`
and must remain writable and available.

Device mode uses `floor((device_bytes - 2 MiB) / segment_bytes)` segments per
device, at offsets `1 MiB + k * segment_bytes`. These are split among
the final I/O workers with remainder segments assigned to workers. Each device's
subsegment tail is unusable. The normal per-worker
free-segment reserve, record headers, AEAD tags, alignment padding, and record
packing reduce payload capacity. Hard limits can reduce it further:

- At most 1,000,000 segments per worker, also bounded by signed 64-bit byte offsets.
- Each worker's page index grows to the larger of its estimated full-page capacity
  after reserves and its share of 65536 node-wide entries, capped at
  1,000,000 entries. The estimate includes the largest record header, AEAD tag,
  and direct-I/O alignment. Small objects can exhaust the index before disk bytes.
- Checkpoint working memory grows from a conservative estimate of page entries,
  metadata entries, and segments, never below 64 MiB, and is capped at 4 GiB
  node-wide.
  Encoded checkpoint files are capped at 2 GiB.
  Oversized snapshots are skipped; recovery rejects snapshots over its budget.

Plan memory for the larger index, resident heat tracking, segment tables, and
checkpoint scratch, not just the configured admission budgets. The automatic
checkpoint budget is not an RSS limit or a guarantee that a full cache can be
checkpointed. Limit warnings explain discarded capacity and checkpoint pressure.

Each segment holds only whole page records. A record is one 16 MiB page, the
largest record header (20 KiB), and a 16-byte AEAD tag, rounded up to the
devices' direct-I/O alignment: 16,801,792 bytes (16 MiB + 24 KiB) with 4 KiB
alignment. The remaining `segment_bytes mod record_bytes` of every segment is
unused tail (`racer_segment_tail_bytes`):

| Segment size | Records per segment | Tail per segment (4 KiB alignment) | Share of device |
| --- | --- | --- | --- |
| 64 MiB | 3 | 16,703,488 bytes | about 24.9% |
| 256 MiB | 15 | 16,408,576 bytes | about 6.1% |
| 1 GiB (device default) | 63 | 15,228,928 bytes | about 1.4% |

Only an exact multiple of the record size has no tail. That size is not a power
of two and depends on device alignment, so Racer does not round the segment size.
When the tail is 10% or more, Racer logs a startup warning with the record
size, the unused bytes per segment and across all segments, and the share
1 GiB would leave. Changing the segment size starts the cache cold.

Checkpoints bind each worker to
file mode or its raw-device IDs, sizes, and segment offsets. The raw-layout
digest also includes both guard sizes. Each checkpoint candidate is
validated for the whole node: one mismatched worker rejects the entire candidate.
A changed device layout, storage mode, worker count, or incompatible
geometry rejects recovery and starts cold when no compatible checkpoint remains.
Racer does not scan payloads to rebuild the index or migrate cached data. Preserve
cluster and node identity state; it is separate from disposable cache checkpoints.

### Range reads

The dataplane always sends a read's pages to the client in order, but fetches
them in any order:

- It checks local memory for every page in the read window. A page already in
  memory is ready without waiting for earlier pages.
- It starts a fill for every missing page in the window, so every missing page
  has a fetch in flight. There is no provider selection: a peer never chooses
  which page to send, and there are no hedged duplicate fetches.
- Pages that arrive early wait in memory until their turn.
- Reads of the same version on one node share page fetches. One caller drives
  each shared page flight. If that caller's credentials, cancellation, or
  deadline fail the flight, every waiter sees the failure; a waiter with its
  own live scope and budget retries. There is no leader election or handover,
  and a finished flight is not kept for late joiners.

The window is four pages, also limited by the client's
unreleased credits. Clients cannot choose the order. The `Racer-Ordered` request
header is no longer used and is ignored.

`RACER_PAGE_HEDGE_DELAY_MS`, `RACER_PAGE_HEDGE_SLOTS`, and
`RACER_PAGE_HEDGE_BYTES` are retired and ignored.

### Host reads

A client on the node can ask the dataplane to write an object straight into a
file it owns, such as a `memfd`, instead of streaming it over the socket:

```
POST /v1/objects/<key>/host-read HTTP/1.1
Host: racer
Content-Length: 0
Range: bytes=<start>-<end>          optional
If-Match: "<etag>"                  optional
Racer-Destination-Offset: <offset>
Racer-Destination-Length: <length>
```

- Send exactly one file descriptor with the request, as `SCM_RIGHTS` data on
  the same `sendmsg` as the start of the request. It must be a regular file
  opened for writing, without `O_APPEND`.
- The bytes at object offset `o` go to file offset
  `Racer-Destination-Offset + (o - range start)`.
- The dataplane answers 400 if there is no descriptor, more than one, a
  descriptor on any other request, a file that is not regular, or a length
  smaller than the range. Range and version errors keep their usual statuses.
- A success has `Racer-Delivery: host`. The body uses the normal frames, but
  page frames carry no data: a page frame means that page is already in the
  file. The last frame is the usual completion frame. The client sends no
  credits.
- If the read fails partway, the connection closes without the completion frame
  and the file may hold partial data.
- If the file is a `memfd` created with `MFD_ALLOW_SEALING`, carries the
  `F_SEAL_SHRINK` seal (and no write seal), is open for reading and writing,
  and is at least `Racer-Destination-Offset + Racer-Destination-Length` bytes
  long, the dataplane maps the destination and decrypts pages straight into
  it on its crypto workers. That skips a plaintext copy in the dataplane and
  the kernel copy of a positioned write. Pages that are already plaintext in
  dataplane memory are still written with positioned writes. The client sees
  the page's ciphertext briefly before the plaintext, and a page that fails
  authentication is zeroed, but a page frame is still sent only after the
  page is authenticated. Any other file gets positioned writes only.
  `racer_host_read_direct_decrypt_pages_total` and
  `racer_host_read_direct_decrypt_bytes_total` count pages and plaintext bytes
  decrypted this way. When such a page arrives from a peer over RDMA, the
  crypto worker copies it out of the RDMA receive buffer into the dataplane's
  ciphertext cache and decrypts it in the same pass, 128 KiB at a time, so
  the received bytes are read from memory once. Each decrypted chunk lands in
  a small cache-resident buffer and is copied into the client's memfd with
  non-temporal stores, so the memfd is never read. The receive buffer is held
  until that pass ends. A page that fails authentication is not cached or
  persisted. `racer_host_read_fused_decrypt_pages_total` counts pages
  decrypted this way. Such a page enters the memory cache only after it
  passes authentication. `racer_host_read_fused_skipped_total` counts host-read pages
  decrypted without the fused pass, by `reason`: `not_registered` (the page
  came from memory, disk, or HTTP rather than an RDMA receive buffer, which
  is expected for local hits), `retained` (another reader already copied the
  page out of the receive buffer, for example a plaintext or GPU read of the
  same page), `reservation` (ciphertext admission refused the copy, so the
  page is copied out before the decrypt instead), or `pool_low` (see below).
  Pages of a host read are delivered in order, so a page fetched ahead of
  the first undelivered page of its window waits there, and a fused page
  holds its receive buffer while it waits. So that such pages cannot take
  every receive buffer and leave the window heads none, a page ahead of its
  head is not granted a receive buffer while fewer than a quarter of the
  buffers of the rail's pool are free: its request fails before anything is
  sent, without waiting for a buffer, and the window fetches it again after
  a short backoff, by then possibly as its head. Window heads still wait for
  a buffer as usual. `racer_rdma_grant_ahead_deferred_total` counts these
  deferred grants. A page granted just before the pool ran low can still
  arrive when it is lower: a page ahead of its head is copied out of its
  receive buffer as soon as it arrives, rather than fused, while fewer than
  an eighth of the buffers of that rail's pool are free. These pages count
  as `pool_low`, and that copy costs an extra pass over the page in memory,
  so a `pool_low` count that keeps growing means the grant reserve is not
  keeping up. Both checks count the buffers the pool may still register as
  free and part of the pool: up to the rail's share of the registered pool
  without memory pressure, at most one block above
  the buffers in use under `Elevated` pressure, and none under `Critical`
  pressure, when the pool does not grow, or while a refused or failed block
  registration waits to retry. If ciphertext admission also refuses
  that copy, the page is dropped, which frees its buffer, and the window
  fetches it again later; `racer_host_read_ahead_registered_dropped_total`
  counts these drops.
  Each page of a host read is fetched by the page's owning worker, which may
  be on the other NUMA node from the requesting worker. The decrypt writes
  two buffers, the ciphertext cache copy and the client's `memfd`, and
  writes across the socket interconnect cost the most, so the dataplane
  picks the decrypt's node from the destination: when a page of the
  client's `memfd` is already resident at the page's destination (for
  example, a pooled buffer reused for later reads), the decrypt runs on a
  crypto helper on that page's NUMA node; otherwise it runs on the
  requesting worker's node, and the decrypt's first write places the
  destination there. The destination's node is looked up without faulting
  pages in, once per 2 MiB of a cached mapping. The owning worker then lands
  an RDMA page on a rail whose NIC is on that node when such a rail is
  ready, and takes the ciphertext cache copy from storage bound to that
  node, so all three buffers are local to the decrypt.
  `racer_host_read_fused_numa_pages_total` counts fused pages by `buffer`
  (`registered` for the RDMA receive buffer, `store` for the ciphertext cache
  copy, `destination` for the client's memfd) and `locality`: `local` when
  the buffer's first page is on the NUMA node of the crypto helper that
  decrypted it, `remote` when it is on another node, and `unknown` when the
  kernel does not report either node (for example when seccomp denies
  `get_mempolicy`). A steady `remote` share means the decrypt reads or writes
  memory across the socket interconnect.
- The dataplane keeps mappings of such files in a process-wide cache keyed
  by the file's device and inode, so repeated requests for the same `memfd`
  (for example, parallel ranges of one buffer, or a pooled buffer reused for
  later objects) skip a `mmap`, `munmap`, and page-table populate per request.
  Every request still presents the descriptor and passes every check above.
  The cache holds up to 128 mappings and 256 GiB of mapped files, evicting the
  least recently used beyond that, and unmaps a mapping that no request has
  used for 5 seconds. While a mapping is cached the client's `memfd` memory
  stays allocated even if the client closed it, and the client cannot add
  `F_SEAL_WRITE` to it. Unmapping happens on a background thread.
  `racer_host_read_mappings_created_total`,
  `racer_host_read_mapping_reuses_total`, and
  `racer_host_read_mappings_evicted_total` count new, reused, and evicted
  mappings; `racer_host_read_mappings_cached` and
  `racer_host_read_mappings_cached_bytes` report the cache's current size.
- Pages of one request that are decrypted into a mapped `memfd` run on crypto
  workers concurrently, up to 4 at a time, instead of one after another.
  Page frames are still sent in page order, each after its page and every
  earlier page is in the file. `racer_host_read_inflight_pages_sum` and
  `racer_host_read_inflight_pages_count` give the average number of such
  decrypts running for a request each time one starts; a value near 1 means
  pages arrive more slowly than they decrypt.
- `racer_host_read_request_nanoseconds_sum` and
  `racer_host_read_request_nanoseconds_count` time each successful host-read
  from the start of its delivery (after the request is parsed and the
  descriptor checked) to the final frame.
  `racer_host_read_first_page_nanoseconds_sum` and
  `racer_host_read_first_page_nanoseconds_count` time the same start to the
  first page being ready, before the response head is sent. The difference
  is time spent delivering pages and sending frames.

`POST /v1/objects/<key>/gpu-read` writes into GPU memory. It works like
`host-read`, with these differences:

- The descriptor comes from `cuMemExportToShareableHandle` with the POSIX file
  descriptor handle type. `Racer-Allocation-Size` is required and must be the
  size passed to `cuMemCreate`.
- `Racer-Gpu-Uuid` is optional: the UUID of the GPU that holds the memory, as
  `nvidia-smi` prints it (`GPU-xxxxxxxx-...`). Device numbers in the client's
  container can differ from the dataplane's, so the dataplane uses the UUID to
  find the GPU. Without it, the dataplane tries each GPU. The Python client
  sends it.
- The answer is 501 when GPU mode is off or the memory is on a GPU the
  dataplane did not find, including an unknown `Racer-Gpu-Uuid`. It is 400 when the size does not match the memory or
  the window does not fit in it.
- A success has `Racer-Delivery: gpu`. A page frame means the GPU copy of that
  page is complete.
- When the read ends for any reason, the dataplane waits for its GPU work,
  then releases the memory. See [GPU reads](#gpu-reads).
- `racer_gpu_read_request_nanoseconds_sum` and
  `racer_gpu_read_request_nanoseconds_count` time each successful gpu-read
  from the start of its delivery (after the request is parsed and the memory
  imported on a GPU) to the final frame.
  `racer_gpu_read_first_page_nanoseconds_sum` and
  `racer_gpu_read_first_page_nanoseconds_count` time the same start to the
  first page being ready, before the response head is sent, including reads
  that fail later. The difference is time spent writing pages to the GPU and
  sending frames. The host-read latency series do not include gpu-reads.

### Prefetch

Prefetch asks Racer to load object ranges into the cache before a job reads
them. It is best effort. Racer does not pin or retain prefetched pages: they are
stored like any other cached page and can be evicted later.

Prefetch uses a JSON API on the client socket
(`/run/racer/<cache>/client/socket`) with HTTP/1.1 and `Host: racer`, like
object reads. A client submits a ticket that lists object ranges. The node finds
the missing 16 MiB pages and asks each page's owner to fill it through the
normal fill path. Tickets live in memory on the node that received them. A
restart loses them; submit the same ticket again and only missing pages are
loaded.

| Method | Path | Purpose |
|--------|------|---------|
| `PUT` | `/v1/prefetches/{id}` | Create or update a ticket |
| `GET` | `/v1/prefetches/{id}` | Ticket status; query `wait`, `coverage`, `refs`, `cursor` |
| `DELETE` | `/v1/prefetches/{id}` | Cancel a ticket |
| `GET` | `/v1/prefetches` | List this cache's tickets on this node |

Other methods return `405` with `Allow: GET, PUT, DELETE` for a ticket path, or
`Allow: GET` for the list path. `{id}` is chosen by the client, matches
`[A-Za-z0-9._-]{1,128}`, and is scoped to the socket's cache. `.` and `..` are
invalid. Query parameters are form-encoded; unknown or repeated parameters are
`400`.

`PUT` needs `Content-Type: application/json` and a body of at most
4 MiB. `Transfer-Encoding`, `Expect`, and
`Content-Encoding` are rejected. `GET` and `DELETE` take no body. `Authorization`
is accepted on `PUT` only. Racer sends it to the origin for every ref, keeps it in
memory only, and replaces it on each accepted `PUT`; a `PUT` without it clears it.
Prefetch responses close the connection.

#### Request body

```json
{
  "cache_uid": "5b0c7a5e-2f7d-4b8e-9d0e-6f6f2f3b1a10",
  "priority": "normal",
  "generation": 0,
  "sequence": 0,
  "ttl_seconds": 600,
  "max_pending_bytes": 0,
  "refs": [
    {"key": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
     "etag": "\"0x8DC1A2B3C4D5E6F\"", "offset": 0, "length": 1073741824,
     "metadata": "opaque"},
    {"key": "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752"}
  ]
}
```

| Field | Default | Rules |
|-------|---------|-------|
| `cache_uid` | Absent | If set, must equal the live ClusterCache UID, else `409 cache_uid_mismatch` |
| `priority` | `normal` | `high`, `normal`, or `low` |
| `generation` | `0` | 0 to 2^53-1 |
| `sequence` | `0` | 0 to 2^53-1 |
| `ttl_seconds` | `600` | At least 1; capped at 3600. Status shows the applied value |
| `max_pending_bytes` | `0` | Bound on the ticket's in-flight bytes. `0` means 1 GiB; capped at 16 GiB |
| `refs` | Required | 1 to 16384 entries |
| `refs[].key` | Required | 64 lowercase hex characters, as in `/v1/objects/{key}` |
| `refs[].etag` | Absent | Strong quoted ETag, as in `If-Match`. If absent, Racer resolves the current version once at submit |
| `refs[].offset` | `0` | Must be less than the object length, else the ref fails with `invalid_range` |
| `refs[].length` | To end | At least 1 when set; clamped to the object end |
| `refs[].metadata` | Absent | Sent to the origin like `Racer-Metadata` |

Unknown fields are `400`. Duplicate refs are allowed; each page is loaded once.
If version lookup fails for a ref, that ref fails and the `PUT` still succeeds.
A ref to an empty object with offset 0 and no length succeeds with no pages.
`max_pending_bytes` limits dispatched bytes, but a ticket with nothing in flight
can always send one page.

#### Generation and sequence

Each ticket stores the `(generation, sequence)` of its last accepted `PUT`, here
`(G, S)`. Racer also stores a hash of the body and of whether `Authorization` was
present. The hash ignores whitespace and field order but not omitted fields: an
explicit default such as `"ttl_seconds": 600` is a different body from leaving
the field out. The SDKs always encode the same request the same way, so their
retries match.

| Incoming `(g, s)` | Result |
|-------------------|--------|
| No ticket | Created, `201` |
| `g == G`, `s == S`, same body | `200` with current status; renews the TTL of a ticket that has not expired or been canceled |
| `g == G`, `s == S`, different body | `409 payload_mismatch` |
| `g == G`, `s > S` | Replaces the wanted set, `200` |
| `g == G`, `s < S` | `409 stale_sequence` |
| `g > G` | Replaces the wanted set and starts a new generation, `200` |
| `g < G` | `409 stale_generation` |

A one-shot batch is one `PUT` with `(0, 0)`. A rolling window is the same ticket
updated with a higher `sequence`. When the wanted set is replaced, pages no
longer wanted lose this ticket's interest. Queued pages that no ticket wants are
dropped. Fills already in flight finish. A `PUT` with a higher position also
restarts a finished ticket.

Every accepted `PUT` renews the TTL. When the TTL ends, a ticket that is still
working becomes `CANCELLED` with reason `expired`. A settled ticket keeps its
state. Either way it releases its interest. Nothing is evicted. Finished tickets
stay visible for 5 minutes after expiry or cancel.

#### Status

`GET /v1/prefetches/{id}` and successful `PUT` and `DELETE` calls return:

```json
{
  "id": "epoch-17",
  "cache_uid": "5b0c7a5e-2f7d-4b8e-9d0e-6f6f2f3b1a10",
  "state": "PARTIAL",
  "reason": null,
  "priority": "normal",
  "generation": 2,
  "sequence": 5,
  "settled": true,
  "ttl_seconds": 600,
  "expires_at_ms": 1793750400000,
  "created_at_ms": 1793749800000,
  "updated_at_ms": 1793749810000,
  "refs_total": 2,
  "refs_succeeded": 1,
  "refs_failed": 1,
  "refs_pending": 0,
  "bytes": {
    "logical_requested": 1073741824,
    "aligned_requested": 1090519040,
    "already_resident": 268435456,
    "queued": 0,
    "in_flight": 0,
    "joined": 16777216,
    "fetched_from_origin": 805306368,
    "admitted": 1090519040,
    "failed": 16777216
  },
  "coverage": {"resident_bytes": 1073741824, "observed_at_ms": 1793749811000},
  "refs": [
    {"index": 1, "key": "60303ae2...c752", "etag": null,
     "offset": 0, "length": 16777216, "outcome": "failed",
     "error": "version_changed"}
  ],
  "next_cursor": null
}
```

| `state` | Meaning |
|---------|---------|
| `QUEUED` | Accepted; nothing sent yet |
| `RUNNING` | Pages are queued or in flight |
| `SUCCEEDED` | Settled; every ref succeeded |
| `PARTIAL` | Settled; some refs failed |
| `FAILED` | Settled; every ref failed |
| `CANCELLED` | Stopped. `reason` is `client`, `expired`, `superseded` (cache UID changed), `cache_removed`, or `passthrough` |

The `CANCELLED` literal keeps its historical spelling because clients match on it.

`reason` is `null` unless the state is `CANCELLED`. `settled` is true when
nothing for the current position is queued or in flight. A settled window goes
back to `RUNNING` on its next update.

A ref succeeds when every one of its pages was stored or already present at an
owner when the ticket settled. Success does not mean the pages stay in the
cache; normal eviction can remove them later.

`bytes` values are 16 MiB aligned except `logical_requested`:

| Field | Meaning |
|-------|---------|
| `logical_requested` | Sum of ref lengths |
| `aligned_requested` | Bytes of distinct pages |
| `already_resident` | Present when planned |
| `queued`, `in_flight` | Current |
| `joined` | Joined a fill already in progress |
| `fetched_from_origin` | Started a new origin fill |
| `admitted` | Stored or already present |
| `failed` | Belong to failed refs |

Query parameters:

- `wait=<duration>` waits until the ticket settles or the time ends, then
  returns status with `200` either way. Use Go-style units `ms`, `s`, or `m`
  (`500ms`, `30s`, `2m`). The limit is `60s`; larger is
  `400`. Closing the connection ends the wait.
- `coverage=1` asks the owners which pages of the wanted set they hold now and
  adds `coverage`. It is a snapshot taken at `observed_at_ms`, not a promise.
  Owners that do not answer before the request deadline count as not holding
  the page, so `resident_bytes` is a lower bound.
- `refs=failed` or `refs=all` adds per-ref results, 256 per response. Pass
  `next_cursor` back as `cursor` for the next page. A cursor from another
  position is `400`. `index` is the ref position in the `PUT`. `outcome` is
  `succeeded`, `failed`, or `pending`. `etag` is the resolved ETag, or `null`.

Ref `error` values:

| Error | Meaning |
|-------|---------|
| `version_changed` | The version is no longer available |
| `not_found` | The object does not exist |
| `forbidden` | The origin rejected the request |
| `origin_error` | The origin or owner failed after retries |
| `peer_unsupported` | The owner runs a dataplane without prefetch |
| `budget_timeout` | The owner stayed busy after 5 tries |
| `invalid_range` | The offset is past the object end |

`GET /v1/prefetches` returns `{"prefetches": [...]}`: summaries sorted by id,
without `refs` or `coverage`.

`DELETE` returns `200` with the `CANCELLED` status and reason `client`. It
releases interest. Fills in flight finish and nothing is evicted.

#### Errors

Every non-2xx prefetch response has `Content-Type: application/json` and a body
like:

```json
{"code": "stale_sequence", "message": "sequence 3 is older than current 5"}
```

`message` is for people and can change. Object read errors still have empty
bodies.

| Status | `code` | When |
|--------|--------|------|
| `400` | `invalid_request` | Bad JSON, field, id, query, or header |
| `404` | `not_found` | Unknown id on `GET` or `DELETE` |
| `405` | `method_not_allowed` | Method not allowed. The `Allow` header lists the allowed methods |
| `409` | `cache_uid_mismatch`, `payload_mismatch`, `stale_sequence`, `stale_generation`, `passthrough` | See above. A `PUT` to a [passthrough](#passthrough) cache is `409 passthrough` |
| `413` | `too_large` | Body over 4 MiB or more than 16384 refs |
| `429` | `ticket_limit`, `pending_limit` | Node ticket or pending-byte limit. `Retry-After` gives the seconds to wait (currently 5) |
| `503` | `unavailable` | Node is draining, the cache is not ready, or this node is not one of the cache's selected nodes |

Before answering `429 ticket_limit`, Racer drops the oldest finished ticket to
make room.

#### How prefetch runs

- **Priority.** `high` goes before `normal`, and `normal` before `low`. Within a
  priority, tickets take turns. Within a ticket, refs go in order.
- **Owners.** Each page goes to its first-ranked owner, which fills it through the
  shared fill table and stores it with normal eviction. Owners are chosen only
  from the cache's [node selector](#node-selector) nodes. If membership or the
  selector changes, queued pages go to the new owner, and stored pages of live
  tickets whose owner left the cluster or the cache's nodes are queued again.
- **Shared work.** Tickets that want the same page share one fill.
- **Demand reads come first.** A read that needs a page being prefetched joins
  that fill and takes it out of the prefetch limits. Queued prefetch work never
  delays reads.
- **Owner limits.** An owner runs at most 16 prefetch fills at once. Over the
  limit it tells the sender to retry later.
- **Retries.** Busy, unavailable, and I/O failures are retried with backoff
  (100 ms base, doubling, 10 s cap, random jitter) up to
  5 times per page. Then the ref fails with
  `budget_timeout` or `origin_error`.
- **Cache changes.** Switching a cache to passthrough cancels its tickets
  (`passthrough`). Removing the ClusterCache, changing its UID, or a selector
  change that drops this node cancels them (`cache_removed`).

Read the prefetched data with the ETag from the ref status, or pin the ETag in
the ref, so later reads select the same version.

#### Prefetch settings

Prefetch limits are fixed. The old `RACER_WARM_*` and `RACER_PREFETCH_*`
settings are retired; the operator removes them from `racer-settings` on
upgrade.

#### Prefetch metrics

All prefetch metrics have a `priority` label.
`racer_prefetch_tickets_finished_total` also has `outcome`: `succeeded`,
`partial`, `failed`, or `cancelled`.

| Metric | Type | Meaning |
| --- | --- | --- |
| `racer_prefetch_requested_bytes_total` | counter | Logical bytes requested |
| `racer_prefetch_aligned_bytes_total` | counter | Page-aligned bytes requested |
| `racer_prefetch_already_resident_bytes_total` | counter | Bytes already present when planned |
| `racer_prefetch_queued_bytes` | gauge | Bytes waiting to be sent |
| `racer_prefetch_fetched_bytes_total` | counter | Bytes that started a new origin fill |
| `racer_prefetch_joined_bytes_total` | counter | Bytes that joined a fill in progress |
| `racer_prefetch_admitted_bytes_total` | counter | Bytes stored or already present |
| `racer_prefetch_failed_bytes_total` | counter | Bytes that failed |
| `racer_prefetch_demand_joins_total` | counter | Reads that joined a prefetch fill |
| `racer_prefetch_demand_wait_seconds` | histogram | Time from a read joining a prefetch fill to fill completion |
| `racer_prefetch_retries_total` | counter | Page retries |
| `racer_prefetch_deferrals_total` | counter | Owner "retry later" answers |
| `racer_prefetch_throttle_seconds_total` | counter | Time spent waiting on owner limits |
| `racer_prefetch_window_updates_total` | counter | Accepted ticket updates |
| `racer_prefetch_window_dropped_bytes_total` | counter | Bytes dropped from the wanted set by updates |
| `racer_prefetch_tickets` | gauge | Tickets on the node |
| `racer_prefetch_tickets_finished_total` | counter | Tickets that finished, by outcome |

### Second-sight disk retention

The default policy allows a currently owned page to persist on its first logical
read. A non-owned page becomes eligible after an independent reader observes it
within the recent history window. Retries and copy-only probes do not create
independent demand. Eligibility is determined before inserting the observation;
concurrent followers can qualify without promoting the first reader's own attempt.
Persistence remains best effort and only uses verified ciphertext. A skipped or
failed optional disk enqueue does not fail an otherwise valid read.

Each I/O worker has four rotating Bloom generations for page history. Reader
accounting uses exact operation-local interest tokens, retained across retries
and handoffs, rather than an approximate reader-history filter.
At the default period, observations remain for approximately 180-240 seconds.
History allocations round down to 32-byte units and do not exceed the node budget.
A budget too small for the final worker count fails startup rather than growing
implicitly. Bloom false positives can retain extra pages but cannot suppress
independent reader detection; history is never authorization or proof of integrity.

Bounded exact resident heat entries use the worker's disk page-index capacity plus
its pending-write queue capacity. Heat saturates at three and decays lazily by
one per 60 seconds, independently of history rotation. Current ownership adds a
soft eviction preference, not a pin; owned pages remain evictable. History and
heat are process-local hints, not checkpoint state. `disabled` restores owned-only
disk admission and neutral eviction scores; resource budgets, integrity checks,
and authorization still apply. Configuration values are validated even when the
policy is disabled.

[ClusterCache priority](#priority) runs before the score. Each eviction ranks a
bounded set of candidate pages, first by whether their cache is over share,
then by score, then by age. Candidates come first from the most over-share
caches, so an over-share page is normally evicted before any under-share page.
An under-share page can still go first when the over-share candidates are held.
An over-share page never replaces an under-share page in a full pending write
queue. Segment reclamation favors
segments that hold mostly over-share data; under-share pages in a recycled
segment are still lost. A non-owned page is not admitted when its cache is over
share and the worker has no free segments beyond the reserve. Owned pages are
always admitted. Held pages are never evicted.

Ownership hints are computed on demand from the current accepted placement.
Each lookup scores at most one pool of 256 members and keeps no cross-request
ranking cache.

Low-cardinality `racer_retention_*` metrics aggregate all I/O workers without page,
cache, or reader labels. Counters report logical observations, qualified
observations, persistence attempts, and accepted persistence attempts. Acceptance
does not prove a completed disk publication; use `racer_disk_publications_total`
for that. Gauges report set/total Bloom bits and tracked heat entries. Samples
refresh on each worker's health tick (normally every 100 ms), so a stalled worker
leaves its last sample visible. The aggregate is not an atomic node-wide snapshot.
Storage metrics use the same health-tick snapshots. `classification` has exactly
two values, `owned` and `nonowned`, sampled from the current ownership hint at
each event. This is an event-time classification, not the class at insertion,
proof of nonownership, or an exact current resident-class aggregate. Ownership
classification affects subsequent events only, never rewrites old counters.

| Metric | Meaning |
| --- | --- |
| `racer_disk_size_bytes{disk}` | Gauge of segment capacity assigned to Racer on this backing disk, including reserve segments |
| `racer_disk_used_bytes{disk}` | Gauge of reserved record bytes on this backing disk, including headers, tags, and alignment padding, until segment recycling |
| `racer_disk_class_publications_total{classification}` | Completed writer publications; excludes checkpoint restoration and deduplicated enqueue |
| `racer_disk_class_published_payload_bytes_total{classification}` | Logical page payload bytes in those publications |
| `racer_disk_class_segment_evicted_pages_total{classification}` | Victim mappings removed by bounded segment reclamation, including index-only segment reclamation |
| `racer_disk_class_segment_evicted_payload_bytes_total{classification}` | Logical payload bytes of those segment victims, not physical reclaimed disk space |
| `racer_disk_class_read_payload_bytes_total{classification}` | Logical page payload bytes returned successfully by StoreReader after framing and mapping checks |
| `racer_disk_pending_payload_bytes` | Total logical payload bytes owned by pending writes, including submitted writes until cleanup |
| `racer_disk_indexed_payload_bytes` | Total logical payload bytes in retained index mappings, including restored mappings |
| `racer_cache_disk_resident_bytes{cache}` | Gauge of logical payload bytes in retained index mappings for one ClusterCache, summed over workers |
| `racer_cache_disk_share_bytes{cache}` | Gauge of the ClusterCache's fair share of disk, summed over workers. Only published ClusterCaches have series; see [Priority](#priority) |
| `racer_retention_share_rejected_total` | Optional (non-owned) pages not written to disk because their ClusterCache was over its share and free segments were at the reserve |
| `racer_disk_publications_total` | Queued page writes that completed and were published to the disk index |
| `racer_dirty_discards_total` | Queued page writes (accepted persistence attempts) dropped without a publication, all reasons |
| `racer_dirty_discard_reasons_total{reason}` | The same discards split by reason, listed below |
| `racer_dirty_write_deferred_total` | Writes kept queued because no free segment or index entry could be reclaimed during a checkpoint |
| `racer_checkpoint_encode_nanoseconds_sum` | Total time spent validating and encoding periodic checkpoint cuts on the checkpoint helper thread. Segment reuse stays frozen on every worker for at least this long per cut |
| `racer_checkpoint_encode_nanoseconds_count` | Checkpoint cuts validated and encoded, including cuts later skipped as unchanged or rejected |
| `racer_free_segments` | Gauge of free segments, summed over workers, refreshed as writes complete |
| `racer_free_segment_target` | Gauge of the free segments reclamation keeps ready, summed over workers; see below |

Each worker's writer keeps up to 8 page writes in flight, submitting the next
queued page as each write completes. A periodic checkpoint holds back new
writes on a worker only until that worker has copied its snapshot. After that,
writes continue into free segments while segment eviction and reuse stay frozen
until the checkpoint is published. A write that finds no free segment or
index entry during that window is not discarded: the page stays queued, the
worker stops starting new writes, and it retries once the checkpoint finishes.
Each such deferral counts in `racer_dirty_write_deferred_total`. Outside a
checkpoint, a write that still finds no space after reclamation fails and is
discarded. Failed writes are logged at most once every 10 seconds per worker
with `stage=persist` and the cause.

Because a checkpoint freezes segment reuse, writes during that window can only
fill segments that were already free. Each worker therefore adapts how many
free segments it keeps ready (`racer_free_segment_target`). It starts at
the free-segment reserve, two segments. When a checkpoint ends, the target
becomes the reserve plus 1.5 times the free segments that checkpoint consumed.
If a write was deferred during it, the target doubles instead. Lower demand
lowers the target gradually, never below the reserve. The target is capped at
one eighth of the worker's segments, because free segments hold no cached
pages. Reclamation evicts whole low-value segments by metadata only: it copies,
reads, and trims nothing.

On raw devices, the part of each segment after its last whole page record is
unused (`racer_segment_tail_bytes`). See [Raw-device storage](#raw-device-storage)
for the arithmetic and the startup warning.

`reason` takes these values:

| Reason | Meaning |
| --- | --- |
| `displaced` | The writer queue was full, so a lower-ranked queued page made room for a new one |
| `memory_pressure` | A queued page's ciphertext or staging memory was reclaimed for other work, such as new fills |
| `owned_reclaim` | A queued optional page was dropped to make room for an owned page's persistence |
| `write_failed_no_space` | The write failed because no free segment was available after reclamation, or the filesystem holding a sparse slab file was full |
| `write_failed_index_full` | The write failed because no index entry was available after reclamation |
| `write_failed_io` | The write failed with a device or OS I/O error |
| `write_failed` | The write failed for any other reason |
| `superseded` | The write finished, but the page was removed, replaced, or its cache became unavailable first |
| `canceled` | A deadline, cancellation, or shutdown dropped the queued write |
| `cache_removed` | The page's ClusterCache was removed while the write was queued |

For per-disk utilization as a percentage, use:

```promql
100 * racer_disk_used_bytes / racer_disk_size_bytes
```

The `disk` label is `device:<by-id basename>` for raw devices and
`file:worker-<id>-slab-0.dat` for file-backed slabs. Workers sharing a device
contribute only their assigned segments. Size excludes device guards, unused
tails outside assigned segments, and unassigned capacity. Used bytes include
failed-write reservations and records whose index mappings were removed, until
their segments are recycled. These gauges measure Racer's reserved record space,
not filesystem allocation or whole-device fullness. Sealed segment tails and
free-segment reserves can require reclamation before utilization reaches 100%.
They are sampled after recovery and on each worker's health tick.

All payload byte metrics exclude AEAD tags, record headers, and alignment padding.
Victim counters exclude invalidation, replacement, cache removal, and pending-write
discards. A mapping is counted only by the removal path that actually evicts it.
Read bytes count repeated full-page reads, including internal/copy-only consumers;
AEAD tag validation happens later in fill. They measure disk-to-reader payload,
not authenticated client-delivered bytes, requested-range bytes, or device I/O.
Use their rates to compare disk reuse in benchmarks, not as client throughput.
The pending and indexed payload gauges are exact unclassified worker totals at sampling time, maintained
on lifecycle events without scanning all pages. A page can briefly count in both
while a published write is still pending cleanup. They are not physical allocation
or unique resident-byte totals, nor ownership-split gauges. Tracked heat entries
remain a separate measurement; persistence acceptance does not measure eviction.

### Topology capacity and version compatibility

Placement scores each lookup on demand over the cache's pool, which has at most
256 members. It keeps no cross-request ranking cache and has no cache-sized
memory budget.

Every pool is a full mesh over stable node IDs, independent of shares: every
member is a neighbor of every other, so a reader fetches each page directly
from an owner. **A pool holds at most 256 Racer nodes.** The default pool holds
every Racer node, meaning every Node that runs a Racer dataplane, so a cluster
with more than 256 Racer nodes must give its ClusterCaches a
`spec.nodeSelector` that selects at most 256 Racer nodes. The control plane
leaves a cache whose pool is larger out of the publication and logs
`ClusterCache <name> left out`; the operator counts selected Nodes that run a
Racer dataplane Pod and reports `PoolTooLarge` on its `RacerReady` condition;
and a dataplane that receives such a publication rejects it and logs
`stage=membership error=pool-too-large`. Nodes that share no pool do
not exchange pages. There are no relays: when the link to an owner is down,
the reader moves on to the page's next owner or the origin.

Publications with unchanged validated membership version and content reuse the
whole membership. New versions with identical node IDs share immutable graph
storage, including shares-only or metadata-only updates; changed IDs rebuild
the graph. Membership byte estimates are cached at construction and read in
constant time, but each snapshot's estimate includes the full shared graph.
Summing them, as the publication grace budget does, is conservative rather than
deduplicated allocation accounting.

Live control updates prepare membership off the I/O polling thread. The
publication store admits one unfinished preparation job with no queued backlog;
additional preparation is rejected as overloaded until it finishes. Canceling
the waiter or reaching its deadline does not interrupt a running CPU job or
free its admission slot. Preparation does not publish by itself. Shutdown joins
the owned job rather than detaching it, so cleanup may wait beyond the request
deadline: the join has no independent timeout. Bounded input and job count are
not a hard wall-clock shutdown guarantee.

Peer exchanges use peer wire version 6, which carries direct, fixed-page
exchanges only. The session handshake is the only place peers use Ed25519;
every later head is authenticated by the session MAC, which binds each response
to its request. Dataplanes do not negotiate the version and refuse other
versions, so mixed versions cannot exchange pages. **When upgrading, quiesce
traffic until all dataplanes run the same version.**

### Peer health

Each worker keeps one bounded health table for the peers it uses. It holds one
circuit per peer (consecutive failures and retry backoff), an adaptive
concurrency limit, and silence state. The configured node peer limits are split
evenly across workers, rounded up. A failure attributable to the peer opens its
circuit and halves its limit; an authenticated success closes the circuit and
restores one slot per `limit` completions or recovery interval. An authenticated
`Overloaded` answer closes the circuit without raising the limit. A peer with an
open circuit admits one probe at a time after its backoff; an abandoned probe
that sent traffic renews the backoff.

## Elected control plane

`racer` is both the cache daemon and the control-plane binary. There is
no `racer-controller` Deployment, image, or control Service. Pods elect control
seats with Leases named `racer-seat-0` through `racer-seat-15`. One seat also
holds `racer-primary` and commits membership, catalog, and keyring changes.

The first primary creates one cluster CA and stores its certificate and key in
the `racer-state` Secret. Every seat signs its control serving certificate and
the node certificates it issues with that CA. The primary Lease publishes the
CA certificate. Clients discover the seats through the Kubernetes API and
verify that a seat's certificate chains to the CA and names the seat's IP before
they send credentials. They try another seat if one is unavailable. The CA is
never rotated; it is valid for ten years from cluster creation.

During managed startup, election keeps running while enrollment and the first
goal state retry with bounded control requests. The pod stays unready while
waiting. The 30-second data request timeout does not limit
how long startup can wait for the control plane. SIGTERM stops startup.

```bash
kubectl -n unbounded-system get leases -l racer.unbounded-cloud.io/control=true
kubectl -n unbounded-system get daemonset racer
```

The `racer-state` Secret holds durable control state. Its UID is the cluster ID.
Do not delete, replace, or clear it to repair a running installation. The
operator creates it only for a new installation; it does not generate keys or
reconcile the runtime's state back to an empty manifest. Back it up securely.
Never log its data: it contains cache encryption keys and the cluster CA key.

When a new installation uses a new cluster ID, nodes automatically re-enroll
and delete their old managed enrollment state. This happens only after cluster
control checks that the live DaemonSet and ServiceAccount record the new ID.
Replacing the Secret alone does not pass this check.

Each cache has one active page key. Key rotation keeps the replaced page key as
a decrypt-only key, so cached pages stay readable for six more rotations (seven
readable page keys in total) before their key is dropped. Origin credential keys
are replaced without a decrypt-only history. State record version 2 replaced
per-seat issuer roots with the cluster CA. When the primary finds a record from
an older release, it discards it and starts the control state fresh under the
same cluster ID: a new cluster CA and new cache keys, committed under its own
term. Older releases refuse the newer record, so they cannot write over it. A
record from a newer release still fails closed. See [Upgrading](#upgrading).

Seats publish only committed state. A primary change preserves publication and
keyring counters. Losing serving authority withdraws the seat rather than
allowing an isolated former primary to keep writing. API access is needed for
new elections and for confirming authority; an API outage is not permission to
reset state or mint a new cluster.

Every dataplane pod can become a control seat and therefore has the Kubernetes
permissions needed for that role. Lease ownership is a coordination rule, not
an RBAC boundary. Every dataplane pod can read `racer-state`, and with it the
cluster CA key, so it can issue a certificate for any node. Treat compromise of
a privileged dataplane node as compromise of Racer's cluster-wide control state,
node identities, and cache keys.

Allow dataplane-to-seat HTTPS on port 8443. Preserve peer traffic, diagnostics,
DNS, and Kubernetes API access. NetworkPolicy behavior depends on the CNI,
especially with host-network Pods.

The operator, not the dataplane, serves the object sidecar admission webhook,
on every operator replica behind the `unbounded-operator-webhook` Service on
port 443 (container port 9445). It keeps the webhook's serving CA in Secret
`unbounded-operator-webhook-cert` and sets the configuration's caBundle. Allow
API-server-to-operator traffic on port 9445.

The control protocol keeps its existing byte limits: 64 KiB for bootstrap,
768 KiB for keyring bundles, and 64 MiB for publications. These are document
limits, not process memory limits.

### Operator-managed dataplane

When any `ClusterCache` exists, the operator installs DaemonSet `racer`
with its ServiceAccount, restricted RBAC, election Leases, initial state Secret,
the webhook configuration, and ConfigMap `racer-settings`. The ConfigMap is seeded
only when absent. The DaemonSet uses the operator's registry and tag and imports
the ConfigMap with `envFrom`. A pod-template annotation carries its payload hash,
so edits roll out.
Existing resources with these names that the operator did not create are not
adopted; reconciliation fails until they are removed. Deleting the last
`ClusterCache` leaves the dataplane and its durable control state installed.
The operator still checks the admission guards. If they drift or disappear, it
revokes dataplane permissions and repairs the guards. It restores permissions
only when a cache exists again.

Earlier releases named these objects `racer-dataplane`, with ConfigMap
`racer-dataplane-config`. On upgrade the operator seeds `racer-settings` from
`racer-dataplane-config`, renaming `RACER_DATAPLANE_NVIDIA` to `RACER_NVIDIA`.
Once the new DaemonSet is applied, it deletes the old objects it created: the
DaemonSet, ServiceAccount, RBAC, and ConfigMap first, then the old admission
policies. Old and new Pods may run side by side briefly. It leaves alone any
old-named object it did not create.

Set `RACER_CONTROL_SEATS` in `racer-settings` to `auto` (the default) or
an integer from 1 to 16. `auto` runs 2 seats for up to 64 members, 3 for up to
2,304, and then `ceil(sqrt(members) / 16)` up to 16. It adds seats as soon as the
cluster grows, but removes them only once 25% more members would still need
fewer. The active count cannot exceed the eligible node count.
For example, to request three seats:

```bash
kubectl -n unbounded-system patch configmap racer-settings \
  --type merge -p '{"data":{"RACER_CONTROL_SEATS":"3"}}'
```

Workload overrides may target `{component: racer, kind: DaemonSet}` to set, for
example, `nodeSelector`, tolerations, `updateStrategy`, annotations, resources, or
additional container `env` entries. A `RACER_*` entry must be one of the
settings listed under [Environment variables](#environment-variables), with a
literal value; see [workload overrides](workload-overrides.md). Overrides cannot change or remove the
operator-wired `env` entries, `envFrom`, volumes, or service account of the
`dataplane` container. Set the seat count through the ConfigMap, not an override.

The operator wires Pod identity through the downward API and mounts two tokens:
an API-audience token for Kubernetes and a `racer-control` token for enrollment.
Automatic ServiceAccount token mounting remains disabled. Node identity comes
from verified enrollment and local recovery, not a caller-supplied Node UID.

Managed dataplanes bind every listener to the Pod IP at fixed ports: peer 8082,
diagnostics 9090, and control 8443. Standalone control with a
static endpoint is for tests only.

### Membership and credential reconciliation

Membership uses Nodes and live Pods owned by the current managed DaemonSet UID.
The Pod report supplies capacity, which sets shares, and NICs unless an
administrator Node annotation overrides them. ClusterCache UIDs remain cache identities; their names determine
the local socket paths.

Seats authenticate enrollment with TokenReview and live Pod, ServiceAccount,
DaemonSet, and Node checks. Node private keys stay on the node. Cache keys are
rotated without resetting version counters. Seats renew their serving
certificates in place, since clients trust the CA rather than a pinned
certificate. Keep node clocks synchronized.

A node certificate is accepted only when it is an Ed25519 leaf, not a CA, with
key usage of exactly digitalSignature, extended key usage of exactly
clientAuth, and exactly one URI SAN `spiffe://<cluster>/node/<node>`, chained to
the cluster CA. Its lifetime is cut to the earliest NotAfter in the chain and
the CA. Seats and dataplanes apply the same rule.

## Diagnostics and metrics

| Dataplane HTTP path | Use |
|---------------------|-----|
| `/healthz` | Process liveness |
| `/readyz` | Serving readiness, including usable admission |
| `/metrics` | Prometheus metrics, including `racer_ready` and `racer_live` |
| `/debug/membership` | Applied membership state |
| `/debug/failures` | Bounded failure diagnostics |
| `/debug/aead`, `/debug/decrypt-failures`, `/debug/send-tag` | Bounded crypto and tag check failure details |
| `/debug/terminal` | Bounded final-outcome records |
| `/debug/hardware` | Live JSON report of block devices, RDMA devices, and Racer's claimed disks and RDMA rails |
| `/debug/config` | JSON of the effective startup sizing: I/O workers, crypto helpers, memory cap and its source, node-wide byte budgets, connection ceilings, and file descriptor limits |
| `/debug/pprof/profile?seconds=30` | Opt-in native CPU profile |

The former `/debug/admission-final`, `/debug/candidate-final`,
`/debug/gate-events`, and `/debug/flight-expiry` endpoints are removed. Their
forensics are now `tracing` events on stderr: `RACER_LOG=debug` enables flight
expiry, candidate-final, and admission-final events, and `RACER_LOG=trace`
also enables per-gate events. They use the same `racer: stage=...` format as
other dataplane logs. The default `info` level leaves them disabled.

`/metrics` is sent with chunked transfer encoding, so its size grows with the
cache catalog without a fixed limit. Counters wrap at 2^64; Prometheus treats
the wrap as a counter reset.

`/debug/hardware` reads sysfs on every request. It never opens block devices.
The read runs on a helper thread, so a slow read does not delay health checks.
Values it cannot read are `null`, and section failures are listed in `errors`.
It returns 503 `response_too_large` if the JSON does not fit in one response
(about 64 KiB), or if discovery exceeds its fixed working-memory budget, which
can happen on hosts with very many block or RDMA devices. Attribute files
larger than 4 KiB are reported as `null`. Only one report is built at a time: a request made while another
is still running returns 409 `busy`. A report that takes longer than 5 seconds
closes the connection without a response. In managed workloads, read it through the API server pod proxy.
This needs RBAC `get` on `pods/proxy`:

```sh
kubectl get --raw "/api/v1/namespaces/<namespace>/pods/<pod>:9090/proxy/debug/hardware"
```

CPU profiling is disabled by default. Set the dataplane environment variable
`RACER_PPROF_ENABLED=true` to enable it; only the exact values `true` and `false`
are accepted. Use `GET /debug/pprof/profile` on the existing diagnostics listener.
The optional `seconds` parameter defaults to 30 and must be an integer from 1 to 60.
Duplicate or unknown parameters return 400. Other methods return 405. Disabled
profiling returns 404, a concurrent capture or download returns 409, and unavailable
native sampling or denied perf permissions return 503 with a fixed error code.

The response is a raw pprof protobuf download, capped at 16 MiB. Capture and download
share a deadline of the requested duration plus 15 seconds, at most 75 seconds.
Headers still have a two-second deadline. One helper performs CPU sampling and
encoding; metrics and health remain available during capture. Profiling uses one
process-wide diagnostic memory reservation (192 MiB, including the output), not a
16 MiB charge on every worker's request-context quota. This reservation is not a
strict process RSS limit. Two extra diagnostic reactor slots and their bookkeeping
are reserved. The enabled per-worker queue floor is ten slots instead of eight;
small configured budgets can reduce worker count or fail startup. Profiling does
not increase configured request or queue budgets automatically.
Shutdown stops new captures, requests cancellation early, and waits for helper cleanup.
Socket resets and full hangups cancel capture. A TCP FIN alone cannot distinguish a
disconnected client from a client that closed only its write side, so capture can
continue until completion or the bounded deadline in that case.

Profiles can contain process addresses and executable paths. This endpoint has no
authentication and uses the existing listener: localhost for the bare binary, but
the Pod IP in managed workloads. Restrict network access before opting in. Do not
expose profiles publicly or grant broad container privileges just to bypass a perf
permission error.

This endpoint captures native CPU samples only, not heap or goroutine profiles.
For a standalone listener, save and inspect a profile with the matching binary:

```sh
curl --fail --max-time 75 'http://127.0.0.1:9090/debug/pprof/profile?seconds=30' -o profile.pb
go tool pprof -top ./racer profile.pb
```

Keep the exact binary and its debug information for symbol resolution. Userspace
frames outside the recorded executable mappings keep their raw address with an
unknown mapping. They do not discard the profile or receive an invented mapping.
Profile comments count unknown locations, frame references, and affected
aggregated samples; these are not CPU-time or lost-sample counts. A changed
executable mapping snapshot still rejects capture with `mapping_changed`.

Native capture requires kernel perf access; the endpoint does not change host perf
settings, container capabilities, or seccomp policy. Release builds retain frame
pointers even when profiling is disabled, which can slightly affect CPU performance.

Monitor `racer_requests_total`, `racer_request_errors_total`, `racer_overloads_total`,
and per-tier `racer_*_lookup_hits_total` / `racer_*_lookup_misses_total`. Page-source events
are not request counts or byte rates. A scrape is not readiness. Restrict diagnostics
network access, especially with host networking.

`racer_delivery_bytes_total` counts every body byte delivered to clients.
Every body byte is sent directly from its page, so
`racer_delivery_direct_bytes_total` reports the same count.

Each I/O worker keeps a pool of page buffers for ciphertext copies, disk
reads, and plaintext. Its series are node-wide sums, updated about once per
second:

| Metric | Type | Meaning |
|--------|------|---------|
| `racer_buffer_pool_entries` | gauge | Idle buffers kept for reuse, warm or cold |
| `racer_buffer_pool_bytes` | gauge | Warm idle buffer bytes kept for reuse, charged to the `pool` admission class |
| `racer_buffer_pool_in_use_bytes` | gauge | Pooled buffer bytes checked out now |
| `racer_buffer_pool_target` | gauge | Bytes of buffers, in use and idle, the pools size themselves to |
| `racer_buffer_pool_cold_bytes` | gauge | Idle buffer bytes whose memory was returned to the kernel but whose mappings are kept for reuse; not charged |
| `racer_buffer_pool_hits_total` | counter | Buffers taken from idle storage |
| `racer_buffer_pool_misses_total` | counter | Buffers that needed new memory (an `mmap` for page-sized buffers) |
| `racer_buffer_pool_cold_hits_total` | counter | Hits that reused a cold buffer and so faulted its memory back in |
| `racer_buffer_pool_rejects_total` | counter | Returned buffers freed instead of kept (an `munmap` for page-sized buffers) |
| `racer_buffer_pool_trimmed_total` | counter | Idle buffers released because demand fell or memory is under pressure |
| `racer_buffer_pool_unpooled_total` | counter | Buffers that could not be pooled because every size class held idle buffers of other sizes; each is also a miss |
| `racer_worker_buffer_pool_bytes` | gauge | `racer_buffer_pool_bytes` per worker, labeled `worker` |

Each pool sizes itself to its recent demand: it keeps the most buffers in use
at once over the last hold time (1 s for small buffers, about 2 s for 16 MiB
pages), and releases the rest a step at a time once demand stays lower for that
long. Released page buffers first go cold, and are unmapped after four more hold
times unused. Under `Elevated` memory pressure a pool keeps at most one idle
buffer above what is in use; under `Critical` it keeps none and frees returned
buffers. The `racer_staging_pool_*` series follow the same rules for disk-write
staging, without the cold stage.

While load is steady, misses, cold hits, and rejects should stay flat. Misses
and cold hits that rise with each burst mean bursts come further apart than the
hold time. Rising rejects mean idle buffers do not fit the `pool` class budget,
which equals the worker's ciphertext budget. A rising
`racer_buffer_pool_unpooled_total` means more buffer sizes are in use at
once than a worker's pool has size classes.

A failed client request also counts in one of
`racer_request_errors_overloaded_total`, `racer_request_errors_unavailable_total`,
`racer_request_errors_deadline_total`, `racer_request_errors_cancelled_total`, or
`racer_request_errors_other_total`, by the first error it reported, and each I/O
thread logs at most one `stage=client-request state=failed` line every 10 s
(with the number suppressed since). `/debug/terminal` keeps the details.

Page hedging and provider selections are removed. Their metrics are gone:
`racer_page_hedges_{started,won,suppressed}_total`,
`racer_page_hedge_duplicate_reserved_bytes_total`,
`racer_fill_hedge_nanoseconds_{count,sum}`, the `direct_http` reason of
`racer_rdma_plan_http_total`, `racer_successor_{hints,deferrals}_total`,
`racer_orphan_notices_total`, `racer_orphan_offers_{sent,delivered,failed,noted}_total`,
and the `rank0_overdue` reason of `racer_origin_walk_reasons_total`.
`/debug/failures` no longer reports `hedge_history_unavailable`.

`racer_origin_fills_total` counts pages this node fetched from origin and published.
`racer_origin_walk_reasons_total{reason}` splits the fills that a candidate walk authorized
by what the walk learned from the page's rank 0 owner:

| `reason` | Meaning |
|----------|---------|
| `rank0_self` | This node is the page's rank 0. |
| `rank0_miss` | Rank 0 answered that it holds no copy of the page. |
| `rank0_failed` | Rank 0 answered that its own acquisition failed. |
| `rank0_shed` | Rank 0 shed the probe with an authenticated `Overloaded`. |
| `rank0_unreachable` | The exchange with rank 0 failed: no route, a connection failure, or an unsigned `Unavailable`. |
| `rank0_unusable` | Rank 0's copy could not be used. |
| `rank0_stale` | Rank 0 was behind this node's membership. |
| `rank0_not_asked` | The walk never probed rank 0. |

An owner above rank 0 whose probe of rank 0 times out, or is refused for load, or
finds rank 0's fetch running, leaves the fetch to rank 0 and fails the attempt so the
caller retries. It asks origin itself only once this node holds rank 0 silent (rank 0
left a ping unanswered), after which its probes of rank 0 fail at once. There are no
successor hints, orphan notices, rank-0 watches, or lineage grants. On a cluster
where every node owns every page, most fills on a node that is not rank 0 should be
`rank0_miss`. A large `rank0_unreachable` count means pages that rank 0 may hold went
to origin.

A peer connect that fails because this node ran out of a local resource is load,
not an unreachable peer: `EADDRNOTAVAIL` (no free ephemeral port toward that peer,
usually because closed connections still sit in `TIME_WAIT`), `EADDRINUSE`,
`EMFILE`, `ENFILE`, `ENOBUFS`, `ENOMEM`, and `EAGAIN` fail the probe `Overloaded`,
so the walk retries the owner later instead of counting it `rank0_unreachable`
and asking origin. `racer_peer_connect_local_exhausted_total` counts these connects.
`/debug/failures` keeps the original errno at `stage=PeerCheckout`.

A peer page body that is already arriving over HTTP when this worker's ciphertext
budget is full waits for budget, polling every 1 ms for up to 250 ms (at most a
quarter of the time left in the request), instead of failing at once. Failing
would close the connection mid-body and leave its port in `TIME_WAIT`.
`racer_peer_receive_ciphertext_waits_total` counts bodies that waited and
`racer_peer_receive_ciphertext_wait_granted_total` those that then got budget.
A page the peer already wrote over an RDMA link waits for budget the same way, and
the connection that carried its authenticated completion returns to the pool even if the
wait runs out.

`racer_peer_connection_closes_total{reason}` counts peer connections this node, as the
requester, closed instead of returning to its pool. Each close leaves a local port in
`TIME_WAIT` toward that peer for 60 s, so a sustained rate near the ephemeral port range
divided by 60 exhausts ports (`racer_peer_connect_local_exhausted_total`). `reason` is
`abandoned` (the exchange was dropped mid-flight, such as a lost race or a read whose
client went away), `canceled`, `deadline`, `overloaded` (local admission refused a
response already on the wire), `peer_close` (the peer answered `Connection: close`),
or `error` (any other failure after the request was sent). An exchange that fails
before sending its request, or after a complete bodiless answer such as a peer's
`Overloaded`, keeps its connection and is not counted. Idle connections closed after
30 s unused are not counted.

The diagnostics listener uses port 9090 by default.
Persist scrape configuration on workload templates or supported overrides, not only live Pods.

### GPU metrics

`/metrics` also reports `gpu-read` state. Labels have fixed values or come
from the GPUs the dataplane found.

| Metric | Type | Meaning |
|--------|------|---------|
| `racer_gpu_read_requests_total{outcome}` | counter | `gpu-read` requests by how the dataplane opened them: `gpu` (imported on a GPU; the read can still fail later), `not_enabled` (501, `gpu-read` is off), `wrong_device` (501, the memory is on a GPU the dataplane cannot use, or the `Racer-Gpu-Uuid` header names a GPU it did not find), `busy` (503), `invalid` (400), or `failed`. Requests the parser rejects before it knows the mode are not counted. |
| `racer_gpu_read_request_nanoseconds_sum`, `racer_gpu_read_request_nanoseconds_count` | counter | Time from the start of delivery to the final frame, and the count, of successful `gpu-read` requests. See [Host reads](#host-reads). |
| `racer_gpu_read_first_page_nanoseconds_sum`, `racer_gpu_read_first_page_nanoseconds_count` | counter | Time from the start of delivery to the first page being ready, and the count, of `gpu-read` requests that reached their first page. |
| `racer_gpu_enabled` | gauge | 1 when `gpu-read` is on and found a usable GPU, else 0. |
| `racer_gpu_standby` | gauge | 1 while `auto` mode waits for the first `gpu-read` before it touches a GPU, else 0. |

The rest are reported only when `racer_gpu_enabled` is 1:

| Metric | Type | Meaning |
|--------|------|---------|
| `racer_gpu_executor_queued{ordinal}` | gauge | Pages queued or running on the GPU's executor. |
| `racer_gpu_read_pages_total` | counter | Verified pages copied from host memory into GPU memory. |
| `racer_gpu_executor_queue_full_total` | counter | Pages refused because their GPU's executor queue was full. The read fails as overloaded. |
| `racer_failed_verdicts_dropped_total` | counter | Failed host-read verdicts lost because the owner worker was far behind. The owner keeps serving the rejected copy, so a nonzero value means corrupt copies may stay eligible. |
| `racer_gpu_open_requests` | gauge | `gpu-read` requests that hold GPU resources now. |
| `racer_gpu_leaked_resources` | gauge | GPU resources leaked on purpose after a failed release. |

## Upgrade and recovery

Keep the operator, dataplane, SDK, and origin adapters on matching
versions from the same Unbounded release. Keep cluster identity, version counters,
credentials, and node identity state. Do not delete them to force a fresh start.
Cached bytes are disposable; this installation state is not. Deleting and
recreating a ClusterCache creates a new cache identity, even with the same name.

The move from `racer-controller` to elected dataplane seats is a cold-cache alpha
upgrade. Quiesce traffic and let the operator retire the old authority before
the new one starts. Do not run old and new controllers together. Checkpoint
recovery rejects the previous format and a different cluster ID rather than
restoring entries under unrelated keys. Origins must remain available while
caches refill. Never clear raw-device guards or unrelated host files as part of
this upgrade.

### Upgrading

Upgrade by updating the operator; it renders the new dataplane DaemonSet. Most
releases roll the dataplane one Pod at a time. A release that changes how
dataplanes share the control plane (the control state record, keyring,
control wire schema, cluster CA, or seat Leases) raises the protocol epoch the
operator stamps on the Pod template as `unbounded-cloud.io/racer-protocol-epoch`.
Pods without it, such as v0.27.0 Pods, belong to an earlier epoch.

When dataplane Pods of an earlier epoch remain, the operator does a cold
cutover with no manual step:

1. It applies the new DaemonSet and waits until the DaemonSet controller has
   observed it.
2. It deletes every dataplane Pod of an earlier epoch at once, whatever the
   DaemonSet `updateStrategy` (including a workload override). The DaemonSet
   recreates them from the new template.
3. The new Pods wait until the old seat and primary Leases are released or
   expire, elect a primary, and become ready.

The decision is read from the live DaemonSet and Pods on every pass, so an
operator restart or leader change during the cutover finishes it. Later
releases of the same epoch keep the rolling update. The operator needs `delete`
on Pods in its namespace for this.

Expect a Racer outage from the old Pods' termination until the new primary is
elected and seats are ready, usually under a minute (the old Leases last 30
seconds when a Pod cannot release them). The cutover discards the control state of the
earlier release: the new primary replaces the `racer-state` record with a
fresh cluster CA and fresh cache keys under the same cluster ID, so cached
pages and checkpoints are lost and caches refill from origins. Nodes enroll
again with the new CA.

The operator refuses migration if the old `racer-config` requests a non-default
peer port, a diagnostics port, host networking, a pod-network node split, or a
non-default `RACER_NVIDIA`. Managed ports are now fixed at 8082 and
9090. Review and remove these old settings before migration; use a DaemonSet
override for host networking and set `RACER_NVIDIA` in
`racer-config`. The operator does
not silently discard them or stop the old controller first.

The operator writes `racer-settings` only when it is absent, so upgrades keep
existing values. It removes keys that earlier releases accepted, such as the
slab, segment, budget, and listener keys, because the dataplane now sizes and
places them itself. The DaemonSet rolls only after the cleaned ConfigMap is
saved. Nodes whose slab or segment size changes as a result start cold; to
limit how many nodes are cold at once, set the DaemonSet `updateStrategy` with
a workload override first.

Once every Pod runs this release, a cluster whose nodes have different amounts
of cache storage switches from equal placement weights to weights that follow
capacity, and pages move between nodes once. The operator no longer sets the
listener, path, and token variables that the dataplane now derives, so do not
pin the dataplane image to an earlier release with a workload override.

Expect a cold cache after changing device layout,
worker count, or storage geometry. Recovery does not scan payloads to rebuild
the cache. Make sure origins can serve the resulting misses.

## Go SDK

The Go SDK is `github.com/Azure/unbounded/pkg/racersdk`. Its
[package documentation](https://pkg.go.dev/github.com/Azure/unbounded/pkg/racersdk)
is the complete SDK reference, including configuration, the copy and no-copy read
paths, the origin contract, and error handling. The SDK does not provision caches
or origins.

### Prefetch

The Go SDK wraps the [prefetch API](#prefetch):

```go
func (c *Client) Prefetch(ctx context.Context, id string, spec PrefetchSpec) (PrefetchStatus, error)
func (c *Client) PrefetchStatus(ctx context.Context, id string, opts StatusOptions) (PrefetchStatus, error)
func (c *Client) CancelPrefetch(ctx context.Context, id string) (PrefetchStatus, error)
func (c *Client) ListPrefetches(ctx context.Context) ([]PrefetchStatus, error)
func SplitPrefetch(id string, spec PrefetchSpec, maxRefs, maxBodyBytes int) []PrefetchPart
func (c *Client) NewPrefetchWindow(id string, spec PrefetchSpec) *PrefetchWindow
func (w *PrefetchWindow) Update(ctx context.Context, refs []PrefetchRef) (PrefetchStatus, error)
func (w *PrefetchWindow) Reset(ctx context.Context, refs []PrefetchRef) (PrefetchStatus, error)
```

`PrefetchSpec.TTL` is rounded up to whole seconds; `0` uses the server default.
`PrefetchRef.Length` `0` means to the end of the object. `PrefetchStatus.Created`
is true when the `PUT` created the ticket. A rejected request returns
`*PrefetchError` with `Status`, `Code`, `Message`, and `RetryAfter`. It matches
`ErrInvalidRequest` for `400` and `413`, `ErrNotFound` for `404`, and
`ErrUnavailable` for `429` and `503`.

With an existing `client`, `ctx`, and object `key`:

```go
status, err := client.Prefetch(ctx, "epoch-17", racersdk.PrefetchSpec{
    Refs: []racersdk.PrefetchRef{{Key: key}},
})
if err != nil {
    return err
}
status, err = client.PrefetchStatus(ctx, "epoch-17", racersdk.StatusOptions{
    Wait: 30 * time.Second,
    Refs: "failed",
})
if err != nil {
    return err
}
// PARTIAL or FAILED: inspect status.Refs. Reads still work through normal fills.
```

`SplitPrefetch` splits a large spec into parts that fit the server's ref and
body limits. Zero limits use the defaults (16,384 refs, 4 MiB). Part ids are
`<id>.<n>`, counting from 0.

`PrefetchWindow` keeps one rolling ticket. `Update` increments the sequence and
`Reset` increments the generation and sets the sequence to 0. A failed call does
not roll the position back.

```go
window := client.NewPrefetchWindow("reader-0", racersdk.PrefetchSpec{Priority: "high"})
if _, err := window.Update(ctx, nextRefs); err != nil {
    return err
}
```

The Python client in `clients/python/racer` has the same calls:
`prefetch(id, spec)`, `prefetch_status(id, wait=None, coverage=False,
refs=None, cursor=None)`, `cancel_prefetch(id)`, `list_prefetches()`,
`split_prefetch`, `PrefetchWindow` (`update` and `reset`), and `PrefetchError`
(`status`, `code`, `message`, `retry_after`).

```python
import racer

client = racer.Client(cache="artifacts")
client.prefetch("epoch-17", racer.PrefetchSpec(refs=[racer.PrefetchRef(key=key)]))
status = client.prefetch_status("epoch-17", wait=30, refs="failed")
```

| Socket | Path |
|--------|------|
| Client | `/run/racer/<name>/client/socket` |
| Origin | `/run/racer/<name>/origin/socket`, mode `0600`, in a dataplane-created directory owned by UID/GID 65532 with mode `0700` |

For tests, `github.com/Azure/unbounded/pkg/racersdk/racersdktest` runs a
noncaching fake Racer. It does not test distributed or RDMA behavior.

## Client socket mount

Pods that talk to the dataplane socket directly, such as the Python client,
opt in with a label. The admission webhook then mounts the cache's client
directory read-only and tells the app where the socket is.

| Key | Meaning |
|-----|---------|
| Label `racer.unbounded-cloud.io/client-socket: enabled` | Turns on the mount |
| Annotation `racer.unbounded-cloud.io/client-cache` | ClusterCache name. Required |
| Annotation `racer.unbounded-cloud.io/client-containers` | Optional comma-separated init or app container names. Default: every init and app container, except the injected `racer-object` sidecar |
| Annotation `racer.unbounded-cloud.io/client-socket-injected` | Set by the webhook to the cache name; do not edit |

Each selected container gets:

- `/run/racer/<cache>/client` mounted read-only at the same path. A read-only
  mount still allows `connect` and `sendmsg` on the socket.
- `RACER_SOCKET=/run/racer/<cache>/client/socket`.

Init containers, including native sidecars (`restartPolicy: Always`), get the
same mount, so an init container can fetch through the socket before the app
starts. The pod is placed on Linux nodes without the `exclude` label, like sidecar pods.
The hostPath type is `Directory`, so the pod waits until the dataplane has
created the cache directory. Host networking is allowed.

This label works alone or with `object-sidecar`. When both name the same cache,
the pod gets one shared volume. The webhook rejects the pod when the cache name
is missing or invalid, when a listed container does not exist, or when a
container already sets `RACER_SOCKET` or mounts that path.

## GPU reads

GPU reads let a client on the node read an object straight into its own NVIDIA
GPU memory. They need:

- A dataplane image built with the `cuda` feature. The released `racer` image
  is, so no setup is needed. It runs on nodes without GPUs too. An image built
  with `--build-arg RACER_NATIVE_CUDA=false` has no GPU reads.
- An NVIDIA node set up by the unbounded agent, which installs the NVIDIA
  container runtime and a CDI spec.
- `RACER_ENABLE_GPU` in `racer-settings`. `auto`, the default, does
  not touch any GPU until a client sends the first `gpu-read`. Only then does
  the dataplane load the CUDA driver, look for GPUs, and turn GPU mode on, or
  off if it finds no usable GPU. It does not try again until the pod restarts.
  `true` sets up the GPUs at startup and makes startup fail when there is no
  usable GPU. `false` turns it off.

When it sets up the GPUs, the dataplane logs each GPU it finds: ordinal, UUID,
PCI address, NUMA node, compute mode, and whether it can use it. It skips GPUs
in `EXCLUSIVE_PROCESS` or `PROHIBITED` mode. One coordinator thread loads the
driver, discovers GPUs, and imports client allocations, and one executor
thread per GPU copies pages into them. At most 256 GPU reads run at once; more
get 503.

The CPU verifies and decrypts every page exactly as for a host read or a plain
`GET`, then copies the verified plaintext into the client's GPU allocation.
This covers pages already plaintext in memory, pages fetched from an origin or
peer, and pages read from local disk. There is no GPU decryption, no direct
disk-to-GPU path (GPUDirect Storage), and no GPU-to-GPU ciphertext sharing.
The GPU sees only verified plaintext.

A GPU read fetches its whole range window directly, so more reads in flight
from the client keep more page fetches in flight.

The dataplane does not request `nvidia.com/gpu`. It is privileged, so it
already sees `/dev/nvidia*`. It only needs the host driver libraries.
`RACER_NVIDIA` in `racer-settings` controls how it asks for them.
The operator reads it and changes the DaemonSet:

| `RACER_NVIDIA` | Behavior |
|----------------|----------|
| `env` (default) | Sets `NVIDIA_VISIBLE_DEVICES=all` and `NVIDIA_DRIVER_CAPABILITIES=compute,utility` on the dataplane container. The NVIDIA runtime injects the driver libraries. Other runtimes ignore these variables, so nodes without NVIDIA are not affected |
| `cdi` | Everything `env` adds, plus the Pod annotation `cdi.k8s.io/racer: nvidia.com/gpu=all`. containerd fails to create the container on any node that cannot resolve this CDI device, so use it only when every dataplane node has an NVIDIA CDI spec |
| `off` | Adds neither the variables nor the CDI annotation. Without driver libraries there is no GPU |

On nodes set up by the unbounded agent, the NVIDIA runtime is the default
containerd runtime and runs in CDI mode, so `env` is enough there. These env
entries are operator wiring: workload overrides cannot change them.

### Testing on GPUs

Regular CI has no GPU. It compiles the GPU crate's native and simulation
backends and runs the simulation tests. On a machine with an NVIDIA driver and
Rust, run:

```sh
make racer-gpu-test
```

This runs the hardware tests in `cmd/racer/gpu/tests/hardware.rs`: driver
load, device discovery, import of an exported client allocation, host-to-GPU
copies, fences, callbacks, and pinned host memory. It fails when no GPU is
found; pass `RACER_GPU_TESTS=1` to skip instead.

Next it runs the dataplane's GPU tests (`gpu::hardware::` in the `racer`
crate, built with the `cuda` feature): CPU-verified plaintext copies into an
exported allocation and a `gpu-read` over the client socket from origin,
memory, and disk, including its latency metrics.

It then runs the Python tests marked `gpu` in a separate virtual environment
(`tmp/racer-python-gpu-venv`) with torch from `RACER_TORCH_INDEX` (CUDA 12.8
wheels by default): Racer GPU allocations, exports, pinned host buffers,
`read_into_gpu` in each delivery mode against a fake dataplane, and the vLLM
loader reading safetensors into CUDA and CPU tensors. Without torch with CUDA
these fail; pass `RACER_GPU_TORCH=1` to skip them instead. To also test
`gpu-read` end to end from the Python client, set `RACER_GPU_E2E_SOCKET` to a
running dataplane's client socket and `RACER_GPU_E2E_KEY` to the hex key of an
object it can serve (`RACER_GPU_E2E_METADATA` and
`RACER_GPU_E2E_AUTHORIZATION` are optional). Without the socket, that test is
skipped; set `RACER_GPU_E2E=require` to make it a failure.

The `racer gpu` workflow (`.github/workflows/racer-gpu.yaml`) runs this target
nightly and on demand. It runs only when the repository variable
`RACER_GPU_RUNNER` holds the GPU runner labels as a JSON array, for example
`["self-hosted", "linux", "gpu"]`.

See [Load vLLM models from Racer]({{< relref "guides/racer-vllm" >}}).

## RDMA

RDMA is optional per hop. Peers need the same **nonempty Site**, the page's selected rail
in both published NIC lists, enabled native resources, and compatible local devices.
Different/missing Sites or unavailable rails retain HTTP, without remapping the page.
Site uses only `unbounded-cloud.io/site`, not `net.unbounded-cloud.io/site`. It does not
change placement; in-flight snapshots mean label changes are not immediate revocation.

| `RACER_ENABLE_RDMA` | Behavior |
|---------------------|----------|
| `auto` (default) | Reserve native resources only with usable startup hardware; otherwise HTTP-only until restart |
| `true` | Reserve native capacity even without startup hardware, allowing later discovery to activate devices |
| `false` | Disable native RDMA |

Release images include native verbs support; discovery/provider failures retain HTTP.

### RDMA page timeout

A page whose grant or write fails or does not finish within
5 s goes over HTTP in the same exchange, so it does
not use up one of the page's retries. There is no in-band release: the
receiver revokes the grant at its deadline, so a write that lands after
revocation may break the link.
`racer_rdma_page_timeouts_total` counts grants and writes that ran out of
that time.

Native activation registers the fixed page-buffer pool within 5 s plus 1 s per
GiB of the pool. When it fails, the dataplane logs
`stage=rdma-activation state=failed`, counts `racer_rdma_activation_failures_total`,
reports no RDMA rails (so peers stop planning RDMA to it), and retries; it
advertises its rails again once activation succeeds. `racer_rdma_active` is 1
while rails are active, and `racer_rdma_free_buffers` counts free page buffers
across the active rails. The pool is sized once at activation from
`RACER_REGISTERED_BYTES`; it never grows, shrinks, or reaps blocks while the
process runs.

`racer_rdma_receive_buffer_hold_nanoseconds_sum` and `_count` time each received
page's buffer from its grant until it returns to the pool. A received page is
copied out of its buffer before it is decrypted, delivered, or persisted, so
divide the sum by the count: a hold well above the sender's send time means
something still pins received buffers, and the pool then limits receive rate.
`racer_rdma_http_fallback_total` counts pages that planned RDMA but went over
HTTP; `racer_rdma_fallback_no_link_total` and `racer_rdma_fallback_grant_total`
split out the two common reasons: no ready link to the peer yet, and a grant that
failed. `racer_rdma_fallback_grant_overloaded_total` counts the subset of grant
failures that found every page buffer of the rail, or every grant slot of the
link, in use; for page requests it should stay near 0, since those push back
instead. A receiver whose grant finds no free slot on its chosen rail first tries
the peer's other ready rails on the same NUMA node, then waits in line on the
chosen rail for up to 1 s (at most half the time left in the request). Waiting
requests are queued in the native thread and use no CPU: each returned buffer
or grant slot goes to the oldest waiting request on its rail. Nothing is reserved
while a request waits. A grant is held from the request until the sender's page
lands, so exhaustion on a healthy link usually means a slow sender, and the
registered pool sets how many pages a node receives at once. If no slot frees in
time, a page request fails `Overloaded` and its range window retries it with
backoff, rather than moving the page over HTTP at a much higher receive CPU cost.
`racer_rdma_grant_backpressure_total` counts those page requests. Non-page
bodies, and grants that fail because a link broke or a device was lost, still
fall back to HTTP. `racer_rdma_grant_waits_total` counts grant requests that
waited, `racer_rdma_grant_wait_granted_total` those that then got a slot, and
`racer_rdma_grant_waiters` the requests waiting now. A steady backpressure count
means the pool is too small for the senders' disk latency. Each link may hold
as many grants as its rail has page buffers (the pool split across rails, at
most 1024), capped by
the largest value whose queue pair and completion queue fit the device's
reported `max_qp_wr` and `max_cqe` (and, with memory windows, `max_mw`), and by
the peer's advertised limit. Registration mode posts up to 4 send work requests
per send, so a device that reports 2048 for both, as MANA does, allows 111
grants per link. A device that cannot fit even one grant fails RDMA activation.
A single native thread per node (the RDMA owner) handles every grant and
write. If the owner spends 2 s inside one pass, or leaves a worker's
commands queued for 2 s, `racer_rdma_owner_stalled` reads 1 and no rail counts as
ready: new exchanges go over HTTP until the owner catches up. A grant whose command
finds the worker's queue to the owner full also goes over HTTP at once, instead of
pushing back, and counts in `racer_rdma_grant_owner_queue_full_total`.
`racer_rdma_owner_passes_total` and `racer_rdma_owner_commands_total` count owner
passes and the commands they handled. `racer_rdma_owner_immediate_wakes_total{reason}`
counts passes followed at once by another pass instead of a sleep: `commands` (the
pass used its whole command budget) or `completions` (a link reaped a full
completion batch, or has completions that raise no event). Passes that keep growing
on an idle node mean the owner is spinning; a stalled owner with passes that do not
grow means it is stuck inside one pass.
`racer_rdma_links_ready`, `racer_rdma_links_connecting`, `racer_rdma_links_backoff`,
and `racer_rdma_links_breaking` count the node's links by state.
`racer_rdma_link_breaks_total{reason}` counts links torn down, by `reason`:
`error` and `timeout` (back off), `abandoned` (a failed setup exchange; backs off),
`declined` (the peer refused the setup with `409`, `429`, or `503`; retries after
1 s), `peer_closed` and `closed` (no backoff), and `device_lost` (the link's RDMA
device was removed; no backoff). `racer_rdma_link_setups_total{outcome}` counts link
setups this node initiated as `success`, `declined`, or `failed`.
`racer_rdma_prefetch_failures_total` counts sends whose source page could not
be mapped into the NIC ahead of the write (window mode prefetches each page
through implicit on-demand paging); those writes may stall on NIC page faults.
`racer_rdma_fallback_overflow_total` counts page bodies received over HTTP because the hop
qualified by Site and rail but was not among the 256 RDMA peers both nodes chose.
The receiving node of each such hop counts each delivered body once. Requests that
deliver no body, such as misses, overloads, and failed exchanges, do not count.
`racer_rdma_plan_http_total{reason}` counts page exchanges this node sends to a peer
over HTTP, without ever planning RDMA, while it publishes RDMA rails itself. `reason` is
`no_rail` (both nodes share a Site and publish rails, but not the page's rail, which
usually means the nodes number their rails differently), `ineligible` (different or
missing Site, or the peer publishes no rails), or `overflow` (the hop qualified but is not
among the RDMA peers both nodes chose). Nodes that publish no rails count nothing.
`racer_rdma_send_declined_total{reason}` counts granted pages the sending node declined
to write, so the body went over HTTP: `not_page` (the response carried no page body)
or `plan_mismatch` (the sender's plan for the page and hop disagreed with the granted
rail, for example across a Site or rail change). There is no in-band release: the
receiver revokes the unused grant at its deadline.

An RDMA device can disappear while the dataplane runs, for example when an
Azure host hot-unplugs a MANA VF (`hv_netvsc ... VF slot 0 removed` in
`dmesg`). The dataplane notices in either of two ways: the RDMA connection
manager reports the device removed, or the device's PCI address is no longer
at its activated name under `/sys/class/infiniband` (checked every 2 s for
rails whose PCI address is known). It then breaks every link on the device at
once, so pending RDMA transfers fail and their reads fall back to HTTP without
waiting for their deadlines. RDMA stays disabled until the process restarts:
`racer_rdma_active` drops to 0, new reads plan HTTP, and the dataplane stops
advertising its rails. Each loss logs
`stage=rdma-device state=lost ...; RDMA disabled until process restart, using HTTP`
and counts `racer_rdma_device_losses_total`. There is no reactivation attempt,
no device rescan, and no refresh of `/dev/char` nodes; a container restart is
the supported way to pick a device up again.

The RDMA owner thread hands queue pair and connection manager teardowns to
helper threads named `racer-rdma-reaper`, at most one teardown every 2 ms per
helper. A burst of link closes, such as every link going idle at once or a node
close, therefore reaches the device spread out. A teardown that hangs in the
kernel also cannot stall the owner. The dataplane keeps every buffer the queue
pair may still use until the teardown returns, so a teardown that never returns
leaks that memory instead of freeing it early. Such a hang also keeps the
owner from draining until the dataplane restarts. Restarting may not help either: a
thread in uninterruptible sleep can keep the process from exiting, and that
takes a node reboot.

The Node annotation `racer.unbounded-cloud.io/rdma-nics` accepts at most 64 entries:

```json
[{"device":"mlx5_0","port":1,"rail":0}]
```

`port` is 1..255; `rail` is 0..65535. Optional `gid` is 32 lowercase hex digits;
optional `numa_node` is `uint32`. Device/port pairs must be unique; NICs may share a rail.

Absent administrator policy uses eligible active ports in PCI BDF/port order,
published from the dataplane's own Pod report. A port is eligible on a device with
type 2B memory windows (window mode), or on a device without memory windows that
supports RC queue pairs and has an IPv4-mapped RoCE GID (registration mode, for
example Azure MANA guest RDMA).

### Registration mode

Registration mode keeps transfers zero copy without memory windows or on-demand
paging. A grant registers the granted page buffer itself for remote write and
sends that registration's key; the arrival deregisters it, so the key works for
exactly one transfer into exactly one buffer. A write registers the sender's
page memory for local access, writes straight from it, and deregisters it on
completion. Page memory is 2 MiB aligned and huge-page backed, so these
registrations are cheap. Queue pairs connect through the RDMA connection manager
on the node's IPv4 address:

- The dataplane must run in the host network namespace: patch the `racer`
  DaemonSet with `hostNetwork: true` and `dnsPolicy: ClusterFirstWithHostNet`.
- Each dataplane listens on TCP port 18515 of its
  RDMA device's address for connection requests. Requests must name a link both
  peers set up through the authenticated exchange.
- The image ships rdma-core 65, which has the MANA RC provider (rdma-core 54 or
  later is required).
- Window keys rotate per grant in both modes; registration mode reports the
  whole written length through the immediate's top byte, so link tags use 24 bits. Explicit
`[]` disables eligibility; a list overrides automatic rails. Discovery cannot infer cabling
or correct asymmetric initial inventories: use explicit mappings when ordinals do not match.

The private identity directory's `rdma-rails.json` (on the host,
`/var/lib/racer/identity/rdma-rails.json`) preserves physical-port reservations across
renewal/restart. A port is identified by its PCI address and port number, or by its device
name when sysfs reports no PCI address, so a device renamed by a VF hot-unplug/replug (for
example `mana_0` becoming `roceP30832p0s0`) keeps its rail. Missing ports retain their rails
until a new port appears; the new port then takes the lowest rail whose port is missing, so
a replaced device reuses its predecessor's rail. Ports with no reservation append. The
journal is versioned; a legacy unversioned journal, which was keyed by device name, is
discarded on start and rails are renumbered in PCI BDF/port order. Do not delete it
independently of coordinated topology changes. Corruption fails enrollment instead of renumbering rails.

Dataplanes run privileged as root with escalation allowed and a read-only root filesystem.
HostPaths `/var/lib/racer/identity`, `/var/lib/racer/slabs`, and `/run/racer` are writable;
host `/dev` at `/host/dev` and `/dev/infiniband` are read-only for directory entries,
not device-I/O isolation. Raw cache writes through `/host/dev` are intentional. This is
hostPath access, not device-plugin/CDI allocation or a host security boundary. Kubelet may
create an empty device directory on HTTP-only nodes; Racer does not provision drivers/devices.

Verify from the actual Pod namespaces:

- Compatible drivers/firmware/providers, active MW2B ports, and sufficient pinned-memory/resources.
- Visible `/sys/class/infiniband`, `/sys/class/infiniband_verbs`, and `/sys/devices`
  targets; no host `/sys` mount is automatically added.
- RDMA namespace mode allows device access. Privilege/mounts do not override exclusive
  namespace ownership; explicitly enable host networking if needed, reviewing port exposure/conflicts.
- RoCE has the correct namespace-local Ethernet device, address, routing, and GID.
  The adapter uses **GID index 0**. Annotation `gid` is a matching constraint, not an index
  selector or RoCE configuration; retain HTTP when another index is required.

Coordinate dataplane and origin-adapter upgrades and quiesce traffic; rolling updates
do not make mixed versions safe.
Validate transfers, HTTP fallback, and recovery on target hardware before relying on RDMA.
