---
title: "Distribute Container Images with Gantry"
weight: 8
description: "Deploy and operate Gantry as a peer-to-peer containerd registry mirror."
---

Gantry is a decentralized, peer-to-peer OCI distribution layer for Kubernetes.
It reduces duplicate origin-registry traffic during large rollouts by
coordinating each digest fetch on a small number of nodes and serving the
content from peers that already have it.

Large container images can put substantial pressure on a registry when hundreds
or thousands of nodes start the same workload at once. Without coordination,
every node downloads the same layers independently. This can amplify registry
traffic, trigger rate limits, and require additional registry replicas or
egress capacity.

Gantry moves that fan-out into the cluster. A bounded group of nodes downloads
new content from the origin, and nodes that finish a pull become providers for
other nodes.

Gantry runs as a DaemonSet and uses each node's existing containerd content
store for complete blobs. Artifact Streaming additionally uses a bounded cache
of partial byte ranges; neither path needs a central metadata service. Peer
discovery uses libp2p and a distributed hash table (DHT). Containerd verifies
complete OCI content digests, while streamed OverlayBD reads validate range
framing and any checksums carried by ZFile layers.

After the node-level mirror configuration is installed, Gantry is transparent
to workloads. Pods continue to use normal OCI image references,
`imagePullSecrets`, and kubelet credential providers.

## Measured at scale

In a 1,000-node cold rollout of a 40 GiB image, the measured chair-design run
set used 99.2% less ACR Private Endpoint traffic than the direct-origin
reference set. Mean pod-start P95 was 24.5% lower. Every Gantry run completed
all 1,000 pods.

See [Gantry Performance at Scale](/guides/gantry-benchmark/) for raw run values,
methodology, calculations, and limitations.

### Artifact Streaming startup

ACR Artifact Streaming removes the requirement to download and unpack the
entire image before starting a container. Gantry serves the required image
ranges from local content, peers, or origin and prefetches mount-critical
metadata, while whole-layer distribution can continue in the background.

The 1,000-node, 40 GiB/40-layer results are:

| Pod-start latency | Gantry full-image pull, three-run mean | Gantry + Artifact Streaming, five-run mean | Observed reduction |
| --- | ---: | ---: | ---: |
| P50 | 636.100s | **8.000s** | **98.7%** |
| P95 | 712.667s | **20.200s** | **97.2%** |
| P100 | 803.933s | **49.000s** | **93.9%** |

All five streaming runs on October 22, 2026 completed **1,000/1,000 pods** each
with a fresh random payload. Values are means of per-run percentiles, not
pooled percentiles; the maximum across all 5,000 pods was **67 seconds**.
The full-image and streaming cohorts are historical, unpaired measurements,
not a controlled A/B test. Streaming times measure startup, not a complete
payload download or read; shared base layers may already be cached.

