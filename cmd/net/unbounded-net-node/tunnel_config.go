// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"fmt"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/vishvananda/netlink"
	"k8s.io/klog/v2"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	ebpfpkg "github.com/Azure/unbounded/cmd/net/internal/ebpf"
	"github.com/Azure/unbounded/cmd/net/internal/healthcheck"
	unboundednetnetlink "github.com/Azure/unbounded/cmd/net/internal/netlink"
)

// unbounded0DeviceName is the dedicated dummy interface for the eBPF tunnel
// dataplane. It has NOARP set so the kernel sends packets directly without
// neighbor resolution. TC egress BPF intercepts and redirects to the tunnel.
// This name is fixed (not configurable); the agent owns the device end to
// end and validateTunnelInterfaceNames refuses any tunnel-interface flag
// that collides with it.
const unbounded0DeviceName = "unbounded0"

// buildSupernetRoutes returns the unbounded0 routes that attract overlay
// traffic into the eBPF dataplane. One route per CIDR is emitted regardless
// of how many peers contribute to that CIDR; the BPF program performs the
// per-destination redirect once traffic reaches unbounded0.
//
// extraSupernets is a set of additional CIDRs the caller has already
// reasoned about (on a gateway node, every Site's pod-CIDR pool plus the
// NodeCidrs of Sites reached through gateway pools, so packets to those
// underlay node IPs are directed through the BPF program instead of out the
// default route). The caller is responsible for excluding any CIDR that
// should keep using the host default route (e.g. the NodeCidrs of the
// gateway's own Site and of Sites it shares a SitePeering with).
func buildSupernetRoutes(cfg *config, state *wireGuardState, meshPeers []meshPeerInfo, gatewayPeers []gatewayPeerInfo, extraSupernets []string) []unboundednetnetlink.DesiredRoute {
	devIface, err := net.InterfaceByName(unbounded0DeviceName)
	if err != nil {
		return nil
	}

	supernets := collectSupernets(state, meshPeers, gatewayPeers, gatewayPeers, extraSupernets, state.manageCniPlugin || cfg.ManageSameSitePodRoutes)

	supernets = excludeLocalSupernets(supernets, meshPeers, state.siteRouting.localCIDRs)

	routes := make([]unboundednetnetlink.DesiredRoute, 0, len(supernets))
	for cidrStr := range supernets {
		_, cidr, err := net.ParseCIDR(cidrStr)
		if err != nil {
			continue
		}

		mtu := routeTunnelMTU(cidr, meshPeers, gatewayPeers)
		routes = append(routes, unboundednetnetlink.DesiredRoute{
			Prefix: *cidr,
			Nexthops: []unboundednetnetlink.DesiredNexthop{{
				PeerID:    unbounded0DeviceName,
				LinkIndex: devIface.Index,
			}},
			Metric:      cfg.BaseMetric,
			MTU:         mtu,
			Table:       0,
			ScopeGlobal: true,
		})
	}

	return routes
}

// unbounded0 dummy device with TC egress for tunnel encapsulation.
func ensureTunnelMap(cfg *config, state *wireGuardState) (nodeTunnelMap, error) {
	if state.tunnelMap == nil {
		tm, err := ebpfpkg.NewTunnelMap(ebpfpkg.TunnelMapOptions{
			MaxEntries: uint32(cfg.TunnelDataplaneMapSize),
		})
		if err != nil {
			return nil, fmt.Errorf("failed to load eBPF tunnel program: %w", err)
		}

		state.bpfHealthMu.Lock()
		state.tunnelMap = tm
		state.bpfHealthMu.Unlock()
	}

	tm := state.tunnelMap

	if !tm.Attached() {
		// Create unbounded0 dummy interface with NOARP.
		// NOARP means the kernel sends packets directly without ARP/neighbor
		// resolution -- no static neighbor entries needed.
		devLM := unboundednetnetlink.NewLinkManager(unbounded0DeviceName)
		if err := devLM.EnsureDummyInterface(); err != nil {
			klog.V(2).Infof("eBPF: could not create %s (will retry): %v", unbounded0DeviceName, err)
			return tm, nil
		}

		// Load TC egress (unbounded_encap) on unbounded0.
		// No ARP responder needed -- NOARP bypasses neighbor resolution.
		if attachErr := tm.AttachToInterface(unbounded0DeviceName); attachErr != nil {
			klog.V(2).Infof("eBPF TC not yet on %s (will retry): %v", unbounded0DeviceName, attachErr)
		}
	}

	// Assign podCIDR gateway IPs to unbounded0 as /32 addresses.
	// These serve as source IPs for overlay-destined traffic.
	// This runs on every reconcile (not just first attach) so that
	// transient address sync failures are retried.
	{
		devLM := unboundednetnetlink.NewLinkManager(unbounded0DeviceName)

		var devAddrs []string

		for _, cidr := range state.nodePodCIDRs {
			gwIP := getGatewayIPFromCIDR(cidr)
			if gwIP == nil {
				continue
			}

			if gwIP.To4() != nil {
				devAddrs = append(devAddrs, gwIP.String()+"/32")
			} else {
				devAddrs = append(devAddrs, gwIP.String()+"/128")
			}
		}

		if len(devAddrs) > 0 {
			if _, _, err := devLM.SyncAddresses(devAddrs, false); err != nil {
				klog.Warningf("eBPF: failed to sync addresses on %s: %v", unbounded0DeviceName, err)
			}
		}
	}

	return tm, nil
}

// neededTunnelProtocols scans mesh and gateway peers to determine which
// tunnel interfaces are required. GENEVE, Auto, and empty protocol values
// map to the geneve0 interface; VXLAN to vxlan0; IPIP to ipip0. None and
// WireGuard do not need a shared tunnel interface.
func neededTunnelProtocols(meshPeers []meshPeerInfo, gatewayPeers []gatewayPeerInfo) (needsGeneve, needsIPIP, needsVXLAN bool) {
	scan := func(proto string) {
		switch unboundednetv1alpha1.TunnelProtocol(proto) {
		case unboundednetv1alpha1.TunnelProtocolIPIP:
			needsIPIP = true
		case unboundednetv1alpha1.TunnelProtocolVXLAN:
			needsVXLAN = true
		case unboundednetv1alpha1.TunnelProtocolNone:
			// no shared tunnel interface needed
		case unboundednetv1alpha1.TunnelProtocolWireGuard:
			// WG uses per-peer interfaces; no shared tunnel interface needed
		default:
			// GENEVE, Auto, empty -- use geneve0
			needsGeneve = true
		}
	}

	for _, p := range meshPeers {
		scan(p.TunnelProtocol)
	}

	for _, p := range gatewayPeers {
		scan(p.TunnelProtocol)
	}

	return needsGeneve, needsIPIP, needsVXLAN
}

