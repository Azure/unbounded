---
title: "Configuration"
weight: 3
description: "All flags, environment variables, ConfigMap settings, and tuning guidance for unbounded-net."
---

This document describes all configuration options for unbounded-net components.
For a conceptual introduction, see [Networking Concepts](https://unbounded-cloud.io/concepts/networking/).

## Runtime Configuration

Both the controller and node agent load runtime settings from a shared YAML
file mounted from the `unbounded-net-config` ConfigMap.

- Default path: `/etc/unbounded-net/config.yaml`
- Override: `--config-file=<path>`
- Startup behavior: fail-fast if the config file is missing or invalid.
- CLI flags still work as explicit overrides when set.

### Summary publication and explicit details

Routine node publications contain overview metadata and aggregate counts, not
peer lists, route entries, or BPF maps. Detailed data is collected for an
explicit single-node request and kept temporarily. Changing these settings
requires restarting the affected controller or node-agent pods.

| Runtime setting | CLI override | Default | Allowed values |
|-----------------|--------------|-----------------|----------------|
| `node.statusDetailMode` | `--status-detail-mode` | `summary` | `summary`, `full` |
| `controller.statusDetailCacheTTL` | `--status-detail-cache-ttl` | `300s` | Strictly positive duration |
| `controller.statusDetailRequestTimeout` | `--status-detail-request-timeout` | `120s` | Strictly positive duration |

The cache lifetime starts when actual details arrive, not on summary updates or
reads. Continuous legacy full publications refresh it; on-demand duplicate or
late replies do not. The request timeout covers all delivery attempts together.

Requests are coalesced per node, but simultaneous requests for different nodes
start independent dispatch workers. Deadline and TTL cleanup bound how long
they remain, not peak concurrency or memory during a burst. The controller's
background aggregate-pull concurrency limit does not apply to these explicit
requests.

Upgrade controllers and their dashboard/CLI consumers before restarting agents
in summary mode. An incompatible controller is reported explicitly; agents do
not silently resume full streaming. For node-publishing rollback, set
`node.statusDetailMode: full` and restart agents. This restores full/delta
publication, not detailed bulk exports or the retired connectivity views.

Bulk APIs and global broadcasts remain summary-only in either mode. With no
active capable node WebSocket, an explicit request tries HTTP pull first,
regardless of the background-pull toggle. Failed pulls leave a command for the
next authenticated status POST response. Both publishers may remain disabled:
local HTTP diagnostics still work, but a failed pull has no polling fallback
until outbound POST publication resumes.

Requests and details are leader-local and in memory. Restart or leadership
change may require an explicit retry. Releasing expired references permits
garbage collection but does not guarantee an immediate RSS decrease.

### Config Structure

```yaml
common:
  azureTenantId: ""           # Only for Azure Portal links in the UI
  apiserverURL: ""            # Override API server URL (empty = in-cluster)
  logLevel: 2                 # klog verbosity (0-10), watched for live changes

controller:
  healthPort: 9999
  nodeAgentHealthPort: 9998
  informerResyncPeriod: 300s
  statusStaleThreshold: 40s
  registerAggregatedAPIServer: true
  managedKubeProxy:
    enabled: true
    image: ""
  leaderElection:
    enabled: true
    leaseDuration: 30s
    renewDeadline: 15s
    retryPeriod: 10s

node:
  cniConfDir: /host/etc/cni/net.d
  cniConfFile: 10-unbounded.conflist
  bridgeName: cbr0
  wireGuardDir: /host/etc/wireguard
  wireGuardPort: 51820
  mtu: 0
  healthPort: 9998
  tunnelDataplaneMapSize: 16384
  tunnelIPFamily: IPv4
  preferredPrivateEncap: GENEVE
  preferredPublicEncap: WireGuard
  genevePort: 6081
  geneveVni: 1
  vxlanPort: 4789
```

---

## Controller Configuration

### Managed kube-proxy

The controller creates a kube-proxy DaemonSet for each Site whose nodes are not
covered by the provider-managed kube-proxy. Each DaemonSet uses the Site's pod
CIDR and runs only on nodes labeled for that Site and for unbounded-managed
kube-proxy.

Set `controller.managedKubeProxy.image` to override the image for all
unbounded-managed kube-proxy DaemonSets, for example when pulling kube-proxy
through a private registry. The setting defaults to an empty string. When the
operator manages unbounded-net, its overrides ConfigMap can set the same image
and takes precedence over this runtime setting. See
[Overriding the managed kube-proxy image](https://unbounded-cloud.io/reference/workload-overrides/#overriding-the-managed-kube-proxy-image).

#### Image selection

The net controller selects the registry, repository, and version as follows:

1. **An override includes a tag or digest:** use the complete reference as-is,
   without Kubernetes image discovery or registry lookup. For example,
   `myregistry.example.com/kube-proxy:v1.36.2-1` remains unchanged even if a
   newer maintenance tag exists.
2. **An override supplies only a registry/repository:** keep that path and take
   the tag from the `kube-proxy` container in the `kube-system/kube-proxy`
   DaemonSet. Only its tag carries over, not its digest. If the DaemonSet or
   container is missing, or its image has no tag (including when it is pinned
   by digest alone), continue with step 4. A registry port, as in
   `localhost:5000/kube-proxy`, is not a version tag.
3. **There is no image override:** copy a versioned provider image from
   `kube-system/kube-proxy` as-is, including any digest. An unversioned provider
   image supplies only its registry/repository and continues with step 4.
   Without a provider image, use `registry.k8s.io/kube-proxy` as the final
   fallback repository.
4. **The version is still missing:** read the Kubernetes API server version,
   normalize it to major.minor.patch without vendor or build metadata, and
   search the selected repository's tags. Choose the highest numeric `-N`
   maintenance suffix for that exact release. For a `1.36.2` cluster,
   `v1.36.2-2` wins over `v1.36.2-1` and `v1.36.2`; `v1.36.2-10` wins over
   `v1.36.2-2`. If no maintenance tag exists, use the exact matching tag.
   Other patch/minor versions, prereleases such as `rc` or `beta`, and
   architecture-specific suffixes are not candidates.

Explicit and provider-supplied versions are not changed or searched for newer
maintenance tags. Automatic selection never chooses `latest`; an explicitly
supplied `:latest` reference is still used as-is.

#### Registry access for API-server-version discovery

**The net controller Pod needs access to the selected image repository when
step 4 is required.** The Kubernetes API server only supplies the version; it
does not search the registry on the controller's behalf. The net controller
queries the registry's tag-list API itself without pulling the image.

Allow DNS resolution and outbound connectivity from the controller Pod to the
selected registry and any redirected registry backends or anonymous token-service
endpoints. This is separate from worker-node image pulls: nodes being able to
pull the image does not establish that the controller can reach or list tags in
the repository.

Registry tag searches use anonymous access and do not reuse worker-node
image-pull credentials. If a private registry requires credentials for tag
listing, supply an explicit tag or digest, or ensure a provider tag can be
inherited. These paths avoid a controller-side registry query for image
selection; the nodes still need access and any credentials required to pull
the chosen image.

| Version source | Net controller queries the image repository? |
|----------------|--------------------------------------------|
| Override includes a tag or digest | No. |
| Versioned provider image is copied, or its tag is inherited | No. |
| API server version is used to discover a tag | Yes; anonymous tag-list access is required. |

#### Startup and failure handling

The controller works out the image once, when it starts leading. Image discovery
and managed kube-proxy startup run in the background; the other network
controllers and shared informers do not wait for them.

Provider discovery makes an initial read immediately and stops on NotFound.
Other read errors use exponential backoff: wait 10 seconds before the first
retry, double the delay after each failure, and cap the delay at 5 minutes.
**The total provider-discovery retry window is limited to 12 hours**, including
both API-request time and time spent waiting between attempts. After that budget
expires, the controller proceeds to API-server-version-based fallback selection.
Leadership cancellation stops discovery immediately without proceeding to
fallback. These background retries do not block the rest of the net controller.

Registry searches have a 30-second total timeout and a limit of 100 pages.
Failure to discover a valid API server version, complete the registry tag
listing, or find a matching tag is logged and leaves the managed kube-proxy
controller unstarted instead of guessing an image or falling back to `latest`.
This includes registry connectivity or access failures. The rest of the net
controller continues running.

Set `controller.managedKubeProxy.enabled` to `false` to disable their creation.

| Flag | Runtime setting | Default | Description |
|------|-----------------|---------|-------------|
| `--managed-kube-proxy` | `controller.managedKubeProxy.enabled` | `true` | Create kube-proxy DaemonSets for unbounded-managed Site nodes not covered by provider kube-proxy. |
| `--managed-kube-proxy-image` | `controller.managedKubeProxy.image` | `""` | Override the kube-proxy image used by unbounded-managed DaemonSets. Without a tag or digest, inherit the provider tag or search the selected registry for the server version's highest numeric maintenance suffix. |

### Leader Election

| Flag | Default | Description |
|------|---------|-------------|
| `--leader-elect` | `true` | Enable leader election for HA. |
| `--leader-elect-lease-duration` | `30s` | Duration of the leader lease. |
| `--leader-elect-renew-deadline` | `15s` | Deadline for renewing leadership. |
| `--leader-elect-retry-period` | `10s` | Retry period for acquiring leadership. |

The node mutating webhook assigns only site labels, including to nodes that already
have pod CIDRs. It never allocates pod CIDRs. Nodes without a matching site are
admitted unchanged; reconciliation handles nodes whose internal IPs appear later.

With leader election enabled, the controller allocates pod CIDRs during node sync
only while it has confirmed it holds the lease: until
the renew deadline has elapsed since the start of its last successful lease write.
A leader whose renewals stop succeeding stops allocating before another replica can
acquire the lease. The lease holder assigns CIDRs after node creation during node sync.

New assignment allocators are seeded before they become available to node workers.
Seeding preserves existing and unconfirmed allocations, including blocks of a
different size that overlap candidate CIDRs. A pending allocation can move to a
different allocator only when its IP families, block sizes, and pool containment
match. Otherwise, reconciliation waits until a changed Node UID or resourceVersion
proves the previous patch cannot apply before allocating replacement CIDRs.
Successful patches remain reserved until the Node informer observes their CIDRs,
even if the original assignment is removed in the meantime. Reservations copied
into new allocators are tracked and released from every recipient when abandoned,
unless another Node or pending assignment still owns the CIDR.

### Health and Monitoring

| Flag | Default | Description |
|------|---------|-------------|
| `--health-port` | `9999` | Health check HTTP server port (0 to disable). |
| `--node-agent-health-port` | `9998` | Node agent health port (for dashboard links). |
| `--status-stale-threshold` | `40s` | Duration after which pushed status is stale. |
| `--register-aggregated-apiserver` | `true` | Enable aggregated API status endpoints. |
| `--informer-resync-period` | `300s` | Informer resync interval. |

### Logging

| Flag | Default | Description |
|------|---------|-------------|
| `-v` | `0` | Log verbosity level (0-10). |
| `--logtostderr` | `true` | Log to stderr. |

---

## Node Agent Configuration

### Large-cluster neighbor tables

The node agent automatically sizes the IPv4 and IPv6 neighbor tables from the
mesh endpoints it uses. No ConfigMap setting or command-line flag is required.
Configured tunnel endpoints and currently learned WireGuard endpoints are
included; a learned-only peer cannot be counted until its endpoint is known.
Each reconciliation resolves the endpoints' routes and counts unique next-hop
IP/interface pairs separately for each address family. Directly connected
endpoints each need a neighbor entry; endpoints reached through the same router
on the same interface share one. Live multipath next hops are included, while
local routes, loopback, NOARP devices, and managed tunnel devices are excluded.

The agent raises these thresholds when needed:

| Sysctl | Minimum | For 2,000 next hops in that family |
|--------|---------|----------------|
| `net.ipv4.neigh.default.gc_thresh1` | 110% of IPv4 next hops, rounded up | 2200 |
| `net.ipv4.neigh.default.gc_thresh2` | 120% of IPv4 next hops, rounded up | 2400 |
| `net.ipv4.neigh.default.gc_thresh3` | 130% of IPv4 next hops, rounded up | 2600 |
| `net.ipv6.neigh.default.gc_thresh1` | 110% of IPv6 next hops, rounded up | 2200 |
| `net.ipv6.neigh.default.gc_thresh2` | 120% of IPv6 next hops, rounded up | 2400 |
| `net.ipv6.neigh.default.gc_thresh3` | 130% of IPv6 next hops, rounded up | 2600 |

Existing higher values are never reduced. Higher lower thresholds also act as
floors for the upper thresholds to keep them ordered. The agent raises the
hard limit first. Peer changes and periodic reconciliation recheck the routes
even when mesh membership is unchanged. Removing peers or switching to shared
routers never lowers existing values. A family with no resolved neighbor next
hops is left untouched, without any sysctl reads or writes.

An unexpected route lookup error, or a required sysctl that cannot be read,
parsed, or raised, fails that reconciliation with an explicit error and is
retried on a subsequent reconciliation. Unreachable endpoints are skipped.
On hosts without the IPv6 neighbor
table (`net.ipv6.neigh.default.gc_thresh1` is absent), the agent logs that IPv6
tuning is skipped; permission errors, invalid values, and other missing
thresholds still fail reconciliation.

Despite the `default` path, Linux implements these as table-wide limits shared
by **all interfaces**, including subsequently created ones. There is no
`neigh/all/gc_thresh*` or per-interface `gc_thresh*` to set. IPv6 has a separate
neighbor table sized from its own next-hop count. See the
[kernel IP sysctl reference](https://docs.kernel.org/networking/ip-sysctl.html)
and [neighbor sysctl registration](https://github.com/torvalds/linux/blob/master/net/core/neighbour.c).

This is a minimum for mesh traffic, not a complete host-capacity estimate.
Neighbor entries can also include local pods and unrelated directly connected
hosts, which are not counted here. Existing larger operator-set values are
preserved. Sizing is reapplied after an agent restart or host reboot; the agent
does not write host `/etc/sysctl.d` files or restore lower values at shutdown.

#### Neighbor table exhaustion warnings

Before tuning, each reconciliation checks the host network namespace's actual
IPv4 and IPv6 neighbor occupancy against that family's current `gc_thresh3`.
Permanent, externally learned, externally validated, and loopback entries are
excluded because they do not count toward the kernel's GC limit. Reaching or
exceeding the limit produces a `neighborTableFullIPv4` or
`neighborTableFullIPv6` warning: forced garbage collection may be needed before
new neighbors can be allocated.

The agent also watches per-CPU `table_fulls` counters in
`/proc/net/stat/arp_cache` and `/proc/net/stat/ndisc_cache`. Increases indicate
actual allocation failures at the GC hard limit and produce
`neighborTableOverflowIPv4` or `neighborTableOverflowIPv6` warnings. These kernel
counters also catch short-lived exhaustion between samples and failures caused
by demand in other network namespaces. The initial sample establishes a
baseline; historical failures are not repeatedly reported as new events.

Warnings are logged and sent to the controller in both full and summary node
status. An observed pressure or overflow warning remains visible for one minute
after its last observation, even if automatic tuning raises the limit in the
same cycle. Observation failures are reported separately as
`neighborTableCheckFailed`, not as healthy or exhausted tables. Missing IPv6
thresholds and unavailable proc counter files are skipped.

#### Other scale-sensitive sysctls

These require workload measurements, not a universal multiplier of node count,
so automatic neighbor sizing does not change them:

| Area | Sysctls | When to adjust |
|------|---------|----------------|
| Connection tracking | `net.netfilter.nf_conntrack_max`, `net.netfilter.nf_conntrack_buckets` | Increase for concurrent tracked flows and provision memory and hash buckets together. Check `nf_conntrack_count`, table-full messages, and insertion failures. The node agent already warns at 80% usage. Coordinate with kube-proxy, which can manage conntrack settings. |
| Receive processing | `net.core.netdev_max_backlog`, `net.core.netdev_budget`, `net.core.netdev_budget_usecs` | Investigate `/proc/net/softnet_stat` drops and budget exhaustion before increasing queue or CPU-processing budgets. More queueing can increase latency. |
| Socket buffers | `net.core.rmem_max`, `net.core.wmem_max`, `net.ipv4.udp_mem` | Tune for measured UDP/tunnel receive drops and memory pressure. Larger maximums alone do not enlarge an application's socket buffers. |
| TCP connection bursts | `net.core.somaxconn`, `net.ipv4.tcp_max_syn_backlog` | Increase for measured listen/SYN queue overflow, with a matching application listen backlog. |
| Fragment reassembly | `net.ipv4.ipfrag_high_thresh`, `net.ipv6.ip6frag_high_thresh` | Consider only if fragmentation counters show reassembly pressure; correct tunnel MTU first rather than masking fragmentation with memory. |

Fragment reassembly thresholds are **memory limits in bytes**, not fragment
or node counts. The corresponding retention timeouts are
`net.ipv4.ipfrag_time` and `net.ipv6.ip6frag_time`, in seconds. Longer timeouts
retain incomplete datagrams longer and can increase memory pressure. Inspect
`IpReasmFails`/`IpReasmTimeout` and `Ip6ReasmFails`/`Ip6ReasmTimeout` when
diagnosing reassembly loss. `net.ipv4.ipfrag_low_thresh` is obsolete on modern
kernels; it is not an additional capacity knob to increase.

Do not tune `net.ipv4.route.max_size`: Linux no longer uses the IPv4 route
cache. IPv6 `route.max_size` is also deprecated on modern kernels. Do not
adjust `neigh.default.gc_interval`, which is unused, to address table overflow.

References: [IP sysctls](https://docs.kernel.org/networking/ip-sysctl.html),
[network core sysctls](https://docs.kernel.org/admin-guide/sysctl/net.html),
and [conntrack sysctls](https://docs.kernel.org/networking/nf_conntrack-sysctl.html).

### General

| Flag | Default | Env Var | Description |
|------|---------|---------|-------------|
| `--node-name` | -- | `NODE_NAME` | Name of this node (required). |
| `--health-port` | `9998` | -- | Health check server port. |
| `--informer-resync-period` | `3600s` | -- | Informer resync period. |
| `--route-table-id` | `252` | -- | Custom routing table ID. |
| `--preferred-private-encap` | `GENEVE` | -- | Preferred encap for internal links. |
| `--preferred-public-encap` | `WireGuard` | -- | Preferred encap for external links. |
| `--health-flap-max-backoff` | `120s` | -- | Max backoff for health check flap dampening. |

### CNI Configuration

| Flag | Default | Description |
|------|---------|-------------|
| `--cni-conf-dir` | `/etc/cni/net.d` | CNI configuration directory. |
| `--cni-conf-file` | `10-unbounded.conflist` | CNI configuration file name. |
| `--bridge-name` | `cbr0` | Bridge interface name. |
| `--mtu` | `0` | Optional MTU cap. Zero derives MTU from each peer's underlay route and encapsulation type. |

### MTU Guidance

The `node.mtu` setting caps the automatically selected MTU on tunnel and bridge interfaces. Zero enables automatic selection.
Encapsulation overhead:

| Type | Overhead |
|------|----------|
| WireGuard | 80 bytes |
| GENEVE | 58 bytes |
| VXLAN | 50 bytes |
| IPIP | 20 bytes |

The node agent resolves the route to each peer and subtracts the selected
encapsulation overhead. For example, WireGuard over a 1500-byte route uses
1420.

**Behavior:**
- Each peer's effective MTU is the lowest applicable configured cap, CRD
  `tunnelMTU`, and route MTU after encapsulation overhead.
- Forwarding-path scopes constrain a node. Direct mesh
  peers use both endpoint Sites and their enabled SitePeering. Gateway paths
  use assignments targeting the worker's own Site, the selected GatewayPool,
  and GatewayPoolPeerings present in an advertised transit path.
- Direct-mesh components also share the lowest configured Site or enabled
  mesh-peering MTU. If A meshes with B at 1200 and C at 1400, A's shared pod
  interfaces use 1200, so C must also use 1200 when sending to A. This propagates
  an interface constraint, not B-C routes. Disabled and `meshNodes: false`
  peerings, missing Sites, and disconnected components do not contribute.
  Gateway assignments and pool peerings do not join direct-mesh components.
- The CNI MTU is the lowest effective MTU among actual mesh and gateway peers
  and the configured direct-mesh component cap.
- At startup and whenever the effective CNI MTU changes, the node agent updates
  the CNI bridge and both endpoints of existing pod veth pairs.
- Forwarded TCP SYN packets on every interface are MSS-clamped to the
  site-wide fabric MTU (`MTU - 40` for IPv4 and `MTU - 60` for IPv6).
- A value of `0` enables route-specific automatic MTU selection.

### WireGuard

| Flag | Default | Description |
|------|---------|-------------|
| `--wireguard-dir` | `/etc/wireguard` | WireGuard key storage directory. |
| `--wireguard-port` | `51820` | WireGuard listen port. |
| `--wireguard-interface-prefix` | `wg` | Prefix for per-port WireGuard interface names; runtime name is `<prefix><port>`. See [Tunnel interface names](#tunnel-interface-names). |

### GENEVE

| Flag | Default | Description |
|------|---------|-------------|
| `--geneve-port` | `6081` | GENEVE UDP destination port. |
| `--geneve-vni` | `1` | GENEVE Virtual Network Identifier. |
| `--geneve-interface` | `geneve0` | Shared flow-based GENEVE interface name. See [Tunnel interface names](#tunnel-interface-names). |

### VXLAN

| Flag | Default | Description |
|------|---------|-------------|
| `--vxlan-port` | `4789` | VXLAN UDP destination port. |
| `--vxlan-src-port-low` | `47891` | VXLAN source port range low. |
| `--vxlan-src-port-high` | `47922` | VXLAN source port range high. |
| `--vxlan-interface` | `vxlan0` | Shared flow-based VXLAN interface name. See [Tunnel interface names](#tunnel-interface-names). |

The narrow source port range (32 ports) limits distinct flows from VMs, helping
avoid flow table limits on cloud platforms (e.g., Azure).

### IPIP

| Flag | Default | Description |
|------|---------|-------------|
| `--ipip-interface` | `ipip0` | Shared flow-based IPIP interface name. See [Tunnel interface names](#tunnel-interface-names). |

### Tunnel interface names

The three shared tunnel device names (`geneve0`, `vxlan0`, `ipip0`) and the per-port WireGuard interface prefix (default `wg`) are configurable via the flags above and via the matching YAML fields under `node:` (`geneveInterfaceName`, `vxlanInterfaceName`, `ipipInterfaceName`, `wireGuardInterfacePrefix`). Operators rarely need to change them.

Constraints, enforced at startup:

* Shared tunnel names: non-empty, at most 15 bytes (Linux IFNAMSIZ limit), pairwise distinct, must not equal `unbounded0`.
* WireGuard prefix: non-empty, at most 10 bytes (so `prefix + 5-digit UDP port` fits in IFNAMSIZ), no `/`, must not equal `unbounded0`.
* `unbounded0` (the agent's eBPF dummy device) is not configurable.

When the names are changed, the agent automatically removes previous-run devices it can confidently identify, scoped narrowly so other CNIs (e.g. Cilium) running flow-based GENEVE / VXLAN on different UDP ports are not touched. IPIP is not auto-cleaned: remove a renamed-away IPIP device manually with `ip link del <old-name>`.


### Tunnel Dataplane

The node agent uses an eBPF dataplane: BPF LPM tries on the `unbounded0` interface drive per-destination tunnel redirection.

| Flag | Default | Description |
|------|---------|-------------|
| `--tunnel-dataplane-map-size` | `16384` | Max entries per BPF LPM trie map. |
| `--tunnel-ip-family` | `IPv4` | Underlay IP family for tunnel encapsulation (`IPv4` or `IPv6`). |

### Tunnel Protocol Selection

The `tunnelProtocol` field is available on all scope CRDs:

| Value | Overhead | Encrypted | Use Case |
|-------|----------|-----------|----------|
| `WireGuard` | 80 bytes | Yes | Cross-site links over public networks |
| `GENEVE` | 58 bytes | No | High-throughput internal links |
| `VXLAN` | ~58 bytes | No | Links with VXLAN hardware offload |
| `IPIP` | 20 bytes | No | Minimal overhead internal links |
| `None` | 0 bytes | No | Direct L3 routing |
| `Auto` | Varies | Varies | System selects based on link type (default) |

When `Auto`, links using external IPs use WireGuard; internal-only links use
the preferred private encap (default GENEVE). The **security-wins rule** ensures
WireGuard is used if any scope explicitly requests it.

See [Routing Flows](https://unbounded-cloud.io/reference/networking/routing-flows/) for
the full protocol selection algorithm.

### Status Push

| Flag | Default | Description |
|------|---------|-------------|
| `--status-push-enabled` | `true` | Push status to controller. |
| `--status-push-interval` | `10s` | Push interval. |
| `--status-ws-enabled` | `true` | Enable WebSocket transport. |
| `--status-ws-apiserver-mode` | `fallback` | Direct controller endpoints first; `fallback` permits API server relay, `never` disables it, and `preferred` is a compatibility alias for `fallback`. |
| `--status-critical-interval` | `1s` | Max critical-delta publish frequency. |
| `--status-stats-interval` | `15s` | Max statistics-delta publish frequency. |

### Health Check (UDP Probes)

| Flag | Default | Description |
|------|---------|-------------|
| `--healthcheck-port` | `9997` | UDP health check probe port (0 to disable). |
| `--base-metric` | `1` | Base metric for programmed routes. |

Health check sessions are automatically created for all routes with nexthops.
Route metric adjustment on failure provides fast failover.

---

## Firewall Requirements

| Port | Protocol | Direction | Purpose |
|------|----------|-----------|---------|
| 51820 | UDP | Inbound | WireGuard intra-site mesh |
| 51821+ | UDP | Inbound | WireGuard gateway links |
| 6081 | UDP | Inbound | GENEVE tunnels |
| 4789 | UDP | Inbound | VXLAN tunnels |
| 9997 | UDP | Inbound | Health check probes |
| 9998 | TCP | Inbound | Node status endpoint |

---

## Resource Requirements

### Controller

```yaml
resources:
  requests: { cpu: 10m, memory: 64Mi }
  limits:   { cpu: 100m, memory: 128Mi }
```

### Node Agent

```yaml
resources:
  requests: { cpu: 10m, memory: 32Mi }
  limits:   { cpu: 100m, memory: 64Mi }
```

### Scaling

| Cluster Size | Controller Memory | Notes |
|--------------|-------------------|-------|
| < 100 nodes | 64Mi | Low informer load |
| 100-500 nodes | 128Mi | Medium |
| 500-1000 nodes | 256Mi | Consider longer resync |
| > 1000 nodes | 512Mi+ | Use `--informer-resync-period=600s` |

---

## Environment Variables

### Controller

| Variable | Description |
|----------|-------------|
| `LOG_LEVEL` | Initial klog verbosity. For live changes, edit `common.logLevel` in ConfigMap. |
| `POD_NAME` | Pod name for leader election identity (downward API). |
| `POD_NAMESPACE` | Namespace for leader election lease (default: `unbounded-system`). |
| `POD_IP` | Pod IP for EndpointSlice management. |
| `NODE_NAME` | Node name, displayed in dashboard. |

### Node Agent

| Variable | Description |
|----------|-------------|
| `LOG_LEVEL` | Initial klog verbosity. |
| `NODE_NAME` | Node name (required, downward API). |

---

## Tuning Recommendations

### High Availability

```yaml
replicas: 2
args:
  - --leader-elect=true
  - --leader-elect-lease-duration=30s
  - --leader-elect-renew-deadline=15s
```

### Gateway Failover Time

When a gateway node stops, traffic through it is dropped until the health check
marks that gateway down and routes move to another gateway in the pool. The
detection time is `detectMultiplier * max(transmitInterval, receiveInterval)`,
which is 45s with the defaults (3 x 15s).

For a site node, the session to each gateway uses the `healthCheckSettings` of
the `SiteGatewayPoolAssignment` that assigns the node's site to that pool.
`GatewayPool.spec.healthCheckSettings` applies to sessions on the gateway nodes
themselves, so setting it alone does not shorten failover for site nodes. To
shorten failover, set the same values on the assignment and on the pool:

```yaml
apiVersion: net.unbounded-cloud.io/v1alpha1
kind: SiteGatewayPoolAssignment
metadata:
  name: remote-gateways
spec:
  sites: ["remote"]
  gatewayPools: ["main-gateways"]
  healthCheckSettings:
    detectMultiplier: 3
    transmitInterval: 1s
    receiveInterval: 1s
```

Example measurement: two sites in different Azure regions (about 65 ms RTT)
connected through a two-node gateway pool over WireGuard. The VM of the gateway
carrying the traffic was stopped while a pod pinged across sites every 200 ms.

| Settings | Traffic interruption |
|----------|----------------------|
| Defaults (3 x 15s) | 36.2s |
| 3 x 1s on `GatewayPool` only | 36.2s |
| 3 x 1s on `SiteGatewayPoolAssignment` and `GatewayPool` | 3.2s |
| 3 x 300ms on `SiteGatewayPoolAssignment` and `GatewayPool` | 0.8s |

Shorter intervals send more probes and react faster to packet loss. 3 x 300ms
had no false detections in a short idle test, but on lossy WAN links prefer a
longer interval or a larger `detectMultiplier`, and check for flapping before
using it in production.

### Large Clusters (1000+ nodes)

```yaml
# Controller
args:
  - --informer-resync-period=600s

# Node agent
args:
  - --informer-resync-period=7200s
```

## Next Steps

- **[Custom Resources](https://unbounded-cloud.io/reference/networking/custom-resources/)** --
  CRD specifications.
- **[Routing Flows](https://unbounded-cloud.io/reference/networking/routing-flows/)** --
  Packet-level routing details.
- **[Operations](https://unbounded-cloud.io/reference/networking/operations/)** --
  Deployment, monitoring, and troubleshooting.
