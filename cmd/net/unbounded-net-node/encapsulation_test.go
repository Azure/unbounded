// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"testing"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
)

func ptrTunnelProto(t unboundednetv1alpha1.TunnelProtocol) *unboundednetv1alpha1.TunnelProtocol {
	return &t
}

func TestResolveSingleScope(t *testing.T) {
	// nil -> Auto
	if got := resolveSingleScope(nil); got != unboundednetv1alpha1.TunnelProtocolAuto {
		t.Errorf("expected Auto for nil, got %q", got)
	}
	// Auto -> Auto
	if got := resolveSingleScope(ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolAuto)); got != unboundednetv1alpha1.TunnelProtocolAuto {
		t.Errorf("expected Auto for explicit Auto, got %q", got)
	}
	// WireGuard -> WireGuard
	if got := resolveSingleScope(ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolWireGuard)); got != unboundednetv1alpha1.TunnelProtocolWireGuard {
		t.Errorf("expected WireGuard, got %q", got)
	}
	// GENEVE -> GENEVE
	if got := resolveSingleScope(ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolGENEVE)); got != unboundednetv1alpha1.TunnelProtocolGENEVE {
		t.Errorf("expected GENEVE, got %q", got)
	}
	// IPIP -> IPIP
	if got := resolveSingleScope(ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolIPIP)); got != unboundednetv1alpha1.TunnelProtocolIPIP {
		t.Errorf("expected IPIP, got %q", got)
	}
}

func TestResolveAutoTunnelProtocol(t *testing.T) {
	if got := resolveAutoTunnelProtocol(true, "WireGuard", "WireGuard"); got != unboundednetv1alpha1.TunnelProtocolWireGuard {
		t.Errorf("expected WireGuard for external IP, got %q", got)
	}
	// Default private preference is GENEVE
	if got := resolveAutoTunnelProtocol(false, "GENEVE", "WireGuard"); got != unboundednetv1alpha1.TunnelProtocolGENEVE {
		t.Errorf("expected GENEVE for internal IP with IPIP preference, got %q", got)
	}
	// GENEVE preference
	if got := resolveAutoTunnelProtocol(false, "GENEVE", "WireGuard"); got != unboundednetv1alpha1.TunnelProtocolGENEVE {
		t.Errorf("expected GENEVE for internal IP with GENEVE preference, got %q", got)
	}
	// Empty preference falls back to IPIP
	if got := resolveAutoTunnelProtocol(false, "", ""); got != unboundednetv1alpha1.TunnelProtocolGENEVE {
		t.Errorf("expected GENEVE for empty preference, got %q", got)
	}
}

func TestEffectiveTunnelProtocol(t *testing.T) {
	// Auto with external IP -> WireGuard (from ConfigMap default)
	got := effectiveTunnelProtocol(true, "GENEVE", "WireGuard", nil)
	if got != unboundednetv1alpha1.TunnelProtocolWireGuard {
		t.Errorf("expected WireGuard for Auto+external, got %q", got)
	}

	// Auto with internal IP -> GENEVE (from ConfigMap default)
	got = effectiveTunnelProtocol(false, "GENEVE", "WireGuard", nil)
	if got != unboundednetv1alpha1.TunnelProtocolGENEVE {
		t.Errorf("expected GENEVE for Auto+internal, got %q", got)
	}

	// Explicit GENEVE on the governing CRD overrides Auto
	got = effectiveTunnelProtocol(true, "GENEVE", "WireGuard", ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolGENEVE))
	if got != unboundednetv1alpha1.TunnelProtocolGENEVE {
		t.Errorf("expected GENEVE for explicit GENEVE scope, got %q", got)
	}

	// Explicit WireGuard on the governing CRD
	got = effectiveTunnelProtocol(false, "GENEVE", "WireGuard", ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolWireGuard))
	if got != unboundednetv1alpha1.TunnelProtocolWireGuard {
		t.Errorf("expected WireGuard for explicit WireGuard scope, got %q", got)
	}

	// Explicit IPIP on the governing CRD
	got = effectiveTunnelProtocol(false, "GENEVE", "WireGuard", ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolIPIP))
	if got != unboundednetv1alpha1.TunnelProtocolIPIP {
		t.Errorf("expected GENEVE for explicit IPIP scope, got %q", got)
	}

	// Auto scope (explicitly set) -> falls through to ConfigMap
	got = effectiveTunnelProtocol(false, "GENEVE", "WireGuard", ptrTunnelProto(unboundednetv1alpha1.TunnelProtocolAuto))
	if got != unboundednetv1alpha1.TunnelProtocolGENEVE {
		t.Errorf("expected GENEVE for explicit Auto scope, got %q", got)
	}
}

