<p align="center">
  <img src="docs/static/img/icon.svg" alt="Unbounded Kubernetes" width="120">
</p>

<h1 align="center">Unbounded Kubernetes</h1>

<p align="center">
  <em>Run Kubernetes worker nodes anywhere — across clouds, on-prem, and at the edge — connected back to a single control plane.</em>
</p>

<p align="center">
  <a href="https://github.com/Azure/unbounded/releases/latest"><img src="https://img.shields.io/github/v/release/Azure/unbounded?style=flat-square" alt="Release"></a>
  <a href="https://github.com/Azure/unbounded/actions/workflows/ci.yaml"><img src="https://img.shields.io/github/actions/workflow/status/Azure/unbounded/ci.yaml?branch=main&label=CI&style=flat-square" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/Azure/unbounded?style=flat-square" alt="License"></a>
</p>

---

> **Early Development** — This project is under active development. It is suitable
> for experimentation and prototyping, but expect rough edges and breaking changes.
> Please report issues on the [Issue Tracker](https://github.com/Azure/unbounded/issues).

## What is Unbounded Kubernetes?

Kubernetes assumes all worker nodes share a network — a single VPC in the cloud
or a flat LAN on-premises. That model breaks when you need compute in multiple
locations: a second cloud region, GPU capacity from a specialized provider,
on-prem hardware behind a NAT, or edge devices at remote sites.

**Unbounded Kubernetes** extends any conformant Kubernetes control plane so that
worker nodes can run anywhere and join back to the cluster over encrypted
tunnels. It provides multiple provisioning paths and a unified networking layer
so that pods, services, and DNS work transparently across sites.

<p align="center">
  <img src="docs/static/img/unbounded-overview.svg" alt="Unbounded Kubernetes overview: Control Plane connected to Bare Metal (PXE Boot), Public Cloud (cloud-init), and AI Infrastructure (SSH) sites via WireGuard and Direct L3 networking" width="800">
</p>

For a deeper dive, see the [Project Overview](https://unbounded-cloud.io/concepts/overview/).

## Key Features

- **Multi-site networking** -- Transparent pod-to-pod connectivity across sites using WireGuard, GENEVE, VXLAN, IPIP, or direct routing through an eBPF dataplane.
- **SSH-based provisioning** — Join existing Linux machines to the cluster over SSH with a single command.
- **Cloud API provisioning** — Auto-provision instances from Nebius, CoreWeave, OCI, Azure, AWS, and others via Karpenter in response to unschedulable pods.
- **Bare-metal PXE boot** — PXE-boot servers with integrated DHCP, TFTP, HTTP, Redfish BMC power management, and TPM 2.0 attestation.
- **Works with any conformant Kubernetes** — AKS, EKS, GKE, kubeadm, k3s, and more. Bring your own cluster or use the quickstart script.
- **GPU support** — Automatic detection and exposure of NVIDIA and AMD GPUs on provisioned nodes.

## Components

| Component | Description | Details |
|-----------|-------------|---------|
| **[unbounded-agent](https://unbounded-cloud.io/guides/agent/)** | Single binary delivered to hosts to bootstrap them as Kubernetes worker nodes. The node stack runs on the host, in a `systemd-nspawn` machine, or in a container. | [Agent Guide](https://unbounded-cloud.io/guides/agent/) |
| **[machina](https://unbounded-cloud.io/guides/ssh/)** | Kubernetes controller that provisions remote Linux machines over SSH. | [SSH Guide](https://unbounded-cloud.io/guides/ssh/), [CRD Reference](https://unbounded-cloud.io/reference/machina-crd/) |
| **[metalman](https://unbounded-cloud.io/guides/pxe/)** | Controller for PXE-booting bare-metal servers with DHCP, TFTP, HTTP, Redfish BMC, and TPM 2.0. | [PXE Guide](https://unbounded-cloud.io/guides/pxe/), [Bare Metal Concepts](https://unbounded-cloud.io/concepts/bare-metal/) |
| **[unbounded-net](https://unbounded-cloud.io/concepts/networking/)** | CNI plugin and multi-site networking system maintained in this repository for cross-site pod connectivity. | [Networking Concepts](https://unbounded-cloud.io/concepts/networking/) |
| **kubectl-unbounded** | kubectl plugin for initializing sites, adding machines, and managing the cluster. | [CLI Reference](https://unbounded-cloud.io/reference/cli/) |

## Quick Start

Get a working multi-site cluster in under 10 minutes. This creates an AKS cluster
and joins a remote node to it. Already have a cluster? See the
[Bring Your Own Cluster](https://unbounded-cloud.io/guides/existing-cluster/) guide.

<p align="center">
  <img src="docs/static/img/quickstart-architecture.svg" alt="Quickstart architecture: AKS cluster with gateway nodes connected to a remote site over WireGuard" width="700">
</p>

### 1. Install the kubectl plugin

```bash
# Linux amd64
curl -sL https://github.com/Azure/unbounded/releases/latest/download/kubectl-unbounded-linux-amd64.tar.gz | tar xz
sudo mv kubectl-unbounded /usr/local/bin/
```

<details>
<summary>macOS (Apple Silicon)</summary>

```bash
curl -sL https://github.com/Azure/unbounded/releases/latest/download/kubectl-unbounded-darwin-arm64.tar.gz | tar xz
sudo mv kubectl-unbounded /usr/local/bin/
```

</details>

### 2. Create the cluster

```bash
curl -fsSLO https://raw.githubusercontent.com/Azure/unbounded/main/hack/scripts/aks-quickstart.sh
chmod +x aks-quickstart.sh

./aks-quickstart.sh create \
    --name my-unbounded \
    --location eastus \
    --remote-node-cidr 192.168.1.0/24 \
    --remote-pod-cidr 10.245.0.0/16
```

> The script creates an AKS cluster, adds a gateway node pool, runs
> `kubectl unbounded install` to bootstrap the operator, then
> `kubectl unbounded site init` to request the networking stack through the
> cluster Site.

### 3. Add a remote node

```bash
kubectl unbounded machine manual-bootstrap my-node --site remote \
    | ssh user@<host> sudo bash
```

> Replace `user@<host>` with the SSH user and IP of your remote machine.

### 4. Verify

```bash
kubectl get nodes -w
```

After a few minutes your remote node appears with status **Ready**.

For the full walkthrough including pod networking verification, see the
[Getting Started Guide](https://unbounded-cloud.io/guides/getting-started/).

### AKS Flex: create the entire cluster with one script

Create one AKS system node and three automatically bootstrapped VMSS workers,
with Unbounded networking and Gantry:

```bash
bash hack/scripts/aks-flex-cluster.sh \
    --name my-flex-cluster \
    --location canadacentral \
    --subscription "<subscription-uuid>" \
    --yes
```

Requires an authenticated Azure CLI >= 2.90.0 and a subscription supporting the
AKS Flex preview. Run `bash hack/scripts/aks-flex-cluster.sh --help` for tools
and options; add `--plan` to preview without creating resources.

Keep the state directory (`tmp/aks-flex/my-flex-cluster/` by default), which
contains the kubeconfig and SSH key. Rerun with the same arguments to resume
provisioning. Scale workers separately with `az vmss scale`; reruns preserve
capacity. The script is not an upgrade or teardown tool.

For ARM64 Flex workers, add `--worker-arch arm64`. This selects the ARM64
Ubuntu 24.04 host and agent archive, with `Standard_D4ps_v6` as the default
worker VM size; the system node keeps its existing AMD64 default.

For a streaming-capable build, add `--artifact-streaming` to preload NBD before
Flex bootstrap and enable operator-managed Gantry Artifact Streaming only on the
Flex workers. The setting is pinned in deployment state and applies to new VMSS
instances after scale-out. ARM64 streaming is experimental; successful ACR
conversion does not by itself establish runtime compatibility.

To install an unreleased build, use `--plugin-binary /path/to/kubectl-unbounded`,
`--image-registry ghcr.io/myorg`, and `--operator-image unbounded-operator:TAG`.
Publish the required component images under that registry with tags matching
the operator's compiled version. These selections are pinned in the deployment
state, so reruns cannot silently switch the installer or images.

Gantry starts without ACR authentication. See the
[ACR attachment guide](docs/content/guides/gantry.md#acr-attachment-and-explicit-authentication-on-flex-nodes)
to enable it with a compatible plugin/operator; the script's pinned `v0.8.0`
baseline does not include managed authentication.

## Documentation

Full documentation is available at **[unbounded-cloud.io](https://unbounded-cloud.io/)**.

| | |
|---|---|
| **Concepts** | [Project Overview](https://unbounded-cloud.io/concepts/overview/) · [Networking](https://unbounded-cloud.io/concepts/networking/) · [Bare Metal](https://unbounded-cloud.io/concepts/bare-metal/) |
| **Guides** | [Getting Started](https://unbounded-cloud.io/guides/getting-started/) · [Existing Cluster](https://unbounded-cloud.io/guides/existing-cluster/) · [SSH Provisioning](https://unbounded-cloud.io/guides/ssh/) · [Cloud API](https://unbounded-cloud.io/guides/cloud-api/) · [PXE Boot](https://unbounded-cloud.io/guides/pxe/) · [Agent](https://unbounded-cloud.io/guides/agent/) |
| **Reference** | [Architecture](https://unbounded-cloud.io/reference/architecture/) · [CLI](https://unbounded-cloud.io/reference/cli/) · [Machine CRD](https://unbounded-cloud.io/reference/machina-crd/) · [GPU / NVIDIA](https://unbounded-cloud.io/reference/gpu/nvidia/) · [GPU / AMD](https://unbounded-cloud.io/reference/gpu/amd/) |

Project direction and stewardship are documented in the [roadmap](ROADMAP.md),
[maintainer list](MAINTAINERS.md), [governance policy](GOVERNANCE.md), and
[security policy](SECURITY.md). CNCF Sandbox preparation is tracked in
[CNCF.md](CNCF.md) and [issue #555](https://github.com/Azure/unbounded/issues/555).

## Repository Structure

```
api/                             API definitions for custom resources
bin/                             Generated binary artifacts
cmd/                             One directory per component
  agent/                         unbounded-agent: turns a host into a worker node
  agent-artifacts-builder/       Offline bootstrap bundles for the agent
  azure-machine-ops-controller/  Machine operations for Azure virtual machines
  gantry/                        In-cluster container image distribution
  inventory/                     Hardware inventory for bare-metal nodes
  kubectl-unbounded/             kubectl plugin
  machina/                       Provisions machines over SSH
  metalman/                      PXE boot and BMC control for bare-metal machines
  net/                           unbounded-net multi-site networking
  orca/                          Origin cache with an S3-compatible API
  racer/                         Node-local read-through cache (Rust)
  racer-loadgen/                 Load generator for Racer and Gantry
  racer-object/                  S3 and Azure Blob APIs over Racer (Rust)
  token-refresher/               Keeps Site bootstrap tokens valid
  unbounded-operator/            Installs and runs the components for each Site
deploy/                          Kubernetes manifests for deployment
docs/                            Documentation site (Hugo)
e2e/                             End-to-end suites that span components
hack/                            Development tools and scripts
images/                          OCI image definitions (Containerfiles)
internal/                        Shared code that no single component owns
pkg/                             Public Go libraries: agent, machineops and racersdk
plugins/                         Integrations built as separate Go modules, such as Karpenter
```

## Building from Source

Requires Go 1.26+.

```bash
# Build the kubectl plugin
make kubectl-unbounded

# Build controllers (includes format, lint, test, and build)
make machina
make metalman

# Build without lint/test (used in container images)
make machina-build
make metalman-build

# Build container images
make machina-oci
make metalman-oci

# Serve docs locally
make docs-serve
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for full build instructions and coding standards.

## Contributing

This project welcomes contributions and suggestions. See [CONTRIBUTING.md](CONTRIBUTING.md) for
details on how to get started, including the CLA process, coding standards, and how to submit
pull requests.

- [Code of Conduct](CODE_OF_CONDUCT.md)
- [Support](SUPPORT.md)
- [Issue Tracker](https://github.com/Azure/unbounded/issues)

## License

This project is licensed under the [Apache License 2.0](LICENSE).

Third-party dependency attributions are listed in the [NOTICE](NOTICE) file.

## Trademarks

This project may contain trademarks or logos for projects, products, or services. Authorized use of
Microsoft trademarks or logos is subject to and must follow
[Microsoft's Trademark & Brand Guidelines](https://www.microsoft.com/en-us/legal/intellectualproperty/trademarks/usage/general).
Use of Microsoft trademarks or logos in modified versions of this project must not cause confusion or
imply Microsoft sponsorship. Any use of third-party trademarks or logos are subject to those
third-party's policies.
