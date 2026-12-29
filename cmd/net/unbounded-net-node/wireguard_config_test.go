// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"errors"
	"testing"

	"github.com/vishvananda/netlink"
	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	unboundednetnetlink "github.com/Azure/unbounded/cmd/net/internal/netlink"
)

func TestGatewaySetupFailureIsReturned(t *testing.T) {
	originalEnsureMesh := ensureMeshWireGuardInterface
	originalEnsureMeshMTU := ensureMeshWireGuardMTU
	originalSyncMesh := syncMeshWireGuardAddresses
	originalBringMeshUp := bringMeshWireGuardLinkUp
	originalEnsureGateway := ensureGatewayWireGuardInterface
	originalEnsureGatewayMTU := ensureGatewayWireGuardMTU
	originalNewManager := newGatewayWireGuardManager
	originalSyncGateway := syncGatewayWireGuardAddresses
	originalBringGatewayUp := bringGatewayWireGuardLinkUp

	t.Cleanup(func() {
		ensureMeshWireGuardInterface = originalEnsureMesh
		ensureMeshWireGuardMTU = originalEnsureMeshMTU
		syncMeshWireGuardAddresses = originalSyncMesh
		bringMeshWireGuardLinkUp = originalBringMeshUp
		ensureGatewayWireGuardInterface = originalEnsureGateway
		ensureGatewayWireGuardMTU = originalEnsureGatewayMTU
		newGatewayWireGuardManager = originalNewManager
		syncGatewayWireGuardAddresses = originalSyncGateway
		bringGatewayWireGuardLinkUp = originalBringGatewayUp
	})

	privateKey, err := wgtypes.GeneratePrivateKey()
	if err != nil {
		t.Fatal(err)
	}

	peerKey, err := wgtypes.GeneratePrivateKey()
	if err != nil {
		t.Fatal(err)
	}

	gatewayKey, err := wgtypes.GeneratePrivateKey()
	if err != nil {
		t.Fatal(err)
	}

	injected := errors.New("gateway setup failed")

	for _, test := range []struct {
		name  string
		setup func(*gatewayPeerInfo)
	}{
		{name: "missing port", setup: func(peer *gatewayPeerInfo) { peer.GatewayWireguardPort = 0 }},
		{name: "ensure interface", setup: func(*gatewayPeerInfo) {
			ensureGatewayWireGuardInterface = func(*unboundednetnetlink.LinkManager) error { return injected }
		}},
		{name: "manager", setup: func(*gatewayPeerInfo) {
			newGatewayWireGuardManager = func(string) (*unboundednetnetlink.WireGuardManager, error) { return nil, injected }
		}},
		{name: "configure", setup: func(*gatewayPeerInfo) {
			newGatewayWireGuardManager = func(iface string) (*unboundednetnetlink.WireGuardManager, error) {
				client := &reconcileWireGuardClient{device: &wgtypes.Device{Name: iface}, deviceErr: injected}

				return unboundednetnetlink.NewWireGuardManagerWithClient(iface, client), nil
			}
		}},
		{name: "sync addresses", setup: func(*gatewayPeerInfo) {
			syncGatewayWireGuardAddresses = func(*unboundednetnetlink.LinkManager, []string) error { return injected }
		}},
		{name: "bring up", setup: func(*gatewayPeerInfo) {
			bringGatewayWireGuardLinkUp = func(*unboundednetnetlink.LinkManager) error { return injected }
		}},
	} {
		t.Run(test.name, func(t *testing.T) {
			ensureMeshWireGuardInterface = func(*unboundednetnetlink.LinkManager) error { return nil }
			ensureMeshWireGuardMTU = func(*unboundednetnetlink.LinkManager, int) error { return nil }
			syncMeshWireGuardAddresses = func(*unboundednetnetlink.LinkManager, []string) error { return nil }
			bringMeshWireGuardLinkUp = func(*unboundednetnetlink.LinkManager) error { return nil }
			ensureGatewayWireGuardInterface = func(*unboundednetnetlink.LinkManager) error { return nil }
			ensureGatewayWireGuardMTU = func(*unboundednetnetlink.LinkManager, int) error { return nil }
			syncGatewayWireGuardAddresses = func(*unboundednetnetlink.LinkManager, []string) error { return nil }
			bringGatewayWireGuardLinkUp = func(*unboundednetnetlink.LinkManager) error { return nil }

			meshClient := &reconcileWireGuardClient{device: &wgtypes.Device{Name: "wg51820"}}
			meshManager := unboundednetnetlink.NewWireGuardManagerWithClient("wg51820", meshClient)
			state := &wireGuardState{
				linkManager:                unboundednetnetlink.NewLinkManager("wg51820"),
				wireguardManager:           meshManager,
				nodePodCIDRs:               []string{"10.244.1.0/24"},
				gatewayNames:               make(map[string]string),
				gatewaySiteNames:           make(map[string]string),
				meshPeerHealthCheckEnabled: make(map[string]bool),
			}
			peer := gatewayPeerInfo{
				Name: "gateway", SiteName: "remote", PoolName: "pool", PoolType: "External",
				WireGuardPublicKey: gatewayKey.PublicKey().String(), GatewayWireguardPort: 51821,
				InternalIPs: []string{"10.0.0.2"}, ExternalIPs: []string{"192.0.2.2"}, PodCIDRs: []string{"10.244.2.0/24"},
			}
			meshPeer := meshPeerInfo{
				Name: "peer", SiteName: "local", WireGuardPublicKey: peerKey.PublicKey().String(),
				InternalIPs: []string{"10.0.0.1"}, PodCIDRs: []string{"10.244.1.0/24"},
			}

			newGatewayWireGuardManager = func(iface string) (*unboundednetnetlink.WireGuardManager, error) {
				return unboundednetnetlink.NewWireGuardManagerWithClient(iface, &reconcileWireGuardClient{device: &wgtypes.Device{Name: iface}}), nil
			}

			test.setup(&peer)

			err := configureWireGuard(t.Context(), &config{WireGuardPort: 51820, WireGuardInterfacePrefix: "wg"}, privateKey.String(),
				[]meshPeerInfo{meshPeer}, []gatewayPeerInfo{peer}, "local", map[string]bool{"local": true}, nil, nil,
				nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, state, nil)
			if err == nil {
				t.Fatal("gateway setup error was hidden")
			}
		})
	}
}

