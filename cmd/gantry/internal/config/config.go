// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package config is the single source of truth for every operator-tunable
// knob the Gantry agent exposes.
//
// The design docs enumerate configuration in many places (the design doc cache, the design doc
// direct-origin-fallback / DHT health, the design doc origin-failure circuit breaker, the design doc hosts.toml /
// upstream registries, the design doc open questions). This package collects them into
// a single Config struct with field-level documentation pointing at the
// design-doc citation.
//
// Sources, in increasing precedence:
//
// 1. Built-in defaults from NewDefault.
// 2. YAML file at --config=PATH (optional).
// 3. Environment variables prefixed GANTRY_.
// 4. Command-line flags.
//
// Later sources win. Validate runs after all sources have been merged and
// returns an aggregate of every problem found, not just the first.
package config

import (
	"bytes"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"net/url"
	"os"
	"strconv"
	"strings"
	"time"

	"gopkg.in/yaml.v3"
	"k8s.io/apimachinery/pkg/util/validation"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/internal/registryauth"
)

// Recognized StorageMode values.
const (
	// StorageModeContainerd routes reads/writes through the local
	// containerd content store (plan). This is the only
	// accepted storage mode; the legacy hostPath "gantry-cache" mode
	// was removed in plan .
	StorageModeContainerd = "containerd"

	// storageModeGantryCache is the legacy hostPath cache mode that
	// was removed in plan . It is referenced only by
	// Validate to surface a clear migration error to operators who
	// still have storage_mode: gantry-cache in their ConfigMap.
	storageModeGantryCache = "gantry-cache"
)

