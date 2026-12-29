// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package netlink

import (
	"net/netip"
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/vishvananda/netlink"
)

// Note: Most netlink operations require root privileges and actual network interfaces.
// These tests focus on the logic that can be tested without root, or are marked as
// integration tests that can be skipped in CI environments.

func TestLinkManager_parseAddress(t *testing.T) {
	tests := []struct {
		name       string
		input      string
		wantIP     string
		wantPrefix int
		wantErr    bool
	}{
		{
			name:       "IPv4 with prefix",
			input:      "10.0.0.1/24",
			wantIP:     "10.0.0.1",
			wantPrefix: 24,
		},
		{
			name:       "IPv4 without prefix",
			input:      "10.0.0.1",
			wantIP:     "10.0.0.1",
			wantPrefix: 32,
		},
		{
			name:       "IPv6 with prefix",
			input:      "fd00::1/64",
			wantIP:     "fd00::1",
			wantPrefix: 64,
		},
		{
			name:       "IPv6 without prefix",
			input:      "fd00::1",
			wantIP:     "fd00::1",
			wantPrefix: 128,
		},
		{
			name:    "invalid IP",
			input:   "not-an-ip",
			wantErr: true,
		},
		{
			name:    "invalid CIDR",
			input:   "10.0.0.1/abc",
			wantErr: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			addr, err := parseAddress(tt.input)
			if tt.wantErr {
				if err == nil {
					t.Error("expected error but got none")
				}

				return
			}

			if err != nil {
				t.Errorf("unexpected error: %v", err)
				return
			}

			if addr.IP.String() != tt.wantIP {
				t.Errorf("expected IP %s, got %s", tt.wantIP, addr.IP.String())
			}

			ones, _ := addr.Mask.Size()
			if ones != tt.wantPrefix {
				t.Errorf("expected prefix %d, got %d", tt.wantPrefix, ones)
			}
		})
	}
}

func TestBuildAddressSyncPlanMatchesPrefixAndPreservesLinkLocal(t *testing.T) {
	address := func(value string) *netlink.Addr {
		t.Helper()

		addr, err := parseAddress(value)
		if err != nil {
			t.Fatal(err)
		}

		return addr
	}
	cidrs := func(values []*netlink.Addr) []string {
		result := make([]string, 0, len(values))
		for _, addr := range values {
			result = append(result, addr.IPNet.String())
		}

		return result
	}
	removedCIDRs := func(values []netlink.Addr) []string {
		result := make([]string, 0, len(values))
		for _, addr := range values {
			result = append(result, addr.IPNet.String())
		}

		return result
	}

	for _, test := range []struct {
		name       string
		current    []string
		desired    []string
		removeAll  bool
		wantAdd    []string
		wantRemove []string
	}{
		{name: "unchanged", current: []string{"10.244.1.1/32"}, desired: []string{"10.244.1.1/32"}},
		{name: "IPv4 prefix replacement", current: []string{"10.244.1.1/24"}, desired: []string{"10.244.1.1/32"}, wantAdd: []string{"10.244.1.1/32"}, wantRemove: []string{"10.244.1.1/24"}},
		{name: "IPv6 prefix replacement", current: []string{"fd00:1::1/64"}, desired: []string{"fd00:1::1/128"}, wantAdd: []string{"fd00:1::1/128"}, wantRemove: []string{"fd00:1::1/64"}},
		{name: "missing address", desired: []string{"10.244.1.1/32"}, wantAdd: []string{"10.244.1.1/32"}},
		{name: "stale address", current: []string{"10.244.1.1/32"}, wantRemove: []string{"10.244.1.1/32"}},
		{name: "preserve link local", current: []string{"169.254.1.1/32"}},
		{name: "remove link local", current: []string{"169.254.1.1/32"}, removeAll: true, wantRemove: []string{"169.254.1.1/32"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			current := make([]netlink.Addr, 0, len(test.current))
			for _, value := range test.current {
				current = append(current, *address(value))
			}

			desired := make([]*netlink.Addr, 0, len(test.desired))
			for _, value := range test.desired {
				desired = append(desired, address(value))
			}

			plan := buildAddressSyncPlan(current, desired, test.removeAll)
			if got := cidrs(plan.add); !slices.Equal(got, test.wantAdd) {
				t.Fatalf("add = %v, want %v", got, test.wantAdd)
			}

			if got := removedCIDRs(plan.remove); !slices.Equal(got, test.wantRemove) {
				t.Fatalf("remove = %v, want %v", got, test.wantRemove)
			}
		})
	}
}

// TestLinkManager_NewLinkManager tests link manager new link manager.
func TestLinkManager_NewLinkManager(t *testing.T) {
	lm := NewLinkManager("test-iface")
	if lm == nil {
		t.Fatal("expected non-nil LinkManager")
	}

	if lm.ifaceName != "test-iface" {
		t.Errorf("expected interface name 'test-iface', got '%s'", lm.ifaceName)
	}
}