// configureTunnelPeers sets up the shared flow-based tunnel interfaces
// (geneve0, ipip0, vxlan0) and programs BPF map entries so the TC
// classifier on the underlay interface redirects overlay traffic to the
// matching tunnel device with the correct tunnel key.
//
// No kernel routes are needed -- the BPF program on the underlay egress
// intercepts overlay-destined packets (matched by LPM trie) before they
// exit via the default gateway and redirects them to the tunnel device
// with tunnel metadata set.
//
// Tunnel interfaces (geneve0, ipip0, vxlan0) are only created when at
// least one peer uses the corresponding protocol. Unneeded interfaces
// are removed immediately so that cleanupUnusedTunnelDevices becomes a
// no-op.
func configureTunnelPeers(
	ctx context.Context,
	cfg *config,
	meshPeers []meshPeerInfo,
	gatewayPeers []gatewayPeerInfo,
	mySiteName string,
	peeredSites map[string]bool,
	networkPeeredSites map[string]bool,
	siteHealthCheckProfileNames map[string]string,
	peeringSiteHealthCheckProfileNames map[string]string,
	assignmentSiteHealthCheckProfileNames map[string]string,
	assignmentPoolHealthCheckProfileNames map[string]string,
	poolHealthCheckProfileNames map[string]string,
	siteTunnelMTUs map[string]int,
	peeringSiteTunnelMTUs map[string]int,
	assignmentSiteTunnelMTUs map[string]int,
	assignmentPoolTunnelMTUs map[string]int,
	poolTunnelMTUs map[string]int,
	state *wireGuardState,
	profiles map[string]healthcheck.HealthCheckSettings,
) ([]unboundednetnetlink.DesiredRoute, map[string]bool, error) {
	// Do NOT early-return when both peer lists are empty. Even when
	// there are no tunnel-protocol peers (e.g. WG-only gateway
	// assignment), this function must still:
	//   1. Create the unbounded0 dummy interface + load the TC BPF program
	//   2. Build supernet routes on unbounded0 (from collectSupernets)
	//   3. Clean up stale tunnel interfaces from previous runs
	// Without this, WG-only remote nodes never get the eBPF
	// infrastructure and the BPF map entries added later by
	// addWireGuardPeersToBPFMap are silently dropped.
	nlCache := state.netlinkCache
	ifName := cfg.GeneveInterfaceName
	ipipIfName := cfg.IPIPInterfaceName
	vxlanIfName := cfg.VXLANInterfaceName

	// Remove any stale flow-based GENEVE/VXLAN devices whose name doesn't
	// match the currently configured names (scoped by configured UDP port
	// so we don't touch other agents' overlay devices). See the function's
	// docstring for the rationale; IPIP is intentionally not swept.
	cleanupStaleFlowBasedTunnels(cfg)

	// Determine which tunnel interfaces are actually needed by scanning
	// all peers before creating any interfaces. This avoids unnecessary
	// interface churn and rp_filter resets.
	needsGeneve, needsIPIP, needsVXLAN := neededTunnelProtocols(meshPeers, gatewayPeers)

	defaultUnderlayMTU := unboundednetnetlink.DetectDefaultRouteMTUFromCache(nlCache)
	geneveMTU := protocolInterfaceMTU(cfg.MTU, siteTunnelMTUs[mySiteName], defaultUnderlayMTU,
		string(unboundednetv1alpha1.TunnelProtocolGENEVE), meshPeers, gatewayPeers)

	// Compute the deterministic MAC used for both shared GENEVE and VXLAN
	// devices. It is set at create time via LinkAttrs.HardwareAddr so the
	// device is born with the right MAC; SetLinkAddress is also called
	// below as a safety net for the case where the device already exists
	// with the wrong MAC (e.g. created by a previous agent version that
	// hit the LinkAdd/SetHWAddr race and ended up with a kernel-random MAC).
	var localUnderlayMAC net.HardwareAddr

	localUnderlayIP := selectUnderlayIP(state.nodeInternalIPs, cfg.TunnelIPFamily)
	if localUnderlayIP != nil {
		localUnderlayMAC = ebpfpkg.TunnelMACFromIP(localUnderlayIP)
	}

	var geneveIfIndex uint32

	if needsGeneve {
		// Ensure single flow-based GENEVE interface exists (external, no VNI).
		lm := unboundednetnetlink.NewLinkManager(ifName)
		if err := lm.EnsureGeneveInterface(uint32(cfg.GeneveVNI), cfg.GenevePort, localUnderlayMAC); err != nil {
			return nil, nil, fmt.Errorf("create flow-based GENEVE interface %s: %w", ifName, err)
		}

		if err := lm.SetLinkUpWithCache(nlCache); err != nil {
			return nil, nil, fmt.Errorf("bring up %s: %w", ifName, err)
		}

		// Strip any addresses from geneve0 -- with eBPF dataplane, overlay IPs
		// live on unbounded0 only. Stale addresses from a previous netlink
		// dataplane can interfere with decapsulated packet delivery.
		if _, _, err := lm.SyncAddresses(nil, true); err != nil {
			klog.V(2).Infof("eBPF: failed to clear addresses on %s: %v", ifName, err)
		}

		// Reconcile the MAC for the existing-device case (no-op when the MAC
		// was just set at LinkAdd time above). Remote nodes' BPF programs
		// derive the inner dst MAC from the remote underlay IP using the
		// same TunnelMACFromIP formula, so the MACs must match.
		if localUnderlayMAC != nil {
			if err := lm.SetLinkAddress(localUnderlayMAC); err != nil {
				klog.Warningf("eBPF: failed to set MAC on %s: %v", ifName, err)
			} else {
				klog.V(2).Infof("eBPF: set %s MAC to %s (from underlay %s)", ifName, localUnderlayMAC, localUnderlayIP)
			}
		}

		if err := lm.EnsureMTUWithCache(nlCache, geneveMTU); err != nil {
			klog.Warningf("eBPF tunnel: failed to set MTU on %s: %v", ifName, err)
		}

		// Disable rp_filter on geneve0 AFTER all link modifications (SetLinkUp,
		// SyncAddresses, SetLinkAddress, EnsureMTU). Some netlink operations
		// can cause the kernel to reset interface sysctls.
		disableRPFilter(ifName)

		if state.forwardManager != nil {
			state.forwardManager.EnsureInterface(ifName)
		}

		if state.isGatewayNode && state.notrackManager != nil {
			state.notrackManager.EnsureInterface(ifName)
		}

		// Get tunnel interface index for BPF map entries (redirect target).
		geneveIface, err := net.InterfaceByName(ifName)
		if err != nil {
			return nil, nil, fmt.Errorf("interface %s not found after creation: %w", ifName, err)
		}

		geneveIfIndex = uint32(geneveIface.Index)
	} else {
		// No peers need geneve0 -- remove it if it exists.
		lm := unboundednetnetlink.NewLinkManager(ifName)
		if lm.Exists() {
			klog.Infof("eBPF: removing %s (no peers use GENEVE)", ifName)

			if err := lm.DeleteLink(); err != nil {
				klog.V(2).Infof("eBPF: failed to remove %s: %v", ifName, err)
			}

			if state.forwardManager != nil {
				state.forwardManager.RemoveInterface(ifName)
			}

			if state.notrackManager != nil {
				state.notrackManager.RemoveInterface(ifName)
			}
		}
	}

	var ipipIfIndex uint32

	if needsIPIP {
		// Ensure IPIP external interface for IPIP peers.
		ipipLM := unboundednetnetlink.NewLinkManager(ipipIfName)
		if err := ipipLM.EnsureIPIPExternalInterface(); err != nil {
			klog.Warningf("eBPF: failed to create IPIP external interface: %v", err)
		}

		if ipipIface, err := net.InterfaceByName(ipipIfName); err == nil {
			ipipIfIndex = uint32(ipipIface.Index)

			if err := ipipLM.SetLinkUpWithCache(nlCache); err != nil {
				klog.Warningf("eBPF: failed to bring up %s: %v", ipipIfName, err)
			}

			ipipMTU := protocolInterfaceMTU(cfg.MTU, siteTunnelMTUs[mySiteName], defaultUnderlayMTU,
				string(unboundednetv1alpha1.TunnelProtocolIPIP), meshPeers, gatewayPeers)

			if err := ipipLM.EnsureMTUWithCache(nlCache, ipipMTU); err != nil {
				klog.Warningf("eBPF: failed to set MTU on %s: %v", ipipIfName, err)
			}

			disableRPFilter(ipipIfName)

			if state.forwardManager != nil {
				state.forwardManager.EnsureInterface(ipipIfName)
			}

			if state.isGatewayNode && state.notrackManager != nil {
				state.notrackManager.EnsureInterface(ipipIfName)
			}

			// IPIP is layer 3 and does not support MAC addresses; skip
			// SetLinkAddress (the kernel returns ENOTSUP).
		}
	} else {
		// No peers need ipip0 -- remove it if it exists.
		ipipLM := unboundednetnetlink.NewLinkManager(ipipIfName)
		if ipipLM.Exists() {
			klog.Infof("eBPF: removing %s (no peers use IPIP)", ipipIfName)

			if err := ipipLM.DeleteLink(); err != nil {
				klog.V(2).Infof("eBPF: failed to remove %s: %v", ipipIfName, err)
			}

			if state.forwardManager != nil {
				state.forwardManager.RemoveInterface(ipipIfName)
			}

			if state.notrackManager != nil {
				state.notrackManager.RemoveInterface(ipipIfName)
			}
		}
	}

	var vxlanIfIndex uint32

	if needsVXLAN {
		// Ensure shared flow-based VXLAN interface exists.
		vxlanLM := unboundednetnetlink.NewLinkManager(vxlanIfName)
		if err := vxlanLM.EnsureVXLANInterface(cfg.VXLANPort, cfg.VXLANSrcPortLow, cfg.VXLANSrcPortHigh, localUnderlayMAC); err != nil {
			return nil, nil, fmt.Errorf("create flow-based VXLAN interface %s: %w", vxlanIfName, err)
		}

		if err := vxlanLM.SetLinkUpWithCache(nlCache); err != nil {
			return nil, nil, fmt.Errorf("bring up %s: %w", vxlanIfName, err)
		}

		// Strip stale addresses from vxlan0 -- eBPF dataplane keeps overlay IPs
		// on unbounded0 only.
		if _, _, err := vxlanLM.SyncAddresses(nil, true); err != nil {
			klog.V(2).Infof("eBPF: failed to clear addresses on %s: %v", vxlanIfName, err)
		}

		// Reconcile the MAC for the existing-device case (no-op after a
		// fresh LinkAdd that already set it). Same rationale as geneve0.
		if localUnderlayMAC != nil {
			if err := vxlanLM.SetLinkAddress(localUnderlayMAC); err != nil {
				klog.Warningf("eBPF: failed to set MAC on %s: %v", vxlanIfName, err)
			}
		}

		vxlanMTU := protocolInterfaceMTU(cfg.MTU, siteTunnelMTUs[mySiteName], defaultUnderlayMTU,
			string(unboundednetv1alpha1.TunnelProtocolVXLAN), meshPeers, gatewayPeers)

		if err := vxlanLM.EnsureMTUWithCache(nlCache, vxlanMTU); err != nil {
			klog.Warningf("eBPF: failed to set MTU on %s: %v", vxlanIfName, err)
		}

		disableRPFilter(vxlanIfName)

		if state.forwardManager != nil {
			state.forwardManager.EnsureInterface(vxlanIfName)
		}

		if state.isGatewayNode && state.notrackManager != nil {
			state.notrackManager.EnsureInterface(vxlanIfName)
		}

		if vxlanIface, err := net.InterfaceByName(vxlanIfName); err == nil {
			vxlanIfIndex = uint32(vxlanIface.Index)
		} else {
			return nil, nil, fmt.Errorf("interface %s not found after creation: %w", vxlanIfName, err)
		}
	} else {
		// No peers need vxlan0 -- remove it if it exists.
		vxlanLM := unboundednetnetlink.NewLinkManager(vxlanIfName)
		if vxlanLM.Exists() {
			klog.Infof("eBPF: removing %s (no peers use VXLAN)", vxlanIfName)

			if err := vxlanLM.DeleteLink(); err != nil {
				klog.V(2).Infof("eBPF: failed to remove %s: %v", vxlanIfName, err)
			}

			if state.forwardManager != nil {
				state.forwardManager.RemoveInterface(vxlanIfName)
			}

			if state.notrackManager != nil {
				state.notrackManager.RemoveInterface(vxlanIfName)
			}
		}
	}

	// Ensure shared eBPF tunnel map + TC on unbounded0.
	_, err := ensureTunnelMap(cfg, state)
	if err != nil {
		return nil, nil, err
	}

	// Build BPF map entries. Peers are routed to the appropriate tunnel
	// interface based on their protocol.
	bpfEntries := make(map[string]ebpfpkg.TunnelEndpoint)
	directEntries := make(map[string]ebpfpkg.TunnelEndpoint)
	assignmentEntries := make(map[string]ebpfpkg.TunnelEndpoint)

	// Detect default route interface for TunnelProtocolNone (direct routing).
	_, defaultLinkIdx, _ := unboundednetnetlink.DetectDefaultRouteInterfaceFromCache(nlCache) //nolint:errcheck
	defaultIfIdx := uint32(defaultLinkIdx)

	for _, peer := range meshPeers {
		if len(peer.InternalIPs) == 0 || len(peer.PodCIDRs) == 0 {
			continue
		}

		underlayIP := selectUnderlayIP(peer.InternalIPs, cfg.TunnelIPFamily)
		if underlayIP == nil {
			continue
		}

		peerIfIdx, peerProto := resolveTunnelPeerTarget(peer.TunnelProtocol, geneveIfIndex, ipipIfIndex, vxlanIfIndex, defaultIfIdx, cfg)
		addMeshPeerBPFEntries(bpfEntries, directEntries, assignmentEntries, peer, underlayIP, uint32(cfg.GeneveVNI), peerIfIdx, peerProto)
	}

	for _, gwPeer := range gatewayPeers {
		if !gatewayPeerReadyForTunnel(gwPeer) {
			continue
		}

		underlayIP := selectUnderlayIP(gwPeer.InternalIPs, cfg.TunnelIPFamily)
		if underlayIP == nil {
			continue
		}

		peerIfIdx, peerProto := resolveTunnelPeerTarget(gwPeer.TunnelProtocol, geneveIfIndex, ipipIfIndex, vxlanIfIndex, defaultIfIdx, cfg)
		// Pin each gateway's own underlay IP to its tunnel via a host-CIDR
		// (/32 v4, /128 v6) LPM entry. Without this, packets destined to a
		// specific gateway node (e.g. kubelet probes from the control
		// plane to a remote gateway's :10250) LPM-match the broader
		// RoutedCidrs entry for that site's NodeCidr (e.g. 100.66.128.0/17),
		// ECMP across all peers in the same gateway pool, and land on the
		// wrong gateway -- which silently fails to forward them on the
		// LAN. The host CIDR is a longest-prefix match so it overrides the
		// supernet ECMP without disturbing pod-CIDR traffic.
		addGatewayBPFEntries(bpfEntries, gatewayBPFPrefixes(gwPeer, state.siteRouting.localCIDRs), gwPeer, underlayIP, uint32(cfg.GeneveVNI), peerIfIdx, peerProto)
	}

	// Store entries for deferred reconcile (after VXLAN and WG entries are added).
	state.mu.Lock()
	if state.pendingBPFEntries == nil {
		state.pendingBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)
	}

	for k, v := range bpfEntries {
		state.pendingBPFEntries[k] = v
	}

	if state.pendingDirectBPFEntries == nil {
		state.pendingDirectBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)
	}

	for k, v := range directEntries {
		state.pendingDirectBPFEntries[k] = v
	}

	state.pendingAssignmentBPFEntries = assignmentEntries
	state.mu.Unlock()

	// Build supernet routes on unbounded0 to attract overlay traffic.
	// NOARP on unbounded0 means no neighbor resolution needed.
	// TC egress BPF intercepts and redirects to geneve0.
	var routes []unboundednetnetlink.DesiredRoute

	state.mu.Lock()
	isGatewayNode := state.isGatewayNode
	state.mu.Unlock()

	hcPeers, healthErr := registerPeersWithHealthCheck(meshPeers, gatewayPeers, mySiteName, isGatewayNode,
		siteHealthCheckProfileNames, peeringSiteHealthCheckProfileNames,
		assignmentSiteHealthCheckProfileNames, assignmentPoolHealthCheckProfileNames,
		poolHealthCheckProfileNames, profiles, state,
		func(gw gatewayPeerInfo) string { return peerIfaceName(cfg, gw) },
		true)
	if healthErr != nil {
		return routes, hcPeers, fmt.Errorf("register shared-tunnel health checks: %w", healthErr)
	}

	klog.V(2).Infof("eBPF tunnel: configured %d mesh + %d gateway peers, %d BPF entries, %d supernet routes on %s",
		len(meshPeers), len(gatewayPeers), len(bpfEntries), len(routes), ifName)

	return routes, hcPeers, nil
}