// Config is the typed configuration surface.
//
// Fields carry YAML tags matching the file names, except environment-only
// switches such as RacerCache. Defaults are set by
// NewDefault; see Validate for hard correctness constraints.
type Config struct {
	// RacerCache is the Racer ClusterCache Gantry serves. It is set only from
	// the environment (GANTRY_RACER_CACHE), which the operator sets when a
	// ClusterCache selects the Racer backend. Empty selects the default
	// backend.
	RacerCache string `yaml:"-"`

	// Zero resource limits select SDK defaults. Negative values are invalid.
	RacerMaxConnections           int `yaml:"racer_max_connections"`
	RacerOriginConcurrentRequests int `yaml:"racer_origin_concurrent_requests"`

	// RacerRetryBudget bounds the total backoff one mirror request may spend
	// retrying transient Racer failures, including resuming a response body
	// after a mid-stream failure. Zero disables retries; negative is invalid.
	RacerRetryBudget time.Duration `yaml:"racer_retry_budget"`

	// ---------- Listeners ----------

	// MirrorListen is the loopback address for containerd's mirror endpoint
	// (the design doc). MUST be loopback-only unless
	// MirrorBindAllowNonLoopback is true (operator opt-in: e.g. when the
	// pod is reached via a hostPort with hostIP=127.0.0.1 DNAT'ing into
	// the pod network - see deploy/gantry/daemonset.yaml).
	MirrorListen string `yaml:"mirror_listen"`

	// MirrorBindAllowNonLoopback relaxes the loopback-only validation on
	// MirrorListen. Set to true ONLY when the deployment guarantees the
	// mirror is unreachable from off-node by some other mechanism - the
	// shipped DaemonSet uses hostPort with hostIP=127.0.0.1, which DNATs
	// the node's loopback into the pod so containerd reaches the mirror
	// over 127.0.0.1 even though the pod itself binds 0.0.0.0. Equivalent
	// alternatives: a host-level firewall blocking the mirror port on
	// non-loopback interfaces, or running the agent in the host network
	// namespace bound to 127.0.0.1. The default (false) is the safe value
	// for any non-Kubernetes deployment. See README.md "Security model"
	// for the full opt-in checklist.
	MirrorBindAllowNonLoopback bool `yaml:"mirror_bind_allow_non_loopback"`

	// ArtifactStreamingEnabled enables the node-local OverlayBD range endpoint
	// on /blobs/ under MirrorListen.
	ArtifactStreamingEnabled bool `yaml:"artifact_streaming_enabled"`

	// ArtifactStreamingAllowedHostSuffixes limits signed-origin requests to
	// approved Azure data endpoints. A leading dot denotes a DNS suffix; values
	// without a leading dot are exact hosts.
	ArtifactStreamingAllowedHostSuffixes []string `yaml:"artifact_streaming_allowed_host_suffixes"`

	// NodeAuthPath optionally points to node-auth.yaml (managed ACR policy) so
	// canonical artifact-streaming origin fallbacks can authenticate against
	// the cluster's managed ACR identity without persisting credentials.
	NodeAuthPath string `yaml:"node_auth_path"`

	// NodeAuthTokenPath is the projected ServiceAccount token file with the
	// audience declared in NodeAuthPath. Required when NodeAuthPath selects
	// aks-identity-binding mode.
	NodeAuthTokenPath string `yaml:"node_auth_token_path"`

	// TransferListen is the peer-facing HTTP/2 endpoint (the design doc). The bind is
	// typically 0.0.0.0; cluster-internal isolation comes from
	// NetworkPolicy + the `Gantry-Mirrored: 1` request-header gate +
	// digestpipe integrity verification, not from the bind address. See
	// README.md "Security model" for the full threat model - in
	// particular, the endpoint is plaintext h2c by design and assumes
	// the cluster network is trusted. Operators that need on-the-wire
	// confidentiality should layer a service mesh (Istio / Linkerd /
	// Cilium mTLS) above Gantry.
	TransferListen string `yaml:"transfer_listen"`

	// MetricsListen is the Prometheus scrape endpoint and /readyz /livez
	// kubelet-probe target (the design doc). Default is 0.0.0.0:9095 because both
	// Prometheus (off-node) and the kubelet (off-pod, node-IP source)
	// need to reach it - a loopback default would silently break the
	// DaemonSet's readiness gate. Access control belongs in NetworkPolicy
	// and pod ports, not in the bind address.
	MetricsListen string `yaml:"metrics_listen"`

	// PprofListen is an optional Go runtime profiling endpoint. Empty disables
	// profiling. When enabled it must bind loopback so profiles, command lines,
	// and runtime state are reachable only through local access such as
	// `kubectl port-forward`.
	PprofListen string `yaml:"pprof_listen"`

	// Libp2pListen is the multiaddr(s) the libp2p host advertises (the design doc).
	// Empty means "use libp2p defaults" and pick at random.
	Libp2pListen []string `yaml:"libp2p_listen"`

	// Libp2pIdentityPath is the on-disk path of the persisted libp2p key
	// (the design doc). Lost identity is not catastrophic; old DHT records age out.
	Libp2pIdentityPath string `yaml:"libp2p_identity_path"`

	// Libp2pBootstrapPeers is an optional list of static multiaddrs to seed
	// the libp2p host's connection set on startup. Chair Lease holder addresses
	// provide the dynamic production bootstrap pool.
	Libp2pBootstrapPeers []string `yaml:"libp2p_bootstrap_peers"`

	// Libp2pConnManagerHigh is the connection count above which libp2p trims
	// idle connections back to Libp2pConnManagerLow, and the ceiling the
	// resource manager's connection and file-descriptor limits are sized
	// against.
	//
	// This bounds the DHT's connection appetite, which is otherwise unbounded:
	// a lookup opens a connection to every peer it walks and nothing reclaims
	// them, so a large cluster tends toward a full mesh. The watermark must
	// therefore exceed the working set rather than the fleet size. The working
	// set is the kad-dht routing table (k*log2(N), already Protect()ed by the
	// DHT) plus peers with an in-flight transfer, which grows logarithmically
	// in cluster size; the default leaves roughly a factor of two of headroom
	// at 100k nodes.
	Libp2pConnManagerHigh int `yaml:"libp2p_conn_manager_high"`

	// Libp2pConnManagerLow is the connection count trimming settles at once
	// Libp2pConnManagerHigh is exceeded.
	Libp2pConnManagerLow int `yaml:"libp2p_conn_manager_low"`

	// Libp2pConnManagerGrace is the minimum age a connection must reach
	// before it becomes a trim candidate.
	Libp2pConnManagerGrace time.Duration `yaml:"libp2p_conn_manager_grace"`

	DHTProviderValidity  time.Duration `yaml:"dht_provider_validity"`
	DHTReprovideInterval time.Duration `yaml:"dht_reprovide_interval"`
	DHTMaxReprovideDelay time.Duration `yaml:"dht_max_reprovide_delay"`

	// ChairListen binds the HTTPS listener that serves cold-start please_pull.
	// Keeping the RPC off libp2p puts it on a connection pool the libp2p
	// connection and resource managers do not govern, so a trimmed DHT
	// connection can no longer evict a chair mid-recruitment. Agents share this
	// port by convention, the same way they share the transfer port.
	ChairListen string `yaml:"chair_listen"`

	// ---------- Kubernetes identity and legacy membership fields ----------

	// NodeName is retained for configuration compatibility. Chair selection
	// uses the persistent libp2p peer ID instead.
	NodeName string `yaml:"node_name"`

	// PodIP rewrites wildcard listeners into the addresses stored in chair
	// Leases.
	PodIP string `yaml:"pod_ip"`

	// MembersKubeconfig is retained by name for compatibility and is used by
	// the chair Lease client. Empty selects in-cluster credentials.
	MembersKubeconfig string `yaml:"members_kubeconfig"`

	// ---------- Lease chairs ----------

	ChairNamespace           string        `yaml:"chair_namespace"`
	ChairLeaseDuration       time.Duration `yaml:"chair_lease_duration"`
	ChairRenewPeriod         time.Duration `yaml:"chair_renew_period"`
	ChairRotationPeriod      time.Duration `yaml:"chair_rotation_period"`
	ChairRotationLead        time.Duration `yaml:"chair_rotation_lead"`
	ChairStartupJitter       time.Duration `yaml:"chair_startup_jitter"`
	ChairClaimRoundPeriod    time.Duration `yaml:"chair_claim_round_period"`
	ChairClaimJitter         time.Duration `yaml:"chair_claim_jitter"`
	ChairClaimInitialDivisor int           `yaml:"chair_claim_initial_divisor"`
	ChairClusterSizeEstimate int           `yaml:"chair_cluster_size_estimate"`
	// ChairCapacityDaemonSet supplies actual Gantry scheduling capacity.
	ChairCapacityDaemonSet string `yaml:"chair_capacity_daemonset"`
	// ChairCount caps the number of agents holding fixed chair Leases.
	ChairCount int `yaml:"chair_count"`
	// ChairHolderCount is the deprecated name for ChairCount.
	ChairHolderCount *int `yaml:"chair_holder_count,omitempty"`
	// ChairSeedCount is the per-digest replica count at a full holder pool.
	ChairSeedCount int `yaml:"chair_seed_count"`
	// ChairSeedPercentage is accepted for compatibility with the short-lived
	// capacity-coupled configuration. Holder and seed sizing ignore it.
	ChairSeedPercentage int           `yaml:"chair_seed_percentage,omitempty"`
	ChairAPITimeout     time.Duration `yaml:"chair_api_timeout"`

	// ---------- Storage backend ----------

	// StorageMode selects which backend the agent uses as the read/write
	// content store. Only "containerd" is supported - the legacy
	// "gantry-cache" hostPath backend was removed. The field is
	// retained so existing ConfigMaps that still set it to "containerd"
	// continue to parse, and so a clear migration error surfaces for
	// any operator still on "gantry-cache". It is not exposed as a
	// CLI flag or env var because there is no other valid value to
	// select.
	//
	// Default is "containerd". Exposed via the
	// gantry_storage_mode_info metric for observability.
	StorageMode string `yaml:"storage_mode"`

	// LegacyDeprecated captures YAML fields that used to live on
	// Config but are no longer consumed by any code path. They are
	// kept here purely so existing ConfigMaps that still set
	// `cache_dir`, `cache_budget_bytes`, etc. continue to parse
	// (LoadYAML uses KnownFields=true). New deployments should not
	// set them. A future major version will remove the struct.
	LegacyDeprecated LegacyDeprecatedConfig `yaml:",inline"`

	// ---------- containerd integration (cdsub) ----------

	// ContainerdSocket is the path to the containerd gRPC API socket
	// that the cdsub subsystem dials to discover locally-cached images
	// and announce them on the DHT (the design doc image-event -> Provide loop),
	// that the transfer endpoint reads from on cache miss to serve
	// peers without a re-download, and that the puller writes into on
	// background origin pulls (storage_mode=containerd is the only
	// supported mode; see).
	//
	// REQUIRED in legacy mode. Racer mode does not use containerd.
	// Validate rejects an empty value in legacy mode when
	// storage_mode=containerd (the only accepted storage_mode), which
	// is enforced at startup. The default deploy manifests set it to
	// "/run/containerd/containerd.sock"; operators on non-default
	// socket paths override via `containerd_socket` in the ConfigMap
	// or GANTRY_CONTAINERD_SOCKET in the environment. The agent will
	// fail to start (and readyz will stay 503) if the socket cannot
	// be reached.
	ContainerdSocket string `yaml:"containerd_socket"`

	// ContainerdNamespace is the containerd namespace cdsub watches.
	// Kubelet uses "k8s.io" for pod containers - the default. Set to
	// "moby" for Docker-managed images, or any custom namespace.
	ContainerdNamespace string `yaml:"containerd_namespace"`

	// ContainerdLeaseTTL is the lifetime of containerd content-store
	// leases that Gantry attaches when ingesting blobs. Containerd's
	// garbage collector will not delete content while at least one
	// lease references it, so the TTL governs how long a Gantry-pulled
	// blob is protected before the pod it was pulled for is
	// responsible for keeping it alive via its own image reference.
	// Plan range: 30m–120m. Default 60m.
	ContainerdLeaseTTL time.Duration `yaml:"containerd_lease_ttl"`

	// ContainerdLeaseCleanupInterval is the period at which the agent
	// scans containerd's lease catalog and deletes expired
	// Gantry-owned leases. Defaults to ContainerdLeaseTTL/2 if zero.
	ContainerdLeaseCleanupInterval time.Duration `yaml:"containerd_lease_cleanup_interval"`

	// ---------- Upstream registries ----------

	// UpstreamRegistries enumerates every OCI registry the agent mirrors
	// (the design doc, the design doc). The agent rejects requests whose ?ns= does not match
	// one of these once more than one is configured.
	UpstreamRegistries []UpstreamRegistry `yaml:"upstream_registries"`

	// ---------- HRW / coordination ----------

	// HRWK is the top-K size for HRW probe (the step 3 default 3; the design doc
	// open question).
	HRWK int `yaml:"hrw_k"`

	// PrefetchPullerReplicas is how many distinct HRW-ranked pullers each
	// prefetched layer digest is dispatched to. 1 designates a single origin
	// puller per layer (tightest dedup), but the whole swarm then fans out
	// from ONE initial seed, which bottlenecks a cold thundering-herd (peer
	// transfers pile onto the lone seed and stall). N>1 asks the top-N pullers
	// to origin-pull the layer in parallel, giving N initial seeds so peer
	// transfers fan out N-fold, at the cost of up to N origin copies of each
	// layer. The default is 8.
	PrefetchPullerReplicas int `yaml:"prefetch_puller_replicas"`

	// PrefetchPullerFraction dynamically sizes the initial puller set from the
	// eligible HRW candidate count. Values are fractions in (0, 1], so 0.02
	// selects ceil(nodes * 0.02) pullers. Zero disables dynamic sizing and uses
	// PrefetchPullerReplicas for backward compatibility. Selection is uncapped
	// except by the number of eligible nodes.
	PrefetchPullerFraction float64 `yaml:"prefetch_puller_fraction"`

	// PrefetchCoordinatorReplicas limits Artifact Streaming convergence
	// dispatch to a deterministic HRW-ranked subset of manifest consumers.
	// The default is 3.
	PrefetchCoordinatorReplicas int `yaml:"prefetch_coordinator_replicas"`

	// PrefetchMaxConcurrentGroups caps simultaneous outbound Artifact Streaming
	// prefetch groups per manifest. Dispatch is best effort and target-side
	// deduplicated.
	PrefetchMaxConcurrentGroups int `yaml:"prefetch_max_concurrent_groups"`

	// PrefetchDispatchJitter spreads Artifact Streaming prefetch across
	// requesters. Each node derives a stable delay in [0, jitter) from itself
	// and the manifest.
	PrefetchDispatchJitter time.Duration `yaml:"prefetch_dispatch_jitter"`

	// LayerSeedConcurrency caps simultaneous local layer downloads started by
	// Artifact Streaming reconciliation.
	LayerSeedConcurrency int `yaml:"layer_seed_concurrency"`

	// LayerSeedPeerPatience is how long a seeding node waits for a peer to
	// advertise a layer before falling back to origin. It exists so a large
	// rollout does not convert into one origin pull per node.
	LayerSeedPeerPatience time.Duration `yaml:"layer_seed_peer_patience"`

	// LayerSeedBudget bounds total local seeding time for one manifest.
	LayerSeedBudget time.Duration `yaml:"layer_seed_budget"`

	// HRWTopologyScope selects "cluster" (HRW over all nodes) or "zone"
	// (HRW within the requester's zone) - the design doc / the design doc open question.
	HRWTopologyScope string `yaml:"hrw_topology_scope"`

	// ZoneLabelKey is the Kubernetes node label that identifies the zone
	// when HRWTopologyScope == "zone". Default
	// `topology.kubernetes.io/zone` (the design doc).
	ZoneLabelKey string `yaml:"zone_label_key"`

	// CoordPeerAuthzEnforce is retained so existing ConfigMaps parse, but
	// coord peer authorization was removed with the membership view it
	// compared against. Validate rejects true rather than accepting a
	// setting that would silently do nothing.
	CoordPeerAuthzEnforce bool `yaml:"coord_peer_authz_enforce"`

	// CoordRequireChairAssignment rejects legacy please_pull requests that do
	// not carry a Lease chair generation. Keep false during a mixed-version
	// rollout, then enable it after every agent supports chair metadata.
	CoordRequireChairAssignment bool `yaml:"coord_require_chair_assignment"`

	// CoordMaxDigestsPerRequest caps a single please_pull batch. The default
	// 256 is intentionally far above normal manifest child counts while staying
	// well below the 1 MiB coord envelope budget.
	CoordMaxDigestsPerRequest int `yaml:"coord_max_digests_per_request"`

	// CoordMaxConcurrentPulls caps background origin pulls started by inbound
	// please_pull. Each pull holds an HTTP response body, a containerd writer,
	// goroutine state, and a lease, so this protects the node from fan-out.
	CoordMaxConcurrentPulls int `yaml:"coord_max_concurrent_pulls"`

	// OriginPullProgressTimeout is the maximum time a detached chair origin
	// pull may make no observable progress. It resets whenever response-body
	// bytes arrive. Zero disables Gantry's progress timeout; caller cancellation
	// and origin transport phase timeouts still apply.
	OriginPullProgressTimeout time.Duration `yaml:"origin_pull_progress_timeout"`

	// PeerFetchTimeout caps the complete peer request, including streaming and
	// committing the response body. The default is 15m so progressing large
	// layers are not forced to switch providers at a size-dependent throughput
	// threshold. The HTTP/2 transport separately probes connections after 10s
	// without reads, so dead connections are detected before this safety ceiling.
	// Live stream-through still preserves a verified prefix if the ceiling fires.
	PeerFetchTimeout time.Duration `yaml:"peer_fetch_timeout"`

	// PeerRediscoverBudget bounds the total wall-clock time the mirror keeps
	// re-running DHT FindProviders and retrying peer fetches on a cache miss
	// before it gives up and falls to origin. Re-discovery lets a node pick up
	// finisher-seeds that advertise mid-swarm (the cascade) instead of
	// exhausting a fixed provider set and going to origin. Zero disables
	// re-discovery, restoring the historical single-shot provider attempt.
	// The default is 5m: paired with the strict containerd hosts.toml (shipped
	// in deploy/gantry/node-config.yaml) and TransferMaxConcurrentServes, this
	// drives the validated cold-start cascade.
	PeerRediscoverBudget time.Duration `yaml:"peer_rediscover_budget"`

	// PeerRediscoverBackoff is the pause between re-discovery rounds. It gives
	// newly-finished seeds time to advertise into the DHT before the next
	// FindProviders. It also bounds how long an accepted peer may withhold its
	// first body byte. Zero uses a built-in default of one second.
	PeerRediscoverBackoff time.Duration `yaml:"peer_rediscover_backoff"`

	// TransferMaxConcurrentServes caps concurrent peer blob-body serves on the
	// transfer endpoint. Requests over the cap receive 429 with a Retry-After
	// hint so the requester re-discovers another provider instead of queueing
	// behind a saturated seed. This load-shedding is what lets the first
	// finishers complete early and seed the swarm. Zero means unlimited; the
	// default is 10. Shedding only preserves dedup with the strict containerd
	// hosts.toml (mirror-only, no origin fall-through), where a shed request
	// retries Gantry rather than falling through to origin.
	TransferMaxConcurrentServes int `yaml:"transfer_max_concurrent_serves"`

	// TransferMaxConcurrentRangeServes caps concurrent serves of small bounded
	// ranges, admitted separately from full blob streams. Artifact Streaming
	// reads OverlayBD indexes as a few KiB at a time; those reads are on the
	// container-start critical path and cost almost no bandwidth, so they must
	// not consume the scarce slots that TransferMaxConcurrentServes reserves
	// for large-layer streams. Zero leaves ranges on the blob cap.
	TransferMaxConcurrentRangeServes int `yaml:"transfer_max_concurrent_range_serves"`

	// LayerSeedOriginFallback lets a seeding node pull a layer straight from
	// origin when no peer has it. Leave this off at fleet scale: every node
	// seeds every layer, so an origin fallback turns one cold image into
	// nodes x layers concurrent origin pulls, which saturates the registry and
	// starves the latency-critical range reads that gate container start.
	// Bootstrap is the chair prefetch path's job.
	LayerSeedOriginFallback bool `yaml:"layer_seed_origin_fallback"`

	// RangeCacheDir holds Artifact Streaming ranges fetched from peers or origin.
	// It defaults to a subdirectory of the libp2p hostPath because that is the
	// only node-backed writable mount the agent already has; the container root
	// is read-only and /tmp is an emptyDir subject to ephemeral-storage eviction.
	// Empty disables range caching.
	RangeCacheDir string `yaml:"range_cache_dir"`

	// RangeCacheMaxBytes caps the on-disk range cache. Once reached the cache
	// stops admitting new blobs rather than evicting, so a steady read pattern
	// keeps its working set.
	RangeCacheMaxBytes int64 `yaml:"range_cache_max_bytes"`

	// MaxCachedRangeBytes is the largest single range worth caching. Index
	// reads are a few KiB; anything large is bulk layer traffic that would
	// evict the small reads that actually gate container start.
	MaxCachedRangeBytes int64 `yaml:"max_cached_range_bytes"`

	// IndexPrefetchHeadBytes and IndexPrefetchTailBytes bound the regions
	// warmed when a manifest is served. OverlayBD reads a layer's head and its
	// trailing index at mount time and nothing else, so these cover container
	// start at a fraction of a percent of the image.
	IndexPrefetchHeadBytes int64 `yaml:"index_prefetch_head_bytes"`
	IndexPrefetchTailBytes int64 `yaml:"index_prefetch_tail_bytes"`

	// IndexPrefetchConcurrency caps simultaneous layer warms per node.
	IndexPrefetchConcurrency int `yaml:"index_prefetch_concurrency"`

	// IndexPrefetchJitter spreads the fleet's first wave so a cold image does
	// not put every node on origin in the same instant.
	IndexPrefetchJitter time.Duration `yaml:"index_prefetch_jitter"`

	// AdvertiseReconcileInterval is the cadence of the background
	// advertiser's full inventory reconcile. Eager per-digest advertise on
	// stream completion is the fast path that makes finishers discoverable
	// within milliseconds; this reconcile is the backstop that catches
	// missed events and drives withdraws. Lower values converge faster
	// after a missed event at the cost of more periodic inventory scans.
	AdvertiseReconcileInterval time.Duration `yaml:"advertise_reconcile_interval"`

	// ---------- DHT / direct-origin-fallback ----------

	// NF5JitterBase is the base delay in the direct-origin-fallback jitter window
	// `[0, base * ln(N))` (the design doc default 3 s).
	NF5JitterBase time.Duration `yaml:"nf5_jitter_base"`

	// NF5JitterCap is a hard ceiling on the computed jitter window.
	// Zero means no cap (original behavior). Set this to bound worst-case
	// cold-start latency on large clusters: at N=300 the uncapped window is
	// ~17s; a cap of 10s limits the maximum additional delay imposed by NF5
	// regardless of cluster size. The configured NF5JitterBase still
	// controls the shape of the distribution up to the cap.
	NF5JitterCap time.Duration `yaml:"nf5_jitter_cap"`

	// NF5PerNodeRateLimit is the per-node direct-origin fallback rate
	// (token bucket, fallbacks/minute; the design doc default 2).
	NF5PerNodeRateLimit int `yaml:"nf5_per_node_rate_limit"`

	// BootstrapWindow is the time after startup during which DHT-empty is
	// not trusted as cold-start evidence (the design doc default 30 s).
	BootstrapWindow time.Duration `yaml:"bootstrap_window"`

	// BootstrapRoutingTablePct is the routing-table-size threshold that
	// supersedes BootstrapWindow once met (the design doc default 25%).
	BootstrapRoutingTablePct int `yaml:"bootstrap_routing_table_pct"`

	// TopKExpansionFactorDegraded is the multiplier applied to HRWK when
	// expanding top-K under Degraded health (the step 5 / the design doc default 2).
	TopKExpansionFactorDegraded int `yaml:"topk_expansion_factor_degraded"`

	// ---------- Origin-failure circuit breaker (the design doc) ----------

	OriginFailureCooldownInitial    time.Duration `yaml:"origin_failure_cooldown_initial"`
	OriginFailureCooldownMax        time.Duration `yaml:"origin_failure_cooldown_max"`
	OriginFailureCooldownMultiplier int           `yaml:"origin_failure_cooldown_multiplier"`
	OriginFailureHonorWindowCap     time.Duration `yaml:"origin_failure_honor_window_cap"`

	// OriginFailureClassesTrustedClusterWide controls which the design doc failure
	// classes are propagated cluster-wide as 5xx-immediate (default
	// {auth, not_found, rate_limited}; `transient` is honored locally
	// only).
	OriginFailureClassesTrustedClusterWide []string `yaml:"origin_failure_classes_trusted_cluster_wide"`

	// ---------- Logging ----------

	// LogLevel is one of "debug", "info", "warn", "error".
	LogLevel string `yaml:"log_level"`

	// LogFormat is "json" (production) or "text" (development).
	LogFormat string `yaml:"log_format"`

	// LayerHandoffDigests selects complete layer blobs to trace from advertisement to peer use.
	LayerHandoffDigests []string `yaml:"layer_handoff_digests,omitempty"`
}

