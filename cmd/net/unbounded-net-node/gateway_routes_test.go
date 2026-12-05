// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	dynamicfake "k8s.io/client-go/dynamic/fake"
	"k8s.io/client-go/kubernetes/fake"
	ktesting "k8s.io/client-go/testing"
	"k8s.io/client-go/tools/cache"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/net/internal/healthcheck"
	unboundednetnetlink "github.com/Azure/unbounded/cmd/net/internal/netlink"
)

// testInformer is a minimal cache.SharedIndexInformer for tests that only need GetStore().
type testInformer struct {
	cache.SharedIndexInformer
	store cache.Store
}

func (f *testInformer) GetStore() cache.Store { return f.store }
func (f *testInformer) HasSynced() bool       { return true }

func TestGatewayForwardingMTURejectsInvalidValue(t *testing.T) {
	for _, mtu := range []int{0, -1, 65536} {
		client := fakeGatewayDynamic()
		if err := syncGatewayNodeRoutesStatus(t.Context(), client, nil, "self", nil, mtu); err == nil {
			t.Fatalf("invalid MTU %d was accepted", mtu)
		}

		if len(client.Actions()) != 0 {
			t.Fatal("invalid MTU reached the API server")
		}
	}
}

func TestGatewayForwardingMTUPublishedAfterConfiguration(t *testing.T) {
	self := &unboundednetv1alpha1.GatewayPoolNode{ObjectMeta: metav1.ObjectMeta{Name: "self"}}
	client := fakeGatewayDynamic(toUnstructured(t, self))
	gatewayNodes := newInformerWithObjects(toUnstructured(t, self))
	sites := newInformerWithObjects(toUnstructured(t, &unboundedv1alpha3.Site{ObjectMeta: metav1.ObjectMeta{Name: "local"}}))
	pools := newInformerWithObjects(toUnstructured(t, &unboundednetv1alpha1.GatewayPool{
		ObjectMeta: metav1.ObjectMeta{Name: "pool"},
		Spec:       unboundednetv1alpha1.GatewayPoolSpec{Type: "Internal"},
		Status: unboundednetv1alpha1.GatewayPoolStatus{Nodes: []unboundednetv1alpha1.GatewayNodeInfo{{
			Name: "self", SiteName: "local", WireGuardPublicKey: "pub-self", GatewayWireguardPort: 51821,
		}}},
	}))
	empty := newInformerWithObjects()
	state := &wireGuardState{
		nodeName: "self", clientset: fake.NewClientset(&corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "self"}}),
		cniConfigWritten: true, nodePodCIDRs: []string{"10.244.1.0/24"},
	}
	cfg := newCNISafetyTestConfig(t)
	cfg.NodeName, cfg.WireGuardPort, cfg.MTU = "self", 51820, 1200
	configureErr := errors.New("programming failed")
	original, originalBridge, originalVerify := configureWireGuardFunc, ensureCNIBridgeMTUFunc, verifyActiveTunnelMTUsFunc

	t.Cleanup(func() {
		configureWireGuardFunc, ensureCNIBridgeMTUFunc, verifyActiveTunnelMTUsFunc = original, originalBridge, originalVerify
	})

	configureCalls := 0

	var programmingOrder []string

	configureWireGuardFunc = func(context.Context, *config, string, []meshPeerInfo, []gatewayPeerInfo, string, map[string]bool, map[string]bool, map[string]bool, map[string]string, map[string]string, map[string]string, map[string]string, map[string]string, map[string]int, map[string]int, map[string]int, map[string]int, map[string]int, []unboundednetnetlink.DesiredRoute, map[string]bool, *wireGuardState, map[string]healthcheck.HealthCheckSettings) error {
		configureCalls++

		programmingOrder = append(programmingOrder, "tunnels")

		return configureErr
	}

	var bridgeErr, verifyErr error

	bridgeMTU, repairedPods := 0, false
	ensureCNIBridgeMTUFunc = func(_ string, mtu int, _ *unboundednetnetlink.NetlinkCache, pods bool) error {
		bridgeMTU, repairedPods = mtu, pods

		programmingOrder = append(programmingOrder, "fabric")

		return bridgeErr
	}
	verifyActiveTunnelMTUsFunc = func(*config, int, []meshPeerInfo, []gatewayPeerInfo) error {
		return verifyErr
	}

	update := func() error {
		return updateWireGuardFromSlices(t.Context(), client, sites, empty, pools, gatewayNodes, empty, empty, empty,
			cfg, "local", "private", "pub-self", true, state)
	}
	if err := update(); !errors.Is(err, configureErr) {
		t.Fatalf("expected failed dataplane configuration, got %v", err)
	}

	for _, action := range client.Actions() {
		if action.GetVerb() == "patch" {
			t.Fatal("failed configuration advertised a forwarding MTU or routes")
		}
	}

	configureErr = nil

	if err := update(); err != nil {
		t.Fatal(err)
	}

	got, err := client.Resource(gatewayNodeGVR).Get(t.Context(), "self", metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	if mtu, ok, err := unstructured.NestedInt64(got.Object, "status", "forwardingMTU"); err != nil || !ok || mtu != 1200 {
		t.Fatalf("successful configuration did not publish effective MTU: %v err=%v", got.Object, err)
	}

	if err := update(); err != nil {
		t.Fatalf("unchanged reconciliation did not refresh advertisement: %v", err)
	}

	beforeCalls, beforeActions := configureCalls, len(client.Actions())

	verifyErr = errors.New("tunnel MTU drift")
	if err := update(); !errors.Is(err, verifyErr) {
		t.Fatalf("verification error=%v", err)
	}

	if !state.dataplaneDirty || configureCalls != beforeCalls {
		t.Fatal("unchanged-state verification failure did not request dataplane repair")
	}

	for _, action := range client.Actions()[beforeActions:] {
		if action.GetVerb() == "patch" {
			t.Fatal("failed verification published gateway status")
		}
	}

	verifyErr = nil

	if err := update(); err != nil {
		t.Fatal(err)
	}

	if state.dataplaneDirty || configureCalls != beforeCalls+1 {
		t.Fatal("verification drift did not trigger programming on retry")
	}

	publicationErr := errors.New("status PATCH failed")
	failPublication := false

	client.PrependReactor("patch", "gatewaypoolnodes", func(ktesting.Action) (bool, runtime.Object, error) {
		if failPublication {
			return true, nil, publicationErr
		}

		return false, nil, nil
	})

	for _, failure := range []string{"status publication", "partial fabric write"} {
		t.Run(failure, func(t *testing.T) {
			cfg.MTU = 1400
			failPublication = failure == "status publication"
			wantErr := publicationErr

			if !failPublication {
				bridgeErr = errors.New("pod MTU update failed")
				wantErr = bridgeErr
			}

			if err := update(); !errors.Is(err, wantErr) {
				t.Fatalf("expected failure after fabric writes, got %v", err)
			}

			if state.cniMTU != 1200 || state.appliedFabricMTU != 1400 || !state.dataplaneDirty {
				t.Fatalf("lost in-flight MTU: committed=%d attempted=%d dirty=%v", state.cniMTU, state.appliedFabricMTU, state.dataplaneDirty)
			}

			current, err := client.Resource(gatewayNodeGVR).Get(t.Context(), "self", metav1.GetOptions{})
			if err != nil {
				t.Fatal(err)
			}

			if mtu, _, err := unstructured.NestedInt64(current.Object, "status", "forwardingMTU"); err != nil || mtu != 1200 {
				t.Fatalf("failed reconcile advertised uncommitted fabric: %v err=%v", current.Object, err)
			}

			cfg.MTU, failPublication, bridgeErr = 1200, false, nil

			if err := update(); err != nil {
				t.Fatal(err)
			}

			if bridgeMTU != 1200 || !repairedPods || state.dataplaneDirty || state.appliedFabricMTU != 1200 {
				t.Fatalf("fabric reversion skipped repair: bridge=%d pods=%v attempted=%d dirty=%v", bridgeMTU, repairedPods, state.appliedFabricMTU, state.dataplaneDirty)
			}

			data, err := os.ReadFile(cniConfigPath(cfg))
			if err != nil {
				t.Fatal(err)
			}

			var cni CNIConfig
			if err := json.Unmarshal(data, &cni); err != nil {
				t.Fatal(err)
			}

			if len(cni.Plugins) == 0 || cni.Plugins[0].MTU != 1200 {
				t.Fatalf("CNI config retained raised MTU: %s", data)
			}
		})
	}

	cfg.MTU = 1400

	if err := update(); err != nil {
		t.Fatal(err)
	}

	cfg.MTU, bridgeErr = 1200, errors.New("lowering pod MTU failed")
	if err := update(); !errors.Is(err, bridgeErr) {
		t.Fatalf("expected partial lowering error, got %v", err)
	}

	cfg.MTU, bridgeErr, programmingOrder = 1400, nil, nil

	if err := update(); err != nil {
		t.Fatal(err)
	}

	if len(programmingOrder) != 2 || programmingOrder[0] != "tunnels" || programmingOrder[1] != "fabric" {
		t.Fatalf("reversion raised fabric before repairing tunnels: %v", programmingOrder)
	}
}

