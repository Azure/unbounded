---
title: "Architecture"
weight: 1
description: "High-level architecture of Unbounded."
---

## Overview

Unbounded extends a standard Kubernetes cluster so that worker Nodes can
run in any environment -- cloud, on-premises, or edge -- and join back to a
central control plane. It adds:

- **CRD-driven lifecycle management** for remote machines (`Machine`).
- **Two provisioning paths**: SSH-based (machina) and PXE-based (metalman).
- **Cross-site networking** via WireGuard tunnels ([unbounded-net](https://unbounded-cloud.io/concepts/networking/)).

![Architecture overview: Control-Plane Cluster with machina and metalman controllers, provisioning Remote Nodes via SSH and Bare-Metal Nodes via PXE, connected through WireGuard Gateway Nodes](../../img/architecture-overview.svg)

## Components

### machina -- SSH Provisioning Controller

Binary `cmd/machina`, deployed as `machina-controller` in the `unbounded-system`
namespace. Built on controller-runtime.

**Responsibilities:**

- Watches `Machine` and `Node` resources.
- Provisions remote hosts over SSH: TCP probe, SSH connect (direct or via
  bastion), copy and execute an install script.
- Sets kubelet's Node name during SSH provisioning to the nonempty
  `spec.kubernetes.nodeRef.name`, if supplied, or to the Machine name.
  The host's OS hostname is unchanged.
- Detects the corresponding Node by the explicit Node reference, or by the
  Machine name when the reference is absent, and transitions the Machine phase
  to Ready. Existing differently named Nodes require an explicit Node reference;
  they are not automatically renamed or rebound.

**Startup resolution:** resolves API server address from
`KUBERNETES_SERVICE_HOST`, cluster CA from the `kube-root-ca.crt` ConfigMap,
DNS from `kube-dns`, and Kubernetes version from `/version`. On AKS the
annotation `kubernetes.azure.com/set-kube-service-host-fqdn: "true"` maps the
service host to a public FQDN.

**Configuration:** ConfigMap mounted at `/etc/machina/config.yaml`
(`metricsAddr`, `probeAddr`, `enableLeaderElection`, `maxConcurrentReconciles`,
`provisioningTimeout`, `experimentalContainerIsolation`). The Go code defaults `maxConcurrentReconciles` to 10,
but the shipped ConfigMap (rendered from `deploy/machina/03-config.yaml.tmpl`) sets it to 50.
`provisioningTimeout` defaults to 5 minutes. `experimentalContainerIsolation`
(default false) enables the experimental `container` isolation mode; see
[Isolation modes](https://unbounded-cloud.io/reference/agent/isolation/).

### metalman -- Bare Metal PXE Controller

Binary `cmd/metalman`, deployed as `metalman-controller` in `unbounded-system`.

Runs three reconcilers and four network servers:

| Reconciler / Server     | Role                                                        |
|-------------------------|-------------------------------------------------------------|
| OCIReconciler           | Pulls and caches OCI netboot images from container registries. |
| Redfish Reconciler      | Observes untrusted BMC certificates, verifies the trusted fingerprint from `spec.host.netboot.redfish.certFingerprint`, and maintains the `RedfishReachable` condition. |
| MachineOperation Reconciler | BMC power control, boot override, reboot, and repave operations via Redfish REST. |
| DHCP server (UDP/67)    | Static IP assignment by MAC address.                        |
| TFTP server (UDP/69)    | Bootloader delivery.                                        |
| HTTP server (TCP/8880)  | Kernel, initrd, Go-templated configs, `/attest` (TPM), `/pxe/disable`. |
| Health server (TCP/8081)| Liveness and readiness probes.                              |

Site-based scoping: the `--site` flag and the `unbounded-cloud.io/site` label
restrict each instance to a subset of Machines. Leader election is per-site.

### kubectl-unbounded -- CLI Plugin

Binary `cmd/kubectl-unbounded`. Provides subcommands:

| Subcommand         | Purpose |
|--------------------|---------|
| `install`          | Bootstraps CRDs and `unbounded-operator`; component workloads are reconciled from `Site.spec.components`. |
| `site init`        | Initializes a new site (requires `unbounded-operator` to be installed first): creates site resources and the bootstrap token. |
| `machine register`   | Registers a machine to a site, creating a `Machine` CR with auto-discovery of SSH secrets and bootstrap tokens. |

### inventory -- Hardware Collector

Four binaries under `cmd/inventory` (private packages under `cmd/inventory/internal`):

| Binary                 | Role |
|------------------------|------|
| `inventory-agent`      | Runs on target nodes and collects chassis, BMC, CPU, memory, disk, NIC, GPU, LLDP, and NVLink data, writing to a local SQLite database and publishing to the aggregator over gRPC. |
| `inventory-aggregator` | Receives collected inventory and stores it in PostgreSQL. |
| `inventory-viewer`     | Read-only web interface for browsing the collected inventory. |
| `inventory-inspector`  | Scheduled job that inspects the stored inventory for conflicts. |

The aggregator, viewer, and inspector are cluster workloads and ship as container
images. The agent is not: it runs directly on the node as root, reading DMI,
IPMI, sysfs, and procfs, so it ships as a released binary. It is a one-shot
collector rather than a daemon, which suits a periodic invocation on the host.
Nothing currently delivers or schedules it.

Inventory is not yet reconciled by `unbounded-operator`, so its manifests under
`deploy/inventory` are applied directly.

## Custom Resources

API group `unbounded-cloud.io`, version `v1alpha3`. CRD manifests live in
`deploy/machina/crd/`. See the [CRD Reference](https://unbounded-cloud.io/reference/machina-crd/) for
full field documentation.

### Machine (cluster-scoped, short name: `mach`)

Represents a host and drives its lifecycle.

| Spec field            | Description |
|-----------------------|-------------|
| `spec.ssh`            | SSH connectivity (host, port, user, privateKeyRef) and optional bastion config. |
| `spec.host.netboot`   | PXE config: machine image reference, optional netboot image override, dhcpLeases, Redfish settings, and trust anchors. Legacy `spec.pxe` remains a fallback. |
| `spec.kubernetes`     | Kubernetes version, bootstrapTokenRef, nodeRef, nodeLabels. |

Status includes phase, message, conditions, SSH fingerprint, observed Redfish
certificate, and the bootstrap credential. The API defines condition type
constants including `Provisioned`, `SSHReachable`, `RedfishReachable`,
`Provisioning`, `CloudInitDone`, and `RepavePending`. Day-2 reboot and repave
progress is tracked on `MachineOperation` objects rather than on the Machine
itself.

### Netboot OCI Images

Metalman uses two OCI images for PXE repaves. `Machine.spec.host.netboot.image`
references the machine image containing `/disk/disk.img.gz`.
`Machine.spec.host.netboot.netbootImage` optionally references the reusable PXE
boot environment; when omitted, Metalman uses its configured default `netboot`
image. `Machine.spec.host.netboot.architecture` selects the OCI platform
manifest for both images and defaults to `amd64`.

Netboot images contain all files needed for PXE booting under `/disk/`. Files
with a `.tmpl` suffix are Go templates rendered per-machine at serve time. A
`metadata.yaml` provides image-level configuration such as `dhcpBootImageName`.

### Resource relationships

![Resource relationships: Secrets and OCI Images referenced by Machine spec fields, with Node-Machine matching by Node reference or Machine name](../../img/architecture-resource-relationships.svg)

## Network Architecture

Cross-site networking is provided by **unbounded-net**, a WireGuard-based CNI
plugin.

- **Gateway nodes** are labeled `unbounded-cloud.io/unbounded-net-gateway=true`
  and expose public IPs with UDP ports 51820-51899.
- Remote nodes establish WireGuard tunnels directly to gateway public IPs (no
  STUN/TURN).
- Pods and Services are routable across sites.
- CRDs: `GatewayPool`, `Site` (nodeCidrs, podCidrAssignments),
  `SiteGatewayPoolAssignment`.
- Clusters without an existing CNI are created with `NetworkPlugin: None` and
  unbounded-net serves as the CNI. Clusters with an existing CNI (e.g. Cilium,
  Calico) set `manageCniPlugin: false` on the Site resource.

![Network architecture: Remote Site node connects via WireGuard UDP tunnel to Gateway Node in Control-Plane Cluster, which routes to Cluster Pods via vxlan](../../img/architecture-network.svg)

## Provisioning Pipelines

### SSH Path (machina)

![SSH provisioning pipeline: kubectl machine register creates Machine CR, machina reconciles with TCP probe, SSH connect, script execution, kubelet joins, Node appears, Machine becomes Ready](../../img/architecture-ssh-provisioning.svg)

Requeue intervals: Pending 30s, Failed 60s, Joining 30s, Ready 5m.

Two install scripts exist in `internal/provision/assets/`:

- `aks-flex-node-install.sh` (AKS Flex Node path): runs `ConfigureBaseOS`,
  containerd install, kubelet/kubeadm install, and `kubeadm join`.
- `unbounded-agent-install.sh`: installs and runs the unbounded agent.

For a walkthrough, see the [SSH Provisioning Guide](https://unbounded-cloud.io/guides/ssh/).

### PXE Path (metalman)

1. `Machine` CR created with `spec.host.netboot` (or legacy `spec.pxe`).
2. Metalman observes the BMC certificate. An administrator verifies the
   observed fingerprint and runs `kubectl unbounded machine trust` to pin it
   in `spec.host.netboot.redfish.certFingerprint`; metalman then reports
   `RedfishReachable=True`.
3. A `HostReplace` `MachineOperation` requests a repave; metalman sets the PXE or HTTP boot override and force-restarts the host through Redfish.
4. Host PXE-boots: DHCP (IP + boot filename) -> TFTP (bootloader) -> HTTP
   (kernel, initrd, configs).
5. Init script: writes disk image, injects configs, calls `/pxe/disable`,
   reboots.
6. Cloud-init: installs containerd, kubelet, tpm2-tools.
7. TPM attestation: TOFU Endorsement Key pinning,
   `MakeCredential`/`ActivateCredential` exchange, AES-256-GCM encrypted
   bootstrap token delivered via `/attest`.
8. kubelet TLS-bootstraps into the cluster.
9. Subsequent reboots: GRUB chainloads the local OS (no PXE).

For a walkthrough, see the [PXE Provisioning Guide](https://unbounded-cloud.io/guides/pxe/).

## Security Model

| Area | Mechanism |
|------|-----------|
| SSH keys | Ed25519, RSA, and ECDSA supported (user-provided). Stored as Secrets in `unbounded-system`. |
| SSH host verification | Currently disabled (`InsecureIgnoreHostKey`). The `status.ssh.fingerprint` field exists in the CRD but host key verification is not yet enforced. |
| Bootstrap tokens | Standard kubeadm tokens (`token-id` + `token-secret`). SSH path passes as env var; PXE path encrypts via TPM. |
| TPM attestation | TOFU EK pinning. AES-256-GCM encrypted service-account tokens with 1-hour expiry. The token credential ID is recorded in `Machine.status.bootstrap`; metalman approves kubelet CSRs only for the matching Machine's node name. Clients are identified by TCP peer address only (no proxy headers). Requires Kubernetes 1.30+. |
| Redfish TLS | Trusted cert fingerprint from `spec.host.netboot.redfish.certFingerprint`. Untrusted observations are recorded in `status.redfish.observedCertFingerprint` and reported through `RedfishReachable`. Legacy status pins are migrated to spec. |
| RBAC | Separate ServiceAccounts, Roles, and ClusterRoles per controller. Admission policies prevent node bootstrap tokens and agent daemon credentials from modifying the Redfish trust anchor, legacy status pins, or MachineOperation boot media. |
| Secret access | Via Kubernetes API only; never mounted as volumes. |

## Deployment

All components deploy into the `unbounded-system` namespace. Installation is driven
by the unbounded operator: `kubectl unbounded install` bootstraps the CRDs and the
operator, and `site init` creates or updates `Site` resources (and writes the
bootstrap token). The operator then reconciles component workloads from each
`Site.spec.components`. The manifests below are plain numbered YAML files (no Helm
or Kustomize) that the operator renders and applies; they are not meant to be
applied by hand.

To customize the generated Deployments and DaemonSets, use
[workload overrides](https://unbounded-cloud.io/reference/workload-overrides/) rather than
editing them directly: the operator applies with server-side apply and reclaims
every field it declares on the next reconcile.

| Directory | Contents |
|-----------|----------|
| `deploy/machina/crd/` | `Machine` CRD definition. |
| `deploy/machina/` | Namespace, RBAC (machina + metalman), ConfigMap, Deployment, Service. |

Resource defaults for both controllers: 100m CPU / 128Mi memory requests,
500m CPU / 256Mi memory limits. Both tolerate `CriticalAddonsOnly`.

Container images are multi-stage builds on Azure Linux 3.0, built with
`podman`. CRDs are generated with `controller-gen` v0.20.1.

**Build toolchain:** Go 1.25.7, controller-runtime v0.23.3.

## See Also

- **[Project Overview](https://unbounded-cloud.io/concepts/overview/)** -- Conceptual
  introduction to the system components.
- **[Networking Concepts](https://unbounded-cloud.io/concepts/networking/)** -- How
  unbounded-net provides cross-site pod connectivity.
- **[Racer Distributed Cache](https://unbounded-cloud.io/concepts/racer/)** -- Shared
  object caching on existing nodes, when to use it, origins, and access
  boundaries.
- **[Networking Reference](https://unbounded-cloud.io/reference/networking/)** -- Full
  unbounded-net CRDs, configuration, routing flows, and operations.
- **[Bare Metal Concepts](https://unbounded-cloud.io/concepts/bare-metal/)** -- PXE boot,
  TPM attestation, and metalman internals.
- **[CLI Reference](https://unbounded-cloud.io/reference/cli/)** -- `kubectl unbounded`
  command and flag reference.
- **[CRD Reference](https://unbounded-cloud.io/reference/machina-crd/)** -- Machine
  API specification.
