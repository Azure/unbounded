# Node host facts

## Problem

Operators need the host OS and running agent version on the Kubernetes Node to diagnose differences across workers. An isolated worker can use a different OS distribution or release from its host. Kubelet reports the worker userspace in `Node.status.nodeInfo.osImage`, so that field does not identify the host OS.

## Proposal

The publisher reports the host OS and running agent version on its own Node, not on a Machina Machine. This does not change the Unbounded daemon's Machine registration at startup:

```yaml
metadata:
  annotations:
    unbounded-cloud.io/host-os-image: "Microsoft Azure Linux 3.0"
    unbounded-cloud.io/agent-version: "unbounded-agent/v0.0.10"
```

The OS image is the host's `/etc/os-release` `PRETTY_NAME`, not the worker-image classifier's output or a value to parse. If `PRETTY_NAME` is unavailable, leave that annotation alone and still report the agent version. Kubelet retains ownership of `osImage` and `kernelVersion`.

The caller supplies `<product>/<version>` from the executing binary's build metadata and a report interval to `Run`. `unbounded-agent daemon --node-facts-report-interval` defaults to `1m`. Setting it to `0` disables the publisher without clearing existing annotations; negative intervals are invalid. When enabled, the shared `SetupNodeFacts` registers a manager runnable outside the lifecycle queue. It runs once at startup and then at the configured interval, reading the local Node from the existing name-scoped cache. When a value changes or an annotation is missing, it patches only the affected annotations. If the Node is missing or the patch fails, the next pass retries without blocking join or machine operations.

## Authorization

Use the daemon's existing credential, not the worker kubelet's. The daemon certificate has a Kubernetes node identity, so the patch depends on the cluster's Node authorization and admission policy. Do not broaden Node RBAC. The annotation is informational and must not be used as proof of host identity or for policy enforcement.

Before validating on AKS Flex, wire the publisher into the separate Flex binary and use its actual daemon credential for server-side dry-runs: accept the patch on its own Node and reject it on another. The AKS Flex sandbox verified the host/worker OS distinction but could not test patch authorization because the Flex daemon credential was unavailable.
