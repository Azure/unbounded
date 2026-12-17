# Enabling Gantry artifact streaming on existing Flex nodes

## Status

Investigated December 16, 2026; deployed December 17, 2026 UTC. The paired
AKSFlex and Gantry fixes are deployed to all 1,000 existing Flex workers.
All 1,000 streaming adapters are Ready. Three canaries passed actual streamed
payload reads while retaining their nspawn process identities and existing
workload identities. No provisioning-script NBD preparation, node-container
restart, host reboot, or VM restart was used.

The live fleet uses nspawn isolation. Isolation off, called `none` in the
agent API, is covered by automated tests but was not separately deployed
in this live experiment.

## Observed gap

An existing 1,000-worker deployment used AKSFlex v0.5.0 and Gantry/Unbounded
v0.30.0. Its workers were originally bootstrapped without artifact streaming.
The node stack runs inside systemd-nspawn containers.

Enabling Gantry artifact streaming through a Site successfully deployed the
operator-managed snapshotter/configurator to one selected worker. Its
configurator failed before containerd activation:

```text
only 0 NBD devices are available; need at least 64
```

The physical host had 1,024 NBD devices after module loading, but the running
node container had neither NBD device bindings nor the required device access
grants. Preparing devices only during initial provisioning does not provide an
existing-node enablement path.

This is distinct from Gantry's fail-open registry mirror behavior. Registry
fallback does not expose a missing host block device to a node container.

## No-node-restart experiment

The experiment targeted one otherwise unused device, `/dev/nbd63`, on the
canary. It did not expose the normal `/dev/nbd*` paths inside the node, so it
did not cause the pending streaming configurator to activate.

1. Used systemd's `machinectl bind` to mount the device into the running node
   at a temporary probe path.
2. Confirmed visibility inside the node. Opening it initially failed with
   `Operation not permitted`, demonstrating that a mount alone is insufficient.
3. Preserved the existing systemd device policy and added access to that one
   device through the live `SetUnitProperties` interface.
4. Successfully queried the device with `blockdev --getsize64` and
   `blockdev --getro`. Both returned zero for the unattached device.
5. Verified the nspawn service retained PID 3012 and its original start time,
   `2026-12-16 23:07:42 UTC`.
6. Verified all three existing demo pods on the canary retained their UIDs,
   container start times, and zero restart counts.
7. Removed the temporary mount and device permission, and verified cleanup.
   The fleet still had 1,000 Ready workers and 1,000 Ready baseline benchmark
   pods.

This initial experiment established live device visibility and access on the
tested Ubuntu/systemd configuration. By itself, it did not establish
successful NBD attachment or streamed filesystem reads. The later paired
deployment described below passed those checks; it does not certify every
supported host and isolation backend.

One implementation detail matters for safe cleanup: systemd's `DeviceAllow`
list is additive. Replacing it requires an explicit empty-list reset followed
by the desired entries. A production implementation must preserve unrelated
grants, serialize updates, and avoid broad device-access changes.

## Ownership and acceptance criteria

The host agent owns host device preparation and node-isolation grants. The
operator owns Gantry deployment and streaming readiness. The configurator
owns snapshotter selection and containerd activation.

The implementation must:

- Support initial and existing-node streaming enablement without resetting
  node identity, rebooting the server, or restarting the node container.
- Prepare and verify required host kernel support, reporting explicit failures.
- Apply narrowly scoped live device mounts and permissions for isolated nodes,
  preserving unrelated grants and rejecting conflicting destinations.
- Keep the required configuration effective after an ordinary subsequent
  node start or host boot, without requiring such a restart for activation.
- Be idempotent and serialized with node lifecycle work.
- Verify actual device access, not only path existence.
- Cover partial failures, retries, disappearing/replaced worker processes,
  and permission-update cleanup.
- Leave ordinary non-streaming nodes unchanged when streaming is not requested.

For isolation off, called `none` in the agent API, there is no nested device
boundary. Host NBD preparation is still required. The Gantry configurator
must operate on the agent-owned `unbounded-containerd.service` and
`/etc/unbounded/containerd/config.toml`, not the distribution's containerd
service and configuration. This requires a companion Unbounded change.

The end-to-end gate is successful streaming activation and payload reads while
existing workload identities and restart counts remain unchanged. The live
deployment passed this gate. A containerd restart to apply snapshotter
selection is separate from, and does not authorize, restarting the Flex
node container.

## Implemented coordination

The Gantry configurator publishes the requested NBD device count under its
persistent configuration state and waits for device exposure before activating
containerd. The request is a decimal integer between 1 and 1024. Restoration
withdraws it; temporary snapshotter recovery does not.

The AKSFlex daemon checks only its applied active worker after the startup gate
opens, serialized with other lifecycle operations. It prepares the host module,
validates source devices and destinations, adds individual systemd permissions,
live-binds missing devices, verifies read-only device ioctls, checks worker
identity, and refreshes the normal persistent nspawn configuration. Commands
from containerized agents run against the physical host. Failed and partial
operations are logged and retried. Missing or withdrawn requests never revoke
device access from existing workloads.

