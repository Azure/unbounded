// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"slices"
	"sort"

	"k8s.io/klog/v2"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/net/internal/healthcheck"
	unboundednetnetlink "github.com/Azure/unbounded/cmd/net/internal/netlink"
	"github.com/Azure/unbounded/cmd/net/internal/routeplan"
)

func meshWireGuardAllowedIPs(peer meshPeerInfo) []string {
	allowedIPs := make([]string, 0, len(peer.PodCIDRs)+len(peer.InternalIPs))
	for _, cidr := range peer.PodCIDRs {
		if normalized := routeplan.NormalizeCIDR(cidr); normalized != "" {
			allowedIPs = append(allowedIPs, normalized)
		}
	}

	// AllowedIPs authorizes sources without installing underlay routes.
	// Node services reply to pods using their node IPs.
	allowedIPs = append(allowedIPs, ipsToHostCIDRs(peer.InternalIPs)...)

	return dedupeStrings(allowedIPs)
}

func (state *wireGuardState) gatewayWireGuardManager(iface string) *unboundednetnetlink.WireGuardManager {
	state.mu.Lock()
	defer state.mu.Unlock()

	return state.gatewayWireguardManagers[iface]
}

func (state *wireGuardState) storeGatewayWireGuardManager(iface string, manager *unboundednetnetlink.WireGuardManager) {
	state.mu.Lock()
	defer state.mu.Unlock()

	if state.gatewayWireguardManagers == nil {
		state.gatewayWireguardManagers = make(map[string]*unboundednetnetlink.WireGuardManager)
	}

	state.gatewayWireguardManagers[iface] = manager
}

type wireGuardDriftTarget struct {
	manager   *unboundednetnetlink.WireGuardManager
	link      *unboundednetnetlink.LinkManager
	addresses []string
	mtu       int
}

var (
	ensureMeshWireGuardInterface = func(link *unboundednetnetlink.LinkManager) error { return link.EnsureWireGuardInterface() }
	ensureMeshWireGuardMTU       = func(link *unboundednetnetlink.LinkManager, mtu int) error { return link.EnsureMTU(mtu) }
	syncMeshWireGuardAddresses   = func(link *unboundednetnetlink.LinkManager, addresses []string) error {
		_, _, err := link.SyncAddresses(addresses, false)
		return err
	}
	bringMeshWireGuardLinkUp = func(link *unboundednetnetlink.LinkManager) error { return link.SetLinkUp() }

	ensureGatewayWireGuardInterface = func(link *unboundednetnetlink.LinkManager) error { return link.EnsureWireGuardInterface() }
	ensureGatewayWireGuardMTU       = func(link *unboundednetnetlink.LinkManager, mtu int) error { return link.EnsureMTU(mtu) }
	newGatewayWireGuardManager      = unboundednetnetlink.NewWireGuardManager
	syncGatewayWireGuardAddresses   = func(link *unboundednetnetlink.LinkManager, addresses []string) error {
		_, _, err := link.SyncAddresses(addresses, false)
		return err
	}
	bringGatewayWireGuardLinkUp = func(link *unboundednetnetlink.LinkManager) error { return link.SetLinkUp() }
)

var repairWireGuardLink = func(link *unboundednetnetlink.LinkManager, addresses []string, mtu int) error {
	if mtu > 0 {
		if err := link.EnsureMTU(mtu); err != nil {
			return err
		}
	}

	if _, _, err := link.SyncAddresses(addresses, false); err != nil {
		return err
	}

	currentAddresses, err := link.GetAddresses()
	if err != nil {
		return err
	}

	for _, desired := range addresses {
		if !slices.Contains(currentAddresses, desired) {
			return fmt.Errorf("WireGuard address %s is not configured", desired)
		}
	}

	return link.SetLinkUp()
}

func repairWireGuardDrift(state *wireGuardState) error {
	state.mu.Lock()

	desiredAddresses := wireGuardAddresses(state.nodePodCIDRs)

	targets := make([]wireGuardDriftTarget, 0, 1+len(state.gatewayWireguardManagers))
	if state.wireguardManager != nil {
		targets = append(targets, wireGuardDriftTarget{
			manager: state.wireguardManager, link: state.linkManager, addresses: desiredAddresses,
			mtu: state.meshWireGuardMTU,
		})
	}

	interfaces := make([]string, 0, len(state.gatewayWireguardManagers))
	for iface := range state.gatewayWireguardManagers {
		interfaces = append(interfaces, iface)
	}

	slices.Sort(interfaces)

	for _, iface := range interfaces {
		manager := state.gatewayWireguardManagers[iface]
		if manager != nil {
			targets = append(targets, wireGuardDriftTarget{
				manager: manager, link: state.gatewayLinkManagers[iface], addresses: desiredAddresses,
				mtu: state.wireGuardMTUs[iface],
			})
		}
	}
	state.mu.Unlock()

	var repairErrors []error

	for _, target := range targets {
		if target.link == nil {
			repairErrors = append(repairErrors, errors.New("managed WireGuard link is unavailable"))
			continue
		}

		if err := target.manager.RepairDrift(); err != nil {
			repairErrors = append(repairErrors, err)
		}

		if err := repairWireGuardLink(target.link, target.addresses, target.mtu); err != nil {
			repairErrors = append(repairErrors, err)
		}
	}

	return errors.Join(repairErrors...)
}