// UpstreamRegistry describes one OCI registry the agent mirrors.
type UpstreamRegistry struct {
	// Name is the canonical identifier (used as the ?ns= value from
	// containerd and as the lookup key for credentials).
	Name string `yaml:"name"`

	// Endpoint is the HTTPS URL of the registry, e.g.
	// "https://registry.example.com".
	Endpoint string `yaml:"endpoint"`

	// CredentialsPath is an optional fallback file containing registry
	// credentials. Format: "username:password" (or "_json_key:<json>" for
	// the well-known GCR pattern). A request-scoped Basic/Bearer credential
	// delegated by containerd takes precedence and is never cached. Setting
	// this file opts the registry into legacy shared-identity mode for requests
	// without delegated auth; leaving it empty enables containerd challenge
	// negotiation for private HTTPS registries.
	CredentialsPath string `yaml:"credentials_path"`

	// AzureWorkloadIdentity makes Artifact Streaming authenticate to this ACR
	// with the pod's Azure Workload Identity.
	AzureWorkloadIdentity bool `yaml:"azure_workload_identity"`

	// NSAlias lets containerd's ?ns= use a different name than Name.
	// Empty means ?ns= must equal Name.
	NSAlias string `yaml:"ns_alias"`
}

// LegacyDeprecatedConfig captures YAML field names that used to live
// on Config but no longer have any effect. They are accepted here
// purely so existing ConfigMaps that still set them parse without
// error under KnownFields=true. None of these fields are exposed via
// CLI flags or environment variables - setting them via env/flag is
// not supported, only YAML round-trips for back-compat. A future
// major version will remove this struct entirely.
//
// Removal trail :
// - cache_dir / cache_budget_bytes / cache_forced_eviction_headroom_pct
// / eviction_provider_count_threshold:
// the hostPath cache backend was deleted; containerd's own GC owns
// blob lifetime now.
type LegacyDeprecatedConfig struct {
	CacheDir                       string        `yaml:"cache_dir,omitempty"`
	CacheBudgetBytes               int64         `yaml:"cache_budget_bytes,omitempty"`
	CacheForcedEvictionHeadroomPct int           `yaml:"cache_forced_eviction_headroom_pct,omitempty"`
	EvictionProviderCountThreshold int           `yaml:"eviction_provider_count_threshold,omitempty"`
	PodName                        string        `yaml:"pod_name,omitempty"`
	MembersNamespace               string        `yaml:"members_namespace,omitempty"`
	MembersLabelSelector           string        `yaml:"members_label_selector,omitempty"`
	MembersSyncTimeout             time.Duration `yaml:"members_sync_timeout,omitempty"`
}

// NewDefault returns a Config populated with the design-doc defaults.
// All fields are set; Validate against this MUST pass.
func NewDefault() *Config {
	return &Config{
		RacerCache:                    "",
		RacerMaxConnections:           64,
		RacerOriginConcurrentRequests: 64,
		RacerRetryBudget:              30 * time.Second,
		MirrorListen:                  "127.0.0.1:5000",
		MirrorBindAllowNonLoopback:    false,
		ArtifactStreamingEnabled:      false,
		ArtifactStreamingAllowedHostSuffixes: []string{
			".azurecr.io",
			".data.mcr.microsoft.com",
			".blob.core.windows.net",
		},
		TransferListen:         "0.0.0.0:5001",
		MetricsListen:          "0.0.0.0:9095",
		PprofListen:            "",
		Libp2pListen:           nil,
		Libp2pIdentityPath:     "/var/lib/gantry/libp2p/libp2p.key",
		Libp2pConnManagerHigh:  900,
		Libp2pConnManagerLow:   600,
		Libp2pConnManagerGrace: time.Minute,
		ChairListen:            "0.0.0.0:5002",
		DHTProviderValidity:    6 * time.Hour,
		DHTReprovideInterval:   3 * time.Hour,
		DHTMaxReprovideDelay:   10 * time.Minute,

		NodeName:          "",
		MembersKubeconfig: "",

		ChairNamespace:           "",
		ChairLeaseDuration:       5 * time.Minute,
		ChairRenewPeriod:         time.Minute,
		ChairRotationPeriod:      6 * time.Hour,
		ChairRotationLead:        5 * time.Minute,
		ChairStartupJitter:       30 * time.Second,
		ChairClaimRoundPeriod:    time.Second,
		ChairClaimJitter:         750 * time.Millisecond,
		ChairClaimInitialDivisor: 2048,
		ChairClusterSizeEstimate: 100_000,
		ChairCapacityDaemonSet:   "gantry",
		ChairCount:               64,
		ChairSeedCount:           8,
		ChairAPITimeout:          5 * time.Second,

		StorageMode: StorageModeContainerd,

		ContainerdSocket:               "/run/containerd/containerd.sock",
		ContainerdNamespace:            "k8s.io",
		ContainerdLeaseTTL:             60 * time.Minute,
		ContainerdLeaseCleanupInterval: 30 * time.Minute,

		UpstreamRegistries: nil,

		HRWK:                        3,
		PrefetchPullerReplicas:      8,
		PrefetchPullerFraction:      0,
		PrefetchCoordinatorReplicas: 3,
		PrefetchMaxConcurrentGroups: 64,
		PrefetchDispatchJitter:      time.Second,
		LayerSeedConcurrency:        8,
		LayerSeedPeerPatience:       45 * time.Minute, // peer-only seeding keeps polling the swarm instead of giving up
		LayerSeedBudget:             time.Hour,
		RangeCacheDir:               "/var/lib/gantry/libp2p/rangecache",
		RangeCacheMaxBytes:          4 << 30,
		MaxCachedRangeBytes:         4 << 20,
		IndexPrefetchHeadBytes:      256 << 10,
		IndexPrefetchTailBytes:      2 << 20,
		// Measured at 1000 nodes: concurrency 16 with 500ms spread moved p90
		// from 15s to 42s. Warming harder makes the nodes fight each other.
		IndexPrefetchConcurrency: 8,
		IndexPrefetchJitter:      2 * time.Second,
		HRWTopologyScope:         "cluster",
		ZoneLabelKey:             "topology.kubernetes.io/zone",

		CoordPeerAuthzEnforce:       false,
		CoordRequireChairAssignment: false,
		CoordMaxDigestsPerRequest:   256,
		CoordMaxConcurrentPulls:     16,
		OriginPullProgressTimeout:   5 * time.Minute,
		PeerFetchTimeout:            15 * time.Minute,
		PeerRediscoverBudget:        5 * time.Minute, // re-discovery cascade on by default (validated at 300 nodes)
		PeerRediscoverBackoff:       time.Second,     // pause between re-discovery rounds
		TransferMaxConcurrentServes: 10,              // serve cap preserves bandwidth per large-layer stream
		// Index reads are small and on the start path; the bound here exists
		// only to keep goroutines and disk seeks finite, not to ration bandwidth.
		TransferMaxConcurrentRangeServes: 512,
		AdvertiseReconcileInterval:       time.Minute,

		NF5JitterBase:               3 * time.Second,
		NF5JitterCap:                0, // no cap by default (original behavior)
		NF5PerNodeRateLimit:         2,
		BootstrapWindow:             30 * time.Second,
		BootstrapRoutingTablePct:    25,
		TopKExpansionFactorDegraded: 2,

		OriginFailureCooldownInitial:    10 * time.Second,
		OriginFailureCooldownMax:        10 * time.Minute,
		OriginFailureCooldownMultiplier: 3,
		OriginFailureHonorWindowCap:     30 * time.Second,
		OriginFailureClassesTrustedClusterWide: []string{
			"auth", "not_found", "rate_limited",
		},

		LogLevel:  "info",
		LogFormat: "json",
	}
}