// TestResolveTunnelProtocolsOnPeers_GatewayMixedPoolTypes verifies that
// cross-site gateway peers use WireGuard when either the local or remote pool
// is External.
func TestResolveTunnelProtocolsOnPeers_GatewayMixedPoolTypes(t *testing.T) {
	tests := []struct {
		name                string
		localPoolIsExternal bool
		remotePoolType      string
		remoteSite          string
		networkPeered       bool
		wantProtocol        string
	}{
		{
			name:                "External-to-External cross-site uses WireGuard",
			localPoolIsExternal: true,
			remotePoolType:      "External",
			remoteSite:          "remote",
			wantProtocol:        "WireGuard",
		},
		{
			name:                "External-to-Internal cross-site uses WireGuard",
			localPoolIsExternal: true,
			remotePoolType:      "Internal",
			remoteSite:          "remote",
			wantProtocol:        "WireGuard",
		},
		{
			name:                "Internal-to-External cross-site uses WireGuard",
			localPoolIsExternal: false,
			remotePoolType:      "External",
			remoteSite:          "remote",
			wantProtocol:        "WireGuard",
		},
		{
			name:                "Internal-to-Internal cross-site uses GENEVE",
			localPoolIsExternal: false,
			remotePoolType:      "Internal",
			remoteSite:          "remote",
			wantProtocol:        "GENEVE",
		},
		{
			name:                "External-to-Internal same-site uses GENEVE",
			localPoolIsExternal: true,
			remotePoolType:      "Internal",
			remoteSite:          "local",
			wantProtocol:        "GENEVE",
		},
		{
			name:                "External-to-Internal network-peered uses GENEVE",
			localPoolIsExternal: true,
			remotePoolType:      "Internal",
			remoteSite:          "peered",
			networkPeered:       true,
			wantProtocol:        "GENEVE",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			gw := []gatewayPeerInfo{{
				Name:     "test-gw",
				SiteName: tt.remoteSite,
				PoolName: "test-pool",
				PoolType: tt.remotePoolType,
			}}

			networkPeeredSites := map[string]bool{}
			if tt.networkPeered {
				networkPeeredSites[tt.remoteSite] = true
			}

			resolveTunnelProtocolsOnPeers(
				nil, gw, "local",
				map[string]bool{}, networkPeeredSites,
				true, tt.localPoolIsExternal, nil,
				"GENEVE", "WireGuard",
				nil, nil, nil, nil,
			)

			if gw[0].TunnelProtocol != tt.wantProtocol {
				t.Errorf("got %q, want %q", gw[0].TunnelProtocol, tt.wantProtocol)
			}
		})
	}
}

func TestAssignmentAutoTransportMatchesBothDirections(t *testing.T) {
	t.Parallel()

	for _, scope := range []string{"", "Auto"} {
		for _, tc := range []struct {
			name          string
			poolType      string
			peered        bool
			networkPeered bool
			sameSite      bool
			want          string
		}{
			{"Internal without peering", "Internal", false, false, false, "GENEVE"},
			{"External without peering", "External", false, false, false, "WireGuard"},
			{"External with Site peering", "External", true, false, false, "WireGuard"},
			{"External with network peering", "External", false, true, false, "GENEVE"},
			{"same-Site fallback", "Internal", false, false, true, "VXLAN"},
		} {
			t.Run(scope+"/"+tc.name, func(t *testing.T) {
				workerSite, gatewaySite := "worker", "hub"
				if tc.sameSite {
					workerSite = gatewaySite
				}

				assignments := map[string]string{workerSite + "|pool": scope}
				sites := map[string]string{gatewaySite: "VXLAN"}
				downlink := []meshPeerInfo{{
					Name: "worker/assignment/pool", SiteName: workerSite, TransitPoolName: "pool", TransitPoolType: tc.poolType,
				}}
				resolveTunnelProtocolsOnPeers(downlink, nil, gatewaySite,
					map[string]bool{workerSite: tc.peered}, map[string]bool{workerSite: tc.networkPeered},
					true, tc.poolType == "External", []string{"pool"}, "GENEVE", "WireGuard", sites, nil, assignments, nil)
				uplink := []gatewayPeerInfo{{Name: "gateway/transit/pool", SiteName: gatewaySite, PoolName: "pool", PoolType: tc.poolType}}
				resolveTunnelProtocolsOnPeers(nil, uplink, workerSite,
					map[string]bool{gatewaySite: tc.peered}, map[string]bool{gatewaySite: tc.networkPeered},
					false, false, nil, "GENEVE", "WireGuard", sites, nil, assignments, nil)

				if downlink[0].TunnelProtocol != tc.want || uplink[0].TunnelProtocol != tc.want {
					t.Fatalf("assignment transports differ: downlink=%s uplink=%s want=%s", downlink[0].TunnelProtocol, uplink[0].TunnelProtocol, tc.want)
				}
			})
		}
	}
}