func wireGuardAddresses(nodePodCIDRs []string) []string {
	var addresses []string

	for _, cidr := range nodePodCIDRs {
		gatewayIP := getGatewayIPFromCIDR(cidr)
		if gatewayIP == nil {
			continue
		}

		if gatewayIP.To4() != nil {
			addresses = append(addresses, gatewayIP.String()+"/32")
		} else {
			addresses = append(addresses, gatewayIP.String()+"/128")
		}
	}

	return addresses
}

func (state *wireGuardState) clearGatewayPeerMetadataLocked(iface string) {
	delete(state.gatewayNames, iface)
	delete(state.gatewaySiteNames, iface)
	delete(state.gatewayHealthEndpoints, iface)
	delete(state.gatewayRoutes, iface)
	delete(state.gatewayRouteDistances, iface)
	delete(state.gatewaySiteCIDRs, iface)
	delete(state.gatewayPodCIDRs, iface)
	delete(state.gatewayPeerHealthCheckEnabled, iface)
}

func (state *wireGuardState) removeGatewayInterfaceState(iface string) {
	state.mu.Lock()
	defer state.mu.Unlock()

	delete(state.gatewayLinkManagers, iface)
	delete(state.gatewayWireguardManagers, iface)
	delete(state.wireGuardMTUs, iface)
	state.clearGatewayPeerMetadataLocked(iface)
}

func (state *wireGuardState) closeMeshWireGuardManager() error {
	state.mu.Lock()
	manager := state.wireguardManager
	state.wireguardManager = nil
	state.meshWireGuardMTU = 0
	state.mu.Unlock()

	if manager == nil {
		return nil
	}

	return manager.Close()
}