See the [Artifact Streaming benchmark details](/guides/gantry-benchmark/#artifact-streaming-startup-benchmarks)
for individual runs, the metadata-prefetch optimization, and measurement limits.

## Design principles

| Principle | Behavior |
| --- | --- |
| Transparent to workloads | Pods keep their normal image references, pull policies, and credentials. |
| Decentralized | There is no central Gantry content server or cluster-wide catalog. |
| Reuse node storage | Complete blobs use containerd's content store; Artifact Streaming also caches bounded partial ranges. |
| Digest addressed | Discovery and transfer operate on immutable OCI digests rather than tags. |
| Horizontally supplied | A node that completes a pull can immediately serve the same content to other nodes. |
| Registry fallback | Retriable mirror responses let containerd continue through its configured registry host chain. |

## Architecture

![Gantry architecture: Requester node with Workload, containerd, and Gantry A; Gantry peer network containing the libp2p DHT and a Selected puller node with Gantry B and its containerd content store; Gantry A looks up providers in the DHT and coordinates pull plus streams image content with Gantry B, which fetches once from the Origin registry, while the requester containerd retains a direct fallback path to the Origin registry](../../img/gantry-architecture.svg)

The DHT contains provider records, not image data. Manifests and layers stream
directly from the selected Gantry peer, while containerd remains responsible
for digest verification and the node-local content store.

Each network endpoint has one role:

| Port | Purpose | Transport |
| ---: | --- | --- |
| 5000 | Node-local containerd mirror | HTTP on node loopback through hostPort |
| 5001 | Peer manifest and layer transfer | Cleartext HTTP/2 inside the trusted cluster network |
| 5002 | Ask selected chairs to start origin pulls | TLS with chair identity validation |
| 4001 | libp2p discovery and coordination | Encrypted TCP and QUIC |
| 9095 | Readiness, health, and Prometheus metrics | HTTP |

## How Gantry Handles a Pull

Containerd still resolves image tags through the origin registry. That produces
immutable manifest and layer digests. Gantry handles the digest-addressed
requests behind containerd's mirror interface.

### Local and warm pulls

1. Gantry first opens the digest from the local containerd content store.
2. On a local miss, Gantry asks the DHT for nodes that advertise the digest.
3. Gantry filters stale, unavailable, self, and suspicious providers, then
   requests the content from a remaining peer.
4. The peer reads the bytes from its containerd store and streams them over
   the transfer endpoint.
5. The requester hashes the stream while containerd performs the final digest
   verification and commits the content.
6. After the commit, the requester advertises itself as another provider.

Supply therefore grows during a rollout. Nodes that complete a layer can serve
it to the next requesters instead of sending every request back to the original
seed.

If a peer stream ends partway through, Gantry can preserve the verified offset
and resume from another provider with an HTTP Range request instead of
restarting the entire transfer.

### Cold pulls

When the DHT has no provider, Gantry selects a bounded origin-puller cohort:

1. Gantry reads the current Kubernetes Lease assignments for the chair pool.
2. Every requester ranks the same chair slots for the digest using
   highest-random-weight selection.
3. The highest-ranked group receives concurrent requests to start the origin
   pull. Each selected chair starts at most one local pull for the digest.
4. A chair commits the content to its containerd store and advertises itself.
5. Waiting requesters discover the provider and continue through the warm path.

The default configuration has 64 chair slots and a full-pool seed target of
eight. Different digests produce different rankings, which distributes origin
work across the pool without a central per-layer coordinator.

Gantry routes content by digest. Tag resolution still reaches the origin, so
the exact reduction in registry requests depends on image composition and
rollout size. Large layers distributed to many nodes receive the greatest
benefit.

Manifest-child prefetch sends bounded requests to start pulls, rather than
tracking them to completion. A failed or stale chair gets one refresh and
retry; failed groups return a partial-prefetch error. Prefetch does not
automatically redispatch when nodes crash or chair assignments change. A later
manifest prefetch or pull retry reads a fresh chair snapshot and can restart
work elsewhere. Once accepted, an origin pull runs independently of the
request context and chair reassignment, but a process or node crash stops it.

## Failure recovery

Gantry classifies failures so one bad provider does not restart the entire
rollout:

| Condition | Behavior |
| --- | --- |
| Peer returns 404 | Mark the provider stale for the digest and try another provider. |
| Peer returns 429 | Treat the peer as busy and reselect without quarantining it. |
| Peer is unavailable | Temporarily avoid that peer. |
| Stream stops | Resume the verified prefix from another provider when possible. |
| Digest mismatch | Reject the transfer and quarantine that provider for the digest. |
| Chair is already pulling | Treat the response as progress and wait for a provider advertisement. |
| Selected chair group makes no progress | Move to the next ranked group after bounded rechecks. |
| Warm providers are exhausted | Return a retriable response so containerd can use its next configured host. |
| Chair ranking is exhausted | Evaluate the guarded direct-origin fallback or return a retriable response. |

The guarded direct-origin fallback checks DHT bootstrap and health,
deduplication, local rate capacity, a randomized delay, and one final provider
lookup before starting another registry pull. These gates favor retry over an
uncoordinated registry stampede.

## Security and integrity

- Containerd verifies every requested digest before using the content.
- Gantry also hashes live peer streams and quarantines a provider after a
  mismatch.
- libp2p discovery and coordination traffic is encrypted.
- Chair origin-pull requests use TLS and validate the current Lease holder's
  identity.
- The high-volume peer transfer endpoint uses cleartext HTTP/2. Restrict port
  5001 to trusted Gantry peers with NetworkPolicy or equivalent network
  controls.
- The containerd mirror is bound to node loopback through hostPort 5000.
- Request-scoped registry credentials are not persisted by Gantry.

## Deployment options

Gantry is available in two deployment models:

- **Operator managed:** the Unbounded operator owns the Gantry configuration,
  image, RBAC, chair Leases, and DaemonSet as part of an Unbounded cluster.
- **Standalone Helm chart:** third-party Kubernetes clusters can install and
  upgrade Gantry directly from the published OCI chart.

Use only one ownership model in a cluster. The standalone chart detects the
operator-managed priority class and refuses to take ownership of the same
resources.

## Installation

### 1. Confirm Compatibility

The standalone chart supports Linux nodes running containerd. Before installing,
confirm that every selected node exposes `/run/containerd/containerd.sock` and
that containerd reads registry host configuration from
`/etc/containerd/certs.d`.

The chart does not modify or restart containerd. Provision the `certs.d`
setting through your node-management system. For standalone installations, the
chart runs a node-config DaemonSet that continuously reconciles the Gantry
mirror route shown below. The Unbounded agent owns that route instead on
operator-managed nodes, where the chart's node-config resources are disabled.

The default route written on each node is:

```toml
# /etc/containerd/certs.d/_default/hosts.toml
[host."http://127.0.0.1:5000"]
   capabilities = ["pull", "resolve"]
   dial_timeout = "200ms"
```

Containerd must already have its CRI registry `config_path` set to
`/etc/containerd/certs.d`. The chart mounts the runtime directory and expects
the socket at `/run/containerd/containerd.sock` by default; use the
`containerd.*` chart values for a different layout.

Do not install the chart on a cluster where the Unbounded operator manages
Gantry. Both paths check `PriorityClass/gantry-low` and reject ownership by the
other manager.

### 2. Install the OCI Chart

Find the release on the
[Unbounded releases page](https://github.com/Azure/unbounded/releases). The
chart version omits the release tag's leading `v`:

```bash
export GANTRY_VERSION="<release-without-v>"
export GANTRY_IMAGE_DIGEST="sha256:<digest-from-release-bom>"

helm upgrade --install gantry oci://ghcr.io/azure/charts/gantry \
   --version "$GANTRY_VERSION" \
   --namespace gantry-system \
   --create-namespace \
   --set image.digest="$GANTRY_IMAGE_DIGEST" \
   --set gantry.upstreamRegistries[0].name=registry.example.com \
   --set gantry.upstreamRegistries[0].endpoint=https://registry.example.com \
   --wait \
   --timeout 15m
```

The chart owns the Gantry ConfigMap, image, RBAC, PriorityClass, chair Leases,
agent DaemonSet, and node-config DaemonSet. The node-config process checks its
`_default/hosts.toml` every five seconds and atomically restores it after drift
or a node upgrade reset. Upgrade those resources through `helm upgrade`, not
direct edits. Set `nodeConfig.enabled=false` only when another node-management
system owns mirror routing.

During graceful disable or uninstall, the node-config pod removes
`hosts.toml` only when it still matches the chart payload. Nodes unavailable
during uninstall may retain the file and should be checked before the Gantry
endpoint is considered fully removed.

### 3. Configure Upstream Registries

Set `gantry.upstreamRegistries` in your values file. This list is an opt-in allowlist: add only the
origin registries whose image pulls you want Gantry to accelerate. Registries
that are not configured here continue using containerd's normal direct-origin
path and are not distributed through Gantry.

```yaml
gantry:
   upstreamRegistries:
      - name: registry.example.com
         endpoint: https://registry.example.com
```

The `name` must match the registry host in the image reference and in
containerd's `certs.d` directory. Include the port when the image reference
uses a non-default port. Gantry requires at least one accelerated upstream
registry.

### 4. Optional: Enable ACR Artifact Streaming

ACR Artifact Streaming support consumes the existing ACR OverlayBD v0.1.0
artifact contract without running the OverlayBD daemon or snapshotter. Use a
Linux node pool with NBD and the filesystem support required by the converted
image. AKS initially selects the native `overlaybd` snapshotter; Gantry's
managed drop-in switches CRI to the distinct `gantry-overlaybd` proxy while
leaving that native plugin registered.
Converted ACR layers use Gantry's NBD data path. Ordinary OCI layers delegate
to containerd's built-in `overlayfs` snapshotter through a read-only mount of
the host containerd runtime directory.

For the standalone chart, set both feature gates and select only the AKS
streaming node pool:

```yaml
gantry:
   artifactStreaming:
      enabled: true

overlaybdConfig:
   enabled: true
   nodeSelector:
      kubernetes.azure.com/agentpool: <streaming-node-pool>
```

For operator-managed Gantry, use the `Site` API instead:

```yaml
spec:
   components:
      gantry:
         enabled: true
         artifactStreaming:
            enabled: true
            nodeSelector:
               kubernetes.azure.com/agentpool: <streaming-node-pool>
```

Every Site that enables the cluster-wide feature must specify the same
selector. The node configurator records the previous containerd configuration,
does not restart containerd on a no-op, and restores its previous value on
graceful removal only when no other writer changed the managed files. The
setting that selects the Gantry snapshotter lives under `/run/gantry-overlaybd`,
so a reboot, or a restart of an nspawn or container node stack, clears it.
containerd then starts with its previous snapshotter, the snapshotter's pod
starts, and the configurator selects the Gantry snapshotter again. If the
snapshotter stops while containerd selects it, the configurator switches
containerd back to its previous snapshotter so the snapshotter's replacement
container can start, then selects the Gantry snapshotter again.

To roll back, drain active streaming workloads first. Operator-managed installs
then set `spec.components.gantry.artifactStreaming.enabled` to `false`; the
operator removes the configurator before rolling Gantry back without the range
endpoint. Standalone installs first set `overlaybdConfig.enabled=false` while
leaving `gantry.artifactStreaming.enabled=true`, wait for
`DaemonSet/gantry-overlaybd-config` to be deleted, and only then disable the
Gantry endpoint.

### 5. Private Registry Authentication

#### Requester-Delegated Authentication

The workload supplies credentials in the normal Kubernetes way, such as an
`imagePullSecret` or a kubelet credential provider. For a private HTTPS
registry, the flow is:

1. Containerd sends an unauthenticated digest request to its local Gantry
   agent.
2. Gantry probes the registry's verified HTTPS `/v2/` endpoint and relays its
   Basic or Bearer `WWW-Authenticate` challenge.
3. Containerd answers the challenge using the credential supplied by kubelet
   or CRI. For Bearer authentication, containerd exchanges that credential at
   the registry's HTTPS token service and sends Gantry the scoped token.
4. Gantry carries the request-scoped authorization to the selected origin
   puller. The selected node does not need its own registry identity or access
   to the requester's `imagePullSecret`.
5. Gantry discards the authorization after the request. It does not persist
   the credential or fall back to the puller's identity if the registry
   rejects it.

Requester-delegated private-registry authentication requires an HTTPS origin.
Private plaintext HTTP registries are not supported by this mode.

#### ACR Attachment and Explicit Authentication on Flex Nodes

Attach an existing ACR to Gantry without changing authentication:

```bash
kubectl unbounded gantry attach-acr \
  --acr-resource-id "$ACR_ID"
```

To also enable managed private-image authentication on current and future
Linux Flex workers, opt into AKS identity bindings:

```bash
kubectl unbounded gantry attach-acr \
  --acr-resource-id "$ACR_ID" \
  --auth-mode aks-identity-binding \
  --cluster-resource-id "$AKS_ID"
```

`ACR_ID` and `AKS_ID` are full Azure resource IDs. They may be in different
subscriptions within the same Microsoft Entra tenant. The command creates or
reuses the Gantry-owned pull identity and identity binding in the AKS subscription,
and uses the caller's Azure CLI permissions to create the pull-role assignment at
the ACR scope in the registry's subscription. Existing sufficient grants are
reused; conditional grants are not broadened. A grant the command creates is named
with a deterministic identifier derived from the cluster, the canonical ACR
resource ID, the pull principal, and the role (Azure role-assignment names are
tenant-wide unique, so the scope and principal are included to avoid collisions
across registries). The matching
`detach-acr --remove-azure --cluster-resource-id ... --acr-resource-id ...`
reverses exactly that grant and leaves any shared or reused grant (a different
name) in place.

Use `--kubeconfig /path/to/kubeconfig` to select a cluster; otherwise the current
context is used. This requires a compatible plugin/operator release, not the
Azure deployment script's pinned `v0.8.0` baseline.

**Warning:** managed attachment restarts the kubelet on every targeted node
without draining it. The restarts are spread across the fleet, about 17 per
second for up to 10 minutes, so a small cluster restarts at once. You are
responsible for the impact on existing workloads.

Managed authentication uses the stock `acr-credential-provider` and one shared,
pull-only identity. Application Pods and ServiceAccounts need no changes, and
new Flex workers inherit the policy without another attachment command.
Native AKS nodes and customer-owned providers remain untouched; conflicting
providers or ownership must be resolved explicitly. Shared identity access is
not per-tenant isolation.

Requirements:

- Linux Flex kubelets >= 1.34 with
  `KubeletServiceAccountTokenForCredentialProviders` enabled.
- A node agent on every Linux Flex worker that applies the policy: the Unbounded
  agent, or an AKS Flex Node agent built with Unbounded registry-auth support. AKS
  Flex Node releases through `v0.5.0-alpha.1` lack that support. The agent needs
  no Unbounded `Machine`. There is no fallback: under a managed policy, a worker
  whose agent does not report keeps attachment and Gantry status waiting.
- Gantry and the operator in the `unbounded-system` namespace, where node agents
  read the policy.
- AKS identity bindings available and their token proxy reachable from every
  worker. API-server VNet integration is unsupported.
- Administrative Kubernetes permissions and Azure read access to both resources,
  permissions to enable AKS workload identity and manage the pull identity and
  identity binding in the AKS subscription, and permission to read ACR role
  assignments. If a sufficient pull grant does not already exist, the caller also
  needs `Microsoft.Authorization/roleAssignments/write` at the ACR scope.
- Installation images accessible before private ACR authentication is configured.

The operator publishes the policy in `ConfigMap/unbounded-system/gantry-node-auth`,
which every node agent watches, and each agent reports its result in labels on
its own Node. A policy change therefore costs one ConfigMap write, and nodes that
never ran the managed provider carry no labels. To see where each node stands:

```bash
kubectl get nodes -l kubernetes.azure.com/nodepool-type=FlexNodes \
  -L registry-auth.unbounded-cloud.io/policy,registry-auth.unbounded-cloud.io/state
```

Each node agent applies the managed policy only on Linux Flex nodes, the nodes
labeled `kubernetes.azure.com/nodepool-type=FlexNodes`, and leaves other nodes'
kubelets alone. Before it adds the provider flags it checks that the node's
kubelet is 1.34 or later and does not disable
`KubeletServiceAccountTokenForCredentialProviders`; a node that fails the check
reports `Failed` with the reason in the `registry-auth.unbounded-cloud.io/message`
annotation. If a kubelet does not keep running after the restart that adds the
provider, the agent removes the provider again and restarts the kubelet without
it, so the node stays Ready. After three failed restarts for a policy the node
reports `Failed` and runs without the managed provider until the policy changes.
Upgrading from a release that installed the provider with the `gantry-acr-auth`
DaemonSet removes that installer's kubelet drop-in on each node, with one
kubelet restart.

The command waits for installation, not proof of a successful private-image pull.
It checks the node labels with server-side selectors rather than reading every
node, and it allows the restart window on top of `--timeout`. Verify a private
pull and Gantry peer distribution separately. Removing the selected upstream
while retaining managed policy reports a configuration error; rerun attachment
to restore it.

#### Shared-Identity Authentication

Shared identity is a compatibility mode for environments where kubelet or CRI
cannot provide a usable request credential. It gives every Gantry agent the
same registry identity.

To enable it, create `Secret/gantry-registry-credentials` in the release
namespace and set the matching registry's `credentialsPath` chart value.
The file contains a `username:password` pair keyed by the registry `name`.

Gantry reads configured credential files eagerly during startup. A missing
file causes the pod to fail, so do not add `credentials_path` unless the Secret
is present. Prefer requester-delegated authentication when possible because it
avoids distributing a shared registry credential to every node.

### 6. Verify Distribution

First verify one agent directly. Select a pod and forward its health and
metrics listener:

```bash
GANTRY_POD=$(kubectl -n gantry-system get pods \
    -l app.kubernetes.io/name=gantry \
    -o jsonpath='{.items[0].metadata.name}')

kubectl -n gantry-system port-forward "pod/${GANTRY_POD}" 9095:9095
```

In another shell:

```bash
curl -fsS http://127.0.0.1:9095/readyz
curl -fsS http://127.0.0.1:9095/metrics
```

Roll out the same multi-layer image to at least two nodes, then inspect these
metrics:

| Signal | Expected result |
| --- | --- |
| `p2p_dht_health_score` | Reaches at least `0.7` after the routing table forms. |
| `gantry_storage_mode_info{mode="containerd"}` | Equals `1` on every agent. |
| `p2p_cache_hit_total` | Increases when the local containerd store satisfies mirror requests. |
| `p2p_peer_fetch_total{outcome="hit"}` | Increases when a node receives content from a peer. |
| `p2p_origin_pull_total` | Increases only on designated origin pullers during a cold rollout. |
| `gantry_origin_bytes_total{kind}` | Counts bytes read from upstream registries, including partial transfers and retries. |
| `gantry_peer_fetch_bytes_total{kind}` | Counts bytes received from peer Gantry agents. |
| `gantry_peer_serve_bytes_total{kind}` | Counts bytes transmitted to peers; range requests count only the transmitted range. |
| `gantry_mirror_bytes_served_total{kind,source}` | Counts bytes served to local containerd, split by `cache`, `peer`, or `origin`. |
| `p2p_origin_fallback_total` | Remains near zero during healthy operation. |
| `gantry_advertise_reconcile_total` | Continues increasing as Gantry reconciles containerd content with the DHT. |
| `gantry_containerd_lease_created_total` | Increases when coordinated background pulls ingest new content. |

### 7. Optional: Prevent Upstream Throttling During Large Scale-Outs

Until the local Gantry agent serves pulls on a new node, containerd falls back
to the upstream registry. When hundreds of nodes join at once, DaemonSet pulls
on those nodes can exceed the registry's rate limit (`429 Too Many Requests`).

- **Agent-provisioned nodes:** opt in by setting
  `Gantry.StartupNoFallbackEnabled: true` and
  `Gantry.StartupNoFallbackRegistries` in the agent configuration (for example
  `["workload.azurecr.io"]`), plus optional `Gantry.StartupNoFallbackTimeout`
  (default `5m`).
- **Standalone Helm installations:** opt in by setting
  `nodeConfig.startupNoFallback.enabled=true` and
  `nodeConfig.startupNoFallback.registries` (plus optional
  `nodeConfig.startupNoFallback.timeoutSeconds`, default `300`) so the
  node-config DaemonSet manages the temporary file. Existing nodes where Gantry
  already returns HTTP 200 are unaffected during `helm upgrade`.

Both flags default to `false` so existing behavior is unchanged until opted in.

In both modes:

- A temporary per-registry `hosts.toml` routes that registry only to
  `http://127.0.0.1:5000`, leaving other registries untouched.
- While Gantry is starting, pulls from those registries fail locally and retry
  on kubelet backoff (`ImagePullBackOff`) without contacting the upstream
  registry.
- Once Gantry serves `/v2/` with HTTP 200, or the timeout elapses, the temporary
  file is removed and normal fallback resumes without restarting containerd.

Do not list the registry that hosts Gantry's own image or your CNI images, or
Gantry will not be able to start before the timeout expires.

To start Gantry earlier during a scale-out, raise its scheduling priority:

- **Standalone Helm chart:** set `priorityClassName` to an existing
  higher-priority class such as `system-node-critical` (no manual PriorityClass
  deletion needed on `helm upgrade`).
- **Operator-managed:** override `spec.template.spec.priorityClassName` on the
  Gantry DaemonSet with a component workload override.

## Use Racer as the Backend

{{< callout type="warning" >}}
Racer is pre-release. Its APIs, flags, and on-disk formats may change without a
migration path. Cached data is disposable; Racer is not durable storage. Start
with the [Azure Blob cache guide](https://unbounded-cloud.io/guides/azure-blob-cache/).
{{< /callout >}}

The installation and distribution flow above describe Gantry's default containerd
backend. In Racer mode, Racer caches image content and shares it between nodes.
Gantry still serves the local registry mirror, and it reads from upstream
registries when Racer asks for content it does not have. Gantry does not use
containerd storage or its own peer network in this mode.

Racer mode gives image distribution the same benefits as other Racer caches:

- Image data is encrypted and authenticated between nodes and on disk, so no
  cleartext peer transfer port needs to be fenced off.
- Large layers are split into 16 MiB pages spread across many nodes, so many
  nodes serve one layer in parallel.
- Only each page's owners read from the registry, which keeps registry load
  low during large rollouts.
- Images share node cache space with model and dataset caches, weighted by
  each cache's `spec.priority`.

Racer mode needs the operator-managed Gantry install and the Racer
[node requirements](https://unbounded-cloud.io/reference/racer/#node-requirements). The
standalone Helm chart does not support Racer mode.

### Turn On Racer Mode

1. Enable Gantry on a Site. Gantry is on by default for every Site unless
   `spec.components.gantry.enabled` is `false`.
2. Create a cluster-scoped cache named `gantry`:

   ```yaml
   apiVersion: racer.unbounded-cloud.io/v1alpha1
   kind: ClusterCache
   metadata:
     name: gantry
   ```

   Do not set `spec.origin` on this cache. Gantry is its origin. If
   `spec.origin` is set, the operator keeps Gantry in default mode and reports
   the reason `RacerOriginConflict`.

Creating any ClusterCache makes the operator install Racer. When the `gantry`
cache exists and Gantry is enabled, the operator changes the `gantry`
DaemonSet in `unbounded-system`:

- It sets `GANTRY_RACER_CACHE=gantry`, which tells Gantry which cache to serve.
- It mounts the Racer sockets from `/run/racer/gantry/client` and
  `/run/racer/gantry/origin`.
- It copies node affinity, node selector, and tolerations from the
  `racer` DaemonSet. Gantry then runs on every Racer node, so each
  node can serve origin reads for the cache.

The operator waits for `racer` to exist before it makes these
changes. The cache does not install Gantry. If no Site enables Gantry, the
`gantry` cache is a plain Racer cache. The exception is a Gantry install the
operator already manages. It stays in place after every Site turns Gantry off,
and it still switches to Racer when the `gantry` cache exists. Workload
overrides on the `gantry` DaemonSet still apply on top of these changes.

### Configure Upstream Registries

The operator creates `ConfigMap/gantry-config` in `unbounded-system` once and
does not overwrite it. Edit `upstream_registries` there:

```yaml
upstream_registries:
  - name: "registry.example.com"
    endpoint: "https://registry.example.com"
```

In Racer mode:

- `name` must be a bare `host` or `host:port`, with no scheme or path.
- Gantry fetches only from registries in this list. Requests for other
  registries return `404`.
- Gantry uses only requester-delegated credentials. It ignores
  `credentials_path`. Delegated credentials need an `https` endpoint; `http`
  endpoints work only for anonymous registries.
- Containerd and the transfer listener are not used.

Use the same `gantry-config` on every node. Any node can be asked to read from
an upstream registry.

### Verify Racer Mode

Check that the DaemonSet runs in Racer mode and that each pod is ready:

```bash
kubectl -n unbounded-system get daemonset gantry \
    -o jsonpath='{.spec.template.spec.containers[?(@.name=="gantry")].env}'
kubectl -n unbounded-system rollout status daemonset/gantry
kubectl -n unbounded-system logs -l app.kubernetes.io/name=gantry -c gantry \
    --prefix --tail=-1 | grep "mirror startup gate released"
```

`/readyz` returns `503` until both Racer sockets accept connections. Then pull
an image from a configured registry and check these metrics:

| Signal | Expected result |
| --- | --- |
| `gantry_racer_mirror_requests_total{method,status,outcome}` | Increases for each mirror request served through Racer. |
| `gantry_racer_mirror_bytes_total{method}` | Counts bytes sent to local containerd. |
| `gantry_racer_mirror_duration_seconds` | Shows mirror request latency. |
| `gantry_racer_origin_requests_total{method,status}` | Increases when Racer asks this node to read from an upstream registry. Stays flat when Racer already has the content. |
| `gantry_racer_origin_bytes_total{kind}` | Counts bytes read from upstream registries. |

### Troubleshooting

- Every response from the Racer backend has a `Gantry-Racer-Request-ID`
  header. Search Gantry logs for that ID.
- A `503` from the mirror means Racer was not available. Gantry does not fall
  back to its own peer network in Racer mode. Containerd handles the error as it
  does for any failed mirror host.
- A `404` without a `Gantry-Racer-Request-ID` header means the registry is not
  in `upstream_registries`.
- If Gantry pods stay not ready, check the `racer` pod on the same
  node and confirm that `/run/racer/gantry/client` and
  `/run/racer/gantry/origin` exist.
- If the operator reports `RacerPending` for Gantry, it is waiting for the
  `racer` DaemonSet.

### Turn Off Racer Mode

Delete the cache:

```bash
kubectl delete clustercache gantry
```

The operator removes the Racer settings and rolls Gantry back to the
containerd backend. Racer stays installed while other ClusterCaches exist.