// LoadYAML overlays a YAML document onto c. Unknown fields are an error so
// typos in config files don't silently no-op.
func (c *Config) LoadYAML(r io.Reader) error {
	raw, err := io.ReadAll(r)
	if err != nil {
		return fmt.Errorf("read config YAML: %w", err)
	}

	var fields map[string]yaml.Node
	if err := yaml.Unmarshal(raw, &fields); err != nil {
		return err
	}

	dec := yaml.NewDecoder(bytes.NewReader(raw))
	dec.KnownFields(true)

	if err := dec.Decode(c); err != nil {
		return err
	}

	_, chairCountSet := fields["chair_count"]
	_, holderCountSet := fields["chair_holder_count"]

	if holderCountSet {
		if c.ChairHolderCount == nil {
			return errors.New("chair_holder_count: must be an integer")
		}

		if chairCountSet && c.ChairCount != *c.ChairHolderCount {
			return fmt.Errorf("chair_count and deprecated chair_holder_count conflict: %d != %d", c.ChairCount, *c.ChairHolderCount)
		}

		if !chairCountSet {
			c.ChairCount = *c.ChairHolderCount
		}
	}

	return nil
}

// LoadEnv overlays environment variables of the form GANTRY_<UPPER_SNAKE>.
// Returns a multi-error of any parse failures encountered.
//
// Only scalar fields are overlaid here; list fields (UpstreamRegistries,
// Libp2pListen, OriginFailureClassesTrustedClusterWide) are file-only by
// design - env vars are an awkward shape for them.
func (c *Config) LoadEnv(env func(string) string) error {
	var errs []error

	setStr := func(key string, dst *string) {
		if v, ok := lookup(env, key); ok {
			*dst = v
		}
	}
	setInt := func(key string, dst *int) {
		if v, ok := lookup(env, key); ok {
			n, err := strconv.Atoi(v)
			if err != nil {
				errs = append(errs, fmt.Errorf("env GANTRY_%s: %w", key, err))
				return
			}

			*dst = n
		}
	}
	parseInt := func(key string) (int, bool) {
		v, ok := lookup(env, key)
		if !ok {
			return 0, false
		}

		n, err := strconv.Atoi(v)
		if err != nil {
			errs = append(errs, fmt.Errorf("env GANTRY_%s: %w", key, err))

			return 0, false
		}

		return n, true
	}
	setFloat := func(key string, dst *float64) {
		if v, ok := lookup(env, key); ok {
			n, err := strconv.ParseFloat(v, 64)
			if err != nil {
				errs = append(errs, fmt.Errorf("env GANTRY_%s: %w", key, err))
				return
			}

			*dst = n
		}
	}
	setInt64 := func(key string, dst *int64) {
		if v, ok := lookup(env, key); ok {
			n, err := strconv.ParseInt(v, 10, 64)
			if err != nil {
				errs = append(errs, fmt.Errorf("env GANTRY_%s: %w", key, err))
				return
			}

			*dst = n
		}
	}
	setDur := func(key string, dst *time.Duration) {
		if v, ok := lookup(env, key); ok {
			d, err := time.ParseDuration(v)
			if err != nil {
				errs = append(errs, fmt.Errorf("env GANTRY_%s: %w", key, err))
				return
			}

			*dst = d
		}
	}
	setBool := func(key string, dst *bool) {
		if v, ok := lookup(env, key); ok {
			b, err := strconv.ParseBool(v)
			if err != nil {
				errs = append(errs, fmt.Errorf("env GANTRY_%s: %w", key, err))
				return
			}

			*dst = b
		}
	}

	setStr("RACER_CACHE", &c.RacerCache)
	setInt("RACER_MAX_CONNECTIONS", &c.RacerMaxConnections)
	setInt("RACER_ORIGIN_CONCURRENT_REQUESTS", &c.RacerOriginConcurrentRequests)
	setDur("RACER_RETRY_BUDGET", &c.RacerRetryBudget)
	setStr("MIRROR_LISTEN", &c.MirrorListen)
	setBool("MIRROR_BIND_ALLOW_NON_LOOPBACK", &c.MirrorBindAllowNonLoopback)
	setBool("ARTIFACT_STREAMING_ENABLED", &c.ArtifactStreamingEnabled)
	setStr("NODE_AUTH_PATH", &c.NodeAuthPath)
	setStr("NODE_AUTH_TOKEN_PATH", &c.NodeAuthTokenPath)
	setStr("TRANSFER_LISTEN", &c.TransferListen)
	setStr("METRICS_LISTEN", &c.MetricsListen)
	setStr("PPROF_LISTEN", &c.PprofListen)
	setStr("LIBP2P_IDENTITY_PATH", &c.Libp2pIdentityPath)
	setInt("LIBP2P_CONN_MANAGER_HIGH", &c.Libp2pConnManagerHigh)
	setInt("LIBP2P_CONN_MANAGER_LOW", &c.Libp2pConnManagerLow)
	setDur("LIBP2P_CONN_MANAGER_GRACE", &c.Libp2pConnManagerGrace)
	setDur("DHT_PROVIDER_VALIDITY", &c.DHTProviderValidity)
	setDur("DHT_REPROVIDE_INTERVAL", &c.DHTReprovideInterval)
	setDur("DHT_MAX_REPROVIDE_DELAY", &c.DHTMaxReprovideDelay)
	setStr("CHAIR_LISTEN", &c.ChairListen)

	setStr("NODE_NAME", &c.NodeName)
	setStr("POD_IP", &c.PodIP)
	setStr("MEMBERS_KUBECONFIG", &c.MembersKubeconfig)
	setStr("CHAIR_NAMESPACE", &c.ChairNamespace)
	setDur("CHAIR_LEASE_DURATION", &c.ChairLeaseDuration)
	setDur("CHAIR_RENEW_PERIOD", &c.ChairRenewPeriod)
	setDur("CHAIR_ROTATION_PERIOD", &c.ChairRotationPeriod)
	setDur("CHAIR_ROTATION_LEAD", &c.ChairRotationLead)
	setDur("CHAIR_STARTUP_JITTER", &c.ChairStartupJitter)
	setDur("CHAIR_CLAIM_ROUND_PERIOD", &c.ChairClaimRoundPeriod)
	setDur("CHAIR_CLAIM_JITTER", &c.ChairClaimJitter)
	setInt("CHAIR_CLAIM_INITIAL_DIVISOR", &c.ChairClaimInitialDivisor)
	setInt("CHAIR_CLUSTER_SIZE_ESTIMATE", &c.ChairClusterSizeEstimate)
	setStr("CHAIR_CAPACITY_DAEMONSET", &c.ChairCapacityDaemonSet)

	chairCount, chairCountSet := parseInt("CHAIR_COUNT")

	holderCount, holderCountSet := parseInt("CHAIR_HOLDER_COUNT")
	if chairCountSet && holderCountSet && chairCount != holderCount {
		errs = append(errs, fmt.Errorf("env GANTRY_CHAIR_COUNT and deprecated GANTRY_CHAIR_HOLDER_COUNT conflict: %d != %d", chairCount, holderCount))
	} else if chairCountSet {
		c.ChairCount = chairCount
		c.ChairHolderCount = nil
	} else if holderCountSet {
		c.ChairCount = holderCount
		c.ChairHolderCount = nil
	}

	setInt("CHAIR_SEED_COUNT", &c.ChairSeedCount)
	setInt("CHAIR_SEED_PERCENTAGE", &c.ChairSeedPercentage)
	setDur("CHAIR_API_TIMEOUT", &c.ChairAPITimeout)

	// Deprecated env vars (GANTRY_CACHE_DIR, GANTRY_CACHE_BUDGET_BYTES,
	// GANTRY_CACHE_FORCED_EVICTION_HEADROOM_PCT,
	// GANTRY_EVICTION_PROVIDER_COUNT_THRESHOLD, GANTRY_STORAGE_MODE)
	// are no longer read. The fields they used to write to are either
	// removed (cache_*) or no longer operator-tunable (storage_mode is
	// fixed to "containerd" - see Validate). Existing ConfigMaps that
	// still set them in YAML continue to parse via
	// LegacyDeprecatedConfig.

	setStr("CONTAINERD_SOCKET", &c.ContainerdSocket)
	setStr("CONTAINERD_NAMESPACE", &c.ContainerdNamespace)
	setDur("CONTAINERD_LEASE_TTL", &c.ContainerdLeaseTTL)
	setDur("CONTAINERD_LEASE_CLEANUP_INTERVAL", &c.ContainerdLeaseCleanupInterval)

	setInt("HRW_K", &c.HRWK)
	setInt("PREFETCH_PULLER_REPLICAS", &c.PrefetchPullerReplicas)
	setFloat("PREFETCH_PULLER_FRACTION", &c.PrefetchPullerFraction)
	setInt("PREFETCH_COORDINATOR_REPLICAS", &c.PrefetchCoordinatorReplicas)
	setInt("PREFETCH_MAX_CONCURRENT_GROUPS", &c.PrefetchMaxConcurrentGroups)
	setDur("PREFETCH_DISPATCH_JITTER", &c.PrefetchDispatchJitter)
	setStr("HRW_TOPOLOGY_SCOPE", &c.HRWTopologyScope)
	setStr("ZONE_LABEL_KEY", &c.ZoneLabelKey)
	setBool("COORD_PEER_AUTHZ_ENFORCE", &c.CoordPeerAuthzEnforce)
	setBool("COORD_REQUIRE_CHAIR_ASSIGNMENT", &c.CoordRequireChairAssignment)
	setInt("COORD_MAX_DIGESTS_PER_REQUEST", &c.CoordMaxDigestsPerRequest)
	setInt("COORD_MAX_CONCURRENT_PULLS", &c.CoordMaxConcurrentPulls)
	setDur("ORIGIN_PULL_PROGRESS_TIMEOUT", &c.OriginPullProgressTimeout)
	setDur("PEER_FETCH_TIMEOUT", &c.PeerFetchTimeout)
	setDur("PEER_REDISCOVER_BUDGET", &c.PeerRediscoverBudget)
	setDur("PEER_REDISCOVER_BACKOFF", &c.PeerRediscoverBackoff)
	setInt("TRANSFER_MAX_CONCURRENT_SERVES", &c.TransferMaxConcurrentServes)
	setInt("TRANSFER_MAX_CONCURRENT_RANGE_SERVES", &c.TransferMaxConcurrentRangeServes)
	setBool("LAYER_SEED_ORIGIN_FALLBACK", &c.LayerSeedOriginFallback)
	setStr("RANGE_CACHE_DIR", &c.RangeCacheDir)
	setInt64("RANGE_CACHE_MAX_BYTES", &c.RangeCacheMaxBytes)
	setInt64("MAX_CACHED_RANGE_BYTES", &c.MaxCachedRangeBytes)
	setInt64("INDEX_PREFETCH_HEAD_BYTES", &c.IndexPrefetchHeadBytes)
	setInt64("INDEX_PREFETCH_TAIL_BYTES", &c.IndexPrefetchTailBytes)
	setInt("INDEX_PREFETCH_CONCURRENCY", &c.IndexPrefetchConcurrency)
	setDur("INDEX_PREFETCH_JITTER", &c.IndexPrefetchJitter)
	setDur("ADVERTISE_RECONCILE_INTERVAL", &c.AdvertiseReconcileInterval)

	setDur("NF5_JITTER_BASE", &c.NF5JitterBase)
	setDur("NF5_JITTER_CAP", &c.NF5JitterCap)
	setInt("NF5_PER_NODE_RATE_LIMIT", &c.NF5PerNodeRateLimit)
	setDur("BOOTSTRAP_WINDOW", &c.BootstrapWindow)
	setInt("BOOTSTRAP_ROUTING_TABLE_PCT", &c.BootstrapRoutingTablePct)
	setInt("TOPK_EXPANSION_FACTOR_DEGRADED", &c.TopKExpansionFactorDegraded)

	setDur("ORIGIN_FAILURE_COOLDOWN_INITIAL", &c.OriginFailureCooldownInitial)
	setDur("ORIGIN_FAILURE_COOLDOWN_MAX", &c.OriginFailureCooldownMax)
	setInt("ORIGIN_FAILURE_COOLDOWN_MULTIPLIER", &c.OriginFailureCooldownMultiplier)
	setDur("ORIGIN_FAILURE_HONOR_WINDOW_CAP", &c.OriginFailureHonorWindowCap)

	setStr("LOG_LEVEL", &c.LogLevel)
	setStr("LOG_FORMAT", &c.LogFormat)

	return errors.Join(errs...)
}