// TestResolveTunnelProtocolsOnPeers_GatewayMeshSGPAScope verifies that gateway
// assignment downlinks use their assignment scope without changing the
// ordinary mesh link, including when both links use WireGuard.
func TestResolveTunnelProtocolsOnPeers_GatewayMeshSGPAScope(t *testing.T) {
	tests := []struct {
		name         string
		siteTunnel   string // Site tunnelProtocol
		sgpaTunnel   string // SGPA tunnelProtocol (keyed as "s6|s6intgw1")
		wantProtocol string
	}{
		{
			name:         "SGPA overrides Site for gateway mesh peers",
			siteTunnel:   "VXLAN",
			sgpaTunnel:   "GENEVE",
			wantProtocol: "GENEVE",
		},
		{
			name:         "SGPA nil falls through to Site",
			siteTunnel:   "VXLAN",
			sgpaTunnel:   "",
			wantProtocol: "VXLAN",
		},
		{
			name:         "SGPA explicit WireGuard wins",
			siteTunnel:   "GENEVE",
			sgpaTunnel:   "WireGuard",
			wantProtocol: "WireGuard",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mesh := []meshPeerInfo{{
				Name:            "user-node",
				SiteName:        "s6",
				TransitPoolName: "s6intgw1",
			}, {
				Name:     "user-node-mesh",
				SiteName: "s6",
			}}
			siteTunnelProtos := map[string]string{"s6": tt.siteTunnel}

			assignmentPoolTunnelProtos := map[string]string{}
			if tt.sgpaTunnel != "" {
				assignmentPoolTunnelProtos["s6|s6intgw1"] = tt.sgpaTunnel
			}

			resolveTunnelProtocolsOnPeers(
				mesh, nil, "s6",
				map[string]bool{}, map[string]bool{},
				true, false, []string{"s6intgw1"},
				"GENEVE", "WireGuard",
				siteTunnelProtos, nil, assignmentPoolTunnelProtos, nil,
			)

			if mesh[0].TunnelProtocol != tt.wantProtocol {
				t.Errorf("got %q, want %q", mesh[0].TunnelProtocol, tt.wantProtocol)
			}

			if mesh[1].TunnelProtocol != tt.siteTunnel {
				t.Errorf("ordinary mesh got %q, want Site protocol %q", mesh[1].TunnelProtocol, tt.siteTunnel)
			}
		})
	}

	// Non-gateway nodes still use the Site scope for same-site mesh peers
	t.Run("Non-gateway uses Site scope", func(t *testing.T) {
		mesh := []meshPeerInfo{{Name: "peer", SiteName: "s6"}}
		resolveTunnelProtocolsOnPeers(
			mesh, nil, "s6",
			map[string]bool{}, map[string]bool{},
			false, false, nil,
			"GENEVE", "WireGuard",
			map[string]string{"s6": "VXLAN"}, nil, nil, nil,
		)

		if mesh[0].TunnelProtocol != "VXLAN" {
			t.Errorf("non-gateway should use Site scope: got %q, want VXLAN", mesh[0].TunnelProtocol)
		}
	})
}

