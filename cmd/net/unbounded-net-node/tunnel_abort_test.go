// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"errors"
	"net"
	"reflect"
	"testing"

	"github.com/vishvananda/netlink"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/tools/cache"

	netv1 "github.com/Azure/unbounded/api/net/v1alpha1"
	ebpfpkg "github.com/Azure/unbounded/cmd/net/internal/ebpf"
	"github.com/Azure/unbounded/cmd/net/internal/healthcheck"
	netlinkpkg "github.com/Azure/unbounded/cmd/net/internal/netlink"
)

type passTunnelMap struct {
	recordingTunnelMap
	writes int
	closed bool
}

func (m *passTunnelMap) Reconcile(entries map[string]ebpfpkg.TunnelEndpoint) error {
	m.writes++
	return m.recordingTunnelMap.Reconcile(entries)
}

func (m *passTunnelMap) Close() error {
	m.closed = true
	return nil
}

func (m *passTunnelMap) RefreshNativeNexthops() error { return nil }

type tunnelPassFixture struct {
	*poolPeeringProtocolFixture
	cfg         *config
	slices      cache.SharedIndexInformer
	primary     passTunnelMap
	sharedCalls int
	sharedIndex uint32
	ruleLists   int
	fail        error
	partial     bool
	assignment  bool
}

func newTunnelPassFixture(t *testing.T, gateway bool) *tunnelPassFixture {
	t.Helper()

	f := &tunnelPassFixture{
		poolPeeringProtocolFixture: newPoolPeeringProtocolFixture(t, gateway),
		cfg: &config{
			NodeName: "self", GeneveInterfaceName: "test-geneve", MTU: 576,
			WireGuardPort: 51820, WireGuardInterfacePrefix: "test-wg", TunnelIPFamily: "IPv4",
		},
		slices:      newInformerWithObjects(),
		sharedIndex: 8,
	}
	// Never run MTU or link cleanup against a live dataplane. The shared
	// peers use None so no tunnel device needs rp_filter changes.
	links, err := net.Interfaces()
	if err != nil {
		t.Fatal(err)
	}

	for _, link := range links {
		if link.Name == unbounded0DeviceName || link.Name == assignmentReturnDeviceName || link.Name == f.cfg.GeneveInterfaceName {
			t.Skipf("dataplane device %s is present", link.Name)
		}
	}

	f.state.tunnelMap = &f.primary
	empty := newInformerWithObjects()
	peerings := newInformerWithObjects(toUnstructured(t, &netv1.SitePeering{
		ObjectMeta: metav1.ObjectMeta{Name: "mesh"},
		Spec:       netv1.SitePeeringSpec{Sites: []string{"local", "wg"}, TunnelProtocol: new(netv1.TunnelProtocolWireGuard)},
	}))
	f.update = func() error {
		return updateWireGuardFromSlices(t.Context(), f.dynamicClient, f.sites, f.slices, f.pools, f.nodes,
			peerings, empty, empty, f.cfg, "local", "priv", "pub-self", true, f.state)
	}

	shared, lookup := configureTunnelPeersFunc, wireGuardBPFInterfaceByName
	list, add, del := assignmentRuleList, assignmentRuleAdd, assignmentRuleDel
	verify := verifyActiveTunnelMTUsFunc

	t.Cleanup(func() {
		configureTunnelPeersFunc, wireGuardBPFInterfaceByName = shared, lookup
		assignmentRuleList, assignmentRuleAdd, assignmentRuleDel = list, add, del
		verifyActiveTunnelMTUsFunc = verify
	})

	verifyActiveTunnelMTUsFunc = func(*config, int, []meshPeerInfo, []gatewayPeerInfo) error { return nil }
	assignmentRuleList = func(int) ([]netlink.Rule, error) {
		f.ruleLists++
		return nil, nil
	}
	assignmentRuleAdd = func(*netlink.Rule) error { return nil }
	assignmentRuleDel = func(*netlink.Rule) error { return nil }
	wireGuardBPFInterfaceByName = func(name string) (*net.Interface, error) {
		// The mesh interface is removed along with its last peer.
		if len(f.mesh) == 0 {
			return nil, errors.New("no WireGuard mesh interface")
		}

		return &net.Interface{Name: name, Index: 7}, nil
	}
	f.configureState = func(state *wireGuardState) {
		// WireGuard prepares return routes before either BPF map is reconciled.
		if f.fail != nil {
			if prefixes := assignmentReturnPrefixes(state.pendingAssignmentBPFEntries, f.mesh); len(prefixes) != 0 {
				t.Errorf("incomplete assignment prefixes reached WireGuard route setup: %v", prefixes)
			}
		}
	}
	configureTunnelPeersFunc = func(_ context.Context, _ *config, mesh []meshPeerInfo, _ []gatewayPeerInfo,
		_ string, _, _ map[string]bool, _, _, _, _, _ map[string]string, _, _, _, _, _ map[string]int,
		state *wireGuardState, _ map[string]healthcheck.HealthCheckSettings,
	) ([]netlinkpkg.DesiredRoute, map[string]bool, error) {
		f.sharedCalls++

		if len(state.pendingBPFEntries)+len(state.pendingDirectBPFEntries)+len(state.pendingAssignmentBPFEntries) != 0 {
			t.Error("previous pass leaked pending entries into shared tunnel setup")
		}

		if f.fail != nil {
			if f.partial {
				state.pendingBPFEntries = map[string]ebpfpkg.TunnelEndpoint{"192.0.2.0/24": {}}
				state.pendingDirectBPFEntries = map[string]ebpfpkg.TunnelEndpoint{"192.0.2.1/32": {}}
			}

			if f.assignment {
				state.pendingAssignmentBPFEntries = map[string]ebpfpkg.TunnelEndpoint{"203.0.113.0/24": {}}
			}

			return nil, nil, f.fail
		}

		state.pendingBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)
		state.pendingDirectBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)
		state.pendingAssignmentBPFEntries = make(map[string]ebpfpkg.TunnelEndpoint)

		for _, peer := range mesh {
			addMeshPeerBPFEntries(state.pendingBPFEntries, state.pendingDirectBPFEntries, state.pendingAssignmentBPFEntries,
				peer, net.ParseIP(peer.InternalIPs[0]), 0, f.sharedIndex, ebpfpkg.TunnelProtoNone)
		}

		return nil, nil, nil
	}

	return f
}

