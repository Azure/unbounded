// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"net"
	"sync"
	"time"

	"k8s.io/client-go/kubernetes"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	ebpfpkg "github.com/Azure/unbounded/cmd/net/internal/ebpf"
	"github.com/Azure/unbounded/cmd/net/internal/healthcheck"
	unboundednetnetlink "github.com/Azure/unbounded/cmd/net/internal/netlink"
	statusv1alpha1 "github.com/Azure/unbounded/cmd/net/internal/status/v1alpha1"
)

type peerHealthManager interface {
	AddScopedPeer(string, string, net.IP, healthcheck.HealthCheckSettings) error
	RemovePeer(string) error
	GetPeerStatus(string) (*healthcheck.PeerStatus, error)
	GetAllPeerStatuses() map[string]*healthcheck.PeerStatus
	WithdrawnPeers() map[string]bool
	Stop()
}

type nodeTunnelMap interface {
	Attached() bool
	AttachToInterface(string) error
	Reconcile(map[string]ebpfpkg.TunnelEndpoint) error
	RefreshNativeNexthops() error
	SetPeerHealth(string, bool) int
	Close() error
}

// wireGuardState tracks the current WireGuard configuration state
type wireGuardState struct {
	peers            []meshPeerInfo    // All mesh peers (intra-site, remote, same-pool gateways)
	gatewayPeers     []gatewayPeerInfo // Peers from gateway pools for dedicated gateway interfaces
	sitePodCIDRs     []string
	sitePodCIDRPools []string // Pod CIDR pool supernets from the local site's PodCidrAssignments
	nodePodCIDRs     []string // This node's own podCIDRs (for cbr0 gateway IPs)
	nodeInternalIPs  []string // This node's internal IPs (cached from node object)
	nodeExternalIPs  []string // This node's external IPs (cached from node object)
	siteName         string   // Site name this node belongs to
	siteRouting      siteRoutingConfig
	manageCniPlugin  bool // Whether this node's site manages CNI plugin and full podCIDR mesh routes
	cniMTU           int  // Last MTU written to the managed CNI configuration
	appliedFabricMTU int  // Last attempted fabric MTU, including writes before a failed reconciliation.
	cniConfigWritten bool // Whether this process has written the managed CNI configuration
	dataplaneDirty   bool // A failed programming attempt must not take the unchanged-state fast path.
	mu               sync.Mutex

	// Kubernetes client for tainting nodes
	clientset kubernetes.Interface
	nodeName  string

	adoptedAssignment nodeAssignment

	// Netlink managers for the main intra-site WireGuard mesh interface
	linkManager      *unboundednetnetlink.LinkManager
	wireguardManager *unboundednetnetlink.WireGuardManager

	// Unified route manager -- all routes are programmed via netlink.
	// Healthcheck handles health-based nexthop removal/restoration; the agent
	// adds/removes routes when nodes join or leave the mesh.
	routeManager *unboundednetnetlink.UnifiedRouteManager

	// routeTableID is the dedicated routing table used for managed routes.
	routeTableID int

	// reconcileCount tracks how many reconciliations have completed.
	// Used to avoid tearing down tunnels on the first reconcile before
	// informers have synced.
	reconcileCount int

	// Healthcheck manager -- UDP-based health monitoring for peers.
	healthCheckManager peerHealthManager

	healthState *nodeHealthState

	// Gateway interface managers - one per gateway peer
	// Key is the interface name (wg<port>, e.g. wg51822)
	gatewayLinkManagers      map[string]*unboundednetnetlink.LinkManager
	gatewayWireguardManagers map[string]*unboundednetnetlink.WireGuardManager
	meshWireGuardMTU         int
	wireGuardMTUs            map[string]int
	gatewayPolicyManager     *unboundednetnetlink.GatewayPolicyManager //nolint:staticcheck // intentional use of deprecated type for backward compat

	// Gateway metadata for status
	gatewayHealthEndpoints         map[string]string                          // interface name -> overlay IP (used for healthcheck matching)
	gatewayRoutes                  map[string][]string                        // interface name -> all routes
	gatewayRouteDistances          map[string]map[string]int                  // interface name -> destination CIDR -> distance
	gatewaySiteCIDRs               map[string][]string                        // interface name -> site CIDRs
	gatewayPodCIDRs                map[string][]string                        // interface name -> pod CIDRs
	meshPeerHealthCheckEnabled     map[string]bool                            // peer name -> whether healthcheck is enabled for this relationship
	gatewayPeerHealthCheckEnabled  map[string]bool                            // interface name -> whether healthcheck is enabled for this gateway peer
	healthCheckProfiles            map[string]healthcheck.HealthCheckSettings // Last applied healthcheck settings by profile name
	siteHealthCheckProfileNames    map[string]string                          // Last resolved site name -> healthcheck profile name
	peeringSiteHealthCheckProfiles map[string]string                          // Last resolved peered site name -> healthcheck profile name
	assignmentSiteHealthCheckNames map[string]string                          // Last resolved assignment site name -> healthcheck profile name
	assignmentPoolHealthCheckNames map[string]string                          // Last resolved assignment pool name -> healthcheck profile name
	poolHealthCheckProfileNames    map[string]string                          // Last resolved gateway pool name -> healthcheck profile name
	siteTunnelMTUs                 map[string]int                             // Last resolved site name -> tunnelMTU override
	peeringSiteTunnelMTUs          map[string]int                             // Last resolved peered site name -> tunnelMTU override
	assignmentSiteTunnelMTUs       map[string]int                             // Last resolved assignment site name -> tunnelMTU override
	assignmentPoolTunnelMTUs       map[string]int                             // Last resolved assignment site|pool key -> tunnelMTU override
	poolTunnelMTUs                 map[string]int                             // Last resolved gateway pool name -> tunnelMTU override
	siteTunnelProtocols            map[string]string                          // Last resolved site name -> tunnelProtocol override
	peeringSiteTunnelProtocols     map[string]string                          // Last resolved peered site name -> tunnelProtocol override
	assignmentSiteTunnelProtocols  map[string]string                          // Last resolved assignment site name -> tunnelProtocol override
	assignmentPoolTunnelProtocols  map[string]string                          // Last resolved assignment site|pool key -> tunnelProtocol override
	poolTunnelProtocols            map[string]string                          // Last resolved gateway pool name -> tunnelProtocol override
	gatewayCIDRs                   []string                                   // shared CIDRs routed through all gateways
	gatewayNames                   map[string]string                          // interface name -> gateway node name
	gatewaySiteNames               map[string]string                          // interface name -> gateway site name

	// Gateway node state
	isGatewayNode       bool     // Whether this node is a gateway node
	myGatewayPort       int32    // This node's assigned gateway WireGuard port (0 if not a gateway)
	localGatewayPools   []string // Gateway pools this node belongs to
	gatewayTaintApplied bool     // Whether the gateway taint has been applied successfully

	// Masquerade manager for iptables rules
	masqueradeManager *unboundednetnetlink.MasqueradeManager

	// MSS clamp manager for TCP MSS clamping across the unbounded fabric
	mssClampManager *unboundednetnetlink.MSSClampManager

	// Forward manager for tunnel-to-tunnel iptables FORWARD rules
	forwardManager *unboundednetnetlink.ForwardManager

	// Notrack manager for skipping conntrack on transit traffic (gateway nodes only)
	notrackManager *unboundednetnetlink.NotrackManager

	// tunnelMap is the eBPF LPM trie on unbounded0 that holds per-CIDR
	// tunnel endpoint entries for every peer (GENEVE/VXLAN/IPIP/WG/None).
	tunnelMap           nodeTunnelMap
	assignmentTunnelMap nodeTunnelMap
	// Serialize map publication, removal and full rebuilds with health callbacks.
	bpfHealthMu sync.Mutex

	// pendingBPFEntries accumulates BPF map entries across GENEVE, VXLAN,
	// and WG config phases. A single Reconcile is done after all entries
	// are collected to avoid protocol paths overwriting each other.
	pendingBPFEntries           map[string]ebpfpkg.TunnelEndpoint
	pendingDirectBPFEntries     map[string]ebpfpkg.TunnelEndpoint
	pendingAssignmentBPFEntries map[string]ebpfpkg.TunnelEndpoint

	// Prometheus collector for WireGuard per-peer stats (rx/tx bytes, last handshake)
	wgCollector *unboundednetnetlink.WireGuardCollector

	// healthFlapMaxBackoff is the node-level maximum backoff for health check flap dampening.
	healthFlapMaxBackoff time.Duration

	// lastGatewayAdvertSummary captures the previous Gateway-route-
	// advertisement state so the periodic "Gateway route advertisement:
	// ..." log line only fires on actual change instead of on every
	// reconcile tick (the reconcile loop runs every ~10s and otherwise
	// produces an identical line at each tick).
	lastGatewayAdvertSummary gatewayAdvertSummary

	// Node-level errors surfaced in node status for troubleshooting and health aggregation.
	nodeErrors         []NodeError
	neighborTableFulls [2]*uint64

	// netlinkCache provides cached reads of links, addresses, and routes.
	// When non-nil, read-path code uses the cache instead of direct netlink
	// syscalls. Writes still go directly to netlink.
	netlinkCache    *unboundednetnetlink.NetlinkCache
	neighborGCTuner *neighborGCTuner

	// Link stats monitor for detecting incrementing error/drop counters.
	linkStatsMonitor *linkStatsMonitor

	// kube-proxy health monitor for detecting kube-proxy failures.
	kubeProxyMonitor *kubeProxyMonitor

	// Persistent logging guard for repeated config-problem warnings.
	lastConfigProblemsLogTime      time.Time
	lastConfigProblemsLogSignature string
}