// TestWireGuardMTUOverhead verifies the overhead constant.
func TestWireGuardMTUOverhead(t *testing.T) {
	if WireGuardMTUOverhead != 80 {
		t.Errorf("expected WireGuardMTUOverhead to be 80, got %d", WireGuardMTUOverhead)
	}
}

// TestGeneveMTUOverhead verifies the GENEVE overhead constant.
func TestGeneveMTUOverhead(t *testing.T) {
	if GeneveMTUOverhead != 58 {
		t.Errorf("expected GeneveMTUOverhead to be 58, got %d", GeneveMTUOverhead)
	}
}

func TestSelectLowerMTUTracksSelectedInterface(t *testing.T) {
	mtu, ifaceName := selectLowerMTU(0, "", 1400, "eth0")
	mtu, ifaceName = selectLowerMTU(mtu, ifaceName, 1500, "eth1")

	if mtu != 1400 {
		t.Fatalf("selectLowerMTU() MTU = %d, want 1400", mtu)
	}

	if ifaceName != "eth0" {
		t.Fatalf("selectLowerMTU() interface = %q, want %q", ifaceName, "eth0")
	}

	mtu, ifaceName = selectLowerMTU(mtu, ifaceName, 1300, "eth2")
	if mtu != 1300 || ifaceName != "eth2" {
		t.Fatalf("selectLowerMTU() = (%d, %q), want (1300, %q)", mtu, ifaceName, "eth2")
	}
}

// TestLinkManager_EnsureMTU_NonExistentInterface verifies EnsureMTU returns an
// error for a non-existent interface.
func TestLinkManager_EnsureMTU_NonExistentInterface(t *testing.T) {
	lm := NewLinkManager("does-not-exist-test-iface")

	err := lm.EnsureMTU(1420)
	if err == nil {
		t.Error("expected error for non-existent interface, got nil")
	}
}

func TestBridgeVethLinks(t *testing.T) {
	links := []netlink.Link{
		&netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "veth-cbr0", MasterIndex: 10}},
		&netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "veth-other", MasterIndex: 20}},
		&netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: "dummy-cbr0", MasterIndex: 10}},
	}

	got := bridgeVethLinks(10, links)
	if len(got) != 1 {
		t.Fatalf("bridgeVethLinks() returned %d links, want 1", len(got))
	}

	if got[0].Attrs().Name != "veth-cbr0" {
		t.Fatalf("bridgeVethLinks() returned %q, want veth-cbr0", got[0].Attrs().Name)
	}
}

func TestBridgePodVethLinks(t *testing.T) {
	hostPeers := map[int]int{
		100: 2,
		200: 3,
	}
	links := []netlink.Link{
		&netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "eth0", Index: 2, ParentIndex: 100}},
		&netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "net1", Index: 3, ParentIndex: 999}},
		&netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "wrong-index", Index: 4, ParentIndex: 200}},
		&netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: "dummy", Index: 3, ParentIndex: 200}},
	}

	got := bridgePodVethLinks(hostPeers, links)
	if len(got) != 1 {
		t.Fatalf("bridgePodVethLinks() returned %d links, want 1", len(got))
	}

	if got[0].Attrs().Name != "eth0" {
		t.Fatalf("bridgePodVethLinks() returned %q, want eth0", got[0].Attrs().Name)
	}
}

func TestProcessNetworkNamespacePaths(t *testing.T) {
	procDir := t.TempDir()

	selfPath := filepath.Join(procDir, "self", "ns", "net")
	if err := os.MkdirAll(filepath.Dir(selfPath), 0o755); err != nil {
		t.Fatal(err)
	}

	if err := os.WriteFile(selfPath, nil, 0o644); err != nil {
		t.Fatal(err)
	}

	duplicatePath := filepath.Join(procDir, "1", "ns", "net")
	if err := os.MkdirAll(filepath.Dir(duplicatePath), 0o755); err != nil {
		t.Fatal(err)
	}

	if err := os.Link(selfPath, duplicatePath); err != nil {
		t.Fatal(err)
	}

	distinctPath := filepath.Join(procDir, "2", "ns", "net")
	if err := os.MkdirAll(filepath.Dir(distinctPath), 0o755); err != nil {
		t.Fatal(err)
	}

	if err := os.WriteFile(distinctPath, []byte("distinct"), 0o644); err != nil {
		t.Fatal(err)
	}

	if err := os.MkdirAll(filepath.Join(procDir, "not-a-pid", "ns"), 0o755); err != nil {
		t.Fatal(err)
	}

	persistentDir := filepath.Join(procDir, "1", "root", "run", "netns")
	if err := os.MkdirAll(persistentDir, 0o755); err != nil {
		t.Fatal(err)
	}

	persistentPath := filepath.Join(persistentDir, "cni-processless")
	if err := os.WriteFile(persistentPath, []byte("processless"), 0o644); err != nil {
		t.Fatal(err)
	}

	persistentDuplicate := filepath.Join(persistentDir, "cni-process-duplicate")
	if err := os.Link(distinctPath, persistentDuplicate); err != nil {
		t.Fatal(err)
	}

	got, err := processNetworkNamespacePaths(procDir)
	if err != nil {
		t.Fatal(err)
	}

	if len(got) != 2 || got[0] != distinctPath || got[1] != persistentPath {
		t.Fatalf("processNetworkNamespacePaths() = %v, want [%s %s]", got, distinctPath, persistentPath)
	}

	t.Run("empty proc root", func(t *testing.T) {
		_, err := processNetworkNamespacePaths("")
		if err == nil {
			t.Fatal("processNetworkNamespacePaths() error = nil, want invalid process root error")
		}
	})

	t.Run("namespace discovery failure", func(t *testing.T) {
		_, err := processNetworkNamespacePaths(filepath.Join(procDir, "missing"))
		if err == nil {
			t.Fatal("processNetworkNamespacePaths() error = nil, want discovery error")
		}
	})
}