The host-native configurator selects the agent-owned containerd configuration,
drop-in directory, and service. Explicit configuration and service overrides
must be supplied together. The distribution containerd configuration remains
the default for isolated nodes.

No new Kubernetes API, RBAC grant, bootstrap reapply, node reset, or node
restart is required. Experimental OCI isolation is outside this preparation
loop's supported scope. An already-loaded NBD module with insufficient
capacity is reported explicitly rather than unloaded.

## Findings from live deployment

Two additional gaps appeared during paired deployment:

- The snapshotter's device mount must use `HostToContainer` propagation.
  Without it, a device live-bound into the node can remain a regular placeholder
  file inside the snapshotter Pod. The first canary failed NBD attachment with
  `inappropriate ioctl for device` until this mount propagation was enabled.
- AKSFlex installations must leave module loading to the host agent. Loading
  1,024 NBD devices from the small configurator container caused `OOMKilled`
  restarts because the kernel allocations were charged against its memory
  limit. The configurator now publishes its request and waits when an AKSFlex
  executable is present, in either supported isolation mode. Other installations
  retain configurator-owned module loading.

The rollout used the existing `AgentUpgrade` operation, not a bootstrap or
provisioning-script reapply. All 1,000 operations completed for 1,000 distinct
workers. Supported operator workload overrides supplied the fixed configurator
and device-mount propagation while retaining released Gantry v0.30.0 binaries.

The first 50 configurator containers were subsequently updated in place to the
final image. All 1,000 snapshotter Pod UIDs, container IDs, and restart counts
were unchanged across this alignment. The DaemonSet retains `OnDelete` so
ordinary template updates do not replace owners of live NBD attachments.
Retained Pods can therefore have older controller-revision labels despite
running the final configurator image; those labels were not rewritten.

## Validation

- Gantry configurator tests pass with the race detector, including native
  runtime selection, restoration, request publication and withdrawal, invalid
  settings, and missing-device timeouts.
- AKSFlex daemon tests pass with the race detector, including both supported
  isolation modes, idempotency, additive permissions, conflicting devices,
  insufficient module capacity, partial failures and retries, worker
  replacement, applied-slot selection, startup gating, lifecycle locking, and
  unsafe request-file rejection.
- Both changed packages pass their repository lint rules, and the AKSFlex
  agent builds successfully.
- Gantry chart rendering tests cover propagation of live host-device mounts.
- Each of three live canaries read 120 one-MiB samples: offsets 0, 476, and
  952 MiB in each of 40 one-billion-byte payload files. All 120 SHA-256 hashes
  per canary matched the original non-streaming image. An actual read-only
  ext4 mount backed by an NBD device was observed.
- The canaries retained nspawn service PIDs 3012, 3041, and 3036 and their
  original service start times. Two began with NBD absent from the physical
  host; the final host-agent-owned-module canary had zero configurator and
  snapshotter restarts and used the image's original sleeping command.
- Every fleet activation batch checked all 1,001 Kubernetes node identities,
  boot IDs, and readiness, plus 3,004 preexisting Pod records, including
  completed image-build Pods. Existing workload UIDs, container IDs, start
  times, and restart counts were unchanged. Exact nspawn PID checks were
  performed on the three canaries, not independently on all 1,000 hosts.

The [streaming benchmark record](benchmarks/gantry-2026-12-17-1000-workers-40gb-streaming.md)
reports startup timing, traffic, and measured cache conditions. Canary
validation populated converted-image caches before the timed benchmark;
it must not be presented as a fully cold repetition of the original run.
Raw canary and rollout evidence is retained in the local deployment workspace
and is not included in the repository.

## Private-origin range authentication fix

The initial streaming benchmark (run with released Gantry v0.30.0 agents)
exposed recovered private-ACR range-read HTTP 401 failures and mount I/O
errors because the v0.30.0 streaming origin client issued unauthenticated
requests for canonical registry URLs.

To close that gap without persisting workload credentials:

- The streaming origin client now supports canonical HTTPS Bearer/Basic
  challenge exchange with per-scope in-memory token caching and singleflight
  deduplication, using configured `credentials_path` entries or managed ACR
  `aks-identity-binding` (`node-auth.yaml` + a projected ServiceAccount token).
- The operator automatically projects the configured `serviceAccountToken`
  audience and sets `GANTRY_NODE_AUTH_PATH` / `GANTRY_NODE_AUTH_TOKEN_PATH` on
  `DaemonSet/gantry` when both Artifact Streaming and `aks-identity-binding`
  are enabled.
- Pre-signed URLs and plaintext HTTP mirrors never receive registry
  credentials, and redirect hops unconditionally strip `Authorization`,
  `Cookie`, and `Proxy-Authorization` while enforcing `URLPolicy` and digest
  consistency.
- Live validation on Flex worker `vapa-flex100-flex884` verified cold uncached
  private-ACR range reads (`HTTP/1.1 206 Partial Content`) and a cold 1-GB
  converted streaming Pod (`gantry-demo/generated@sha256:dd2e846b...`) reading
  payload files with zero warning events and `source="origin",outcome="error"`
  at zero (`outcome="success"` = 9). Projected token mounting was verified on
  both the AKS system node and Flex workers.