// gatewayAdvertSummary captures the content of one Gateway route-
// advertisement publish via a sha256 of a canonical JSON form of the
// inputs. We dedupe the periodic log line by comparing successive
// summaries; logging happens only when the summary changes (e.g. when
// the pool the node is in changes, an assignment is added/removed, an
// upstream advertised route changes, or the publish path transitions
// between the happy path and the "skipped" branch). The zero value
// means "no advertisement has been logged yet by this process", so the
// next publish (skipped or otherwise) will always emit.
type gatewayAdvertSummary struct {
	// state is "" (zero-value, no log emitted yet), "active" (we logged
	// a publish summary), or "skipped" (we logged the skipped branch).
	state string
	// hash is sha256-hex of a canonical JSON encoding of the inputs to
	// the publish branch this summary covers. Two summaries with the
	// same hash describe an identical advertisement.
	hash string
}

// gatewayPeerInfo contains information about a gateway peer for inter-site routing
type gatewayPeerInfo struct {
	Name                   string
	SiteName               string // Site this gateway belongs to
	PoolName               string // GatewayPool this peer was discovered from
	PeeringTunnelProtocol  string // Explicit GatewayPoolPeering protocol for this cross-pool link
	HealthCheckProfileName string // Optional resolved healthcheck profile for this specific link
	PoolType               string // Gateway pool type (External or Internal)
	WireGuardPublicKey     string
	GatewayWireguardPort   int32    // Assigned WireGuard port for gateway-to-gateway peering
	InternalIPs            []string // For same-site connections
	ExternalIPs            []string // For cross-site connections
	HealthEndpoints        []string // Full health check URLs (e.g., http://10.0.1.1:9998/healthz)
	RoutedCidrs            []string // CIDRs that should be routed through this gateway (includes global podCIDR pools)
	SourceCIDRs            []string // Additional source authorization, not forwarding destinations
	RouteDistances         map[string]int
	LearnedRoutes          map[string]unboundednetv1alpha1.GatewayNodeRoute
	PodCIDRs               []string // Gateway node's podCIDRs for specific routing
	SkipPodCIDRRoutes      bool     // Keep tunnel reachability host routes but skip explicit PodCIDR routes
	UnmanagedCNISite       bool     // Gateway's Site has manageCniPlugin=false, so it never gets a podCIDR
	TunnelProtocol         string   // Resolved tunnel protocol for this peer (WireGuard or GENEVE)
	TunnelMTU              int      // Effective MTU after route, encapsulation, and CRD limits
	TransitTunnelMTU       int      // MTU imposed by an actual downstream GatewayPoolPeering path
}