// TestWireGuardManager_prefixToIPNet tests wire guard manager prefix to ipnet.
func TestWireGuardManager_prefixToIPNet(t *testing.T) {
	tests := []struct {
		name       string
		input      string
		wantIP     string
		wantPrefix int
	}{
		{
			name:       "IPv4 /24",
			input:      "10.0.0.0/24",
			wantIP:     "10.0.0.0",
			wantPrefix: 24,
		},
		{
			name:       "IPv4 /32",
			input:      "10.0.0.1/32",
			wantIP:     "10.0.0.1",
			wantPrefix: 32,
		},
		{
			name:       "IPv6 /64",
			input:      "fd00::/64",
			wantIP:     "fd00::",
			wantPrefix: 64,
		},
		{
			name:       "IPv6 /128",
			input:      "fd00::1/128",
			wantIP:     "fd00::1",
			wantPrefix: 128,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			prefix, err := netip.ParsePrefix(tt.input)
			if err != nil {
				t.Fatalf("failed to parse prefix: %v", err)
			}

			ipNet := prefixToIPNet(prefix)

			if ipNet.IP.String() != tt.wantIP {
				t.Errorf("expected IP %s, got %s", tt.wantIP, ipNet.IP.String())
			}

			ones, _ := ipNet.Mask.Size()
			if ones != tt.wantPrefix {
				t.Errorf("expected prefix %d, got %d", tt.wantPrefix, ones)
			}
		})
	}
}

// TestWireGuardPeer_AllowedIPsParsing tests wire guard peer allowed ips parsing.
func TestWireGuardPeer_AllowedIPsParsing(t *testing.T) {
	// Test that we correctly handle various allowed IP formats
	tests := []struct {
		name       string
		allowedIPs []string
		wantCount  int
	}{
		{
			name:       "IPv4 CIDRs",
			allowedIPs: []string{"10.0.0.0/24", "192.168.1.0/24"},
			wantCount:  2,
		},
		{
			name:       "IPv6 CIDRs",
			allowedIPs: []string{"fd00::/64", "2001:db8::/32"},
			wantCount:  2,
		},
		{
			name:       "Mixed IPv4 and IPv6",
			allowedIPs: []string{"10.0.0.0/24", "fd00::/64"},
			wantCount:  2,
		},
		{
			name:       "Plain IP addresses (should get /32 or /128)",
			allowedIPs: []string{"10.0.0.1", "fd00::1"},
			wantCount:  2,
		},
		{
			name:       "Empty list",
			allowedIPs: []string{},
			wantCount:  0,
		},
		{
			name:       "With invalid entries",
			allowedIPs: []string{"10.0.0.0/24", "invalid", "192.168.1.0/24"},
			wantCount:  2, // invalid should be skipped
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// We can't fully test buildPeerConfig without a real WireGuard manager,
			// but we can test the allowed IPs parsing logic
			count := 0

			for _, cidr := range tt.allowedIPs {
				prefix, err := netip.ParsePrefix(cidr)
				if err != nil {
					// Try parsing as just an IP address
					addr, err := netip.ParseAddr(cidr)
					if err != nil {
						continue // Invalid, skip
					}
					// Convert to prefix
					if addr.Is4() {
						prefix = netip.PrefixFrom(addr, 32)
					} else {
						prefix = netip.PrefixFrom(addr, 128)
					}
				}

				_ = prefixToIPNet(prefix)
				count++
			}

			if count != tt.wantCount {
				t.Errorf("expected %d valid IPs, got %d", tt.wantCount, count)
			}
		})
	}
}