// BindFlags registers command-line flags on fs that overlay c. Call after
// LoadYAML / LoadEnv but before fs.Parse so flags win.
func (c *Config) BindFlags(fs *flag.FlagSet) {
	fs.IntVar(&c.RacerMaxConnections, "racer-max-connections", c.RacerMaxConnections, "Racer bulk connection and live value limit (0 uses 64)")
	fs.IntVar(&c.RacerOriginConcurrentRequests, "racer-origin-concurrent-requests", c.RacerOriginConcurrentRequests, "Racer origin concurrent GET callback and body limit (0 uses 64)")
	fs.DurationVar(&c.RacerRetryBudget, "racer-retry-budget", c.RacerRetryBudget, "Total backoff per mirror request for retrying transient Racer failures (0 disables retries)")
	fs.StringVar(&c.MirrorListen, "mirror-listen", c.MirrorListen, "address for the containerd-facing mirror endpoint (loopback)")
	fs.BoolVar(&c.MirrorBindAllowNonLoopback, "mirror-bind-allow-non-loopback", c.MirrorBindAllowNonLoopback, "opt in to a non-loopback mirror bind (e.g. when using hostPort + hostIP=127.0.0.1 in Kubernetes)")
	fs.BoolVar(&c.ArtifactStreamingEnabled, "artifact-streaming-enabled", c.ArtifactStreamingEnabled, "enable the node-local OverlayBD /blobs/ range endpoint")
	fs.StringVar(&c.NodeAuthPath, "node-auth-path", c.NodeAuthPath, "optional path to managed ACR node-auth.yaml for canonical streaming origin fallback")
	fs.StringVar(&c.NodeAuthTokenPath, "node-auth-token-path", c.NodeAuthTokenPath, "optional path to projected ServiceAccount token for managed ACR streaming origin fallback")
	fs.StringVar(&c.TransferListen, "transfer-listen", c.TransferListen, "address for the peer-facing transfer endpoint")
	fs.StringVar(&c.MetricsListen, "metrics-listen", c.MetricsListen, "address for the Prometheus metrics endpoint")
	fs.StringVar(&c.PprofListen, "pprof-listen", c.PprofListen, "optional loopback address for Go runtime profiles (empty disables pprof)")
	fs.StringVar(&c.Libp2pIdentityPath, "libp2p-identity-path", c.Libp2pIdentityPath, "path to the persisted libp2p identity key")
	fs.IntVar(&c.Libp2pConnManagerHigh, "libp2p-conn-manager-high", c.Libp2pConnManagerHigh, "libp2p connection count above which idle connections are trimmed")
	fs.IntVar(&c.Libp2pConnManagerLow, "libp2p-conn-manager-low", c.Libp2pConnManagerLow, "libp2p connection count that trimming settles at")
	fs.DurationVar(&c.Libp2pConnManagerGrace, "libp2p-conn-manager-grace", c.Libp2pConnManagerGrace, "minimum connection age before it becomes a trim candidate")
	fs.DurationVar(&c.DHTProviderValidity, "dht-provider-validity", c.DHTProviderValidity, "time a DHT peer serves a provider record after its last publication")
	fs.DurationVar(&c.DHTReprovideInterval, "dht-reprovide-interval", c.DHTReprovideInterval, "interval over which the sweeping provider refreshes all local content")
	fs.DurationVar(&c.DHTMaxReprovideDelay, "dht-max-reprovide-delay", c.DHTMaxReprovideDelay, "maximum delay beyond the scheduled reprovide interval")
	fs.StringVar(&c.ChairListen, "chair-listen", c.ChairListen, "address for the HTTPS cold-start please_pull endpoint")

	fs.StringVar(&c.NodeName, "node-name", c.NodeName, "legacy no-op Kubernetes node name")
	fs.StringVar(&c.PodIP, "pod-ip", c.PodIP, "Kubernetes pod IP of this agent (Downward API status.podIP); used to rewrite 0.0.0.0 listeners into dialable advertised addresses")
	fs.StringVar(&c.MembersKubeconfig, "members-kubeconfig", c.MembersKubeconfig, "optional kubeconfig for chair Lease access (empty = in-cluster)")
	fs.StringVar(&c.ChairNamespace, "chair-namespace", c.ChairNamespace, "namespace containing the Gantry chair Leases")
	fs.DurationVar(&c.ChairLeaseDuration, "chair-lease-duration", c.ChairLeaseDuration, "heartbeat expiry for a chair holder")
	fs.DurationVar(&c.ChairRenewPeriod, "chair-renew-period", c.ChairRenewPeriod, "chair heartbeat renewal period")
	fs.DurationVar(&c.ChairRotationPeriod, "chair-rotation-period", c.ChairRotationPeriod, "wall-clock assignment epoch duration")
	fs.DurationVar(&c.ChairRotationLead, "chair-rotation-lead", c.ChairRotationLead, "time before an epoch boundary to reserve a successor")
	fs.DurationVar(&c.ChairStartupJitter, "chair-startup-jitter", c.ChairStartupJitter, "maximum deterministic delay before the startup chair snapshot")
	fs.DurationVar(&c.ChairClaimRoundPeriod, "chair-claim-round-period", c.ChairClaimRoundPeriod, "interval between widening empty-chair claim rounds")
	fs.DurationVar(&c.ChairClaimJitter, "chair-claim-jitter", c.ChairClaimJitter, "maximum deterministic delay before a chair claim")
	fs.IntVar(&c.ChairClaimInitialDivisor, "chair-claim-initial-divisor", c.ChairClaimInitialDivisor, "initial hash-lottery divisor, halved each claim round")
	fs.IntVar(&c.ChairClusterSizeEstimate, "chair-cluster-size-estimate", c.ChairClusterSizeEstimate, "cluster size used to size chair observation and direct-origin fallback without pod watches")
	fs.StringVar(&c.ChairCapacityDaemonSet, "chair-capacity-daemonset", c.ChairCapacityDaemonSet, "DaemonSet whose desired scheduled count bounds the holder pool")

	var chairCountFlagName string

	setChairCountFlag := func(name string) func(string) error {
		return func(raw string) error {
			value, err := strconv.Atoi(raw)
			if err != nil {
				return err
			}

			if chairCountFlagName != "" && chairCountFlagName != name && c.ChairCount != value {
				return fmt.Errorf("--%s conflicts with --%s: %d != %d", name, chairCountFlagName, value, c.ChairCount)
			}

			c.ChairCount = value
			c.ChairHolderCount = nil
			chairCountFlagName = name

			return nil
		}
	}
	fs.Func("chair-count", "number of agents holding fixed chair Leases", setChairCountFlag("chair-count"))
	fs.Func("chair-holder-count", "deprecated alias for --chair-count", setChairCountFlag("chair-holder-count"))
	fs.IntVar(&c.ChairSeedCount, "chair-seed-count", c.ChairSeedCount, "per-digest seed replicas at a full holder pool")
	fs.IntVar(&c.ChairSeedPercentage, "chair-seed-percentage", c.ChairSeedPercentage, "deprecated and ignored")
	fs.DurationVar(&c.ChairAPITimeout, "chair-api-timeout", c.ChairAPITimeout, "timeout for one Kubernetes chair Lease API operation")

	// Deprecated cache flags (--cache-dir, --cache-budget-bytes,
	// --cache-forced-eviction-headroom-pct,
	// --eviction-provider-count-threshold) and --storage-mode were
	// removed in plan . The cache fields are no-ops under
	// containerd-only storage; storage_mode itself is no longer an
	// operator knob because "containerd" is the only accepted value
	// (Validate enforces it). YAML-only back-compat for these names
	// lives in Config.StorageMode and Config.LegacyDeprecated.

	fs.StringVar(&c.ContainerdSocket, "containerd-socket", c.ContainerdSocket, "containerd gRPC socket path (REQUIRED; storage_mode=containerd is the only supported mode and Validate() rejects an empty value)")
	fs.StringVar(&c.ContainerdNamespace, "containerd-namespace", c.ContainerdNamespace, "containerd namespace cdsub watches (default k8s.io)")
	fs.DurationVar(&c.ContainerdLeaseTTL, "containerd-lease-ttl", c.ContainerdLeaseTTL, "TTL for containerd content leases attached by Gantry on ingest (storage_mode=containerd only)")
	fs.DurationVar(&c.ContainerdLeaseCleanupInterval, "containerd-lease-cleanup-interval", c.ContainerdLeaseCleanupInterval, "period of the expired-lease sweep loop (storage_mode=containerd only)")

	fs.IntVar(&c.HRWK, "hrw-k", c.HRWK, "legacy no-op membership HRW size")
	fs.IntVar(&c.PrefetchPullerReplicas, "prefetch-puller-replicas", c.PrefetchPullerReplicas, "legacy no-op prefetch replica count")
	fs.Float64Var(&c.PrefetchPullerFraction, "prefetch-puller-fraction", c.PrefetchPullerFraction, "legacy no-op prefetch fraction")
	fs.IntVar(&c.PrefetchCoordinatorReplicas, "prefetch-coordinator-replicas", c.PrefetchCoordinatorReplicas, "number of deterministic chair holders allowed to dispatch manifest prefetch")
	fs.IntVar(&c.PrefetchMaxConcurrentGroups, "prefetch-max-concurrent-groups", c.PrefetchMaxConcurrentGroups, "maximum simultaneous outbound manifest prefetch groups")
	fs.DurationVar(&c.PrefetchDispatchJitter, "prefetch-dispatch-jitter", c.PrefetchDispatchJitter, "maximum deterministic delay before manifest prefetch dispatch")
	fs.StringVar(&c.HRWTopologyScope, "hrw-topology-scope", c.HRWTopologyScope, "legacy no-op membership HRW scope")
	fs.StringVar(&c.ZoneLabelKey, "zone-label-key", c.ZoneLabelKey, "legacy no-op zone label key")
	fs.BoolVar(&c.CoordPeerAuthzEnforce, "coord-peer-authz-enforce", c.CoordPeerAuthzEnforce, "unsupported in Lease-chair mode; validation requires false")
	fs.BoolVar(&c.CoordRequireChairAssignment, "coord-require-chair-assignment", c.CoordRequireChairAssignment, "reject legacy please_pull requests without Lease-chair metadata after rollout")
	fs.IntVar(&c.CoordMaxDigestsPerRequest, "coord-max-digests-per-request", c.CoordMaxDigestsPerRequest, "maximum digests accepted in one please_pull batch")
	fs.IntVar(&c.CoordMaxConcurrentPulls, "coord-max-concurrent-pulls", c.CoordMaxConcurrentPulls, "maximum background origin pulls started by inbound please_pull")
	fs.DurationVar(&c.OriginPullProgressTimeout, "origin-pull-progress-timeout", c.OriginPullProgressTimeout, "maximum time a detached origin response body may make no progress (0 disables)")
	fs.DurationVar(&c.PeerFetchTimeout, "peer-fetch-timeout", c.PeerFetchTimeout, "maximum time for a complete peer fetch, including body transfer and commit")
	fs.DurationVar(&c.PeerRediscoverBudget, "peer-rediscover-budget", c.PeerRediscoverBudget, "total wall-clock budget for the peer re-discovery loop (0 disables re-discovery, restoring the single-shot provider attempt)")
	fs.DurationVar(&c.PeerRediscoverBackoff, "peer-rediscover-backoff", c.PeerRediscoverBackoff, "pause between peer re-discovery rounds (0 uses the built-in 1s default when re-discovery is enabled)")
	fs.IntVar(&c.TransferMaxConcurrentServes, "transfer-max-concurrent-serves", c.TransferMaxConcurrentServes, "cap on concurrent peer blob-body serves (over the cap returns 429; 0 = unlimited)")
	fs.IntVar(&c.TransferMaxConcurrentRangeServes, "transfer-max-concurrent-range-serves", c.TransferMaxConcurrentRangeServes, "cap on concurrent small bounded-range serves, admitted separately from blob streams (0 = use the blob cap)")
	fs.BoolVar(&c.LayerSeedOriginFallback, "layer-seed-origin-fallback", c.LayerSeedOriginFallback, "allow layer seeding to pull from origin when no peer has the layer (unsafe at fleet scale)")
	fs.DurationVar(&c.AdvertiseReconcileInterval, "advertise-reconcile-interval", c.AdvertiseReconcileInterval, "cadence of the background DHT advertiser inventory reconcile (backstop; eager advertise handles the fast path)")

	fs.DurationVar(&c.NF5JitterBase, "nf5-jitter-base", c.NF5JitterBase, "base delay for the NF5 jitter window")
	fs.DurationVar(&c.NF5JitterCap, "nf5-jitter-cap", c.NF5JitterCap, "hard ceiling on the NF5 jitter window (0 = no cap)")
	fs.IntVar(&c.NF5PerNodeRateLimit, "nf5-per-node-rate-limit", c.NF5PerNodeRateLimit, "per-node direct-origin fallback rate (per minute)")
	fs.DurationVar(&c.BootstrapWindow, "bootstrap-window", c.BootstrapWindow, "time after startup during which DHT-empty is not trusted as cold-start")
	fs.IntVar(&c.BootstrapRoutingTablePct, "bootstrap-routing-table-pct", c.BootstrapRoutingTablePct, "routing-table-size percent that ends the bootstrap window")
	fs.IntVar(&c.TopKExpansionFactorDegraded, "topk-expansion-factor-degraded", c.TopKExpansionFactorDegraded, "multiplier applied to HRW K when expanding under Degraded health")

	fs.DurationVar(&c.OriginFailureCooldownInitial, "origin-failure-cooldown-initial", c.OriginFailureCooldownInitial, "initial cooldown for the origin-failure circuit breaker")
	fs.DurationVar(&c.OriginFailureCooldownMax, "origin-failure-cooldown-max", c.OriginFailureCooldownMax, "max cooldown for the origin-failure circuit breaker")
	fs.IntVar(&c.OriginFailureCooldownMultiplier, "origin-failure-cooldown-multiplier", c.OriginFailureCooldownMultiplier, "exponential multiplier between successive cooldowns")
	fs.DurationVar(&c.OriginFailureHonorWindowCap, "origin-failure-honor-window-cap", c.OriginFailureHonorWindowCap, "requester-side honor window cap for transient cooldowns")

	fs.StringVar(&c.LogLevel, "log-level", c.LogLevel, "log level (debug/info/warn/error)")
	fs.StringVar(&c.LogFormat, "log-format", c.LogFormat, "log format (json/text)")
}