func (f *tunnelPassFixture) addPeer(t *testing.T, site, ip, cidr string) {
	t.Helper()

	slice := &netv1.SiteNodeSlice{
		ObjectMeta: metav1.ObjectMeta{Name: site}, SiteName: site,
		Nodes: []netv1.NodeInfo{{
			Name: site, WireGuardPublicKey: "pub-" + site, InternalIPs: []string{ip}, PodCIDRs: []string{cidr},
		}},
	}
	if err := f.slices.GetStore().Add(toUnstructured(t, slice)); err != nil {
		t.Fatal(err)
	}
}

func (f *tunnelPassFixture) program(t *testing.T, wg bool) {
	t.Helper()

	f.addPeer(t, "local", "10.0.0.4", "10.244.4.0/24")

	if wg {
		f.addPeer(t, "wg", "10.0.0.5", "10.244.5.0/24")
	}

	if err := f.update(); err != nil {
		t.Fatal(err)
	}

	if f.sharedCalls != 1 || f.primary.writes != 1 || len(f.primary.entries["10.244.4.0/24"].Nexthops) != 1 {
		t.Fatalf("shared peer not programmed: %+v", f.primary.entries)
	}

	if wg {
		checkWireGuardPeer(t, &f.primary)
	}
}

func checkWireGuardPeer(t *testing.T, m *passTunnelMap) {
	t.Helper()

	hops := m.entries["10.244.5.0/24"].Nexthops
	if len(hops) != 1 || hops[0].Protocol != ebpfpkg.TunnelProtoWireGuard || hops[0].IfIndex != 7 {
		t.Fatalf("missing WireGuard contribution: %+v", m.entries)
	}
}

func TestAbortedSharedTunnelPassPreservesBPFState(t *testing.T) {
	for _, tc := range []struct {
		name       string
		gateway    bool
		wg         bool
		partial    bool
		assignment bool
	}{
		{name: "empty"},
		{name: "WireGuard rebuilds nil", wg: true},
		{name: "partial plus WireGuard", wg: true, partial: true},
		{name: "partial assignment", partial: true, assignment: true},
		{name: "gateway", gateway: true, wg: true, partial: true},
		{name: "gateway partial assignment", gateway: true, wg: true, partial: true, assignment: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newTunnelPassFixture(t, tc.gateway)
			client := fakeGatewayDynamic(toUnstructured(t, &netv1.GatewayPoolNode{ObjectMeta: metav1.ObjectMeta{Name: "self"}}))
			f.dynamicClient = client
			f.program(t, tc.wg)

			if tc.gateway && len(client.Actions()) == 0 {
				t.Fatal("healthy gateway did not publish")
			}

			client.ClearActions()

			want := f.primary.entries
			returns := &passTunnelMap{}
			returns.entries = map[string]ebpfpkg.TunnelEndpoint{"198.51.100.0/24": {}}
			f.state.assignmentTunnelMap = returns
			ruleLists := f.ruleLists
			f.fail = errors.New("shared tunnel setup failed")
			f.partial = tc.partial
			f.assignment = tc.assignment
			f.state.dataplaneDirty = true

			if err := f.update(); !errors.Is(err, f.fail) {
				t.Errorf("expected shared tunnel error, got %v", err)
			}

			if f.primary.writes != 1 || f.primary.closed || f.state.tunnelMap != &f.primary {
				t.Errorf("aborted pass replaced primary map: writes=%d entries=%v", f.primary.writes-1, f.primary.entries)
			}

			if returns.closed || returns.writes != 0 || f.state.assignmentTunnelMap != returns || f.ruleLists != ruleLists {
				t.Errorf("aborted pass changed assignment returns: closed=%t writes=%d rule lists=%d", returns.closed, returns.writes, f.ruleLists-ruleLists)
			}

			if len(client.Actions()) != 0 || !f.state.dataplaneDirty || f.state.reconcileCount != 1 {
				t.Errorf("aborted pass published or committed: actions=%d dirty=%t count=%d", len(client.Actions()), f.state.dataplaneDirty, f.state.reconcileCount)
			}

			if tc.partial {
				f.fail = nil
				if err := f.update(); err != nil || !reflect.DeepEqual(f.primary.entries, want) || f.sharedCalls != 3 || f.primary.writes != 2 {
					t.Errorf("fresh pass after partial setup: err=%v calls=%d writes=%d entries=%v", err, f.sharedCalls, f.primary.writes, f.primary.entries)
				}
			}
		})
	}
}

