---
title: "Configuration"
weight: 1
description: "JSON configuration file specification for the unbounded-agent."
---

The agent reads a JSON config file whose path is set through the
`UNBOUNDED_AGENT_CONFIG_FILE` environment variable. This config can be
generated from the cluster using the
[`kubectl unbounded machine manual-bootstrap`](https://unbounded-cloud.io/reference/cli/)
command, or authored by hand.

The same config is used by `unbounded-agent start` and
`unbounded-agent preflight`. Before bootstrap, run preflight on the target host
to validate the loaded config, host prerequisites, API server reachability,
artifact sources, node stack provisioning paths, and GPU driver readiness when
applicable. See [Agent Preflight](https://unbounded-cloud.io/reference/agent/preflight/)
for command usage, exit behavior, and the current check list.

## Example

```json
{
  "MachineName": "mysite-worker-01",
  "Cluster": {
    "CaCertBase64": "<base64-encoded CA certificate>",
    "ClusterDNS": "10.0.0.10",
    "Version": "1.33.1"
  },
  "Kubelet": {
    "ApiServer": "https://api.example.com:6443",
    "Auth": {
      "BootstrapToken": "abc123.0123456789abcdef"
    },
    "Labels": {
      "unbounded-cloud.io/site": "mysite"
    },
    "RegisterWithTaints": [],
    "Configuration": {
      "maxPods": 250,
      "imageGCHighThresholdPercent": 85,
      "imageGCLowThresholdPercent": 80
    },
    "ImageCredentialProvider": {
      "ConfigPath": "/etc/kubernetes/credential-provider.yaml",
      "BinDir": "/usr/local/lib/kubelet-credential-providers"
    }
  }
}
```

Opt-in registry authentication on AKS Flex nodes is configured through the
operator, not these agent settings. See the
[ACR attachment guide](https://unbounded-cloud.io/guides/gantry/#acr-attachment-and-explicit-authentication-on-flex-nodes)
for the workflow and requirements.

## Fields

| Field | Description |
|---|---|
| `MachineName` | *(optional)* Name of the Kubernetes `Machine` and node. When omitted, the agent resolves it at startup from the `AGENT_MACHINE_NAME` environment variable, falling back to the host hostname. |
| `Cluster.CaCertBase64` | Base64-encoded cluster CA certificate. |
| `Cluster.ClusterDNS` | ClusterIP of the kube-dns Service. |
| `Cluster.Version` | Kubernetes version to install (e.g. `1.33.1`). |
| `Kubelet.ApiServer` | Address of the Kubernetes API server. |
| `Kubelet.Auth.BootstrapToken` | Token used for TLS bootstrapping (omit when using TPM attestation). |
| `Kubelet.Labels` | Key-value labels applied to the Node on registration. |
| `Kubelet.RegisterWithTaints` | Taints applied to the Node on registration (`key=value:effect`). |
| `Kubelet.Configuration` | *(optional)* JSON object merged over the generated `kubelet.config.k8s.io/v1beta1` `KubeletConfiguration`. Use kubelet configuration field names such as `maxPods`, `podPidsLimit`, and `imageGCHighThresholdPercent`. Setting `apiVersion`, `kind`, `authentication`, `authorization.mode`, `clusterDNS`, `containerRuntimeEndpoint`, `registerWithTaints`, or `rotateCertificates` here is not supported because the agent configures those fields. |
| `Kubelet.ImageCredentialProvider.ConfigPath` | *(optional)* Absolute path inside the node stack (the nspawn machine, or the host in `none` mode) to a kubelet exec image credential provider configuration file or supported configuration directory. Must be set together with `BinDir`. |
| `Kubelet.ImageCredentialProvider.BinDir` | *(optional)* Absolute path inside the node stack containing exec image credential provider binaries. The files must be included in the OCI rootfs or exposed through an additional host mount. |
| `Isolation` | *(optional)* Where the node stack runs: `nspawn`, `none`, or `container`. Empty means `nspawn`. Other values are rejected, and `container` is rejected unless `Experimental.ContainerIsolation` is set. How it is set and overridden is described in [Selecting a mode](https://unbounded-cloud.io/reference/agent/isolation/#selecting-a-mode); changing it on a running host does nothing, see [Changing the mode](https://unbounded-cloud.io/reference/agent/isolation/#changing-the-mode). |
| `Experimental.ContainerIsolation` | *(optional)* `true` opts the host in to the experimental `container` isolation mode: bootstrap in it, and a later change of the node to it. Default `false`. Machina with `experimentalContainerIsolation`, `metalman serve-pxe --experimental-container-isolation`, `azure-machine-ops-controller --experimental-container-isolation` (for a host replace) and `kubectl unbounded machine manual-bootstrap --experimental-container-isolation` set it. See [Enabling the container mode](https://unbounded-cloud.io/reference/agent/isolation/#enabling-the-container-mode). |
| `OCIImage` | *(optional)* OCI registry reference, `oci-layout://` directory, or HTTPS URL to a tarred OCI image layout. Uses the built-in default image when empty. The agent automatically selects the archive's single tagged image reference. HTTPS URLs may include signed query strings such as Azure Blob SAS parameters. |
| `NvidiaToolkit.CTKPath`, `NvidiaToolkit.ContainerRuntimePath` | *(optional)* Absolute, clean paths of `nvidia-ctk` and `nvidia-container-runtime` on a host that installs the NVIDIA Container Toolkit somewhere other than `/usr/bin`. An unset field keeps its default. Only valid with `Isolation: none`. Not set by the Machine resource. See [Toolkit and CDI in `none` mode](https://unbounded-cloud.io/reference/gpu/nvidia/#toolkit-and-cdi-in-none-mode). |
| `OfflineArtifacts.Source` | *(optional)* Complete bootstrap artifact source. Accepts an absolute directory, `file://` directory, `oci://` artifact reference, or HTTPS tar/tar.gz archive. HTTPS archives are downloaded and extracted into the host artifact cache, and their URLs may include signed query strings such as Azure Blob SAS parameters. |
| `LocalDNS.Enabled` | *(optional)* Runs a CoreDNS cache in the node stack (the nspawn machine, or a host unit in `none` mode) and configures machine and ClusterFirst DNS through separate link-local listeners. |
| `LocalDNS.NodeListenerIP` | *(optional)* Listener used by machine services and Default-policy pods. Defaults to `169.254.10.10`. |
| `LocalDNS.ClusterListenerIP` | *(optional)* Listener supplied to kubelet for ClusterFirst pods. Defaults to `169.254.10.11`. |
| `LocalDNS.MetricsAddress` | *(optional)* Native CoreDNS Prometheus bind address. Defaults to port `9253` on the IPv4 node address selected by following kubelet's non-cloud behavior: `Kubelet.NodeIP`, an IP-valued node name, a host-local node-name DNS result, then the host's default-route interface. |
| `LocalDNS.CPULimitInMilliCores` | *(optional)* CoreDNS slice CPU quota. Defaults to `2000`. |
| `LocalDNS.MemoryLimitInMB` | *(optional)* CoreDNS slice memory limit. Defaults to `128`. |
| `LocalDNS.RequiredPlugins` | *(optional)* Additional plugins that the selected binary must report through `coredns -plugins`. |
| `LocalDNS.CorefileTemplate` | *(optional)* Full replacement Go template for the Corefile. Empty uses the built-in two-listener template. |
| `Downloads.CoreDNS` | *(optional)* CoreDNS URL, BaseURL, and version override. The default version is `1.14.7`. The offline manifest `versions.coredns` takes precedence when offline artifacts are configured. |
| `Attest.URL` | *(optional)* Base URL of a metalman serve-pxe instance for TPM attestation. |

LocalDNS requires direct IPv4 nameservers in `/etc/resolv.conf`, or a
`systemd-resolved` stub backed by direct nameservers in
`/run/systemd/resolve/resolv.conf`. Other local caching stubs and split-DNS
routing policies are not supported when LocalDNS is enabled.

With CoreDNS `1.14.7` or later, the built-in Corefile allows only one upstream
refresh at a time per stale cache entry on each listener. Concurrent requests
receive the stale answer while a refresh is in flight. After a failed refresh,
LocalDNS waits one second before retrying that entry. This setting is not added
for older CoreDNS pins or custom Corefile templates.

## Kubelet serving certificates

Kubelet serving certificate bootstrap is off by default. When joining an AKS
cluster that approves and signs `kubernetes.io/kubelet-serving` certificate
signing requests (CSRs) for your workers, set `Kubelet.Configuration.serverTLSBootstrap`
to `true` to use cluster-signed kubelet serving certificates:

```json
{
  "Kubelet": {
    "Configuration": {
      "serverTLSBootstrap": true
    }
  }
}
```

Use `kubectl get csr` to verify that the worker's serving CSR reaches
`Approved,Issued`. Until the first serving certificate is issued, the node can
be `Ready` while `kubectl logs`, `kubectl exec`, and `kubectl port-forward` fail.