func TestMissingGatewayNodeHasNoFallbackRoutes(t *testing.T) {
	routes, distances, learned, _ := routedCIDRsForGatewayPeer(nil, []string{"10.0.0.0/16"}, "local", nil, nil, nil, time.Time{}, time.Minute)
	if len(routes) != 0 || len(distances) != 0 || len(learned) != 0 {
		t.Fatalf("missing gateway retained routes: %v %v %v", routes, distances, learned)
	}
}

func TestClearGatewayNodeRoutesStatusWithoutCache(t *testing.T) {
	node := &unstructured.Unstructured{Object: map[string]interface{}{
		"apiVersion": "net.unbounded-cloud.io/v1alpha1",
		"kind":       "GatewayPoolNode",
		"metadata":   map[string]interface{}{"name": "gateway-a"},
		"status": map[string]interface{}{
			"routes":        map[string]interface{}{"10.0.0.0/16": map[string]interface{}{"type": "NodeCidr"}},
			"publicKey":     "keep",
			"forwardingMTU": int64(1200),
		},
	}}

	client := dynamicfake.NewSimpleDynamicClient(runtime.NewScheme(), node)
	if err := clearGatewayNodeRoutesStatus(t.Context(), client, node.GetName()); err != nil {
		t.Fatal(err)
	}

	got, err := client.Resource(gatewayNodeGVR).Get(t.Context(), node.GetName(), metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	if _, found, err := unstructured.NestedMap(got.Object, "status", "routes"); err != nil || found {
		t.Fatalf("routes remain after clear: %v, err=%v", got.Object, err)
	}

	if value, _, _ := unstructured.NestedString(got.Object, "status", "publicKey"); value != "keep" {
		t.Fatalf("unrelated status removed: %v", got.Object)
	}

	if _, found, err := unstructured.NestedInt64(got.Object, "status", "forwardingMTU"); err != nil || found {
		t.Fatalf("forwarding MTU remains after clear: %v, err=%v", got.Object, err)
	}
}

func toUnstructured(t *testing.T, obj interface{}) *unstructured.Unstructured {
	t.Helper()

	data, err := json.Marshal(obj)
	if err != nil {
		t.Fatalf("marshal object: %v", err)
	}

	m := map[string]interface{}{}
	if err := json.Unmarshal(data, &m); err != nil {
		t.Fatalf("unmarshal object to map: %v", err)
	}

	return &unstructured.Unstructured{Object: m}
}

// TestParseSiteSliceAndGatewayPool tests ParseSiteSliceAndGatewayPool.
func TestParseSiteSliceAndGatewayPool(t *testing.T) {
	siteSrc := &unboundedv1alpha3.Site{
		ObjectMeta: metav1.ObjectMeta{Name: "site-a"},
		Spec: unboundedv1alpha3.SiteSpec{
			NodeCidrs: []string{"10.0.0.0/16"},
		},
	}

	site, err := parseSite(toUnstructured(t, siteSrc))
	if err != nil {
		t.Fatalf("parseSite() error = %v", err)
	}

	if site.Name != "site-a" || len(site.Spec.NodeCidrs) != 1 {
		t.Fatalf("unexpected site parse result: %#v", site)
	}

	sliceSrc := &unboundednetv1alpha1.SiteNodeSlice{
		ObjectMeta: metav1.ObjectMeta{Name: "slice-a"},
		SiteName:   "site-a",
		SliceIndex: 1,
		Nodes: []unboundednetv1alpha1.NodeInfo{
			{Name: "node-1", InternalIPs: []string{"10.0.0.10"}},
		},
	}

	slice, err := parseSiteNodeSlice(toUnstructured(t, sliceSrc))
	if err != nil {
		t.Fatalf("parseSiteNodeSlice() error = %v", err)
	}

	if slice.SiteName != "site-a" || len(slice.Nodes) != 1 || slice.Nodes[0].Name != "node-1" {
		t.Fatalf("unexpected SiteNodeSlice parse result: %#v", slice)
	}

	poolSrc := &unboundednetv1alpha1.GatewayPool{
		ObjectMeta: metav1.ObjectMeta{Name: "pool-a"},
		Spec: unboundednetv1alpha1.GatewayPoolSpec{
			Type:         "Internal",
			NodeSelector: map[string]string{"role": "gateway"},
			RoutedCidrs:  []string{"100.64.0.0/16"},
		},
	}

	pool, err := parseGatewayPool(toUnstructured(t, poolSrc))
	if err != nil {
		t.Fatalf("parseGatewayPool() error = %v", err)
	}

	if pool.Name != "pool-a" || pool.Spec.Type != "Internal" || len(pool.Spec.RoutedCidrs) != 1 {
		t.Fatalf("unexpected gateway pool parse result: %#v", pool)
	}
}

// TestNormalizeGatewayPoolType tests NormalizeGatewayPoolType.
func TestNormalizeGatewayPoolType(t *testing.T) {
	if got := normalizeGatewayPoolType(""); got != gatewayPoolTypeExternal {
		t.Fatalf("expected empty type to normalize to External, got %q", got)
	}

	if got := normalizeGatewayPoolType(gatewayPoolTypeInternal); got != gatewayPoolTypeInternal {
		t.Fatalf("expected Internal type to be preserved, got %q", got)
	}
}

// TestBuildGatewayPoolRoutedCIDRs tests BuildGatewayPoolRoutedCIDRs.
func TestBuildGatewayPoolRoutedCIDRs(t *testing.T) {
	fallback := []string{"100.64.0.0/16", "100.65.0.0/16"}
	if got := buildGatewayPoolRoutedCIDRs(nil, fallback); len(got) != 0 {
		t.Fatalf("expected nil pool to return empty result, got %#v", got)
	}

	pool := &unboundednetv1alpha1.GatewayPool{
		Spec: unboundednetv1alpha1.GatewayPoolSpec{
			RoutedCidrs: []string{"100.65.0.0/16", "100.66.0.0/16"},
		},
	}

	got := buildGatewayPoolRoutedCIDRs(pool, fallback)
	if len(got) != 3 {
		t.Fatalf("expected deduped merged CIDRs, got %#v", got)
	}
}

// TestBuildGatewayNodeRoutesForStatus tests BuildGatewayNodeRoutesForStatus.
func TestBuildGatewayNodeRoutesForStatus(t *testing.T) {
	pool := &unboundednetv1alpha1.GatewayPool{
		ObjectMeta: metav1.ObjectMeta{Name: "pool-a"},
		Spec: unboundednetv1alpha1.GatewayPoolSpec{
			RoutedCidrs: []string{"100.64.0.0/16", ""},
		},
	}
	site := &unboundedv1alpha3.Site{
		ObjectMeta: metav1.ObjectMeta{Name: "site-a"},
		Spec: unboundedv1alpha3.SiteSpec{
			NodeCidrs: []string{"10.0.0.0/16"},
			PodCidrAssignments: []unboundednetv1alpha1.PodCidrAssignment{
				{CidrBlocks: []string{"10.244.0.0/16", ""}},
			},
		},
	}

	routes := buildGatewayNodeRoutesForStatus(pool, site)
	if len(routes) != 3 {
		t.Fatalf("expected three non-empty routes, got %#v", routes)
	}

	if routes["100.64.0.0/16"].Type != "RoutedCidr" {
		t.Fatalf("expected routed CIDR type")
	}

	if routes["10.0.0.0/16"].Type != "NodeCidr" {
		t.Fatalf("expected node CIDR type")
	}

	if routes["10.244.0.0/16"].Type != "PodCidr" {
		t.Fatalf("expected pod CIDR type")
	}

	for cidr, route := range routes {
		if len(route.Paths) != 1 || len(route.Paths[0]) != 2 {
			t.Fatalf("expected full path for %s, got %#v", cidr, route.Paths)
		}

		if route.Paths[0][0].Type != "Site" || route.Paths[0][0].Name != "site-a" {
			t.Fatalf("unexpected first hop for %s: %#v", cidr, route.Paths[0])
		}

		if route.Paths[0][1].Type != "GatewayPool" || route.Paths[0][1].Name != "pool-a" {
			t.Fatalf("unexpected second hop for %s: %#v", cidr, route.Paths[0])
		}
	}
}

// TestResolveGatewayPoolSiteName tests ResolveGatewayPoolSiteName.
func TestResolveGatewayPoolSiteName(t *testing.T) {
	pool := &unboundednetv1alpha1.GatewayPool{}

	if got := resolveGatewayPoolSiteName("site-local", "pub-self", pool); got != "site-local" {
		t.Fatalf("expected mySiteName to win, got %q", got)
	}

	pool.Status.Nodes = []unboundednetv1alpha1.GatewayNodeInfo{{
		Name:               "gw-a",
		WireGuardPublicKey: "pub-self",
		SiteName:           "site-a",
	}}
	if got := resolveGatewayPoolSiteName("", "pub-self", pool); got != "site-a" {
		t.Fatalf("expected gateway pool node membership site fallback, got %q", got)
	}

	pool.Status.Nodes = nil
	if got := resolveGatewayPoolSiteName("", "pub-self", pool); got != "" {
		t.Fatalf("expected empty site when no fallback available, got %q", got)
	}
}

// TestSyncGatewayNodeRoutesStatusEarlyReturn tests SyncGatewayNodeRoutesStatusEarlyReturn.
func TestSyncGatewayNodeRoutesStatusEarlyReturn(t *testing.T) {
	if err := syncGatewayNodeRoutesStatus(context.TODO(), nil, nil, "node-a", nil, 1400); err != nil {
		t.Fatalf("expected nil client to no-op, got %v", err)
	}

	if err := syncGatewayNodeRoutesStatus(context.TODO(), nil, nil, "", nil, 1400); err != nil {
		t.Fatalf("expected empty node name to no-op, got %v", err)
	}
}

func fakeGatewayDynamic(objects ...runtime.Object) *dynamicfake.FakeDynamicClient {
	for _, obj := range objects {
		if u, ok := obj.(*unstructured.Unstructured); ok {
			if u.GetAPIVersion() == "" {
				u.SetAPIVersion("net.unbounded-cloud.io/v1alpha1")
			}

			if u.GetKind() == "" {
				u.SetKind("GatewayPoolNode")
			}
		}
	}

	return dynamicfake.NewSimpleDynamicClientWithCustomListKinds(
		runtime.NewScheme(),
		map[schema.GroupVersionResource]string{
			gatewayNodeGVR: "GatewayPoolNodeList",
		},
		objects...,
	)
}

// TestPatchGatewayNodeStatusPaths tests PatchGatewayNodeStatusPaths.
func TestPatchGatewayNodeStatusPaths(t *testing.T) {
	base := toUnstructured(t, &unboundednetv1alpha1.GatewayPoolNode{
		ObjectMeta: metav1.ObjectMeta{Name: "gw-a"},
	})
	patch := map[string]interface{}{
		"status": map[string]interface{}{
			"routes": map[string]interface{}{
				"10.0.0.0/16": map[string]interface{}{
					"type": "RoutedCidr",
				},
			},
		},
	}

	t.Run("status subresource succeeds", func(t *testing.T) {
		dyn := fakeGatewayDynamic(base.DeepCopy())
		if err := patchGatewayNodeStatus(context.Background(), dyn, "gw-a", patch); err != nil {
			t.Fatalf("patchGatewayNodeStatus() error = %v", err)
		}

		got, err := dyn.Resource(gatewayNodeGVR).Get(context.Background(), "gw-a", metav1.GetOptions{})
		if err != nil {
			t.Fatalf("failed to get patched object: %v", err)
		}

		if _, ok, _ := unstructured.NestedMap(got.Object, "status", "routes"); !ok {
			t.Fatalf("expected status.routes to be patched")
		}
	})

	t.Run("fallback patch succeeds", func(t *testing.T) {
		dyn := fakeGatewayDynamic(base.DeepCopy())
		dyn.PrependReactor("patch", "gatewaypoolnodes", func(action ktesting.Action) (bool, runtime.Object, error) {
			if pa, ok := action.(ktesting.PatchAction); ok && pa.GetSubresource() == "status" {
				return true, nil, fmt.Errorf("status subresource unsupported")
			}

			return false, nil, nil
		})

		if err := patchGatewayNodeStatus(context.Background(), dyn, "gw-a", patch); err != nil {
			t.Fatalf("expected fallback patch success, got %v", err)
		}
	})

	t.Run("fallback not found returned", func(t *testing.T) {
		dyn := fakeGatewayDynamic()
		dyn.PrependReactor("patch", "gatewaypoolnodes", func(action ktesting.Action) (bool, runtime.Object, error) {
			if pa, ok := action.(ktesting.PatchAction); ok && pa.GetSubresource() == "status" {
				return true, nil, fmt.Errorf("status subresource unsupported")
			}

			return false, nil, nil
		})

		if err := patchGatewayNodeStatus(context.Background(), dyn, "missing-node", patch); err == nil {
			t.Fatalf("expected not-found fallback to be returned")
		}
	})

	t.Run("fallback error returned", func(t *testing.T) {
		dyn := fakeGatewayDynamic(base.DeepCopy())
		dyn.PrependReactor("patch", "gatewaypoolnodes", func(action ktesting.Action) (bool, runtime.Object, error) {
			pa, ok := action.(ktesting.PatchAction)
			if !ok {
				return false, nil, nil
			}

			if pa.GetSubresource() == "status" {
				return true, nil, fmt.Errorf("status subresource unsupported")
			}

			return true, nil, fmt.Errorf("fallback failed")
		})

		if err := patchGatewayNodeStatus(context.Background(), dyn, "gw-a", patch); err == nil {
			t.Fatalf("expected fallback error to be returned")
		}
	})
}

// TestSyncGatewayNodeRoutesStatus tests SyncGatewayNodeRoutesStatus.
func TestSyncGatewayNodeRoutesStatus(t *testing.T) {
	dyn := fakeGatewayDynamic(toUnstructured(t, &unboundednetv1alpha1.GatewayPoolNode{
		ObjectMeta: metav1.ObjectMeta{Name: "gw-a"},
	}))

	routes := map[string]unboundednetv1alpha1.GatewayNodeRoute{
		"10.244.0.0/16": {Type: "RoutedCidr"},
	}
	if err := syncGatewayNodeRoutesStatus(context.Background(), dyn, nil, "gw-a", routes, 1200); err != nil {
		t.Fatalf("syncGatewayNodeRoutesStatus() error = %v", err)
	}

	got, err := dyn.Resource(gatewayNodeGVR).Get(context.Background(), "gw-a", metav1.GetOptions{})
	if err != nil {
		t.Fatalf("failed to get gateway node: %v", err)
	}

	if _, ok, _ := unstructured.NestedString(got.Object, "status", "lastUpdated"); !ok {
		t.Fatalf("expected status.lastUpdated to be set")
	}

	if _, ok, _ := unstructured.NestedMap(got.Object, "status", "routes"); !ok {
		t.Fatalf("expected status.routes to be set")
	}

	if mtu, ok, err := unstructured.NestedInt64(got.Object, "status", "forwardingMTU"); err != nil || !ok || mtu != 1200 {
		t.Fatalf("forwardingMTU=%d present=%v err=%v", mtu, ok, err)
	}
}

// TestSyncGatewayNodeRoutesStatusRemovesStaleRoutes verifies that CIDRs
// present in the existing GatewayPoolNode status but absent from the new
// routes map are explicitly removed (set to null in the MergePatch).
func TestSyncGatewayNodeRoutesStatusRemovesStaleRoutes(t *testing.T) {
	// Seed the GatewayPoolNode with two existing routes in its status.
	existing := toUnstructured(t, &unboundednetv1alpha1.GatewayPoolNode{
		ObjectMeta: metav1.ObjectMeta{Name: "gw-a"},
	})

	err := unstructured.SetNestedField(existing.Object, map[string]interface{}{
		"10.0.0.0/16": map[string]interface{}{
			"type":   "NodeCidr",
			"source": "site-a",
		},
		"10.244.0.0/16": map[string]interface{}{
			"type":   "PodCidr",
			"source": "site-a",
		},
	}, "status", "routes")
	if err != nil {
		t.Fatalf("failed to set nested field: %v", err)
	}

	dyn := fakeGatewayDynamic(existing)

	// Build an informer cache containing the existing object so the stale route
	// detection can find routes to remove.
	indexer := cache.NewIndexer(cache.MetaNamespaceKeyFunc, cache.Indexers{})
	_ = indexer.Add(existing)
	fakeInf := &testInformer{store: indexer}

	// Sync with a new routes map that only contains one of the two CIDRs.
	// The stale "10.0.0.0/16" route should be removed.
	newRoutes := map[string]unboundednetv1alpha1.GatewayNodeRoute{
		"10.244.0.0/16": {Type: "PodCidr"},
	}
	if err := syncGatewayNodeRoutesStatus(context.Background(), dyn, fakeInf, "gw-a", newRoutes, 1400); err != nil {
		t.Fatalf("syncGatewayNodeRoutesStatus() error = %v", err)
	}

	got, err := dyn.Resource(gatewayNodeGVR).Get(context.Background(), "gw-a", metav1.GetOptions{})
	if err != nil {
		t.Fatalf("failed to get gateway node: %v", err)
	}

	routes, ok, _ := unstructured.NestedMap(got.Object, "status", "routes")
	if !ok {
		t.Fatalf("expected status.routes to be present")
	}

	// The surviving route must still be present.
	if _, ok := routes["10.244.0.0/16"]; !ok {
		t.Fatalf("expected 10.244.0.0/16 route to remain, got %v", routes)
	}

	// The stale route must have been removed (set to null in the patch).
	if _, ok := routes["10.0.0.0/16"]; ok {
		t.Fatalf("expected stale route 10.0.0.0/16 to be removed, but it still exists: %v", routes)
	}
}

// TestPatchGatewayNodeStatusFallbackNotFoundDetection tests PatchGatewayNodeStatusFallbackNotFoundDetection.
func TestPatchGatewayNodeStatusFallbackNotFoundDetection(t *testing.T) {
	dyn := fakeGatewayDynamic(toUnstructured(t, &unboundednetv1alpha1.GatewayPoolNode{
		ObjectMeta: metav1.ObjectMeta{Name: "gw-a"},
	}))
	dyn.PrependReactor("patch", "gatewaypoolnodes", func(action ktesting.Action) (bool, runtime.Object, error) {
		pa, ok := action.(ktesting.PatchAction)
		if !ok {
			return false, nil, nil
		}

		if pa.GetSubresource() == "status" {
			return true, nil, fmt.Errorf("status subresource unsupported")
		}

		return true, nil, apierrors.NewNotFound(schema.GroupResource{Group: gatewayNodeGVR.Group, Resource: gatewayNodeGVR.Resource}, "gw-a")
	})

	if err := patchGatewayNodeStatus(context.Background(), dyn, "gw-a", map[string]interface{}{"status": map[string]interface{}{"routes": map[string]interface{}{}}}); err == nil {
		t.Fatalf("expected not found fallback to return an error")
	}
}

func TestGatewayAdvertHashActive(t *testing.T) {
	t.Parallel()

	localA := map[string]unboundednetv1alpha1.GatewayNodeRoute{
		"10.0.0.0/16": {Type: "PodCidr"},
		"10.1.0.0/16": {Type: "NodeCidr"},
	}
	mergedA := map[string]unboundednetv1alpha1.GatewayNodeRoute{
		"10.0.0.0/16": {Type: "PodCidr"},
	}

	h1 := gatewayAdvertHashActive("pool-1", localA, mergedA, 3)
	h2 := gatewayAdvertHashActive("pool-1", localA, mergedA, 3)

	if h1 != h2 {
		t.Fatalf("hash for identical inputs differs: %q vs %q", h1, h2)
	}

	// Same key count, different content -> hash MUST change. This is the
	// case the previous count-only dedupe missed.
	localB := map[string]unboundednetv1alpha1.GatewayNodeRoute{
		"10.0.0.0/16": {Type: "PodCidr"},
		"10.2.0.0/16": {Type: "NodeCidr"}, // changed CIDR
	}

	if got := gatewayAdvertHashActive("pool-1", localB, mergedA, 3); got == h1 {
		t.Fatalf("hash unchanged after CIDR substitution at same count: %q", got)
	}

	// Same content, different pool name.
	if got := gatewayAdvertHashActive("pool-2", localA, mergedA, 3); got == h1 {
		t.Fatalf("hash unchanged after pool name change: %q", got)
	}

	// Same content, different assignment count.
	if got := gatewayAdvertHashActive("pool-1", localA, mergedA, 4); got == h1 {
		t.Fatalf("hash unchanged after assignment count change: %q", got)
	}

	// Route Type changes within the same CIDR.
	localC := map[string]unboundednetv1alpha1.GatewayNodeRoute{
		"10.0.0.0/16": {Type: "RoutedCidr"}, // type changed
		"10.1.0.0/16": {Type: "NodeCidr"},
	}

	if got := gatewayAdvertHashActive("pool-1", localC, mergedA, 3); got == h1 {
		t.Fatalf("hash unchanged after route Type change: %q", got)
	}
}

func TestGatewayAdvertHashSkipped(t *testing.T) {
	t.Parallel()

	// Pool slice order MUST NOT affect the hash.
	h1 := gatewayAdvertHashSkipped(true, []string{"pool-a", "pool-b"})
	h2 := gatewayAdvertHashSkipped(true, []string{"pool-b", "pool-a"})

	if h1 != h2 {
		t.Fatalf("hash differs for reordered pool slice: %q vs %q", h1, h2)
	}

	if got := gatewayAdvertHashSkipped(false, []string{"pool-a", "pool-b"}); got == h1 {
		t.Fatalf("hash unchanged after hasDynamicClient flip: %q", got)
	}

	if got := gatewayAdvertHashSkipped(true, []string{"pool-a"}); got == h1 {
		t.Fatalf("hash unchanged after pool set change: %q", got)
	}
}