// meshPeerInfo contains information about a peer on the main mesh interface.
// Endpoint and routing decisions are driven by SiteName and peerSites membership:
//   - Peered site (including same site): endpoint = InternalIPs[0], no internal IP routes
//   - Non-peered site: endpoint = "" (peer initiates connection), add internal IP routes
type meshPeerInfo struct {
	Name                   string
	SiteName               string // Site this peer belongs to -- drives endpoint/routing logic
	TransitPoolName        string // Nonempty for an assignment downlink, not an ordinary mesh link
	TransitPoolType        string
	TransitWireguardPort   int32
	HealthCheckProfileName string // Optional resolved healthcheck profile for this specific link
	WireGuardPublicKey     string
	InternalIPs            []string
	PodCIDRs               []string
	SkipPodCIDRRoutes      bool   // Keep tunnel reachability host routes but skip explicit PodCIDR routes
	TunnelProtocol         string // Resolved tunnel protocol for this peer (WireGuard or GENEVE)
	TunnelMTU              int    // Effective MTU after route, encapsulation, and CRD limits
}

// Status types for /status and /status/json endpoints

// NodeStatusResponse provides test support.
type NodeStatusResponse = statusv1alpha1.NodeStatusResponse

// BuildInfo aliases shared build metadata in node status responses.
type BuildInfo = statusv1alpha1.BuildInfo