// Load is the convenience composition of NewDefault -> LoadYAML(file) ->
// LoadEnv -> BindFlags -> fs.Parse(args). It returns the fully-merged Config
// and the FlagSet for callers that want to print -help text. Validate is
// the caller's responsibility - Load does not call it so callers can
// inspect partial configs (e.g., for `gantry version`).
func Load(args []string, env func(string) string, configPath string) (*Config, *flag.FlagSet, error) {
	c := NewDefault()

	if configPath != "" {
		f, err := os.Open(configPath) //#nosec G304 -- operator-supplied path
		if err != nil {
			return nil, nil, fmt.Errorf("config: open %s: %w", configPath, err)
		}

		defer func() { _ = f.Close() }() //nolint:errcheck // best-effort close

		if err := c.LoadYAML(f); err != nil {
			return nil, nil, fmt.Errorf("config: parse %s: %w", configPath, err)
		}
	}

	if err := c.LoadEnv(env); err != nil {
		return nil, nil, err
	}

	fs := flag.NewFlagSet("gantry", flag.ContinueOnError)
	c.BindFlags(fs)
	// --config is parsed by the caller (chicken-and-egg with the file load)
	// but we still register it so -help lists it.
	_ = fs.String("config", configPath, "path to YAML config file") //nolint:errcheck // best-effort
	if err := fs.Parse(args); err != nil {
		return nil, fs, err
	}

	return c, fs, nil
}

// RacerEnabled reports whether Gantry serves a Racer cache instead of the
// default backend.
func (c *Config) RacerEnabled() bool {
	return c.RacerCache != ""
}