// gatewayPeerReadyForTunnel reports whether a gateway peer can be programmed
// into the tunnel BPF map. Managed gateways wait for CNI readiness; unmanaged
// gateways can become ready without allocating their own PodCIDRs.
func gatewayPeerReadyForTunnel(gwPeer gatewayPeerInfo) bool {
	if len(gwPeer.InternalIPs) == 0 {
		return false
	}

	return len(gwPeer.PodCIDRs) > 0 || (gwPeer.UnmanagedCNISite && len(gwPeer.RoutedCidrs) > 0)
}

// addPeerBPFEntries adds LPM trie entries for a set of CIDRs pointing to a
// tunnel endpoint. Healthy=true is set on every new nexthop so it is
// forwarded immediately; the healthcheck callback later clears Healthy if
// the peer goes down. Supports both IPv4 and IPv6 CIDRs.
func addPeerBPFEntries(entries map[string]ebpfpkg.TunnelEndpoint, cidrs []string, underlayIP net.IP, vni, ifindex, protocol uint32, peerName string, internalIPs []string) {
	for _, cidrStr := range cidrs {
		_, cidr, err := net.ParseCIDR(cidrStr)
		if err != nil {
			continue
		}

		remoteIP := underlayIP

		if protocol == ebpfpkg.TunnelProtoNone {
			family := "IPv6"
			if cidr.IP.To4() != nil {
				family = "IPv4"
			}

			remoteIP = selectUnderlayIP(internalIPs, family)
			if remoteIP == nil {
				continue
			}
		}

		key := cidr.String()
		ep := entries[key] // get existing (may be zero value)
		ep.Nexthops = append(ep.Nexthops, ebpfpkg.TunnelNexthop{
			RemoteIP: remoteIP,
			VNI:      vni,
			IfIndex:  ifindex,
			Healthy:  true,
			Protocol: protocol,
			PeerName: peerName,
		})
		entries[key] = ep
	}
}

