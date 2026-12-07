# Racer Dataplane

Racer's node-local read-through cache dataplane and its supporting Rust libraries.

## Configuration

Every environment variable the dataplane accepts is one entry in
`src/config/table.rs`. That table drives parsing, defaults, per-variable bounds,
and the generated reference in `docs/content/reference/racer.md`, and it is
exported to `deploy/racer/dataplane-settings.json` for the operator's checks.
After changing the table, regenerate both with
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
  per-worker value. Startup multiplies it by the planned worker count, lowers
  the node-wide total to fit node memory or the open-file limit, and divides
  it back across the final workers.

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
| `racer_worker_relay_used` | Removed with relay admission |
| `racer_worker_relay_limit` | Removed with relay admission |
| `racer_admission_used{class="relay"}` | Removed; the `relay` resource class no longer exists |
| `racer_admission_limit{class="relay"}` | Removed; the `relay` resource class no longer exists |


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
