# Racer Dataplane

Racer's node-local read-through cache dataplane and its supporting Rust libraries.

## Configuration

Every environment variable the dataplane accepts is one entry in
`src/config/table.rs`. That table drives parsing, defaults, per-variable bounds,
and the generated reference in `docs/content/reference/racer.md`, and it is
exported to `internal/operator/components/racer/dataplane-settings.json` for the
operator's checks. After changing the table, regenerate both with
`BLESS=1 cargo test -p racer config::tests::generated_reference_is_current`;
the same test fails when they are stale.

The table puts every variable in one of three tiers:

- **Settings**, which administrators set in `racer-settings`:
  `RACER_MAX_THREADS`, `RACER_DISK_PERCENT`, `RACER_ENABLE_RDMA`,
  `RACER_ENABLE_GPU`, `RACER_CONTROL_SEATS`, `RACER_NVIDIA` (read only by the
  operator), and `RACER_PPROF_ENABLED`. Everything else is sized or detected on
  each node; `/debug/config` on the diagnostics listener shows the result.
- **Wiring**, which the operator and kubelet set on the Pod: `RACER_NAMESPACE`,
  `RACER_POD_NAME`, `RACER_POD_UID`, `RACER_NODE_NAME`, `RACER_POD_IP`,
  `RACER_POD_IPS`, `RACER_OBJECT_IMAGE`, and `KUBERNETES_SERVICE_HOST` and
  `_PORT`. In managed mode the listeners bind `RACER_POD_IP` at fixed ports
  (peer 8082, diagnostics 9090, control 8443, webhook 9443), and the token,
  identity, slab, and device paths are the operator's mount points.
- **Hidden** test and benchmark overrides: every other table entry, such as the
  budgets, timeouts, listener addresses, and standalone control
  (`RACER_CLUSTER_ID`, `RACER_CONTROL_ENDPOINT`). Debug builds honor them. A
  release build honors them only when `RACER_TEST_OVERRIDES=1`; otherwise it
  logs `racer: ignoring internal setting RACER_X` and uses the default. They are
  not documented, and the operator's JSON marks them retired so it drops them
  from `racer-settings`. `RACER_TEST_OVERRIDES` itself is not in that JSON, so
  the operator rejects it in `racer-settings`.

Other rules:

- Only `main` reads the process environment (`Config::from_env`). Tests and
  simulations build a `Config` from an explicit map (`Config::from_map`), which
  honors hidden variables in every build.
- Names that earlier releases accepted and nothing reads now are listed in
  `RETIRED` in `src/config/table.rs`. Every build logs and ignores them, so an
  `racer-settings` from the previous release never stops a Pod from starting.
  Any other `RACER_*` name fails startup, including the names releases before
  that renamed; the operator removes those from `racer-settings`. Test harness knobs therefore use other prefixes (for
  example `DST_SEEDS`).
- Errors name the variable, its value, and the rule it broke, for example
  `RACER_RANGE_WINDOW_PAGES="65": must be from 1 to 64`.
- A budget that I/O workers share, such as `RACER_PLAINTEXT_BYTES`, is a
  node-wide total when set. Unset, its per-worker default is multiplied by the
  final worker count and may be lowered to fit node memory or the open-file
  limit.

Renamed and removed Prometheus metrics (no compatibility aliases). Update
dashboards and alerts that use the old names:

| Old | New |
| --- | --- |
| `racer_recycler_bytes` | `racer_buffer_pool_bytes` |
| `racer_recycler_entries` | Removed; see `racer_buffer_pool_misses_total` and `racer_buffer_pool_rejects_total` |
| `racer_worker_recycler_bytes` | `racer_worker_buffer_pool_bytes` |
| `racer_fill_checksum_nanoseconds_{sum,count}` | `racer_fill_tag_check_nanoseconds_{sum,count}` |
| `racer_crypto_decrypt_crc_rejected_total` | Removed; use `racer_crypto_decrypt_aead_rejected_total` |
| `racer_crypto_decrypt_failure_corrupt_crc_total` | Removed; use `racer_crypto_decrypt_failure_corrupt_aead_total` |
| `racer_disk_class_index_evicted_pages_total` | Removed |
| `racer_disk_class_index_evicted_payload_bytes_total` | Removed |
| `racer_retention_heat_entries` | Removed |
| `racer_peer_local_pressure_total` | Removed; `racer_peer_admission_limit` is now a fixed cap |


## Lane io-wq helpers

Production lane reactors explicitly constrain the kernel helpers that handle
offloaded I/O. The policy uses the final, resource-funded affinity plan:

- Both helper categories may run only on planned I/O CPUs on the lane's NUMA
  node, excluding crypto-only CPUs and unused host CPUs. Unknown NUMA locality
  falls back to the lane's own CPU. These CPUs already honor discovered process
  affinity, effective cgroup cpusets, CPU quota, and SMT policy. A lane is pinned
  to one CPU, but its helpers may use the other planned I/O CPUs on the same node.
  The existing single-CPU fallback can colocate I/O and crypto on that CPU.
- The bounded-worker maximum is the minimum of the actual kernel SQ entries,
  admitted operation slots, and four times the lane's one-I/O-CPU budget. The
  factor four follows Linux's existing bounded-worker default, replacing the
  host-online CPU count with assigned CPU capacity. It is not a measured optimal
  queue depth or a throughput guarantee.