// RoutingTableInfo aliases shared routing table details in node status responses.
type RoutingTableInfo = statusv1alpha1.RoutingTableInfo

// RouteEntry aliases shared route entries in node status responses.
type RouteEntry = statusv1alpha1.RouteEntry

// NextHop aliases shared next hop data in node status responses.
type NextHop = statusv1alpha1.NextHop

// NextHopInfo aliases shared next hop metadata in node status responses.
type NextHopInfo = statusv1alpha1.NextHopInfo

// RouteType aliases shared route type values in node status responses.
type RouteType = statusv1alpha1.RouteType

// NodeInfo aliases shared node identity and runtime status details.
type NodeInfo = statusv1alpha1.NodeInfo

// WireGuardStatusInfo aliases shared WireGuard status details.
type WireGuardStatusInfo = statusv1alpha1.WireGuardStatusInfo

// HealthCheckPeerStatus aliases shared health check peer status details.
type HealthCheckPeerStatus = statusv1alpha1.HealthCheckPeerStatus

// HealthCheckStatus aliases shared health check status details.
type HealthCheckStatus = statusv1alpha1.HealthCheckStatus

// NodeError aliases shared node error details.
type NodeError = statusv1alpha1.NodeError

// PeerTunnelStatus aliases shared tunnel link status details.
type PeerTunnelStatus = statusv1alpha1.PeerTunnelStatus

// WireGuardPeerLinkStatus aliases shared WireGuard link status details.
type WireGuardPeerLinkStatus = statusv1alpha1.WireGuardPeerLinkStatus

// WireGuardPeerStatus aliases shared WireGuard peer status details.
type WireGuardPeerStatus = statusv1alpha1.WireGuardPeerStatus

// BpfEntry aliases shared BPF trie entry details.
type BpfEntry = statusv1alpha1.BpfEntry
