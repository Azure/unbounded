---
title: "Host Operations"
weight: 1
description: "Power management and host replacement operations."
---

Host operations change the power state of the VM, PXE host, or bare-metal
machine. They are handled by `azure-machine-ops-controller` for Azure VMs and by
`metalman` for PXE/bare-metal machines with BMC. The exception is
`HostSoftReboot`, which the `unbounded-agent` daemon on the host executes.

For metalman-managed bare-metal machines, host operations may target a single
machine with `spec.machineRef` or a group of machines with
`spec.machineSelector`, like every other operation kind except `HostAllocate`
and `HostRelease`. A selector operation is matched against Machine
labels by machina-controller, which creates one child operation per matched
Machine and releases them at the pace in `spec.rollout`. The parent's status
has counts; each child has its machine's result. Agents and provider
controllers execute only the child operations.

For `machineRef` operations, exactly one metalman instance owns each
operation, and the other instances ignore it without changing its status:

- A `machineRef` operation is owned by the metalman instance for the target
  Machine's `unbounded-cloud.io/site`. The default unlabeled metalman instance
  owns operations for Machines that have no site label.
- An operation that mounts boot media is owned by the metalman instance for
  the boot media's site.

An operation that no metalman instance can own is marked `Failed`. This covers
a `machineRef` that names a Machine that does not exist.

For Azure VMs, run `azure-machine-ops-controller` scoped to the Machine's site and
provider, for example `--site=remote --provider=AzureVM`. A scoped controller
only executes operations whose target Machine has the matching
`unbounded-cloud.io/site` label and `spec.provider`; other controllers ignore
the operation.

## Provider Requirements

Host operations require out-of-band management access to the machine through a
cloud provider API or BMC. The controller executing the operation communicates
directly with the provider rather than through the agent on the host.

`HostSoftReboot` is the exception: the agent reboots the host OS itself, so it
works on any machine running the agent, including SSH-joined machines.

Machines joined via SSH do not have a cloud provider or BMC backing them.
`HostHardReboot`, `HostPowerOff`, `HostPowerOn`, and `HostReplace` cannot work
for SSH-joined machines because there is no out-of-band API to power-cycle,
power on, or recreate the machine. Use `HostSoftReboot` to reboot them.

| Operation | Azure VM | Bare metal (BMC) | SSH-joined |
|-----------|----------|-------------------|------------|
| `HostHardReboot` | Yes | Yes | Not supported |
| `HostSoftReboot` | Yes (agent) | Yes (agent) | Yes (agent) |
| `HostPowerOff` | Yes | Yes | Not supported |
| `HostPowerOn` | Yes | Yes | Not supported |
| `HostReplace` | Yes | Yes | Not supported |

## HostHardReboot

Reboots or power-cycles the host through the provider or BMC. Use this when a
host is unresponsive or you need to apply host-level changes that require a
restart.

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineOperation
metadata:
  name: reboot-worker-01
spec:
  machineRef: worker-01
  operationKind: HostHardReboot
```

```bash
kubectl apply -f reboot-worker-01.yaml
kubectl get mop reboot-worker-01 -w
```

```
NAME                KIND              MACHINE      PHASE        AGE
reboot-worker-01    HostHardReboot    worker-01    Pending      0s
reboot-worker-01    HostHardReboot    worker-01    InProgress   2s
reboot-worker-01    HostHardReboot    worker-01    Complete     45s
```

### Provider Behavior

| Provider | Action |
|----------|--------|
| Azure VM | `VirtualMachinesClient.BeginRestart` |
| Bare metal (BMC) | Redfish power reset |

## HostSoftReboot

Reboots the host operating system from inside the host. The `unbounded-agent`
daemon runs `systemctl reboot`, so systemd stops services in order before the
host restarts. No cloud provider or BMC access is needed. Use this to apply
kernel or OS changes on a healthy host. If the host is unresponsive, use
`HostHardReboot` instead.

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineOperation
metadata:
  name: soft-reboot-worker-01
spec:
  machineRef: worker-01
  operationKind: HostSoftReboot
```

```bash
kubectl unbounded machine host-soft-reboot worker-01
```

The agent marks the operation `InProgress` and records the current kernel boot
ID in `status.targets[].bootID` before it issues the reboot. When the agent
starts again, it marks the operation `Complete` if the boot ID changed, or
`Failed` if the host did not reboot. The operation is reported only after the host comes back and the agent
reconnects to the cluster.

The agent does not start a `HostSoftReboot` while a `HostHardReboot`,
`HostPowerOff`, `HostPowerOn`, or `HostReplace` targeting the same Machine is
unfinished. A `HostReplace` that still holds boot media, or has not confirmed
the host booted from disk, counts as unfinished even after it fails or
completes. The operation stays `Pending` and `status.message` names the
operation it is waiting for. Out-of-band operations do not wait for a
`HostSoftReboot`, so you can always use them to recover a host. If an
out-of-band operation will never finish, for example because no controller
handles it, delete it to let the `HostSoftReboot` run.

## HostPowerOff

Powers off the VM or physical host. The machine remains registered but stops
running workloads. Use this for scaling in, cost savings during off-hours, or
maintenance windows.

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineOperation
metadata:
  name: poweroff-worker-01
spec:
  machineRef: worker-01
  operationKind: HostPowerOff
```

```bash
kubectl apply -f poweroff-worker-01.yaml
```

### Provider Behavior

| Provider | Action |
|----------|--------|
| Azure VM | `VirtualMachinesClient.BeginPowerOff` |
| Bare metal (BMC) | Redfish power off |

## HostPowerOn

Powers on or starts the VM or physical host. Use this to scale back out after a
`HostPowerOff` or to bring machines online for scheduled workloads.

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineOperation
metadata:
  name: poweron-worker-01
spec:
  machineRef: worker-01
  operationKind: HostPowerOn
```