// TestResolveTunnelProtocolsOnPeers_CrossCloudPrivateUnderlay covers the
// managed-interconnect topology: two sites in different clouds joined by a
// private, provider-managed L3 path (for example Azure Multicloud Interconnect,
// a DIY ExpressRoute plus Direct Connect stitch, or a site-to-site VPN).
//
// Unbounded never provisions that underlay. A SitePeering naming both sites is
// the operator's assertion that it exists, and the only thing the node agent
// derives from it is that the link is not an internet link: usesExternal is
// false, so Auto stops forcing WireGuard and the peering's tunnelProtocol is
// honored. That is what makes every underlying transport interchangeable here.
func TestResolveTunnelProtocolsOnPeers_CrossCloudPrivateUnderlay(t *testing.T) {
	const (
		localSite  = "azure-eastus"
		remoteSite = "aws-us-east-1"
	)

	tests := []struct {
		name string
		// meshNodes true puts the remote site in peeredSites as well as
		// networkPeeredSites; false puts it only in networkPeeredSites.
		// The SitePeering tunnelProtocol is still collected either way,
		// matching production.
		meshNodes bool
		// peeringTunnel is SitePeering.spec.tunnelProtocol, "" meaning unset.
		peeringTunnel string
		wantProtocol  string
	}{
		{
			// The recommended configuration: the interconnect already applies
			// MACsec at the link layer, so IPIP avoids paying for WireGuard
			// encryption a second time.
			name:          "meshNodes with explicit IPIP is honored",
			meshNodes:     true,
			peeringTunnel: "IPIP",
			wantProtocol:  "IPIP",
		},
		{
			// Unset means Auto, and Auto over a private underlay resolves to
			// preferredPrivateNetworkEncapsulation rather than WireGuard.
			name:          "meshNodes unset peering falls back to the private default",
			meshNodes:     true,
			peeringTunnel: "",
			wantProtocol:  "GENEVE",
		},
		{
			// Security-wins is still available: an operator who does not trust
			// the provider's encryption can demand WireGuard explicitly.
			name:          "meshNodes explicit WireGuard still wins",
			meshNodes:     true,
			peeringTunnel: "WireGuard",
			wantProtocol:  "WireGuard",
		},
		{
			// With meshNodes false the sites are network-peered but nodes do
			// not mesh. The SitePeering's explicit IPIP is still collected in
			// peeringSiteTunnelProtos, but no SitePeering scope applies to
			// this mesh peer, so it resolves through Auto and ignores the
			// override. It must not become WireGuard either: the site is still
			// reachable on internal IPs across the interconnect.
			name:          "network-peered without node mesh ignores peering protocol and is not an internet link",
			meshNodes:     false,
			peeringTunnel: "IPIP",
			wantProtocol:  "GENEVE",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mesh := []meshPeerInfo{{Name: "aws-node-1", SiteName: remoteSite}}

			peeredSites := map[string]bool{localSite: true}
			networkPeeredSites := map[string]bool{localSite: true, remoteSite: true}

			peeringSiteTunnelProtos := map[string]string{}
			if tt.peeringTunnel != "" {
				peeringSiteTunnelProtos[remoteSite] = tt.peeringTunnel
			}

			if tt.meshNodes {
				peeredSites[remoteSite] = true
			}

			resolveTunnelProtocolsOnPeers(
				mesh, nil, localSite,
				peeredSites, networkPeeredSites,
				false, false, nil,
				"GENEVE", "WireGuard",
				nil, peeringSiteTunnelProtos, nil, nil,
			)

			if mesh[0].TunnelProtocol != tt.wantProtocol {
				t.Errorf("cross-cloud mesh peer: got %q, want %q", mesh[0].TunnelProtocol, tt.wantProtocol)
			}
		})
	}

	// Control: without any SitePeering the same cross-cloud peer is an internet
	// link and Auto must force WireGuard. This is the line the SitePeering
	// moves, and it is the whole reason declaring one is required.
	t.Run("no SitePeering means the cross-cloud link forces WireGuard", func(t *testing.T) {
		mesh := []meshPeerInfo{{Name: "aws-node-1", SiteName: remoteSite}}

		resolveTunnelProtocolsOnPeers(
			mesh, nil, localSite,
			map[string]bool{localSite: true}, map[string]bool{localSite: true},
			false, false, nil,
			"GENEVE", "WireGuard",
			nil, nil, nil, nil,
		)

		if mesh[0].TunnelProtocol != "WireGuard" {
			t.Errorf("unpeered cross-cloud peer: got %q, want WireGuard", mesh[0].TunnelProtocol)
		}
	})
}
