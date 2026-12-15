---
title: "Machine Operations"
weight: 7
description: "Day-2 lifecycle operations for scaling, upgrades, and troubleshooting."
---

Machine operations are job-like custom resources that let you perform day-2
lifecycle actions on Unbounded machines. Each operation targets one or more
machines and is handled by the component that owns the relevant boundary.

## Boundaries

Unbounded has two lifecycle boundaries:

- **Host** - the VM, PXE host, or bare-metal machine. Host operations change
  the power state or replace the host entirely.
- **Node** - the `systemd-nspawn` container running kubelet, containerd, CNI
  plugins, and pod workloads. Node operations restart the container while
  leaving the host running.

The agent itself is a third operational target. Agent operations upgrade or
remove the host-resident agent binary and its managed resources.

## Operations at a Glance

| Operation | Boundary | Responsible Component | Description |
|-----------|----------|-----------------------|-------------|
| `HostPowerOff` | Host | `azure-machine-ops-controller` / `metalman` | Power off the VM or physical host. |
| `HostPowerOn` | Host | `azure-machine-ops-controller` / `metalman` | Power on or start the VM or physical host. |
| `HostHardReboot` | Host | `azure-machine-ops-controller` / `metalman` | Reboot or power-cycle the host out of band. |
| `HostSoftReboot` | Host | `unbounded-agent` | Reboot the host OS from inside the host (`systemctl reboot`). |
| `HostReplace` | Host | `azure-machine-ops-controller` / `metalman` | Delete and recreate the VM or reimage the physical host. |
| `NodeReboot` | Node | `unbounded-agent` | Restart the nspawn container without replacing the rootfs. |
| `AgentUpgrade` | Agent | `unbounded-agent` | Replace the host agent binary using blue-green staging. |
| `AgentReset` | Agent | `unbounded-agent` | Remove the agent and all managed resources from the host. |

## Component Ownership

`azure-machine-ops-controller` owns Azure VM host operations. Other providers
run their own machine-ops controller. It maps `HostPowerOff`, `HostPowerOn`,
`HostHardReboot`, and `HostReplace` to provider APIs based on
`Machine.spec.host.azure` or `Machine.spec.host.external`. Deprecated
top-level provider fields remain readable for existing Machines.

`metalman` owns bare-metal host operations for PXE-managed machines. It uses
Redfish/BMC control for power state and boot-order changes.

`unbounded-agent` owns node and agent operations because it runs on the host
alongside `machinectl`, systemd, and the nspawn rootfs.

## Creating an Operation

Operations are created by applying a `MachineOperation` resource. Target a
single machine with `spec.machineRef` or a group of machines with
`spec.machineSelector`. Every operation kind works with a selector except
`HostAllocate` and `HostRelease`. The selector matches Machine labels;
machina-controller creates one child operation per
matched Machine and releases them at the pace in `spec.rollout`. The parent's
status has counts; each child has its machine's result. Agents and provider
controllers execute only the child operations.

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
```

If you have the kubectl plugin installed, you can create the same operation
imperatively:

```bash
kubectl unbounded machine operation create reboot-worker-01 \
  --kind HostHardReboot \
  --machine worker-01
```

Convenience commands are also available for common single-machine operations:

```bash
kubectl unbounded machine node-reboot worker-01
kubectl unbounded machine host-hard-reboot worker-01
kubectl unbounded machine host-soft-reboot worker-01
kubectl unbounded machine power-off worker-01
kubectl unbounded machine power-on worker-01
kubectl unbounded machine agent-upgrade worker-01 --download-url https://example.com/agent.tar.gz
kubectl unbounded machine agent-reset worker-01 --force
```

## Checking Status

Operations move through phases: `Pending`, `InProgress`, `Complete`, or
`Failed`.

```bash
# List all operations
kubectl get machineoperations

# Short name
kubectl get mop

# Watch a specific operation
kubectl get mop reboot-worker-01 -w

# View machines and operations together
kubectl get machines,mop

# Detailed status
kubectl describe mop reboot-worker-01
```

Example output:

```
NAME                KIND              MACHINE      PHASE       AGE
reboot-worker-01    HostHardReboot    worker-01    Complete    2m
```

## Cleanup

Set `spec.ttlSecondsAfterFinished` to automatically delete completed or failed
operations:

```yaml
spec:
  ttlSecondsAfterFinished: 3600
```

## Next Steps

- [Host Operations](https://unbounded-cloud.io/guides/operations/host-operations/) -
  power management and host replacement
- [Node Operations](https://unbounded-cloud.io/guides/operations/node-operations/) -
  restarting the nspawn container and node recreation
- [Agent Operations](https://unbounded-cloud.io/guides/operations/agent-operations/) -
  upgrading and resetting the agent
- [Automation Patterns](https://unbounded-cloud.io/guides/operations/automation/) -
  scaling, rolling upgrades, and troubleshooting workflows