// configureWireGuard sets up WireGuard interfaces and configures peers
// - wg<port>: Main mesh interface for all mesh peers (intra-site, remote, same-pool gateways)
// - wg<gwPort>: Separate interfaces for each gateway peer (for ECMP routing)
// Endpoint and routing decisions are driven by peer.SiteName and peeredSites membership.
func configureWireGuard(ctx context.Context, cfg *config, privKey string, peers []meshPeerInfo, gatewayPeers []gatewayPeerInfo, mySiteName string, peeredSites, networkPeeredSites, gatewayNodePubKeys map[string]bool, siteHealthCheckProfileNames, peeringSiteHealthCheckProfileNames, assignmentSiteHealthCheckProfileNames, assignmentPoolHealthCheckProfileNames, poolHealthCheckProfileNames map[string]string, siteTunnelMTUs, peeringSiteTunnelMTUs, assignmentSiteTunnelMTUs, assignmentPoolTunnelMTUs, poolTunnelMTUs map[string]int, additionalRoutes []unboundednetnetlink.DesiredRoute, geneveHCPeers map[string]bool, state *wireGuardState, profiles map[string]healthcheck.HealthCheckSettings) error {
	nodePodCIDRs := state.nodePodCIDRs
	isGatewayNode := state.isGatewayNode
	myGatewayPort := state.myGatewayPort

	port := cfg.WireGuardPort
	iface := wireGuardInterfaceName(cfg, port)

	// Remove any leftover WireGuard kernel devices whose name does not
	// match the currently configured prefix. The kernel binds each WG
	// device to a UDP port (wg51820 on port 51820, etc.), so if a previous
	// agent run used --wireguard-interface-prefix=wg and we're now booting
	// with a different prefix, the old wg<port> devices still own those
	// listen ports and the new <prefix><port> devices fail to bring up
	// with EADDRINUSE. Removing stale devices before any creation lets
	// the prefix change converge in a single reconcile.
	removeStaleWireGuardInterfaces(cfg)

	// Detect the tunnel MTU once for all interfaces in this reconciliation.
	// MTU = default-route interface MTU minus WireGuard encapsulation overhead.
	detectedMTU := 0
	if defaultMTU := unboundednetnetlink.DetectDefaultRouteMTUFromCache(state.netlinkCache); defaultMTU > 0 {
		detectedMTU = defaultMTU - unboundednetnetlink.WireGuardMTUOverhead
	}

	tunnelMTU := protocolInterfaceMTU(cfg.MTU, siteTunnelMTUs[mySiteName],
		detectedMTU+unboundednetnetlink.WireGuardMTUOverhead,
		string(unboundednetv1alpha1.TunnelProtocolWireGuard), peers, gatewayPeers)

	// Warn if the configured MTU exceeds the detected maximum for this node.
	if cfg.MTU > 0 && detectedMTU > 0 && cfg.MTU > detectedMTU {
		klog.Errorf("Configured MTU %d exceeds this node's maximum tunnel MTU %d (default route MTU minus %d overhead); clamping to %d",
			cfg.MTU, detectedMTU, unboundednetnetlink.WireGuardMTUOverhead, tunnelMTU)
		mtuErrMsg := fmt.Sprintf("configured MTU %d exceeds node maximum tunnel MTU %d; clamped to %d", cfg.MTU, detectedMTU, tunnelMTU)
		hasMTUError := false

		for _, e := range state.nodeErrors {
			if e.Type == "mtuMismatch" {
				hasMTUError = true
				break
			}
		}

		if !hasMTUError {
			state.nodeErrors = append(state.nodeErrors, NodeError{Type: "mtuMismatch", Message: mtuErrMsg})
		}
	} else {
		// Clear any stale MTU mismatch error when the condition no longer applies.
		filtered := state.nodeErrors[:0]
		for _, e := range state.nodeErrors {
			if e.Type != "mtuMismatch" {
				filtered = append(filtered, e)
			}
		}

		state.nodeErrors = filtered
	}

	// === Configure main mesh interface ===
	returnPrefixes := assignmentReturnPrefixes(state.pendingAssignmentBPFEntries, peers)

	returnRoutes, err := prepareAssignmentReturnRoutes(cfg, state, returnPrefixes, tunnelMTU)
	if err != nil {
		return err
	}

	additionalRoutes = append(additionalRoutes, returnRoutes...)

	// If there are no WireGuard peers, remove the mesh interface and flush
	// routes. The informer sync guard in reconcileUpdate ensures we only
	// reach here after all caches are populated, so an empty peer list is
	// genuine (not a transient startup state).
	//
	// We still need to clean up any leftover gateway wg<port> interfaces:
	//   - Tracked in state (e.g. SiteGatewayPoolAssignment was just deleted
	//     and the node had no other WG peers because intra-site uses GENEVE).
	//   - Present in the kernel but not in state (e.g. agent restarted after
	//     an SGPA was deleted, leaving orphan interfaces from the prior run).
	// removeUnmanagedWireGuardInterfaces handles both cases by listing wg*
	// links and deleting any that aren't in desiredGatewayIfaces.
	if len(peers) == 0 && len(gatewayPeers) == 0 {
		var cleanupErr error

		if state.linkManager.Exists() {
			klog.Infof("No WireGuard peers -- removing mesh interface %s", iface)

			if err := state.linkManager.DeleteLink(); err != nil {
				cleanupErr = errors.Join(cleanupErr, fmt.Errorf("remove unused WireGuard interface %s: %w", iface, err))
			}
		}
		// Tear down any tracked or kernel-resident gateway wg* interfaces.
		cleanupErr = errors.Join(cleanupErr, removeUnmanagedWireGuardInterfaces(cfg, state, nil, iface))
		if cleanupErr == nil && cfg.EnablePolicyRouting && state.gatewayPolicyManager != nil {
			cleanupErr = errors.Join(cleanupErr, state.gatewayPolicyManager.ReconcileExpectedInterfaces(nil))
		}
		// Sync routes (clear WG routes, keep any GENEVE/IPIP additional routes)
		if state.routeManager != nil {
			if state.netlinkCache != nil {
				state.netlinkCache.BeginRouteBatch()
			}

			if err := state.routeManager.SyncRoutes(additionalRoutes); err != nil {
				cleanupErr = errors.Join(cleanupErr, fmt.Errorf("sync routes during WireGuard teardown: %w", err))
			}

			if state.netlinkCache != nil {
				state.netlinkCache.EndRouteBatch()
			}
		}
		// Clean up stale health check peers even when no WG peers exist.
		// GENEVE peers are still tracked via geneveHCPeers.
		if state.healthCheckManager != nil {
			for peerName := range state.healthCheckManager.GetAllPeerStatuses() {
				if !geneveHCPeers[peerName] {
					if err := state.healthCheckManager.RemovePeer(peerName); err != nil {
						cleanupErr = errors.Join(cleanupErr, fmt.Errorf("remove stale healthcheck peer %s: %w", peerName, err))
					} else {
						klog.V(4).Infof("Healthcheck: removed stale peer %s", peerName)
					}
				}
			}
		}

		if cleanupErr == nil {
			cleanupErr = errors.Join(cleanupErr, state.closeMeshWireGuardManager())
		}

		return cleanupErr
	}

	// Ensure WireGuard interface exists using netlink
	if err := ensureMeshWireGuardInterface(state.linkManager); err != nil {
		return fmt.Errorf("failed to ensure WireGuard interface: %w", err)
	}

	// Set tunnel MTU so tunnel packets fit within the underlying network
	// MTU without fragmentation. Also corrects stale MTUs on startup.
	if tunnelMTU > 0 {
		if err := ensureMeshWireGuardMTU(state.linkManager, tunnelMTU); err != nil {
			return fmt.Errorf("set mesh WireGuard MTU on %s: %w", iface, err)
		}

		state.mu.Lock()
		state.meshWireGuardMTU = tunnelMTU
		state.mu.Unlock()
	}

	// Initialize WireGuard manager if not already done (after interface exists)
	if state.wireguardManager == nil {
		wm, err := unboundednetnetlink.NewWireGuardManager(iface)
		if err != nil {
			return fmt.Errorf("failed to create WireGuard manager: %w", err)
		}

		state.wireguardManager = wm
	}

	// Build peer configurations for mesh interface.
	// Endpoint selection is driven by SiteName:
	//   - Peered site (including same site): endpoint = InternalIPs[0]
	//   - Non-peered site: endpoint = "" (peer initiates connection to gateways)
	wgPeerByPublicKey := make(map[string]unboundednetnetlink.WireGuardPeer, len(peers))
	assignmentWGPeers := make(map[int][]unboundednetnetlink.WireGuardPeer)

	for _, peer := range peers {
		if peer.WireGuardPublicKey == "" {
			continue
		}

		peerEndpointPort := port
		if peer.TransitPoolName != "" {
			peerEndpointPort = int(peer.TransitWireguardPort)
			if peerEndpointPort == 0 {
				return fmt.Errorf("assignment peer %s has no transit WireGuard port", peer.Name)
			}
		}

		var endpoint string

		if peeredSites[peer.SiteName] {
			// Same site or directly peered site -- use internal IP as endpoint
			if endpointIP := selectUnderlayIP(peer.InternalIPs, cfg.TunnelIPFamily); endpointIP != nil {
				endpoint = net.JoinHostPort(endpointIP.String(), fmt.Sprintf("%d", peerEndpointPort))
			}
		}
		// Non-peered sites: no endpoint, WireGuard learns it from incoming packets

		desiredPeer := unboundednetnetlink.WireGuardPeer{
			PublicKey:  peer.WireGuardPublicKey,
			Endpoint:   endpoint,
			AllowedIPs: meshWireGuardAllowedIPs(peer),
		}
		if peer.TransitPoolName != "" {
			assignmentWGPeers[peerEndpointPort] = append(assignmentWGPeers[peerEndpointPort], desiredPeer)
			continue
		}

		if existingPeer, exists := wgPeerByPublicKey[peer.WireGuardPublicKey]; exists {
			if existingPeer.Endpoint == "" && desiredPeer.Endpoint != "" {
				existingPeer.Endpoint = desiredPeer.Endpoint
			}

			existingPeer.AllowedIPs = dedupeStrings(append(existingPeer.AllowedIPs, desiredPeer.AllowedIPs...))
			wgPeerByPublicKey[peer.WireGuardPublicKey] = existingPeer

			continue
		}

		wgPeerByPublicKey[peer.WireGuardPublicKey] = desiredPeer
	}

	wgPeerKeys := make([]string, 0, len(wgPeerByPublicKey))
	for key := range wgPeerByPublicKey {
		wgPeerKeys = append(wgPeerKeys, key)
	}

	sort.Strings(wgPeerKeys)

	wgPeers := make([]unboundednetnetlink.WireGuardPeer, 0, len(wgPeerKeys))
	for _, key := range wgPeerKeys {
		wgPeers = append(wgPeers, wgPeerByPublicKey[key])
	}

	// Configure mesh interface with intra-site peers
	if err := state.wireguardManager.Configure(privKey, port, wgPeers); err != nil {
		return fmt.Errorf("failed to configure WireGuard: %w", err)
	}

	// Calculate cbr0 gateway IPs for WireGuard address assignment
	wgAddresses := wireGuardAddresses(nodePodCIDRs)

	// Sync addresses on mesh interface
	if err := syncMeshWireGuardAddresses(state.linkManager, wgAddresses); err != nil {
		return fmt.Errorf("failed to sync addresses on WireGuard interface: %w", err)
	}

	// Bring mesh interface up
	if err := bringMeshWireGuardLinkUp(state.linkManager); err != nil {
		return fmt.Errorf("failed to bring up WireGuard interface: %w", err)
	}

	// A delegated CNI can reset default.rp_filter after our init container.
	disableRPFilter(iface)

	// Accept forwarded traffic arriving on the mesh WG interface.
	if state.forwardManager != nil {
		state.forwardManager.EnsureInterface(iface)
	}

	if state.isGatewayNode && state.notrackManager != nil {
		state.notrackManager.EnsureInterface(iface)
	}

	// Routes are managed centrally: per-CIDR unbounded0 routes are built by
	// buildSupernetRoutes in the parent reconcile and arrive here via
	// additionalRoutes. No per-peer kernel routes are emitted; the BPF
	// program performs all per-destination redirection.
	var allDesiredRoutes []unboundednetnetlink.DesiredRoute

	// === Configure separate gateway interfaces for gateway peers ===

	// Initialize gateway interface maps if needed
	state.mu.Lock()
	if state.gatewayLinkManagers == nil {
		state.gatewayLinkManagers = make(map[string]*unboundednetnetlink.LinkManager)
	}

	if state.gatewayWireguardManagers == nil {
		state.gatewayWireguardManagers = make(map[string]*unboundednetnetlink.WireGuardManager)
	}

	if state.gatewayHealthEndpoints == nil {
		state.gatewayHealthEndpoints = make(map[string]string)
	}

	if state.gatewayRoutes == nil {
		state.gatewayRoutes = make(map[string][]string)
	}

	if state.gatewayRouteDistances == nil {
		state.gatewayRouteDistances = make(map[string]map[string]int)
	}

	if state.gatewaySiteCIDRs == nil {
		state.gatewaySiteCIDRs = make(map[string][]string)
	}

	if state.gatewayPodCIDRs == nil {
		state.gatewayPodCIDRs = make(map[string][]string)
	}
	state.mu.Unlock()

	// Initialize gateway policy manager if unavailable.
	if state.gatewayPolicyManager == nil {
		var err error

		state.gatewayPolicyManager, err = unboundednetnetlink.NewGatewayPolicyManager(cfg.WireGuardPort)
		if err != nil {
			if cfg.EnablePolicyRouting {
				return fmt.Errorf("create gateway policy manager: %w", err)
			}

			klog.Errorf("Failed to create gateway policy manager: %v", err)
		} else {
			klog.V(2).Info("Initialized gateway policy manager for policy routing")
		}
	}

	// Track which gateway interfaces we're using this round
	desiredGatewayIfaces := make(map[string]bool)
	desiredGatewayPolicyTables := make(map[string]int)

	var (
		gatewayCIDRs  []string
		gatewayErrors []error
	)

	// Create/update a separate interface for each gateway peer
	for _, gwPeer := range gatewayPeers {
		// Determine the listen port for this gateway interface.
		// The port is encoded in the interface name (wg<port>).
		// Always use the peer's advertised gateway port for stable interface naming.
		// If missing, skip this peer to avoid creating an unstable interface.
		if gwPeer.GatewayWireguardPort == 0 {
			gatewayErrors = append(gatewayErrors, fmt.Errorf("gateway peer %s has no WireGuard port", gwPeer.Name))
			continue
		}

		gwPort := int(gwPeer.GatewayWireguardPort)

		gwIfaceName := wireGuardInterfaceName(cfg, gwPort)
		desiredGatewayIfaces[gwIfaceName] = true
		desiredGatewayPolicyTables[gwIfaceName] = gwPort

		// Collect all routed CIDRs (they're the same for all gateways)
		if len(gatewayCIDRs) == 0 {
			gatewayCIDRs = gwPeer.RoutedCidrs
		}

		// Get or create link manager for this gateway interface
		state.mu.Lock()

		gwLinkManager, exists := state.gatewayLinkManagers[gwIfaceName]
		if !exists {
			gwLinkManager = unboundednetnetlink.NewLinkManager(gwIfaceName)
			state.gatewayLinkManagers[gwIfaceName] = gwLinkManager
		}
		state.mu.Unlock()

		// Ensure gateway interface exists
		if err := ensureGatewayWireGuardInterface(gwLinkManager); err != nil {
			gatewayErrors = append(gatewayErrors, fmt.Errorf("ensure gateway interface %s: %w", gwIfaceName, err))
			continue
		}

		gatewayMTU := gwPeer.TunnelMTU
		if gatewayMTU == 0 {
			gatewayMTU = tunnelMTU
		}

		if gatewayMTU > 0 {
			if err := ensureGatewayWireGuardMTU(gwLinkManager, gatewayMTU); err != nil {
				gatewayErrors = append(gatewayErrors, fmt.Errorf("set gateway interface %s MTU: %w", gwIfaceName, err))
				continue
			}
		}

		// Get or create WireGuard manager for this gateway interface
		gwWgManager := state.gatewayWireGuardManager(gwIfaceName)
		if gwWgManager == nil {
			var err error

			gwWgManager, err = newGatewayWireGuardManager(gwIfaceName)
			if err != nil {
				gatewayErrors = append(gatewayErrors, fmt.Errorf("create WireGuard manager for %s: %w", gwIfaceName, err))
				continue
			}

			state.storeGatewayWireGuardManager(gwIfaceName, gwWgManager)
		}

		// Build endpoint using three-way site-based rule:
		//   1. Same site: use internal IP
		//   2. Different site, External pool: use public (external) IP
		//   3. Different site, Internal pool: no endpoint (WireGuard learns from incoming)
		//
		// Port selection:
		//   Gateway-to-gateway: crossover -- endpoint port is our own gateway port
		//     (the remote gateway's interface for us listens on our GatewayWireguardPort).
		//   Worker to gateway: use the assigned transit port on both ends,
		//     independently of the ordinary mesh interface.
		var (
			endpoint     string
			endpointPort int32
		)

		if isGatewayNode && myGatewayPort != 0 && gwPeer.GatewayWireguardPort != 0 {
			// Gateway-to-gateway: crossover -- endpoint port is our own gateway port
			endpointPort = myGatewayPort
		} else {
			endpointPort = gwPeer.GatewayWireguardPort
		}

		if gwPeer.SiteName == mySiteName {
			// Same site -- always use internal IP regardless of pool type
			if endpointIP := selectUnderlayIP(gwPeer.InternalIPs, cfg.TunnelIPFamily); endpointIP != nil {
				endpoint = net.JoinHostPort(endpointIP.String(), fmt.Sprintf("%d", endpointPort))
				klog.V(3).Infof("Gateway %s is in same site, using internal IP %s:%d", gwPeer.Name, endpointIP, endpointPort)
			}
		} else if networkPeeredSites[gwPeer.SiteName] {
			// Different site but network-peered -- use internal IP since sites can reach each other
			if endpointIP := selectUnderlayIP(gwPeer.InternalIPs, cfg.TunnelIPFamily); endpointIP != nil {
				endpoint = net.JoinHostPort(endpointIP.String(), fmt.Sprintf("%d", endpointPort))
				klog.V(3).Infof("Gateway %s is in peered site (%s), using internal IP %s:%d", gwPeer.Name, gwPeer.SiteName, endpointIP, endpointPort)
			}
		} else if gwPeer.PoolType == "External" {
			// Different site, External pool, not peered -- use public IP
			if endpointIP := gatewayPeerUnderlayIP(gwPeer, mySiteName, networkPeeredSites, cfg.TunnelIPFamily); endpointIP != nil {
				endpoint = net.JoinHostPort(endpointIP.String(), fmt.Sprintf("%d", endpointPort))
				klog.V(3).Infof("Gateway %s is in different site (%s), external pool, using public IP %s:%d", gwPeer.Name, gwPeer.SiteName, endpointIP, endpointPort)
			}
		} else if gwPeer.PoolType == "Internal" {
			// Different site, Internal pool -- no endpoint, WireGuard learns it
			klog.V(3).Infof("Gateway %s is in different site (%s), internal pool, no endpoint (WireGuard learns)", gwPeer.Name, gwPeer.SiteName)
		}

		// Source authorization must not restore loop-prone transit destinations.
		allowedIPs := pruneCoveredAllowedCIDRs(append(gatewayBPFPrefixes(gwPeer, state.siteRouting.localCIDRs), gwPeer.SourceCIDRs...))

		// ECMP can send routed health probes over a different gateway. Keep each
		// direct WireGuard link active so NAT-only gateways establish endpoints.
		gwPeersCfg := []unboundednetnetlink.WireGuardPeer{
			{
				PublicKey:           gwPeer.WireGuardPublicKey,
				Endpoint:            endpoint,
				AllowedIPs:          allowedIPs,
				PersistentKeepalive: 25,
			},
		}

		if err := gwWgManager.Configure(privKey, gwPort, gwPeersCfg); err != nil {
			gatewayErrors = append(gatewayErrors, fmt.Errorf("configure gateway interface %s: %w", gwIfaceName, err))
			continue
		}

		// Add the same addresses to gateway interfaces for source IP selection
		if err := syncGatewayWireGuardAddresses(gwLinkManager, wgAddresses); err != nil {
			gatewayErrors = append(gatewayErrors, fmt.Errorf("sync addresses on gateway interface %s: %w", gwIfaceName, err))
			continue
		}

		// Bring gateway interface up
		if err := bringGatewayWireGuardLinkUp(gwLinkManager); err != nil {
			gatewayErrors = append(gatewayErrors, fmt.Errorf("bring up gateway interface %s: %w", gwIfaceName, err))
			continue
		}

		disableRPFilter(gwIfaceName)

		// Accept forwarded traffic arriving on the gateway WG interface.
		if state.forwardManager != nil {
			state.forwardManager.EnsureInterface(gwIfaceName)
		}

		if state.isGatewayNode && state.notrackManager != nil {
			state.notrackManager.EnsureInterface(gwIfaceName)
		}

		// Configure policy routing for this gateway interface
		// This ensures return traffic leaves via the same interface it arrived on
		if cfg.EnablePolicyRouting && state.gatewayPolicyManager != nil {
			if err := state.gatewayPolicyManager.ConfigureInterface(gwIfaceName, gwPort); err != nil {
				return fmt.Errorf("configure policy routing for %s: %w", gwIfaceName, err)
			}
		}

		state.mu.Lock()
		if state.wireGuardMTUs == nil {
			state.wireGuardMTUs = make(map[string]int)
		}

		state.wireGuardMTUs[gwIfaceName] = gatewayMTU
		prevName, hadPrevName := state.gatewayNames[gwIfaceName]
		prevSiteName := state.gatewaySiteNames[gwIfaceName]
		prevRoutedCIDRs := state.gatewaySiteCIDRs[gwIfaceName]
		prevPodCIDRs := state.gatewayPodCIDRs[gwIfaceName]
		prevHealthEndpoint := state.gatewayHealthEndpoints[gwIfaceName]

		// Store health endpoint for this gateway (use first available)
		desiredHealthEndpoint := ""
		if len(gwPeer.HealthEndpoints) > 0 {
			desiredHealthEndpoint = gwPeer.HealthEndpoints[0]
			state.gatewayHealthEndpoints[gwIfaceName] = desiredHealthEndpoint
		} else {
			delete(state.gatewayHealthEndpoints, gwIfaceName)
		}

		gatewayIfaceChanged := !hadPrevName ||
			prevName != gwPeer.Name ||
			prevSiteName != gwPeer.SiteName ||
			!strSliceEqual(prevRoutedCIDRs, gwPeer.RoutedCidrs) ||
			!strSliceEqual(prevPodCIDRs, gwPeer.PodCIDRs) ||
			prevHealthEndpoint != desiredHealthEndpoint

		// Store gateway metadata for status endpoint
		state.gatewayNames[gwIfaceName] = gwPeer.Name
		state.gatewaySiteNames[gwIfaceName] = gwPeer.SiteName

		// Store routes for tracking
		state.gatewayRoutes[gwIfaceName] = nil
		state.gatewayRouteDistances[gwIfaceName] = copyStringIntMap(gwPeer.RouteDistances)
		state.gatewaySiteCIDRs[gwIfaceName] = gwPeer.RoutedCidrs // Shared routed CIDRs
		state.gatewayPodCIDRs[gwIfaceName] = gwPeer.PodCIDRs     // Specific gateway podCIDRs
		state.mu.Unlock()

		if gatewayIfaceChanged {
			klog.V(4).Infof("Configured gateway interface %s with peer %s (%s)",
				gwIfaceName, gwPeer.Name, endpoint)
		}
	}

	if err := errors.Join(gatewayErrors...); err != nil {
		return err
	}

	for assignmentPort, assignmentPeers := range assignmentWGPeers {
		assignmentIface := wireGuardInterfaceName(cfg, assignmentPort)
		desiredGatewayIfaces[assignmentIface] = true

		desiredGatewayPolicyTables[assignmentIface] = assignmentPort
		if err := configureAssignmentWireGuard(cfg, state, assignmentIface, assignmentPort, privKey, assignmentPeers, wgAddresses, tunnelMTU); err != nil {
			return err
		}

		state.mu.Lock()
		if state.wireGuardMTUs == nil {
			state.wireGuardMTUs = make(map[string]int)
		}

		state.wireGuardMTUs[assignmentIface] = tunnelMTU
		state.mu.Unlock()
	}

	// Store gateway CIDRs for health monitoring.
	// Collect stale interfaces and clean up state under lock, then
	// perform netlink cleanup outside the lock.
	state.mu.Lock()
	state.gatewayCIDRs = gatewayCIDRs
	staleGatewayIfaces := make(map[string]*unboundednetnetlink.LinkManager)

	for ifaceName, linkManager := range state.gatewayLinkManagers {
		if !desiredGatewayIfaces[ifaceName] {
			staleGatewayIfaces[ifaceName] = linkManager
		}
	}
	state.mu.Unlock()

	// Remove old gateway interfaces that are no longer needed
	for ifaceName, linkManager := range staleGatewayIfaces {
		klog.Infof("Removing unused gateway interface %s", ifaceName)

		if cfg.EnablePolicyRouting && state.gatewayPolicyManager != nil {
			if err := state.gatewayPolicyManager.RemoveInterface(ifaceName); err != nil {
				return fmt.Errorf("remove policy routing for %s: %w", ifaceName, err)
			}
		}

		if err := linkManager.DeleteLink(); err != nil {
			return fmt.Errorf("delete gateway interface %s: %w", ifaceName, err)
		}

		state.removeGatewayInterfaceState(ifaceName)

		if state.forwardManager != nil {
			state.forwardManager.RemoveInterface(ifaceName)
		}

		if state.notrackManager != nil {
			state.notrackManager.RemoveInterface(ifaceName)
		}
	}

	if cfg.EnablePolicyRouting && state.gatewayPolicyManager != nil {
		if err := state.gatewayPolicyManager.ReconcileExpectedInterfaces(desiredGatewayPolicyTables); err != nil {
			return fmt.Errorf("reconcile gateway policy routing chains: %w", err)
		}
	}

	// Full ownership reconcile: remove any unmanaged wg* interfaces not present
	// in the current desired map (mesh interface + desired gateway interfaces).
	if err := removeUnmanagedWireGuardInterfaces(cfg, state, desiredGatewayIfaces, iface); err != nil {
		return err
	}

	// === Sync all routes via unified route manager (netlink) ===
	// This handles intra-site routes on the mesh interface, gateway-specific routes on gateway interfaces,
	// shared RoutedCidrs ECMP routes (same prefix via multiple gateway interfaces), and GENEVE routes.
	// The unified route manager handles ECMP automatically when the same prefix has multiple nexthops.
	// Healthcheck handles health-based nexthop removal/restoration.
	allDesiredRoutes = append(allDesiredRoutes, additionalRoutes...)

	if state.routeManager != nil {
		if state.netlinkCache != nil {
			state.netlinkCache.BeginRouteBatch()
		}

		syncErr := state.routeManager.SyncRoutes(allDesiredRoutes)

		if state.netlinkCache != nil {
			state.netlinkCache.EndRouteBatch()
		}

		if syncErr != nil {
			return fmt.Errorf("sync routes via unified route manager: %w", syncErr)
		}

		klog.V(4).Infof("Unified route sync complete (total desired: %d)", len(allDesiredRoutes))
	} else {
		return fmt.Errorf("unified route manager unavailable: %d routes not programmed", len(allDesiredRoutes))
	}

	// Log summary
	klog.V(4).Infof("WireGuard configured: mesh interface with %d intra-site peers; %d gateway interfaces; %d total desired routes",
		len(peers), len(gatewayPeers), len(allDesiredRoutes))

	// === Register healthcheck peers via shared HC registration ===
	wgHCPeers, err := registerPeersWithHealthCheck(peers, gatewayPeers, mySiteName, isGatewayNode,
		siteHealthCheckProfileNames, peeringSiteHealthCheckProfileNames,
		assignmentSiteHealthCheckProfileNames, assignmentPoolHealthCheckProfileNames,
		poolHealthCheckProfileNames, profiles, state,
		func(gw gatewayPeerInfo) string { return peerIfaceNameWireGuard(cfg, gw) },
		false)
	if err != nil {
		return fmt.Errorf("register WireGuard health checks: %w", err)
	}

	// Remove peers that are no longer desired (preserve GENEVE HC peers)
	if state.healthCheckManager != nil {
		for peerName := range state.healthCheckManager.GetAllPeerStatuses() {
			if !wgHCPeers[peerName] && !geneveHCPeers[peerName] {
				if err := state.healthCheckManager.RemovePeer(peerName); err != nil {
					klog.V(2).Infof("Healthcheck: failed to remove stale peer %s: %v", peerName, err)
				} else {
					klog.V(4).Infof("Healthcheck: removed stale peer %s", peerName)
				}
			}
		}
	}

	// Update Prometheus collector with current set of WireGuard managers
	if state.wgCollector != nil {
		state.mu.Lock()

		managers := make([]*unboundednetnetlink.WireGuardManager, 0, 1+len(state.gatewayWireguardManagers))
		if state.wireguardManager != nil {
			managers = append(managers, state.wireguardManager)
		}

		for _, gwm := range state.gatewayWireguardManagers {
			managers = append(managers, gwm)
		}
		state.mu.Unlock()

		state.wgCollector.SetManagers(managers)
	}

	return nil
}