func addMeshPeerBPFEntries(entries, directEntries, assignmentEntries map[string]ebpfpkg.TunnelEndpoint, peer meshPeerInfo, underlayIP net.IP, vni, ifindex, protocol uint32) {
	cidrs := append(append([]string(nil), peer.PodCIDRs...), ipsToHostCIDRs(peer.InternalIPs)...)
	addPeerBPFEntries(entries, cidrs, underlayIP, vni, ifindex, protocol, peer.Name, peer.InternalIPs)

	if peer.TransitPoolName == "" {
		addPeerBPFEntries(directEntries, cidrs, underlayIP, vni, ifindex, protocol, peer.Name, peer.InternalIPs)
	} else {
		addPeerBPFEntries(assignmentEntries, cidrs, underlayIP, vni, ifindex, protocol, peer.Name, peer.InternalIPs)
	}
}

func addGatewayBPFEntries(entries map[string]ebpfpkg.TunnelEndpoint, cidrs []string, peer gatewayPeerInfo, underlayIP net.IP, vni, ifindex, protocol uint32) {
	healthPrefixes := gatewayHealthPrefixes(peer)

	for _, cidr := range cidrs {
		prefix, err := parseRoutingPrefix(cidr)
		if err != nil {
			continue
		}

		distance, mostSpecific := 1, -1

		for advertised, advertisedDistance := range peer.RouteDistances {
			parent, parseErr := parseRoutingPrefix(advertised)
			if parseErr != nil || parent.Bits() > prefix.Bits() || !parent.Contains(prefix.Addr()) || parent.Bits() <= mostSpecific {
				continue
			}

			distance, mostSpecific = effectiveRouteDistance(advertisedDistance), parent.Bits()
		}

		key := prefix.String()
		peerName := peer.Name

		if slices.Contains(healthPrefixes, key) {
			// A failed session must not withdraw its own recovery probe.
			delete(entries, key)

			peerName = ""
		}

		before := len(entries[key].Nexthops)
		addPeerBPFEntries(entries, []string{key}, underlayIP, vni, ifindex, protocol, peerName, peer.InternalIPs)

		endpoint := entries[key]
		if len(endpoint.Nexthops) == before {
			continue
		}

		endpoint.Nexthops[len(endpoint.Nexthops)-1].RouteDistance = distance
		entries[key] = endpoint
	}
}

