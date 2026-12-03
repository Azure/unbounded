---
title: "CLI Reference"
weight: 3
description: "Complete reference for the kubectl-unbounded plugin commands."
---

## Overview

`kubectl-unbounded` is a kubectl plugin that extends `kubectl` with commands for
managing Unbounded sites. Once installed, commands are available as:

```bash
kubectl unbounded <command>
```

The plugin binary can also be invoked directly as `kubectl-unbounded`.

## Installation

Download the plugin binary from the
[GitHub releases](https://github.com/Azure/unbounded/releases)
page and place it on your `PATH`. kubectl automatically discovers plugins named
`kubectl-<name>`.

You can also install via [Krew](https://krew.sigs.k8s.io/):

```bash
kubectl krew install unbounded
```

## Global Behavior

All commands that interact with the cluster accept a `--kubeconfig` flag. If
omitted, the plugin falls back to the `KUBECONFIG` environment variable. If
neither is set, the default kubeconfig location (`~/.kube/config`) is used.

---

## Commands

### `kubectl unbounded site`

Manage Unbounded sites.

This is a command group with no action of its own. Use one of the subcommands
below.

---

### `kubectl unbounded install`

Bootstrap a cluster with the Unbounded CRDs and `unbounded-operator`. This
command applies the operator manifests and waits for the operator to roll out.
The operator itself installs and upgrades the machina and net CRDs at startup, so
`install` no longer applies CRDs directly. It does not deploy component workloads
directly; the operator reconciles those from `Site.spec.components` after Sites
are created or updated.

```bash
kubectl unbounded install
```

Optional flags:

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--kubeconfig` | `string` | `$KUBECONFIG` or default | Path to kubeconfig file |
| `--namespace` | `string` | `unbounded-system` | Namespace for the operator and default components |
| `--wait` | `bool` | `true` | Wait for the operator rollout and CRD establishment |
| `--timeout` | `duration` | `5m0s` | Timeout for rollout waits |
| `--api-server-endpoint` | `string` | auto-discovered | Override the API server endpoint advertised to provisioned machines; by default the operator discovers it from `kube-public/cluster-info`, or the `KUBERNETES_SERVICE_HOST` FQDN on clusters (e.g. AKS) that do not publish cluster-info |
| `--image-registry` | `string` | build default | Full image-repository prefix (registry host plus org/namespace) all unbounded images are pulled from |
| `--operator-image` | `string` | build default | `unbounded-operator` image name and tag, **without** a registry (e.g. `unbounded-operator:v1`); the registry comes from `--image-registry` |

> **Breaking change:** the `--skip-crds` flag has been removed. CRDs are now owned
> and installed by the operator at startup (`operator.BootstrapCRDs`), so there is
> nothing for `install` to skip. Automation passing `--skip-crds` must drop it.

`--image-registry` is the single knob for where **all** unbounded images come
from. It is written to `UNBOUNDED_IMAGE_REGISTRY`; the operator resolves each
component as `<registry>/<component>:<operator-version>`, and the operator's own
Deployment image is `<registry>/<operator-name:tag>`. Because both the operator
and its components take the registry from this one value, they can never come from
different registries. `--operator-image` overrides only the operator's `name:tag`
(it must not include a registry); it is rarely needed. The component image tag is
always the operator's compiled version.

Unset, both the registry and the operator `name:tag` come from the manifests baked
into the binary at build time (rendered from `CONTAINER_REGISTRY`), so fork and
mirror builds work without any flag. The registry is applied on every install, not
preserved from cluster state, so it cannot drift; upgrading a cluster that stored a
pre-change bare `ghcr.io` rewrites it to the full prefix and install logs the
change. A private or air-gapped install sets `--image-registry` (e.g.
`--image-registry registry.corp/unbounded`); the operator image follows.

`install` is the only command that bootstraps `unbounded-operator`
([`site init`](#kubectl-unbounded-site-init) requires it to be installed
already), so a private or air-gapped setup runs `install --image-registry ...`
first, then `site init`.

The operator objects are defined once, as the Helm chart in
`deploy/unbounded-operator/chart`. `install` applies manifests rendered from
that chart at build time (`make unbounded-operator-manifests`), and the same
render is published with each release as `unbounded-operator-<tag>.yaml`. Platforms
that manage cluster add-ons with Helm, such as AKS cluster extensions, can
install the chart directly; `imageRegistry`, `image.tag`,
`apiServerEndpoint` and `reapLegacyResources` correspond to the flags above.
Install it into the operator namespace:

```bash
helm install unbounded-operator deploy/unbounded-operator/chart \
  --namespace unbounded-system --create-namespace \
  --set image.tag=<release>
```

Use one method per cluster. Each refuses to take over the other: the chart
won't install over an operator that `install` created, and `install` won't
apply over an operator Deployment or ClusterRoleBinding owned by a Helm release
(including the AKS flex operator extension). To switch methods, remove the
existing install first, as below.

The chart always runs the operator from `imageRegistry`, like its components;
`image.reference` and `image.name` are fixed for Helm installs, the same way
`--operator-image` can't carry a registry.

#### Switching install methods

From `install` to the chart, delete the operator objects but keep the
namespace. Every component the operator deployed, including unbounded-net,
runs in it, so `kubectl delete -f unbounded-operator-<tag>.yaml` (which
includes the Namespace) would take networking down on attached nodes.

```bash
NS=unbounded-system
# Carry UNBOUNDED_API_SERVER_ENDPOINT and UNBOUNDED_REAP_LEGACY_RESOURCES over
# to the chart values (apiServerEndpoint, reapLegacyResources) first.
kubectl -n "$NS" get configmap unbounded-operator-config -o yaml

kubectl -n "$NS" delete deployment/unbounded-operator serviceaccount/unbounded-operator \
  configmap/unbounded-operator-config \
  role/unbounded-operator-registry-auth-migration \
  rolebinding/unbounded-operator-registry-auth-migration
kubectl delete clusterrolebinding/unbounded-operator clusterrole/unbounded-operator
# Do not delete the namespace.
```

Then `helm install` into the same namespace. From the chart to `install`,
`helm uninstall` is enough; it leaves the namespace alone.

`helm uninstall` removes the operator, its RBAC and its ConfigMap. The chart
never creates the release namespace (`--create-namespace` does), so Helm leaves
the namespace alone, and the CRDs, Sites and the components the operator
reconciled into it, including unbounded-net, keep running.

> **Breaking change:** `--image-registry` is now a full image-repository prefix
> (registry host plus org/namespace), not a bare host the operator appends
> `/azure/` to. `--operator-image` is now a `name:tag` with no registry (the
> registry comes from `--image-registry`); a registry-qualified value is rejected.
> Automation passing a bare `ghcr.io` to `--image-registry`, or a fully-qualified
> image to `--operator-image`, must update.

---

### `kubectl unbounded site init`

Initialize a new Unbounded site. This command:

1. Validates inputs and kubeconfig access.
2. Verifies `unbounded-operator` is installed: the cluster must serve the API
   types `site init` applies (`Site` in `unbounded-cloud.io/v1alpha3`;
   `GatewayPool` and `SiteGatewayPoolAssignment` in
   `net.unbounded-cloud.io/v1alpha1`). This is checked via API discovery.
3. Creates a cluster `Site`, a remote `Site`, and related net `GatewayPool` resources.
4. Records component choices in `Site.spec.components` for `unbounded-operator`.
5. Creates a bootstrap token for the remote site.

> **Prerequisite:** `site init` no longer bootstraps `unbounded-operator`. Run
> [`kubectl unbounded install`](#kubectl-unbounded-install) first. If the cluster
> is not serving the required API types, `site init` fails with guidance to run
> `install`. If those types are served but the operator Deployment is missing or
> not yet rolled out, `site init` warns and proceeds (the operator reconciles the
> Site once ready).

Global components (`unbounded-net` and `machina`) are required and deployed
whenever at least one Site exists. `metalman` is per-site and is enabled on the remote
Site when `--enable-metalman` is set.

#### Required Flags

| Flag | Type | Description |
|------|------|-------------|
| `--name` | `string` | Name of the site |
| `--cluster-node-cidr` | `string` | Node CIDR of the control-plane cluster (e.g. `10.224.0.0/16`) |
| `--cluster-pod-cidr` | `string` | Pod CIDR of the control-plane cluster (e.g. `10.244.0.0/16`) |
| `--node-cidr` | `string` | Node CIDR for the new site (e.g. `10.100.0.0/24`) |
| `--pod-cidr` | `string` | Pod CIDR for the new site (e.g. `10.101.0.0/24`) |

#### Optional Flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--kubeconfig` | `string` | `$KUBECONFIG` or default | Path to kubeconfig file |
| `--manage-cni-plugin` | `bool` | `true` | Whether unbounded-net manages the CNI plugin |
| `--enable-metalman` | `bool` | `false` | Enable metalman in `Site.spec.components` |

> **Breaking change:** the `--skip-install` and `--install-timeout` flags have
> been removed. `site init` no longer installs the operator, so there is nothing
> to skip or time out. Run `kubectl unbounded install` first. Automation passing
> `--skip-install` must drop it.

The `--enable-machina` flag has also been removed. Machina is required for
machine configuration and daemon credentials, not just SSH provisioning.
The deprecated `Site.spec.components.machina` field is ignored, including
`enabled: false`; Machina cannot be disabled.

#### Validation

- All CIDR values must be valid IPv4 CIDR notation.
- The kubeconfig must be readable.
- `unbounded-operator` must be installed (the cluster must serve the required API types).

#### Example

```bash
kubectl unbounded install

kubectl unbounded site init \
  --name my-edge-site \
  --cluster-node-cidr 10.224.0.0/16 \
  --cluster-pod-cidr 10.244.0.0/16 \
  --node-cidr 10.100.0.0/24 \
  --pod-cidr 10.101.0.0/24
```

With optional components:

```bash
kubectl unbounded site init \
  --name dc2 \
  --cluster-node-cidr 10.224.0.0/16 \
  --cluster-pod-cidr 10.244.0.0/16 \
  --node-cidr 10.200.0.0/24 \
  --pod-cidr 10.201.0.0/24 \
  --enable-metalman \
  --kubeconfig ~/.kube/config
```

---

### `kubectl unbounded machine`

Manage Unbounded machines.

This is a command group with no action of its own. Use one of the subcommands
below.

| Command | Description |
|---------|-------------|
| `kubectl unbounded machine trust NAME` | Reviews observed BMC/TPM identity and pins it into the Machine spec. |

---

### `kubectl unbounded machine register`

Register a machine to an existing site. This command:

1. Creates a Kubernetes Secret containing the SSH private key.
2. Optionally creates a separate Secret for bastion SSH credentials.
3. Resolves the bootstrap token created by `site init`.
4. Detects the cluster's Kubernetes version.
5. Creates a `Machine` custom resource with SSH and Kubernetes configuration.

#### Required Flags

| Flag | Type | Description |
|------|------|-------------|
| `--site` | `string` | Name of the site (must match a site created by `site init`) |
| `--host` | `string` | Host address of the machine, optionally with port (e.g. `10.0.0.5` or `10.0.0.5:2222`) |
| `--ssh-username` | `string` | SSH username for connecting to the machine |

#### Optional Flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--name` | `string` | *derived from `--host`* | Name for the machine (final name is `{site}-{name}`) |
| `--ssh-private-key` | `string` | *(none)* | Path to SSH private key file. **Required** when no bastion flags are set. |
| `--ssh-secret-name` | `string` | `ssh-{site}` | Name of the Kubernetes Secret for SSH credentials |
| `--bastion-host` | `string` | *(none)* | Host address of the bastion, optionally with port |
| `--bastion-ssh-username` | `string` | value of `--ssh-username` | SSH username for the bastion |
| `--bastion-ssh-private-key` | `string` | value of `--ssh-private-key` | Path to SSH private key for the bastion |
| `--bastion-ssh-secret-name` | `string` | value of `--ssh-secret-name` | Name of the Kubernetes Secret for bastion credentials |
| `--kubeconfig` | `string` | `$KUBECONFIG` or default | Path to kubeconfig file |

#### Default Derivation

- **Machine name:** If `--name` is omitted, it is derived from `--host` by
  replacing dots and colons with hyphens, then prefixed with the site name.
  For example, `--site dc1 --host 10.0.0.5:2222` produces the machine name
  `dc1-10-0-0-5-2222`.
- **Bastion credentials:** Bastion SSH username, key, and secret name all
  default to the corresponding non-bastion values.

#### Validation

- `--site`, `--host`, and `--ssh-username` must be non-empty.
- `--ssh-private-key` is required when no bastion flags are specified.
- Key files (both `--ssh-private-key` and `--bastion-ssh-private-key`) must be
  readable if provided.

#### Examples

**Direct SSH:**

```bash
kubectl unbounded machine register \
  --site dc1 \
  --host 10.0.0.5 \
  --ssh-username admin \
  --ssh-private-key ~/.ssh/id_ed25519
```

**With explicit machine name:**

```bash
kubectl unbounded machine register \
  --site dc1 \
  --name worker-1 \
  --host 10.0.0.5 \
  --ssh-username admin \
  --ssh-private-key ~/.ssh/id_ed25519
```

**With bastion (shared credentials):**

```bash
kubectl unbounded machine register \
  --site dc1 \
  --host 10.0.0.5:2222 \
  --ssh-username admin \
  --ssh-private-key ~/.ssh/id_ed25519 \
  --bastion-host 5.6.7.8
```

**With bastion (separate credentials):**

```bash
kubectl unbounded machine register \
  --site dc1 \
  --host 10.0.0.5 \
  --ssh-username admin \
  --ssh-private-key ~/.ssh/host_key \
  --bastion-host 5.6.7.8 \
  --bastion-ssh-username bastion-user \
  --bastion-ssh-private-key ~/.ssh/bastion_key \
  --bastion-ssh-secret-name bastion-ssh
```

---

### `kubectl unbounded machine manual-bootstrap`

Generate the bootstrap script or cloud-init payload for a host. Run
`kubectl unbounded machine manual-bootstrap --help` for all flags; the one that
selects where the node stack runs is:

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--isolation` | string | empty (`nspawn`) | `nspawn`, `none`, or `container`. Other values are rejected; `container` needs `--experimental-container-isolation`. |
| `--experimental-container-isolation` | bool | `false` | Opts the generated agent configuration in to the experimental `container` mode (`Experimental.ContainerIsolation`), for `--isolation container` or a later change to it. |

See [Selecting a mode]({{< relref "reference/agent/isolation#selecting-a-mode" >}}).

---

### `kubectl unbounded machine trust NAME`

Review the Redfish BMC certificate fingerprint and TPM endorsement key (EK)
observed by metalman, then pin them into the Machine spec as trust anchors.
Metalman no longer trusts first-seen values.

```bash
kubectl unbounded machine trust server-01
```

The command shows the observed values and asks for confirmation. Use `--yes` to
skip the prompt. Values come from `status.redfish.observedCertFingerprint` and
`status.tpm.observedEKPublicKey` when present.

#### Optional Flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--redfish-cert-fingerprint` | string | none | Manually verified, colon-separated SHA-256 Redfish certificate fingerprint. |
| `--ek-public-key-file` | string | none | Path to a PEM-encoded PKIX TPM endorsement public key. |
| `--yes` | bool | `false` | Skip the confirmation prompt. |
| `--redfish` | bool | `false` | Trust only the Redfish certificate. Required to replace an existing Redfish pin. |
| `--tpm` | bool | `false` | Trust only the TPM endorsement key. Required to replace an existing TPM pin. |
| `--replace` | bool | `false` | Replace a different trusted value for the selected anchor. |
| `--timeout` | duration | `2m` | Time to wait for the `RedfishReachable` condition after pinning Redfish. `0` waits indefinitely. |
| `--kubeconfig` | string | `$KUBECONFIG` or default | Path to kubeconfig file. |

If a manual value differs from the observed value, the command fails. Without
`--redfish` or `--tpm`, the command trusts only anchors that are new or already
match. To replace a different trusted value, select the anchor explicitly:

```bash
kubectl unbounded machine trust server-01 --redfish --replace
kubectl unbounded machine trust server-01 --tpm --replace
```

Trust anchors are written to `spec.host.netboot.redfish.certFingerprint` and
`spec.host.netboot.tpm.ekPublicKey`. The legacy
`status.redfish.certFingerprint` and `status.tpm.ekPublicKey` fields are
auto-migrated and deprecated.

This command does not reboot the machine. After trusting an EK, the next
attestation attempt succeeds. If the machine already failed attestation, reboot
it with the existing `reboot` command:

```bash
kubectl unbounded machine reboot server-01
```

---

### `kubectl unbounded machine operation`

Create and watch `MachineOperation` resources.

This command group is the resource-oriented surface for day-2 machine
operations. It creates the same `MachineOperation` CRD you can manage directly
with `kubectl get mop`, `kubectl describe mop`, and `kubectl delete mop`.

---

### `kubectl unbounded machine operation create`

Create a `MachineOperation`.

#### Required Arguments and Flags

| Name | Type | Description |
|------|------|-------------|
| `NAME` | argument | Name of the `MachineOperation` resource |
| `--kind` | string | Operation kind: `NodeReboot`, `AgentUpgrade`, `AgentReset`, `HostHardReboot`, `HostSoftReboot`, `HostPowerOff`, `HostPowerOn`, or `HostReplace` |
| `--machine` or `--selector` | string | Target one Machine by name or select Machines by label selector |

`AgentUpgrade` requires `--param downloadURL=<url>` and optionally accepts `--param sha256=<archive-sha256>`.

#### Optional Flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--param` | `key=value` | none | Operation parameter. Repeat for multiple parameters. |
| `--ttl` | `int32` | unset | Seconds after completion before cleanup. `0` keeps the operation indefinitely. |
| `--wait` | `bool` | `false` | Wait until the operation reaches `Complete` or `Failed`. |
| `--timeout` | duration | `0` | Client-side wait timeout. `0` waits indefinitely. |
| `--dry-run` | string | `none` | `none`, `client`, or `server`. |
| `-o`, `--output` | string | `name` | `name`, `yaml`, or `json`. |
| `--field-manager` | string | `kubectl-unbounded` | Field manager used on create. |
| `--kubeconfig` | string | `$KUBECONFIG` or default | Path to kubeconfig file. |

`--wait` streams progress output and can only be used with the default
`-o name` output.

#### Examples

Create a host reboot operation:

```bash
kubectl unbounded machine operation create reboot-worker-01 \
  --kind HostHardReboot \
  --machine worker-01
```

Create and wait for a node reboot operation selected by labels:

```bash
kubectl unbounded machine operation create reboot-gpu \
  --kind NodeReboot \
  --selector role=gpu \
  --wait
```

Generate YAML without creating the operation:

```bash
kubectl unbounded machine operation create poweroff-worker-01 \
  --kind HostPowerOff \
  --machine worker-01 \
  --dry-run=client \
  -o yaml
```

Upgrade the agent:

```bash
kubectl unbounded machine operation create upgrade-worker-01 \
  --kind AgentUpgrade \
  --machine worker-01 \
  --param downloadURL=https://example.com/unbounded-agent-linux-amd64.tar.gz \
  --param sha256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
```

Selector support is implemented at the CRD level. Agent operations support
selectors. Metalman bare-metal host operations support selectors when the
selector includes `unbounded-cloud.io/site=<site>`. Cloud VM host operations
currently require one operation per Machine.

---

### `kubectl unbounded machine operation wait`

Wait for an existing `MachineOperation` to reach `Complete` or `Failed`.

```bash
kubectl unbounded machine operation wait reboot-worker-01 --timeout 5m
```

Use native kubectl commands for listing and inspection:

```bash
kubectl get mop
kubectl describe mop reboot-worker-01
kubectl get mop reboot-worker-01 -o yaml
```

---

### Machine Operation Convenience Commands

Convenience commands create a `MachineOperation` with a generated operation
name, default `--ttl 300`, and `--wait=true`.

| Command | Operation kind | Notes |
|---------|----------------|-------|
| `kubectl unbounded machine node-reboot NAME` | `NodeReboot` | Restarts the node stack (the nspawn machine, the host units in `none` mode, or the container in `container` mode). The host does not reboot. |
| `kubectl unbounded machine host-hard-reboot NAME` | `HostHardReboot` | Reboots or power-cycles the host through the owning backend. |
| `kubectl unbounded machine host-soft-reboot NAME` | `HostSoftReboot` | Reboots the host OS through the in-host agent (`systemctl reboot`). |
| `kubectl unbounded machine power-off NAME` | `HostPowerOff` | Powers off the host. |
| `kubectl unbounded machine power-on NAME` | `HostPowerOn` | Powers on the host. |
| `kubectl unbounded machine agent-upgrade NAME --download-url URL [--sha256 DIGEST]` | `AgentUpgrade` | Upgrades the host-side agent binary. |
| `kubectl unbounded machine agent-reset NAME --force` | `AgentReset` | Removes the agent and managed resources from the host. Requires confirmation unless `--force` is set. |
| `kubectl unbounded machine replace NAME --force` | `HostReplace` | Destructively replaces the host. Requires confirmation unless `--force` is set. |

Common flags:

| Flag | Default | Description |
|------|---------|-------------|
| `--operation-name` | generated | Explicit `MachineOperation` name. |
| `--ttl` | `300` | Seconds after completion before cleanup. `0` keeps indefinitely. |
| `--wait` | `true` | Wait for terminal operation phase. |
| `--timeout` | `0` | Client-side wait timeout. |
| `--kubeconfig` | `$KUBECONFIG` or default | Path to kubeconfig file. |

---

### Legacy Machine Operation Commands

The older counter-backed commands remain available for compatibility:

| Command | Mechanism |
|---------|-----------|
| `kubectl unbounded machine reboot NAME` | Patches `Machine.spec.operations.rebootCounter`. |
| `kubectl unbounded machine repave NAME` | Patches `Machine.spec.operations.repaveCounter` and `rebootCounter`. |

These commands do not create `MachineOperation` resources.

---

### `kubectl unbounded overrides`

Inspect the component workload overrides the operator reads from the
`unbounded-component-overrides` ConfigMap. See
**[Workload Overrides]({{< relref "reference/workload-overrides" >}})** for the
document format and the security model.

| Command | Description |
|----------|-------------|
| `overrides validate [-f FILE]` | Check syntax, schema, and the allowlist. The checks are offline, so their answer is correct regardless of which operator version is running; they deliberately do not resolve container or volume names, which depend on the workloads the operator renders. With no `-f` it reads the live ConfigMap, so the default invocation needs a cluster. |
| `overrides list` | Show the entries the ConfigMap declares, warn about Site names that match no Site, and report any validation failure. |
| `overrides status` | Show what the operator actually applied, including any container image drift. Reads persisted state only; performs no rendering or hashing of its own. Exits non-zero when any Site reports overrides `Degraded`, so it can gate a post-apply check. |

#### Optional Flags

| Flag | Type | Description |
|------|------|-------------|
| `-f`, `--filename` | string | `validate` only. Document to check, or `-` for standard input. Repeatable. Accepts a bare overrides document or the ConfigMap manifest you would apply. |
| `--namespace` | string | Namespace holding the overrides ConfigMap. Defaults to `unbounded-system`; pass it if the operator is installed elsewhere. |
| `--kubeconfig` | string | Path to kubeconfig file. |

```bash
# Check a document before applying it.
kubectl unbounded overrides validate -f overrides.yaml

# Confirm the operator resolved and applied it.
kubectl unbounded overrides status
```

---

## Environment Variables

| Variable | Description |
|----------|-------------|
| `KUBECONFIG` | Fallback kubeconfig path when `--kubeconfig` is not provided |

## Agent subcommands for node access

Two `unbounded-agent` subcommands, run on the host, reach the node stack in every
isolation mode:

| Command | Description |
|---------|-------------|
| `unbounded-agent exec -- <cmd...>` | Run a command in the node stack. |
| `unbounded-agent logs [--unit NAME] [--follow] [--lines N]` | Stream the journal of a unit in the node stack. |
| `unbounded-agent supports-isolation MODE` | Exit zero if this agent binary can operate the isolation mode. Agent upgrades and the daemon's recovery use it. |

See [Running commands and reading logs]({{< relref "reference/agent/isolation#running-commands-and-reading-logs" >}}).

## See Also

- **[Isolation Modes]({{< relref "reference/agent/isolation" >}})** -- Where the
  node stack runs, and how to choose and change between modes.
- **[Getting Started]({{< relref "guides/getting-started" >}})** -- Walks
  through `site init` and `machine register` step by step.
- **[SSH Guide]({{< relref "guides/ssh" >}})** -- Detailed SSH provisioning
  walkthrough with examples.
- **[Workload Overrides]({{< relref "reference/workload-overrides" >}})** --
  Customizing the Deployments and DaemonSets the operator generates.
- **[CRD Reference]({{< relref "reference/machina-crd" >}})** -- Full Machine
  and Image API specification.