// Validate runs hard-correctness checks on c. Returns nil if c is usable;
// otherwise returns a joined error listing every problem found.
func (c *Config) Validate() error {
	var errs []error

	for _, raw := range c.LayerHandoffDigests {
		if _, err := digest.Parse(raw); err != nil {
			errs = append(errs, fmt.Errorf("layer_handoff_digests: %w", err))
		}
	}

	if c.RacerEnabled() && len(c.LayerHandoffDigests) != 0 {
		errs = append(errs, errors.New("layer_handoff_digests requires the containerd peer transfer backend"))
	}

	if c.RacerEnabled() {
		// The cache names a ClusterCache, so it follows Kubernetes object
		// naming. Checking it here keeps an invalid name from reaching the
		// socket paths built from it.
		for _, msg := range validation.IsDNS1123Subdomain(c.RacerCache) {
			errs = append(errs, fmt.Errorf("GANTRY_RACER_CACHE %q: %s", c.RacerCache, msg))
		}
	}

	if c.RacerEnabled() && c.ArtifactStreamingEnabled {
		errs = append(errs, errors.New("artifact_streaming_enabled cannot be combined with GANTRY_RACER_CACHE; Artifact Streaming requires the containerd backend"))
	}

	mustAddr := func(field, val string) {
		if val == "" {
			errs = append(errs, fmt.Errorf("%s: required", field))
			return
		}

		if _, _, err := net.SplitHostPort(val); err != nil {
			errs = append(errs, fmt.Errorf("%s: %w", field, err))
		}
	}
	mustAddr("mirror_listen", c.MirrorListen)

	if !c.RacerEnabled() {
		mustAddr("transfer_listen", c.TransferListen)
	}

	mustAddr("metrics_listen", c.MetricsListen)

	if !c.RacerEnabled() {
		if c.ArtifactStreamingEnabled && len(c.ArtifactStreamingAllowedHostSuffixes) == 0 {
			errs = append(errs, errors.New("artifact_streaming_enabled requires artifact_streaming_allowed_host_suffixes"))
		}

		for _, allowed := range c.ArtifactStreamingAllowedHostSuffixes {
			value := strings.TrimSpace(strings.TrimSuffix(allowed, "."))

			base := strings.TrimPrefix(value, ".")
			if !validArtifactStreamingHostRule(value, base) {
				errs = append(errs, fmt.Errorf("artifact_streaming_allowed_host_suffixes contains invalid host %q", allowed))
			}
		}
	}

	if strings.TrimSpace(c.NodeAuthTokenPath) != "" && strings.TrimSpace(c.NodeAuthPath) == "" {
		errs = append(errs, errors.New("node_auth_token_path requires node_auth_path"))
	}

	if c.PprofListen != "" {
		mustAddr("pprof_listen", c.PprofListen)

		if host, portText, err := net.SplitHostPort(c.PprofListen); err == nil {
			ip := net.ParseIP(host)
			if host == "" || (ip != nil && !ip.IsLoopback()) || (ip == nil && host != "localhost") {
				errs = append(errs, fmt.Errorf("pprof_listen %q must bind loopback (127.0.0.1, ::1, or localhost)", c.PprofListen))
			}

			port, portErr := strconv.Atoi(portText)
			if portErr != nil || port < 1 || port > 65535 {
				errs = append(errs, fmt.Errorf("pprof_listen %q must use a numeric port between 1 and 65535", c.PprofListen))
			}
		}
	}

	// MirrorListen MUST be loopback (the design doc, the design doc) unless the operator has
	// explicitly opted in to a non-loopback bind. See the field comment on
	// Config.MirrorBindAllowNonLoopback for when that's safe.
	if !c.MirrorBindAllowNonLoopback {
		if host, _, err := net.SplitHostPort(c.MirrorListen); err == nil {
			ip := net.ParseIP(host)
			if ip != nil && !ip.IsLoopback() {
				errs = append(errs, fmt.Errorf("mirror_listen %q is not loopback; only 127.0.0.1 / ::1 are safe - set mirror_bind_allow_non_loopback: true to override (operator opt-in)", c.MirrorListen))
			}

			// Empty host (e.g. ":5000") binds all interfaces, which is
			// equivalent to 0.0.0.0 and must also require the opt-in.
			if host == "" {
				errs = append(errs, fmt.Errorf("mirror_listen %q binds all interfaces; only loopback is safe - set mirror_bind_allow_non_loopback: true to override", c.MirrorListen))
			}

			if ip == nil && host != "localhost" && host != "" {
				errs = append(errs, fmt.Errorf("mirror_listen host %q: must be loopback (or set mirror_bind_allow_non_loopback: true)", host))
			}
		}
	}

	// Deprecated cache fields (CacheDir, CacheBudgetBytes,
	// CacheForcedEvictionHeadroomPct, EvictionProviderCountThreshold)
	// are no longer validated - they are silently ignored under
	// storage_mode=containerd. Validation here would force operators
	// to either keep sensible-looking values (defeating the
	// "deprecated" signal) or remove them from their ConfigMap (a
	// breaking change). We do neither; the fields exist as no-ops
	// until a future major version removes them.

	if !c.RacerEnabled() {
		switch c.StorageMode {
		case StorageModeContainerd:
			// valid
		case storageModeGantryCache:
			errs = append(errs, errors.New("storage_mode \"gantry-cache\" was removed in ; set storage_mode: containerd and remove the cache_dir/cache_budget_bytes hostPath volume from your DaemonSet"))
		case "":
			errs = append(errs, errors.New("storage_mode: required (must be \"containerd\")"))
		default:
			errs = append(errs, fmt.Errorf("storage_mode %q: must be \"containerd\"", c.StorageMode))
		}

		if c.StorageMode == StorageModeContainerd && c.ContainerdSocket == "" {
			errs = append(errs, errors.New("storage_mode=containerd requires containerd_socket to be set"))
		}

		if c.StorageMode == StorageModeContainerd {
			// mandates a 30m–120m TTL. We accept a wider
			// range with warnings deferred to log; pure validation just
			// requires positive values so the cleanup interval cannot
			// degenerate into a tight loop.
			if c.ContainerdLeaseTTL <= 0 {
				errs = append(errs, fmt.Errorf("containerd_lease_ttl: must be > 0 in storage_mode=containerd, got %s", c.ContainerdLeaseTTL))
			}

			if c.ContainerdLeaseCleanupInterval <= 0 {
				errs = append(errs, fmt.Errorf("containerd_lease_cleanup_interval: must be > 0 in storage_mode=containerd, got %s", c.ContainerdLeaseCleanupInterval))
			}
		}
	}

	if len(c.UpstreamRegistries) == 0 {
		errs = append(errs, errors.New("upstream_registries: at least one entry required"))
	}

	seen := map[string]int{}
	for i, ur := range c.UpstreamRegistries {
		if ur.Name == "" {
			errs = append(errs, fmt.Errorf("upstream_registries[%d].name: required", i))
		} else if prev, ok := seen[ur.Name]; ok {
			errs = append(errs, fmt.Errorf("upstream_registries[%d].name: duplicates upstream_registries[%d]", i, prev))
		} else {
			seen[ur.Name] = i
		}

		// Check NSAlias duplicates and alias-vs-name collisions.
		if ur.NSAlias != "" {
			if prev, ok := seen[ur.NSAlias]; ok {
				errs = append(errs, fmt.Errorf("upstream_registries[%d].ns_alias %q: collides with upstream_registries[%d]", i, ur.NSAlias, prev))
			} else {
				seen[ur.NSAlias] = i
			}
		}

		if ur.Endpoint == "" {
			errs = append(errs, fmt.Errorf("upstream_registries[%d].endpoint: required", i))
		} else if !strings.HasPrefix(ur.Endpoint, "http://") && !strings.HasPrefix(ur.Endpoint, "https://") {
			errs = append(errs, fmt.Errorf("upstream_registries[%d].endpoint: must start with http:// or https://", i))
		} else if u, err := url.Parse(ur.Endpoint); err != nil {
			errs = append(errs, fmt.Errorf("upstream_registries[%d].endpoint: invalid URL", i))
		} else if u.Hostname() == "" {
			errs = append(errs, fmt.Errorf("upstream_registries[%d].endpoint: hostname is required", i))
		}

		if ur.AzureWorkloadIdentity {
			if !registryauth.IsACR(ur.Name) {
				errs = append(errs, fmt.Errorf("upstream_registries[%d].azure_workload_identity: name must be an ACR login server", i))
			}

			// The token goes wherever the endpoint points, so it must be the registry itself.
			if strings.TrimSuffix(ur.Endpoint, "/") != "https://"+ur.Name {
				errs = append(errs, fmt.Errorf("upstream_registries[%d].azure_workload_identity: endpoint must be https://<name>", i))
			}

			if ur.CredentialsPath != "" {
				errs = append(errs, fmt.Errorf("upstream_registries[%d].azure_workload_identity: cannot be combined with credentials_path", i))
			}
		}
	}

	switch c.LogLevel {
	case "debug", "info", "warn", "error":
	default:
		errs = append(errs, fmt.Errorf("log_level %q: must be debug|info|warn|error", c.LogLevel))
	}

	switch c.LogFormat {
	case "json", "text":
	default:
		errs = append(errs, fmt.Errorf("log_format %q: must be json|text", c.LogFormat))
	}

	if c.RacerEnabled() {
		for i, ur := range c.UpstreamRegistries {
			if ur.Name == "" {
				continue
			}

			// Match racer.validRegistry without importing the Racer adapter.
			u, err := url.Parse("//" + ur.Name)
			if err != nil || u.Host != ur.Name || u.Hostname() == "" || u.User != nil ||
				u.Path != "" || u.RawQuery != "" || u.Fragment != "" || u.ForceQuery {
				errs = append(errs, fmt.Errorf("upstream_registries[%d].name: must be a host without a scheme, userinfo, path, query, or fragment in Racer mode", i))
			}
		}

		for field, value := range map[string]int{
			"racer_max_connections":            c.RacerMaxConnections,
			"racer_origin_concurrent_requests": c.RacerOriginConcurrentRequests,
		} {
			if value < 0 {
				errs = append(errs, fmt.Errorf("%s: must be >= 0 (zero selects the default)", field))
			}
		}

		if c.RacerRetryBudget < 0 {
			errs = append(errs, fmt.Errorf("racer_retry_budget: must be >= 0 (zero disables retries), got %v", c.RacerRetryBudget))
		}

		return errors.Join(errs...)
	}

	if c.HRWK < 1 {
		errs = append(errs, fmt.Errorf("hrw_k: must be >= 1, got %d", c.HRWK))
	}

	if c.ChairLeaseDuration <= 0 {
		errs = append(errs, fmt.Errorf("chair_lease_duration: must be > 0, got %v", c.ChairLeaseDuration))
	}

	if c.ChairRenewPeriod <= 0 || c.ChairRenewPeriod >= c.ChairLeaseDuration {
		errs = append(errs, fmt.Errorf("chair_renew_period: must be > 0 and less than chair_lease_duration, got %v", c.ChairRenewPeriod))
	}

	if c.ChairRotationPeriod <= 0 {
		errs = append(errs, fmt.Errorf("chair_rotation_period: must be > 0, got %v", c.ChairRotationPeriod))
	}

	if c.ChairRotationLead <= 0 || c.ChairRotationLead >= c.ChairRotationPeriod {
		errs = append(errs, fmt.Errorf("chair_rotation_lead: must be > 0 and less than chair_rotation_period, got %v", c.ChairRotationLead))
	}

	if c.ChairStartupJitter < 0 || c.ChairClaimJitter < 0 {
		errs = append(errs, errors.New("chair_startup_jitter and chair_claim_jitter must be >= 0"))
	}

	if c.ChairClaimRoundPeriod <= 0 {
		errs = append(errs, fmt.Errorf("chair_claim_round_period: must be > 0, got %v", c.ChairClaimRoundPeriod))
	}

	if c.ChairClaimInitialDivisor < 1 {
		errs = append(errs, fmt.Errorf("chair_claim_initial_divisor: must be >= 1, got %d", c.ChairClaimInitialDivisor))
	}

	if c.ChairClusterSizeEstimate < 8 {
		errs = append(errs, fmt.Errorf("chair_cluster_size_estimate: must be >= 8, got %d", c.ChairClusterSizeEstimate))
	}

	if c.ChairCapacityDaemonSet == "" {
		errs = append(errs, errors.New("chair_capacity_daemonset: must not be empty"))
	}

	if c.ChairCount < 1 {
		errs = append(errs, fmt.Errorf("chair_count: must be >= 1, got %d", c.ChairCount))
	}

	if c.ChairSeedCount < 1 || c.ChairSeedCount > c.ChairCount {
		errs = append(errs, fmt.Errorf("chair_seed_count: must be between 1 and chair_count (%d), got %d", c.ChairCount, c.ChairSeedCount))
	}

	if c.Libp2pConnManagerHigh <= 0 {
		errs = append(errs, fmt.Errorf("libp2p_conn_manager_high: must be > 0, got %d", c.Libp2pConnManagerHigh))
	}

	if c.Libp2pConnManagerLow <= 0 {
		errs = append(errs, fmt.Errorf("libp2p_conn_manager_low: must be > 0, got %d", c.Libp2pConnManagerLow))
	}

	if c.Libp2pConnManagerLow >= c.Libp2pConnManagerHigh {
		errs = append(errs, fmt.Errorf("libp2p_conn_manager_low: must be < libp2p_conn_manager_high, got %d >= %d", c.Libp2pConnManagerLow, c.Libp2pConnManagerHigh))
	}

	if c.Libp2pConnManagerGrace < 0 {
		errs = append(errs, fmt.Errorf("libp2p_conn_manager_grace: must be >= 0, got %v", c.Libp2pConnManagerGrace))
	}

	if c.DHTProviderValidity <= 0 {
		errs = append(errs, fmt.Errorf("dht_provider_validity: must be > 0, got %v", c.DHTProviderValidity))
	}

	if c.DHTReprovideInterval <= 0 {
		errs = append(errs, fmt.Errorf("dht_reprovide_interval: must be > 0, got %v", c.DHTReprovideInterval))
	}

	if c.DHTMaxReprovideDelay <= 0 {
		errs = append(errs, fmt.Errorf("dht_max_reprovide_delay: must be > 0, got %v", c.DHTMaxReprovideDelay))
	}

	if c.DHTReprovideInterval+c.DHTMaxReprovideDelay >= c.DHTProviderValidity {
		errs = append(errs, fmt.Errorf("dht reprovide interval plus maximum delay must be less than provider validity: %v + %v >= %v", c.DHTReprovideInterval, c.DHTMaxReprovideDelay, c.DHTProviderValidity))
	}

	if c.ChairListen == "" {
		errs = append(errs, errors.New("chair_listen: must be set"))
	} else if _, _, err := net.SplitHostPort(c.ChairListen); err != nil {
		errs = append(errs, fmt.Errorf("chair_listen: %w", err))
	}

	if c.ChairAPITimeout <= 0 {
		errs = append(errs, fmt.Errorf("chair_api_timeout: must be > 0, got %v", c.ChairAPITimeout))
	}

	if c.CoordPeerAuthzEnforce {
		errs = append(errs, errors.New("coord_peer_authz_enforce cannot be enabled with Lease-chair discovery: the design has no pod-membership identity oracle"))
	}

	if c.PrefetchPullerReplicas < 1 {
		errs = append(errs, fmt.Errorf("prefetch_puller_replicas: must be >= 1, got %d", c.PrefetchPullerReplicas))
	}

	if c.PrefetchPullerFraction != c.PrefetchPullerFraction || c.PrefetchPullerFraction < 0 || c.PrefetchPullerFraction > 1 {
		errs = append(errs, fmt.Errorf("prefetch_puller_fraction: must be between 0 and 1, got %g", c.PrefetchPullerFraction))
	}

	if c.PrefetchCoordinatorReplicas < 1 {
		errs = append(errs, fmt.Errorf("prefetch_coordinator_replicas: must be >= 1, got %d", c.PrefetchCoordinatorReplicas))
	}

	switch c.HRWTopologyScope {
	case "cluster", "zone":
	default:
		errs = append(errs, fmt.Errorf("hrw_topology_scope %q: must be \"cluster\" or \"zone\"", c.HRWTopologyScope))
	}

	if c.CoordMaxDigestsPerRequest < 1 {
		errs = append(errs, fmt.Errorf("coord_max_digests_per_request: must be >= 1, got %d", c.CoordMaxDigestsPerRequest))
	}

	if c.PrefetchMaxConcurrentGroups < 1 {
		errs = append(errs, fmt.Errorf("prefetch_max_concurrent_groups: must be >= 1, got %d", c.PrefetchMaxConcurrentGroups))
	}

	if c.PrefetchDispatchJitter < 0 {
		errs = append(errs, fmt.Errorf("prefetch_dispatch_jitter: must be >= 0, got %v", c.PrefetchDispatchJitter))
	}

	if c.CoordMaxConcurrentPulls < 1 {
		errs = append(errs, fmt.Errorf("coord_max_concurrent_pulls: must be >= 1, got %d", c.CoordMaxConcurrentPulls))
	}

	if c.OriginPullProgressTimeout < 0 {
		errs = append(errs, fmt.Errorf("origin_pull_progress_timeout: must be >= 0, got %v", c.OriginPullProgressTimeout))
	}

	if c.PeerFetchTimeout <= 0 {
		errs = append(errs, fmt.Errorf("peer_fetch_timeout: must be > 0, got %v", c.PeerFetchTimeout))
	}

	if c.PeerRediscoverBudget < 0 {
		errs = append(errs, fmt.Errorf("peer_rediscover_budget: must be >= 0, got %v", c.PeerRediscoverBudget))
	}

	if c.PeerRediscoverBackoff < 0 {
		errs = append(errs, fmt.Errorf("peer_rediscover_backoff: must be >= 0, got %v", c.PeerRediscoverBackoff))
	}

	if c.TransferMaxConcurrentServes < 0 {
		errs = append(errs, fmt.Errorf("transfer_max_concurrent_serves: must be >= 0, got %d", c.TransferMaxConcurrentServes))
	}

	if c.TransferMaxConcurrentRangeServes < 0 {
		errs = append(errs, fmt.Errorf("transfer_max_concurrent_range_serves: must be >= 0, got %d", c.TransferMaxConcurrentRangeServes))
	}

	if c.AdvertiseReconcileInterval <= 0 {
		errs = append(errs, fmt.Errorf("advertise_reconcile_interval: must be > 0, got %v", c.AdvertiseReconcileInterval))
	}

	if c.NF5JitterBase <= 0 {
		errs = append(errs, fmt.Errorf("nf5_jitter_base: must be > 0, got %v", c.NF5JitterBase))
	}

	if c.NF5JitterCap < 0 {
		errs = append(errs, fmt.Errorf("nf5_jitter_cap: must be >= 0, got %v", c.NF5JitterCap))
	}

	if c.NF5JitterCap > 0 && c.NF5JitterBase > 0 && c.NF5JitterCap < c.NF5JitterBase {
		errs = append(errs, fmt.Errorf("nf5_jitter_cap (%v) must be >= nf5_jitter_base (%v) when set", c.NF5JitterCap, c.NF5JitterBase))
	}

	if c.NF5PerNodeRateLimit < 1 {
		errs = append(errs, fmt.Errorf("nf5_per_node_rate_limit: must be >= 1, got %d", c.NF5PerNodeRateLimit))
	}

	if c.BootstrapWindow <= 0 {
		errs = append(errs, fmt.Errorf("bootstrap_window: must be > 0, got %v", c.BootstrapWindow))
	}

	if c.BootstrapRoutingTablePct < 1 || c.BootstrapRoutingTablePct > 100 {
		errs = append(errs, fmt.Errorf("bootstrap_routing_table_pct: must be in [1,100], got %d", c.BootstrapRoutingTablePct))
	}

	if c.TopKExpansionFactorDegraded < 1 {
		errs = append(errs, fmt.Errorf("topk_expansion_factor_degraded: must be >= 1, got %d", c.TopKExpansionFactorDegraded))
	}

	if c.OriginFailureCooldownInitial <= 0 {
		errs = append(errs, fmt.Errorf("origin_failure_cooldown_initial: must be > 0, got %v", c.OriginFailureCooldownInitial))
	}

	if c.OriginFailureCooldownMax < c.OriginFailureCooldownInitial {
		errs = append(errs, fmt.Errorf("origin_failure_cooldown_max %v: must be >= origin_failure_cooldown_initial %v", c.OriginFailureCooldownMax, c.OriginFailureCooldownInitial))
	}

	if c.OriginFailureCooldownMultiplier < 2 {
		errs = append(errs, fmt.Errorf("origin_failure_cooldown_multiplier: must be >= 2, got %d", c.OriginFailureCooldownMultiplier))
	}

	// Validate failure classes if explicitly set.
	validClasses := map[string]bool{"auth": true, "not_found": true, "rate_limited": true, "transient": true}
	for _, cls := range c.OriginFailureClassesTrustedClusterWide {
		if !validClasses[cls] {
			errs = append(errs, fmt.Errorf("origin_failure_classes_trusted_cluster_wide: unknown class %q (valid: auth, not_found, rate_limited, transient)", cls))
		}
	}

	// A chair publishes its dialable addresses on its Lease, and those are
	// built by rewriting wildcard listeners with pod_ip. Without pod_ip a
	// chair advertises 0.0.0.0 and no peer can reach it, which surfaces as
	// silent cold-start failure rather than a startup error.
	if c.ChairNamespace != "" && c.PodIP == "" {
		errs = append(errs, errors.New("chair_namespace requires pod_ip for holder address publication"))
	}

	return errors.Join(errs...)
}