// selectUnderlayIP picks the peer's underlay IP matching the configured tunnel IP family.
func selectUnderlayIP(internalIPs []string, ipFamily string) net.IP {
	for _, ipStr := range internalIPs {
		ip := net.ParseIP(ipStr)
		if ip == nil {
			continue
		}

		if ipFamily == "IPv6" && ip.To4() == nil {
			return ip
		}

		if ipFamily == "IPv4" && ip.To4() != nil {
			return ip
		}
	}

	return nil
}

// resolveTunnelPeerTarget returns the tunnel ifindex and BPF protocol constant
// for a peer based on its tunnel protocol. The BPF program derives whether
// to call bpf_skb_set_tunnel_key from the protocol value (GENEVE/VXLAN/IPIP
// need it; WireGuard/None do not), so there is no separate set-key flag.
func resolveTunnelPeerTarget(protocol string, geneveIfIdx, ipipIfIdx, vxlanIfIdx, defaultIfIdx uint32, cfg *config) (uint32, uint32) {
	switch unboundednetv1alpha1.TunnelProtocol(protocol) {
	case unboundednetv1alpha1.TunnelProtocolIPIP:
		return ipipIfIdx, ebpfpkg.TunnelProtoIPIP
	case unboundednetv1alpha1.TunnelProtocolVXLAN:
		return vxlanIfIdx, ebpfpkg.TunnelProtoVXLAN
	case unboundednetv1alpha1.TunnelProtocolNone:
		// Direct routing: redirect to default route interface, no tunnel key.
		return defaultIfIdx, ebpfpkg.TunnelProtoNone
	default:
		// GENEVE or unset -- use GENEVE interface
		return geneveIfIdx, ebpfpkg.TunnelProtoGENEVE
	}
}

// collectSupernets gathers the CIDRs that need routes on unbounded0 to attract
// overlay traffic through the bridge for BPF interception.
// Includes site pod CIDR pools (supernets) and gateway routedCIDRs.
// Individual peer podCIDRs are only added when no pool supernet covers them.
// allGatewayPeers includes ALL gateway peers (GENEVE, VXLAN, and WG) so that
// cross-site supernet routes are created regardless of the tunnel protocol
// used for the gateway link.
func collectSupernets(state *wireGuardState, meshPeers []meshPeerInfo, gatewayPeers, allGatewayPeers []gatewayPeerInfo, extraSupernets []string, manageLocalPodRoutes bool) map[string]bool {
	supernets := make(map[string]bool)
	// Site pod CIDR assignment pools (supernets covering all node podCIDRs).
	if manageLocalPodRoutes {
		for _, cidr := range state.sitePodCIDRPools {
			supernets[cidr] = true
		}
	}
	// Gateway pool RoutedCidrs (cross-site supernets).
	for _, cidr := range state.sitePodCIDRs {
		supernets[cidr] = true
	}
	// Gateway peer routedCIDRs (remote site supernets advertised via gateways).
	// Use allGatewayPeers (all protocols) so cross-site routes are created
	// on unbounded0 even when the gateway link uses WireGuard.
	for _, gwPeer := range allGatewayPeers {
		for _, cidr := range gwPeer.RoutedCidrs {
			supernets[cidr] = true
		}
	}

	for _, cidr := range extraSupernets {
		supernets[cidr] = true
	}

	if !manageLocalPodRoutes {
		localPools := buildNormalizedCIDRSet(state.sitePodCIDRPools)
		for cidr := range supernets {
			if _, local := localPools[normalizeCIDR(cidr)]; local {
				delete(supernets, cidr)
			}
		}
	}
	// Remove the local node's own podCIDRs (those are handled by the bridge directly).
	for _, cidr := range state.nodePodCIDRs {
		delete(supernets, cidr)
	}
	// Only add individual peer podCIDRs if no existing supernet covers them.
	addIfUncovered := func(cidrStr string) {
		_, cidr, err := net.ParseCIDR(cidrStr)
		if err != nil {
			return
		}

		for sn := range supernets {
			_, snNet, err := net.ParseCIDR(sn)
			if err != nil {
				continue
			}

			if snNet.Contains(cidr.IP) {
				snOnes, _ := snNet.Mask.Size()

				cOnes, _ := cidr.Mask.Size()
				if snOnes <= cOnes {
					return // covered by a broader supernet
				}
			}
		}

		supernets[cidrStr] = true
	}

	for _, peer := range meshPeers {
		if peer.SkipPodCIDRRoutes {
			continue
		}

		for _, cidr := range peer.PodCIDRs {
			addIfUncovered(cidr)
		}
	}

	for _, peer := range allGatewayPeers {
		if peer.SkipPodCIDRRoutes {
			continue
		}

		for _, prefix := range gatewayHealthPrefixes(peer) {
			addIfUncovered(prefix)
		}
	}

	return supernets
}