- The unbounded-worker maximum is the lane reactor's admitted-operation ceiling.
  Unlike regular-file I/O, unbounded operations can wait indefinitely. Keeping
  one possible helper per admitted operation avoids adding an unmeasured small
  socket concurrency limit that could block dependent work. A smaller fallback
  SQ does not reduce this ceiling because SQ size does not limit in-flight I/O.
  Neither category uses zero, which would leave the kernel default unchanged.

io-wq accounting is shared by rings submitted from the same thread, not a
separate allowance per ring. Configured rings on a thread must use the same
policy and ring budgets. Generic `racer-io` reactors do not register a policy
and therefore leave any existing thread pool settings unchanged.

Production enrollment installs the final lane-zero policy before its first
offloaded operation. Lane zero runs on the bootstrap caller, not a fresh thread
(see `src/lifecycle/mod.rs`, `run_prepared`). Closing the last bootstrap ring
removes the ring's task-context membership but does not destroy the caller's
io-wq pool or reset its caps. Existing helpers can survive too: Linux v6.12
keeps the last idle helper in each category, whereas v7.0 marks all helpers for
idle exit after the last ring closes. Neither version's affinity registration
migrates existing helpers; it updates the mask used when creating new ones.

`src/app.rs` (`bootstrap`) therefore temporarily pins enrollment to lane zero's
final CPU and configures its ring with that lane's CPU mask and budgets before
filesystem operations can create helpers. It restores the caller's affinity on
success and failure. Bootstrap retries and the later lane-zero ring reapply the
same policy, so retained bootstrap helpers already have the correct mask and
never need migration. Other lanes initialize their own pools on their owning
threads. On older kernels, maxima apply per NUMA node rather than to the entire
thread pool; pinning bootstrap and lane zero to the same CPU also avoids
creating bootstrap pools on other NUMA nodes. The process entry point starts
embedded authority on a separate thread, not on this caller (`src/main.rs`).

Setup submits a pointer-free, non-async NOP before registration to establish the
thread's kernel io-wq context. Registering affinity before that can produce
`EINVAL` even when the kernel supports the operation. `EINVAL` and `EOPNOTSUPP`
from either registration are nonfatal and logged once per constraint per
process; the other constraint is still attempted. Other failures stop reactor
initialization and retain their errno. `iowq_state()` exposes the requested caps
and which registrations succeeded, not live counts or a kernel readback.
`RLIMIT_NPROC`, cgroup task limits, and kernel policy can further restrict helper
creation. Kernel helpers are separate from Racer's user-thread budget; this
policy is not a new process-wide `pids.max` guarantee.

The kernel behavior above was checked against Linux v6.12
[`tctx.c`](https://github.com/torvalds/linux/blob/v6.12/io_uring/tctx.c),
[`register.c`](https://github.com/torvalds/linux/blob/v6.12/io_uring/register.c),
and [`io-wq.c`](https://github.com/torvalds/linux/blob/v6.12/io_uring/io-wq.c).
Legacy per-node accounting is visible in
[Linux v6.1 `io-wq.c`](https://github.com/torvalds/linux/blob/v6.1/io_uring/io-wq.c).
Pool lifetime and affinity behavior are explicit in
[v6.12 `tctx.c:155-195`](https://github.com/torvalds/linux/blob/v6.12/io_uring/tctx.c#L155-L195),
[v7.0 `tctx.c:181-224`](https://github.com/torvalds/linux/blob/v7.0/io_uring/tctx.c#L181-L224),
[v6.12 `io-wq.c:1324-1349`](https://github.com/torvalds/linux/blob/v6.12/io_uring/io-wq.c#L1324-L1349),
and [v7.0 `io-wq.c:1445-1469`](https://github.com/torvalds/linux/blob/v7.0/io_uring/io-wq.c#L1445-L1469).
Representative-node tracing is still needed to evaluate helper queue delay,
CPU contention with lanes, NUMA placement, and cold-cache throughput/tail latency.
No disk-read splitting or evidence-gated offload changes are implied here.

## Origin HTTPS

Origins reached over HTTPS (for example Azure Blob Storage) use rustls for the
handshake and then move the record layer into the kernel (kernel TLS, the `tls`
module) so response bodies are decrypted directly into page buffers. Kernel TLS is
optional: if `setsockopt(TCP_ULP, "tls")` fails, for example because the module is
not loaded and cannot be autoloaded from the container, Racer logs
`racer: kernel TLS unavailable (...); using userspace TLS` once and encrypts and
decrypts with rustls on the worker's own reactor instead, which costs more CPU per
byte but no extra threads. A missing module is remembered per origin endpoint; an
`EPERM` from a security policy is retried on each new connection. To get kernel
TLS, load the module on the node (`modprobe tls`) or list it in
`/etc/modules-load.d`.

Hidden settings, for tests:

- `RACER_ORIGIN_TRUST_BUNDLE`: PEM trust roots for origin and token endpoint
  HTTPS. Defaults to `/etc/ssl/certs/ca-certificates.crt`, which the Racer image
  installs. Loaded once at startup and never reloaded. If it cannot be loaded,
  startup is unaffected but every HTTPS origin request fails as unavailable
  until the process restarts with a usable bundle.
- `RACER_AZURE_FEDERATED_TOKEN_FILE`: projected service account token for Azure
  workload identity; reread on every token exchange. Defaults to
  `/var/run/secrets/azure/tokens/azure-identity-token`, where the operator
  projects it.
- `RACER_AZURE_AUTHORITY_HOST`: Entra authority for workload identity. Defaults
  to `https://login.microsoftonline.com/`.