func TestWireGuardTeardownFailureRetainsGatewayGeneration(t *testing.T) {
	originalList, originalDelete := listWireGuardLinks, deleteWireGuardLink

	t.Cleanup(func() {
		listWireGuardLinks, deleteWireGuardLink = originalList, originalDelete
	})

	cfg := &config{WireGuardInterfacePrefix: "retiretestwg", WireGuardPort: 51820}
	state := &wireGuardState{
		linkManager:  unboundednetnetlink.NewLinkManager("no-such-test-wg"),
		gatewayNames: map[string]string{"retiretestwg51821": "old-gateway"},
	}
	injected := errors.New("injected teardown failure")

	for _, mode := range []string{"list", "delete"} {
		t.Run(mode, func(t *testing.T) {
			lifecycle := newGatewayInformerLifecycle(newGatewayLifecycleClient(), 0)
			t.Cleanup(lifecycle.close)

			snapshot, _, err := lifecycle.prepare(t.Context(), true)
			if err != nil {
				t.Fatal(err)
			}

			lifecycle.setRequired(false)

			cleanupFails := true
			listWireGuardLinks = func() ([]netlink.Link, error) {
				if cleanupFails && mode == "list" {
					return nil, injected
				}

				return []netlink.Link{&netlink.GenericLink{LinkAttrs: netlink.LinkAttrs{Name: "retiretestwg51821"}, LinkType: "wireguard"}}, nil
			}
			deleteWireGuardLink = func(netlink.Link) error {
				if cleanupFails {
					return injected
				}

				return nil
			}

			reconcile := func() error {
				err := configureWireGuard(t.Context(), cfg, "", nil, nil, "local", nil, nil, nil,
					nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, state, nil)
				if err == nil {
					lifecycle.retire(snapshot.generation)
				}

				return err
			}
			if err := reconcile(); !errors.Is(err, injected) {
				t.Fatalf("cleanup swallowed failure: %v", err)
			}

			if got := lifecycle.snapshot(); !got.available || got.generation != snapshot.generation {
				t.Fatal("failed cleanup retired synchronized caches")
			}

			if ready, _ := lifecycle.readiness(); ready {
				t.Fatal("failed cleanup marked retirement ready")
			}

			cleanupFails = false

			if err := reconcile(); err != nil {
				t.Fatal(err)
			}

			if lifecycle.snapshot().available {
				t.Fatal("successful cleanup retained caches")
			}
		})
	}
}