var wireGuardBPFInterfaceByName = net.InterfaceByName

// addWireGuardPeersToBPFMap adds WireGuard peer CIDRs to the pending BPF
// entries so that traffic routed via unbounded0 is redirected to the WireGuard
// interface. WG peers use redirect-only (no set_tunnel_key) -- the WireGuard
// driver handles crypto routing via its own AllowedIPs.
func addWireGuardPeersToBPFMap(cfg *config, state *wireGuardState, wgMeshPeers []meshPeerInfo, wgGatewayPeers []gatewayPeerInfo) {
	if state.tunnelMap == nil {
		return
	}

	// Determine WG interface index. The mesh WG interface is wg<port>.
	wgIfName := wireGuardInterfaceName(cfg, cfg.WireGuardPort)

	wgIface, err := wireGuardBPFInterfaceByName(wgIfName)
	if err != nil {
		klog.V(2).Infof("eBPF: WG interface %s not found, skipping BPF map entries", wgIfName)
		return
	}

	wgIfIndex := uint32(wgIface.Index)

	state.mu.Lock()
	if state.pendingBPFEntries == nil {
		state.pendingBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)
	}

	if state.pendingDirectBPFEntries == nil {
		state.pendingDirectBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)
	}

	if state.pendingAssignmentBPFEntries == nil {
		state.pendingAssignmentBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)
	}

	// Add mesh WG peers -- redirect only, no tunnel key.
	for _, peer := range wgMeshPeers {
		if len(peer.InternalIPs) == 0 || len(peer.PodCIDRs) == 0 {
			continue
		}

		underlayIP := selectUnderlayIP(peer.InternalIPs, cfg.TunnelIPFamily)
		if underlayIP == nil {
			continue
		}

		peerIfIndex := wgIfIndex

		if peer.TransitPoolName != "" {
			link, linkErr := net.InterfaceByName(wireGuardInterfaceName(cfg, int(peer.TransitWireguardPort)))
			if linkErr != nil {
				continue
			}

			peerIfIndex = uint32(link.Index)
		}

		addMeshPeerBPFEntries(state.pendingBPFEntries, state.pendingDirectBPFEntries, state.pendingAssignmentBPFEntries, peer, underlayIP, 0, peerIfIndex, ebpfpkg.TunnelProtoWireGuard)
	}

	// Add gateway WG peers.
	for _, gwPeer := range wgGatewayPeers {
		if len(gwPeer.InternalIPs) == 0 {
			continue
		}

		underlayIP := selectUnderlayIP(gwPeer.InternalIPs, cfg.TunnelIPFamily)
		if underlayIP == nil {
			continue
		}

		if gwPeer.GatewayWireguardPort == 0 {
			continue
		}

		gwWgIfName := wireGuardInterfaceName(cfg, int(gwPeer.GatewayWireguardPort))

		gwIface, gwErr := net.InterfaceByName(gwWgIfName)
		if gwErr != nil {
			continue
		}

		gwIfIdx := uint32(gwIface.Index)

		allCIDRs := gatewayBPFPrefixes(gwPeer, state.siteRouting.localCIDRs)
		addGatewayBPFEntries(state.pendingBPFEntries, allCIDRs, gwPeer, underlayIP, 0, gwIfIdx, ebpfpkg.TunnelProtoWireGuard)
	}
	state.mu.Unlock()

	klog.V(2).Infof("eBPF: added %d WG mesh + %d WG gateway peers to BPF map (pending total: %d)",
		len(wgMeshPeers), len(wgGatewayPeers), len(state.pendingBPFEntries))
}

// reconcilePendingBPFEntries performs a single BPF map reconcile with all
// accumulated entries from GENEVE, VXLAN, and WireGuard config phases.
func reconcilePendingBPFEntries(state *wireGuardState) error {
	tm := state.tunnelMap
	if tm == nil {
		return nil
	}

	entries := takePendingBPFEntries(state)
	if err := state.reconcileTunnelMap(tm, entries); err != nil {
		return fmt.Errorf("reconcile primary BPF map: %w", err)
	}

	klog.V(2).Infof("eBPF: reconciled BPF map with %d total entries", len(entries))

	return nil
}

func (state *wireGuardState) reconcileTunnelMap(tm nodeTunnelMap, entries map[string]ebpfpkg.TunnelEndpoint) error {
	state.bpfHealthMu.Lock()
	defer state.bpfHealthMu.Unlock()

	if state.healthCheckManager != nil {
		withdrawn := state.healthCheckManager.WithdrawnPeers()

		for _, ep := range entries {
			for i, nh := range ep.Nexthops {
				if withdrawn[nh.PeerName] {
					ep.Nexthops[i].Healthy = false
				}
			}
		}
	}

	return tm.Reconcile(entries)
}

func takePendingBPFEntries(state *wireGuardState) map[string]ebpfpkg.TunnelEndpoint {
	state.mu.Lock()
	defer state.mu.Unlock()

	entries := state.pendingBPFEntries
	if entries == nil {
		entries = make(map[string]ebpfpkg.TunnelEndpoint)
	}
	// Resolve ownership after every protocol has contributed. More-specific
	// transit advertisements must not redirect a directly meshed PodCIDR.
	for cidr := range entries {
		prefix, err := netip.ParsePrefix(cidr)
		if err != nil {
			continue
		}

		for bits := prefix.Bits() - 1; bits >= 0; bits-- {
			parent := netip.PrefixFrom(prefix.Addr(), bits).Masked().String()
			if _, direct := state.pendingDirectBPFEntries[parent]; direct {
				delete(entries, cidr)
				break
			}
		}
	}

	for prefix, endpoint := range state.pendingDirectBPFEntries {
		entries[prefix] = endpoint
	}

	state.pendingBPFEntries = nil
	state.pendingDirectBPFEntries = nil

	return entries
}