func validArtifactStreamingHostRule(value, base string) bool {
	if value == "" || base == "" || net.ParseIP(base) != nil || strings.ContainsAny(base, "*/:?#@") || len(base) > 253 {
		return false
	}

	for _, label := range strings.Split(base, ".") {
		if len(label) == 0 || len(label) > 63 || !isDNSAlphaNumeric(label[0]) || !isDNSAlphaNumeric(label[len(label)-1]) {
			return false
		}

		for index := 1; index < len(label)-1; index++ {
			if !isDNSAlphaNumeric(label[index]) && label[index] != '-' {
				return false
			}
		}
	}

	return true
}

func isDNSAlphaNumeric(value byte) bool {
	return value >= 'a' && value <= 'z' || value >= 'A' && value <= 'Z' || value >= '0' && value <= '9'
}

// ResolveUpstream returns the UpstreamRegistry whose Name (or NSAlias)
// equals ns. Returns false if ns does not match any configured registry.
func (c *Config) ResolveUpstream(ns string) (UpstreamRegistry, bool) {
	for _, ur := range c.UpstreamRegistries {
		if ur.Name == ns || (ur.NSAlias != "" && ur.NSAlias == ns) {
			return ur, true
		}
	}

	return UpstreamRegistry{}, false
}

// Redacted returns a copy of c suitable for logging, without endpoint userinfo,
// queries, or fragments.
// Invalid endpoints are hidden because their credentials cannot be safely parsed.
func (c *Config) Redacted() *Config {
	cp := *c

	cp.UpstreamRegistries = append([]UpstreamRegistry(nil), c.UpstreamRegistries...)

	cp.ArtifactStreamingAllowedHostSuffixes = append([]string(nil), c.ArtifactStreamingAllowedHostSuffixes...)
	for i := range cp.UpstreamRegistries {
		endpoint := cp.UpstreamRegistries[i].Endpoint
		if endpoint == "" {
			continue
		}

		u, err := url.Parse(endpoint)
		if err != nil || u.Host == "" || (u.Scheme != "http" && u.Scheme != "https") {
			cp.UpstreamRegistries[i].Endpoint = "[REDACTED]"
		} else {
			u.User = nil
			u.RawQuery = ""
			u.ForceQuery = false
			u.Fragment = ""
			u.RawFragment = ""
			cp.UpstreamRegistries[i].Endpoint = u.String()
		}
	}
	// CredentialsPath is a path, not the secret; safe to log as-is.
	return &cp
}

func lookup(env func(string) string, key string) (string, bool) {
	v := env("GANTRY_" + key)
	return v, v != ""
}
