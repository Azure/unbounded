# Enabling Gantry artifact streaming on existing Flex nodes

## Status

Investigated December 16, 2026. A canary demonstrated live NBD device exposure
and access without restarting its Flex node container or existing benchmark
pods. The paired AKSFlex and Gantry fixes are implemented and pass their
targeted tests and lint checks. Deployment of these changes and a complete
streaming activation test are still pending. No node-container restart is an
accepted prerequisite for this fix.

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

This establishes that live device visibility and access are feasible on the
tested Ubuntu/systemd configuration. It does not yet establish successful
NBD attachment, streamed filesystem reads, or compatibility with every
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

The remaining end-to-end gate is successful streaming activation and payload
reads while existing workload identities and restart counts remain unchanged.
A containerd restart to apply snapshotter selection is separate from, and
does not authorize, restarting the Flex node container.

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

These are local automated checks, not a successful streaming benchmark.
Production deployment, streamed payload reads, and a comparable benchmark
remain pending. Raw canary investigation evidence is retained in the local
deployment workspace and is not included in the repository.