// peerIfaceName returns the shared tunnel interface name for any gateway
// peer based on its tunnel protocol. All peers using the same protocol
// share one flow-based interface; the BPF program on unbounded0 selects
// the per-peer underlay endpoint from the LPM trie.
func peerIfaceName(cfg *config, gwPeer gatewayPeerInfo) string {
	switch gwPeer.TunnelProtocol {
	case "VXLAN":
		return cfg.VXLANInterfaceName
	case "IPIP":
		return cfg.IPIPInterfaceName
	default:
		return cfg.GeneveInterfaceName
	}
}

// wireGuardInterfaceName returns the per-port WireGuard interface name
// using the configured prefix.
func wireGuardInterfaceName(cfg *config, port int) string {
	return fmt.Sprintf("%s%d", cfg.WireGuardInterfacePrefix, port)
}

// isWireGuardInterface reports whether name belongs to the per-port
// WireGuard interface namespace (prefix + numeric port). It matches the
// pattern produced by wireGuardInterfaceName.
func isWireGuardInterface(cfg *config, name string) bool {
	return strings.HasPrefix(name, cfg.WireGuardInterfacePrefix)
}

// disableRPFilter sets rp_filter=0 on the given interface and on the "all"
// pseudo-interface. Decapsulated inbound packets arrive on the tunnel
// interface (geneve0, vxlan0, ipip0) with overlay source IPs, but overlay
// routes point to unbounded0. Both strict (1) and loose (2) rp_filter would
// drop these packets because the reverse path does not match the arrival
// interface. The kernel uses max(all, iface) for the effective rp_filter
// value, so both must be set to 0.
//
// The container's /proc/sys may be an overlay mount that accepts writes but
// does not propagate them to the real kernel sysctl. We write through
// /proc/1/root/proc/sys/ which accesses PID 1's root filesystem and the
// real procfs (requires hostPID: true on the pod).
func disableRPFilter(ifName string) {
	for _, iface := range []string{ifName, "all"} {
		path := filepath.Join("/proc/1/root/proc/sys/net/ipv4/conf", iface, "rp_filter")
		if err := os.WriteFile(path, []byte("0\n"), 0o644); err != nil {
			klog.Warningf("failed to disable rp_filter on %s: %v", iface, err)
			continue
		}
		// Verify the write took effect via the same path.
		if val, err := os.ReadFile(path); err == nil {
			v := strings.TrimSpace(string(val))
			if v != "0" {
				klog.Warningf("rp_filter on %s is %s after writing 0 -- write did not take effect", iface, v)
			} else {
				klog.V(2).Infof("disabled rp_filter on %s", iface)
			}
		}
	}
}

// using. This avoids leaving stale geneve0, vxlan0, or ipip0 interfaces
// when the tunnel protocol has been changed or when all peers use WireGuard.
func cleanupUnusedTunnelDevices(cfg *config, meshPeers []meshPeerInfo, gatewayPeers, wgGatewayPeers []gatewayPeerInfo, fwdMgr *unboundednetnetlink.ForwardManager, notrackMgr *unboundednetnetlink.NotrackManager) {
	usesGeneve := false
	usesVXLAN := false
	usesIPIP := false

	for _, p := range meshPeers {
		switch p.TunnelProtocol {
		case "GENEVE":
			usesGeneve = true
		case "VXLAN":
			usesVXLAN = true
		case "IPIP":
			usesIPIP = true
		}
	}

	for _, p := range gatewayPeers {
		switch p.TunnelProtocol {
		case "GENEVE":
			usesGeneve = true
		case "VXLAN":
			usesVXLAN = true
		case "IPIP":
			usesIPIP = true
		}
	}

	for _, p := range wgGatewayPeers {
		switch p.TunnelProtocol {
		case "GENEVE":
			usesGeneve = true
		case "VXLAN":
			usesVXLAN = true
		case "IPIP":
			usesIPIP = true
		}
	}

	type devInfo struct {
		name string
		used bool
	}

	devices := []devInfo{
		{cfg.GeneveInterfaceName, usesGeneve},
		{cfg.VXLANInterfaceName, usesVXLAN},
		{cfg.IPIPInterfaceName, usesIPIP},
	}
	for _, d := range devices {
		if d.used {
			continue
		}

		lm := unboundednetnetlink.NewLinkManager(d.name)
		if lm.Exists() {
			klog.Infof("eBPF: removing unused tunnel device %s (no peers use this protocol)", d.name)

			if err := lm.DeleteLink(); err != nil {
				klog.V(2).Infof("eBPF: failed to remove unused device %s: %v", d.name, err)
			}

			if fwdMgr != nil {
				fwdMgr.RemoveInterface(d.name)
			}

			if notrackMgr != nil {
				notrackMgr.RemoveInterface(d.name)
			}
		}
	}
}