```bash
kubectl apply -f poweron-worker-01.yaml
```

### Provider Behavior

| Provider | Action |
|----------|--------|
| Azure VM | `VirtualMachinesClient.BeginStart` |
| Bare metal (BMC) | Redfish power on |

## HostReplace

Deletes and recreates the VM or reimages the physical host. The new host is
bootstrapped with fresh cloud-init or equivalent first-boot configuration,
installs `unbounded-agent`, and the agent recreates the node so it rejoins the
cluster.

This is the most disruptive host operation. Use it when you need to replace the
host OS, change VM sizing, or recover from corruption that a reboot cannot fix.

On Azure the VM is deleted and created again under the same name. It gets a
new OS disk from the host image, and its network interfaces and managed data
disks are detached before the delete and attached to the new VM. The operation
is refused, before anything is changed, for a VM that cannot be recreated this
way:

- a Windows VM, or a Linux VM that allows password authentication
- a VM with an unmanaged (VHD) OS disk or data disk
- a VM whose network interfaces were defined inline with the VM instead of
  being attached by ID
- a VM that was not created from an image, when the operation names no host
  image

VM extensions are not installed on the new VM, and a system-assigned managed
identity gets a new principal, so role assignments made to the old one must be
made again. A VM that changes after the operation started, for example because
a disk is attached, is not deleted: the operation fails and a new one replaces
the VM as it is then.

A user-assigned managed identity stays on the new VM, so the controller's
Azure identity needs
`Microsoft.ManagedIdentity/userAssignedIdentities/assign/action` on each one;
the Managed Identity Operator role grants it. This includes identities that an
Azure Policy attaches to every VM. Without it Azure rejects the first change
to the VM, and the operation fails with `AuthFailed` and leaves the VM as it
was.

Before the delete, the operation changes the VM's delete options so that its
network interfaces and data disks survive, and tags the VM with
`unbounded-replace-pending` and `unbounded-replace-restore`. An operation that
fails while the VM still exists undoes both. If the `MachineOperation` is
deleted in between, they stay; the next `HostReplace` restores the original
options from the tags, or refuses the VM if it changed since and tells you
which tags to remove.

If Azure rejects the new VM after the old one is deleted, for example because
of quota, the operation fails and the VM must be recreated manually. Its
network interfaces and data disks are left in place.

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineOperation
metadata:
  name: replace-worker-01
spec:
  machineRef: worker-01
  operationKind: HostReplace
```

```bash
kubectl apply -f replace-worker-01.yaml
kubectl get mop replace-worker-01 -w
```

```
NAME                 KIND           MACHINE      PHASE        AGE
replace-worker-01    HostReplace    worker-01    Pending      0s
replace-worker-01    HostReplace    worker-01    InProgress   3s
replace-worker-01    HostReplace    worker-01    Complete     4m
```

Operation completion means the replacement VM or host has been created. It does
not mean the Kubernetes Node is Ready. The Machine controller continues tracking
whether the Node disappears and rejoins.

For bare-metal PXE replacements, metalman keeps the `MachineOperation` active
until the replacement Node object exists so provisioning retries can continue if
cloud-init times out before the node rejoins.

### Provider Behavior

**Azure VM** - reads the existing VM model, detaches NICs and data disks,
deletes the VM resource, and recreates the same VM name with fresh cloud-init
custom data that installs `unbounded-agent`. The old OS disk is not reused.
Configure `azure-machine-ops-controller --api-server-endpoint` with an API server
address reachable from replaced hosts; the generated agent bootstrap config uses
that value. A Machine that declares the experimental `spec.isolation: container`
is replaced only when `azure-machine-ops-controller` runs with
`--experimental-container-isolation`; see
[Enabling the container mode](https://unbounded-cloud.io/reference/agent/isolation/#enabling-the-container-mode).

**Bare metal (PXE)** - metalman sets the PXE or HTTP boot override, force-restarts
the machine through Redfish, writes the selected host OS image, installs or
configures the agent, and lets the agent create the nspawn node. The
`MachineOperation` records per-machine progress in `status.targets[]`; each
target completes after `BootImageWritten=True`, `CloudInitDone=True`, and the
corresponding Kubernetes Node object exists. Metalman also latches
`status.conditions[type=BootLoaderDownloaded]` to `True` when the machine first
downloads the initial PXE boot loader for the operation, typically over TFTP.
For installer visibility, `status.conditions[type=BootImageWritten]` starts as
`Unknown`, transitions to `False` when the PXE installer starts and requests the
disk image, and transitions to `True` when the installer finishes and sends the
existing PXE disable signal. `status.conditions[type=CloudInitDone]` tracks the
first boot after the image is written: it starts as `Unknown`, moves to `False`
when cloud-init starts, and then records either final success or a summarized
failure without updating for every cloud-init log entry.

### HostReplace vs Node Recreation

`HostReplace` deletes and recreates the entire host. If you only need to replace
the nspawn rootfs (for example, to upgrade the Kubernetes version), delete the
Kubernetes Node object instead and let the agent reconcile. See
[Node Operations](https://unbounded-cloud.io/guides/operations/node-operations/) for
details.

## See Also

- [Machine Operations Overview](https://unbounded-cloud.io/guides/operations/)
- [MachineOperation CRD Reference](https://unbounded-cloud.io/reference/machina-crd/)