func TestAbortedSharedTunnelPassRetriesOnNextPass(t *testing.T) {
	f := newTunnelPassFixture(t, false)
	// Use one slice so informer iteration order cannot trigger a spurious topology change.
	f.program(t, false)
	f.fail = errors.New("transient shared tunnel failure")
	f.partial = true
	f.state.dataplaneDirty = true

	if err := f.update(); !errors.Is(err, f.fail) || !f.state.dataplaneDirty || f.state.reconcileCount != 1 || f.primary.writes != 1 {
		t.Errorf("failed pass: err=%v dirty=%t count=%d writes=%d", err, f.state.dataplaneDirty, f.state.reconcileCount, f.primary.writes)
	}

	// The interface was recreated. Replaying the last good map would point
	// to the wrong device even though the informer contents did not change.
	f.fail = nil

	f.sharedIndex = 9
	if err := f.update(); err != nil {
		t.Fatal(err)
	}

	want := ebpfpkg.TunnelEndpoint{Nexthops: []ebpfpkg.TunnelNexthop{{
		RemoteIP: net.ParseIP("10.0.0.4"), IfIndex: 9, Healthy: true, Protocol: ebpfpkg.TunnelProtoNone, PeerName: "local",
	}}}

	wantEntries := map[string]ebpfpkg.TunnelEndpoint{"10.0.0.4/32": want, "10.244.4.0/24": want}
	if f.sharedCalls != 3 || f.primary.writes != 2 || !reflect.DeepEqual(f.primary.entries, wantEntries) || f.state.dataplaneDirty || f.state.reconcileCount != 2 {
		t.Fatalf("retry: shared calls=%d writes=%d entries=%v dirty=%t count=%d", f.sharedCalls, f.primary.writes, f.primary.entries, f.state.dataplaneDirty, f.state.reconcileCount)
	}

	if err := f.update(); err != nil || f.primary.writes != 2 || f.state.reconcileCount != 2 {
		t.Fatalf("unchanged pass after recovery: err=%v writes=%d count=%d", err, f.primary.writes, f.state.reconcileCount)
	}
}

func (f *tunnelPassFixture) removeAllPeers(t *testing.T) {
	t.Helper()

	if err := f.slices.GetStore().Replace(nil, ""); err != nil {
		t.Fatal(err)
	}

	if err := f.update(); err != nil {
		t.Fatal(err)
	}

	if f.primary.writes != 2 || len(f.primary.entries) != 0 || f.state.dataplaneDirty || f.state.reconcileCount != 2 {
		t.Fatalf("empty update: writes=%d entries=%v dirty=%t count=%d", f.primary.writes, f.primary.entries, f.state.dataplaneDirty, f.state.reconcileCount)
	}
}

func TestSuccessfulSharedTunnelPassReconcilesEmptySet(t *testing.T) {
	f := newTunnelPassFixture(t, false)
	f.program(t, false)
	f.removeAllPeers(t)

	if f.sharedCalls != 2 {
		t.Fatalf("shared calls=%d, want 2", f.sharedCalls)
	}
}

func TestWireGuardOnlyModeReconcileUnchanged(t *testing.T) {
	f := newTunnelPassFixture(t, false)
	f.cfg.GeneveInterfaceName = ""
	f.addPeer(t, "wg", "10.0.0.5", "10.244.5.0/24")

	if err := f.update(); err != nil {
		t.Fatal(err)
	}

	checkWireGuardPeer(t, &f.primary)

	if f.primary.writes != 1 || len(f.primary.entries) != 2 || len(f.primary.entries["10.0.0.5/32"].Nexthops) != 1 || f.state.dataplaneDirty || f.state.reconcileCount != 1 {
		t.Fatalf("WireGuard-only update: writes=%d entries=%v dirty=%t count=%d", f.primary.writes, f.primary.entries, f.state.dataplaneDirty, f.state.reconcileCount)
	}

	f.removeAllPeers(t)

	if f.sharedCalls != 0 {
		t.Fatalf("WireGuard-only mode ran %d shared passes", f.sharedCalls)
	}
}