// reapplyRPFilterOnActiveTunnels restores filtering and forwarding rules on
// active tunnel and native interfaces. Call it after cleanupUnusedTunnelDevices
// because deleting interfaces can reset rp_filter on remaining interfaces.
func reapplyRPFilterOnActiveTunnels(cfg *config, meshPeers []meshPeerInfo, gatewayPeers, wgGatewayPeers []gatewayPeerInfo, fwdMgr *unboundednetnetlink.ForwardManager, isGateway bool, notrackMgr *unboundednetnetlink.NotrackManager, nlCache *unboundednetnetlink.NetlinkCache) error {
	usesGeneve := false
	usesVXLAN := false
	usesIPIP := false
	usesNative := false

	for _, p := range meshPeers {
		switch p.TunnelProtocol {
		case "GENEVE":
			usesGeneve = true
		case "VXLAN":
			usesVXLAN = true
		case "IPIP":
			usesIPIP = true
		case "None":
			usesNative = true
		}
	}

	for _, p := range gatewayPeers {
		switch p.TunnelProtocol {
		case "GENEVE":
			usesGeneve = true
		case "VXLAN":
			usesVXLAN = true
		case "IPIP":
			usesIPIP = true
		case "None":
			usesNative = true
		}
	}

	for _, p := range wgGatewayPeers {
		switch p.TunnelProtocol {
		case "GENEVE":
			usesGeneve = true
		case "VXLAN":
			usesVXLAN = true
		case "IPIP":
			usesIPIP = true
		case "None":
			usesNative = true
		}
	}

	type devInfo struct {
		name string
		used bool
	}
	for _, d := range []devInfo{
		{cfg.GeneveInterfaceName, usesGeneve},
		{cfg.VXLANInterfaceName, usesVXLAN},
		{cfg.IPIPInterfaceName, usesIPIP},
	} {
		if d.used {
			disableRPFilter(d.name)

			if fwdMgr != nil {
				fwdMgr.EnsureInterface(d.name)
			}

			if isGateway && notrackMgr != nil {
				notrackMgr.EnsureInterface(d.name)
			}
		}
	}

	if fwdMgr == nil && notrackMgr == nil {
		return nil
	}

	native, _, err := unboundednetnetlink.DetectDefaultRouteInterfaceFromCache(nlCache)
	if err != nil && usesNative {
		return fmt.Errorf("detect native forwarding interface: %w", err)
	}

	if usesNative {
		disableRPFilter(native)
	}

	if fwdMgr != nil {
		var prefixes []string

		for _, peer := range meshPeers {
			if peer.TunnelProtocol == "None" {
				prefixes = append(prefixes, peer.PodCIDRs...)
				prefixes = append(prefixes, ipsToHostCIDRs(peer.InternalIPs)...)
			}
		}

		for _, peer := range append(append([]gatewayPeerInfo(nil), gatewayPeers...), wgGatewayPeers...) {
			if peer.TunnelProtocol == "None" {
				prefixes = append(prefixes, gatewayBPFPrefixes(peer, nil)...)
			}
		}

		if err := fwdMgr.ReconcileNativeInterface(native, dedupeStrings(prefixes)); err != nil {
			return fmt.Errorf("reconcile native forwarding: %w", err)
		}
	}

	// Native ingress and tunnel ingress must agree about transit conntrack,
	// or a tracked SYN followed by an untracked SYN-ACK makes ACKs INVALID.
	if notrackMgr != nil {
		if err := notrackMgr.ReconcileNativeInterface(native, usesNative && isGateway); err != nil {
			return fmt.Errorf("reconcile native notrack ingress: %w", err)
		}
	}

	return nil
}

// filterPeersByTunnelProtocol partitions mesh and gateway peer lists into
// WireGuard peers and shared-tunnel peers (GENEVE, VXLAN, IPIP, None, Auto,
// or empty). The shared-tunnel set is handled by configureTunnelPeers, which
// creates the matching geneve0/vxlan0/ipip0 interface for each protocol that
// has at least one peer.
func filterPeersByTunnelProtocol(meshPeers []meshPeerInfo, gatewayPeers []gatewayPeerInfo) (wgMesh []meshPeerInfo, wgGw []gatewayPeerInfo, tunnelMesh []meshPeerInfo, tunnelGw []gatewayPeerInfo) {
	for _, p := range meshPeers {
		if unboundednetv1alpha1.TunnelProtocol(p.TunnelProtocol) == unboundednetv1alpha1.TunnelProtocolWireGuard {
			wgMesh = append(wgMesh, p)
		} else {
			tunnelMesh = append(tunnelMesh, p)
		}
	}

	for _, p := range gatewayPeers {
		if unboundednetv1alpha1.TunnelProtocol(p.TunnelProtocol) == unboundednetv1alpha1.TunnelProtocolWireGuard {
			wgGw = append(wgGw, p)
		} else {
			tunnelGw = append(tunnelGw, p)
		}
	}

	return wgMesh, wgGw, tunnelMesh, tunnelGw
}

// cleanupStaleFlowBasedTunnels removes leftover flow-based GENEVE and
// VXLAN devices that belong to a previous agent run. A device is
// considered stale if it is flow-based AND its UDP port matches the
// port this agent is configured to use AND its name does not match the
// currently configured cfg.GeneveInterfaceName / cfg.VXLANInterfaceName.
// Without this sweep, renaming via --geneve-interface or --vxlan-interface
// would fail to fully take effect: the old device would remain bound to
// the configured port and would interfere with the new device, including
// the flow-based dispatch by the BPF program on unbounded0.
//
// CRITICAL: we deliberately key on the configured UDP port (Dport for
// GENEVE, Port for VXLAN). The whole motivation for letting operators
// rename our shared tunnel interfaces is so we can coexist with another
// local agent (for example a CNI like Cilium running in the same site)
// that may also be running flow-based GENEVE or VXLAN encap. Cilium-style
// overlay devices typically use a different UDP port than ours; matching
// on port keeps this sweep scoped to devices we ourselves created. Two
// agents on the same host that both choose the same port + flow-based
// configuration cannot coexist regardless -- only one device can own a
// given UDP port -- and renaming would not help that case anyway.
//
// IPIP is intentionally not swept here. The kernel IPIP "external mode"
// device exposes no port or other configuration field we can use to
// safely tell our device apart from another agent's. If an operator
// renames --ipip-interface, the previous IPIP device must be removed
// manually (typically `ip link del <old-name>`).
func cleanupStaleFlowBasedTunnels(cfg *config) {
	links, err := netlink.LinkList()
	if err != nil {
		klog.Warningf("eBPF: failed to list links for stale-tunnel sweep; stale GENEVE/VXLAN devices from a previous --geneve-interface / --vxlan-interface value will be left in place: %v", err)
		return
	}

	for _, link := range links {
		name := link.Attrs().Name

		var stale bool

		switch tl := link.(type) {
		case *netlink.Geneve:
			stale = tl.FlowBased && int(tl.Dport) == cfg.GenevePort && name != cfg.GeneveInterfaceName
		case *netlink.Vxlan:
			stale = tl.FlowBased && tl.Port == cfg.VXLANPort && name != cfg.VXLANInterfaceName
		}

		if !stale {
			continue
		}

		klog.Infof("eBPF: removing stale flow-based %s device %s (matches our configured port but not our configured name)", link.Type(), name)

		if err := netlink.LinkDel(link); err != nil {
			klog.Warningf("eBPF: failed to delete stale flow-based device %s: %v", name, err)
		}
	}
}
