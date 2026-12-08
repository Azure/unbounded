// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package registryauth

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"errors"
	"io"
	"log/slog"
	"math/big"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/client-go/util/workqueue"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	authpolicy "github.com/Azure/unbounded/internal/registryauth"
	"github.com/Azure/unbounded/pkg/agent/config"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/isolation"
)

func testCACert(t *testing.T) string {
	t.Helper()

	public, private, err := ed25519.GenerateKey(rand.Reader)
	require.NoError(t, err)

	template := &x509.Certificate{SerialNumber: big.NewInt(1), IsCA: true, BasicConstraintsValid: true, KeyUsage: x509.KeyUsageCertSign}

	der, err := x509.CreateCertificate(rand.Reader, template, template, public, private)
	require.NoError(t, err)

	return string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}))
}

func testManagedPolicy(t *testing.T) authpolicy.Config {
	t.Helper()

	return authpolicy.Config{
		Mode: authpolicy.IdentityBindingMode, Registry: "myacr.azurecr.io",
		ClientID: "11111111-2222-3333-4444-555555555555", TenantID: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
		SNIName: "proxy.example.com", ProxyAddress: "10.0.0.1", Audience: "api://AKSIdentityBinding", CACert: testCACert(t),
	}
}

func policyConfigMap(t *testing.T, data string) *corev1.ConfigMap {
	t.Helper()

	return &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{Namespace: authpolicy.PolicyNamespace, Name: authpolicy.PolicyConfigMapName},
		Data:       map[string]string{authpolicy.PolicyKey: data},
	}
}

func publicationJSON(t *testing.T, pub authpolicy.Publication) string {
	t.Helper()

	data, err := json.Marshal(pub)
	require.NoError(t, err)

	return string(data)
}

func newFakeClient(t *testing.T, objects ...client.Object) client.Client {
	t.Helper()

	scheme := runtime.NewScheme()
	require.NoError(t, corev1.AddToScheme(scheme))

	return fake.NewClientBuilder().WithScheme(scheme).WithObjects(objects...).Build()
}

func TestDesiredRegistryAuth(t *testing.T) {
	t.Parallel()

	managed := testManagedPolicy(t)
	managedPublication := authpolicy.Publication{Policy: managed, PublishedAt: time.Unix(1000, 0).UTC(), RestartWindowSeconds: 600}

	tests := []struct {
		name       string
		objects    []client.Object
		wantErr    string
		wantActive bool
		wantID     string
	}{
		{
			name:   "no published policy is external",
			wantID: authpolicy.ExternalPolicyID,
		},
		{
			name:    "published external policy",
			objects: []client.Object{policyConfigMap(t, publicationJSON(t, authpolicy.Publication{Policy: authpolicy.Config{Mode: authpolicy.ExternalMode}}))},
			wantID:  authpolicy.ExternalPolicyID,
		},
		{
			name:       "published managed policy",
			objects:    []client.Object{policyConfigMap(t, publicationJSON(t, managedPublication))},
			wantActive: true,
			wantID:     managed.PolicyID(),
		},
		{
			name:    "damaged publication",
			objects: []client.Object{policyConfigMap(t, "{")},
			wantErr: "parse policy.json",
		},
	}

	for i := range tests {
		tc := tests[i]
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			r := &registryAuthReconciler{nodeName: "flex-a", policyKey: policyKey, client: newFakeClient(t, tc.objects...)}

			got, err := r.desiredRegistryAuth(t.Context())
			if tc.wantErr != "" {
				require.ErrorContains(t, err, tc.wantErr)

				return
			}

			require.NoError(t, err)
			require.Equal(t, tc.wantActive, got.active)
			require.Equal(t, tc.wantID, got.policyID)

			if tc.wantActive {
				require.Equal(t, managed.Registry, got.policy.Registry)
				require.NotEmpty(t, got.policyHash)
				require.Equal(t, managedPublication.RestartAt("flex-a"), got.restartAt)
			}
		})
	}
}

// A node reports on its own Node only when its state changes, and the external
// policy leaves no labels behind.
func TestWriteNodeStatus(t *testing.T) {
	t.Parallel()

	ctx := t.Context()
	c := newFakeClient(t, &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "flex-a", Labels: map[string]string{"keep": "me"}}})
	r := &registryAuthReconciler{nodeName: "flex-a", client: c}

	read := func() *corev1.Node {
		var node corev1.Node
		require.NoError(t, c.Get(ctx, client.ObjectKey{Name: "flex-a"}, &node))

		return &node
	}

	require.NoError(t, r.writeNodeStatus(ctx, statusLabels("abc", authpolicy.StatePending), "RestartFailed: boom"))

	node := read()
	require.Equal(t, "abc", node.Labels[authpolicy.PolicyLabel])
	require.Equal(t, string(authpolicy.StatePending), node.Labels[authpolicy.StateLabel])
	require.Equal(t, "RestartFailed: boom", node.Annotations[authpolicy.MessageAnnotation])

	version := node.ResourceVersion

	require.NoError(t, r.writeNodeStatus(ctx, statusLabels("abc", authpolicy.StatePending), "RestartFailed: boom"))
	require.Equal(t, version, read().ResourceVersion, "an unchanged status must not write the Node")

	require.NoError(t, r.writeNodeStatus(ctx, statusLabels("abc", authpolicy.StateConfigured), ""))

	node = read()
	require.Equal(t, string(authpolicy.StateConfigured), node.Labels[authpolicy.StateLabel])
	require.NotContains(t, node.Annotations, authpolicy.MessageAnnotation)

	require.NoError(t, r.writeNodeStatus(ctx, statusLabels("abc", authpolicy.StatePending), strings.Repeat("x", 2*maxStatusMessage)))
	require.Len(t, read().Annotations[authpolicy.MessageAnnotation], maxStatusMessage)

	require.NoError(t, r.writeNodeStatus(ctx, nil, ""))

	node = read()
	require.NotContains(t, node.Labels, authpolicy.PolicyLabel)
	require.NotContains(t, node.Labels, authpolicy.StateLabel)
	require.NotContains(t, node.Annotations, authpolicy.MessageAnnotation)
	require.Equal(t, "me", node.Labels["keep"])
}

// A node that reports the policy Configured withdraws the report before the
// kubelet restart that repairs it, as after a repave or reboot rebuilt the
// drop-in without the provider. A node still converging is not written.
func TestWithdrawConfigured(t *testing.T) {
	t.Parallel()

	desired := registryAuthActivePolicy{active: true, policyID: "abc"}
	log := slog.New(slog.NewTextHandler(io.Discard, nil))

	tests := []struct {
		name      string
		labels    map[string]string
		wantState authpolicy.State
		wantWrite bool
	}{
		{name: "configured for the policy", labels: statusLabels("abc", authpolicy.StateConfigured), wantState: authpolicy.StatePending, wantWrite: true},
		{name: "configured for another policy", labels: statusLabels("old", authpolicy.StateConfigured), wantState: authpolicy.StateConfigured},
		{name: "already pending", labels: statusLabels("abc", authpolicy.StatePending), wantState: authpolicy.StatePending},
		{name: "no report"},
	}

	for i := range tests {
		tc := tests[i]
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			c := newFakeClient(t, &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "flex-a", Labels: tc.labels}})
			r := &registryAuthReconciler{log: log, nodeName: "flex-a", client: c}

			var before corev1.Node
			require.NoError(t, c.Get(t.Context(), client.ObjectKey{Name: "flex-a"}, &before))

			r.withdrawConfigured(t.Context(), desired)

			var after corev1.Node
			require.NoError(t, c.Get(t.Context(), client.ObjectKey{Name: "flex-a"}, &after))
			require.Equal(t, string(tc.wantState), after.Labels[authpolicy.StateLabel])

			if !tc.wantWrite {
				require.Equal(t, before.ResourceVersion, after.ResourceVersion, "a node that does not report the policy Configured must not be written")

				return
			}

			require.Equal(t, "abc", after.Labels[authpolicy.PolicyLabel])
			require.True(t, strings.HasPrefix(after.Annotations[authpolicy.MessageAnnotation], "Reapplying: "), after.Annotations[authpolicy.MessageAnnotation])
		})
	}

	// A Node that cannot be read is left for the pass's own status write.
	r := &registryAuthReconciler{log: log, nodeName: "flex-a", client: newFakeClient(t)}
	r.withdrawConfigured(t.Context(), desired)
}

// A pass holds the host agent's lifecycle lock from start to finish. When the
// lifecycle work holds the lock, the pass is retried later without running.
func TestRegistryAuthAdapterLock(t *testing.T) {
	t.Parallel()

	held, passes := false, 0
	r := &registryAuthReconciler{log: slog.New(slog.NewTextHandler(io.Discard, nil)), ready: func() bool {
		passes++

		require.True(t, held, "a pass must run under the lock")

		return false
	}}

	busy := &registryAuthControllerAdapter{r: r, lock: func(context.Context) (func(), error) {
		return nil, errors.New("a repave holds the lock")
	}}

	result, err := busy.Reconcile(t.Context(), reconcile.Request{})
	require.NoError(t, err)
	require.Equal(t, registryAuthBusyRequeue, result.RequeueAfter)
	require.Zero(t, passes, "a pass must not run without the lock")

	locked := &registryAuthControllerAdapter{r: r, lock: func(context.Context) (func(), error) {
		held = true

		return func() { held = false }, nil
	}}

	_, err = locked.Reconcile(t.Context(), reconcile.Request{})
	require.NoError(t, err)
	require.Equal(t, 1, passes)
	require.False(t, held, "a pass must release the lock")
}

// The controller queues a pass when it starts and after every change the host
// agent reports. Reporting a change never blocks the host agent.
func TestPassTriggers(t *testing.T) {
	t.Parallel()

	var none Changes
	none.Notify()

	q := workqueue.NewTypedRateLimitingQueue(workqueue.DefaultTypedControllerRateLimiter[reconcile.Request]())
	t.Cleanup(q.ShutDown)

	take := func() {
		t.Helper()

		item, shutdown := q.Get()
		require.False(t, shutdown)
		require.Equal(t, policyKey, item.NamespacedName)
		q.Done(item)
	}

	require.NoError(t, passTriggers(none).Start(t.Context(), q))
	require.Equal(t, 1, q.Len(), "the controller must reconcile once at start")
	take()

	changes := NewChanges()
	require.NoError(t, passTriggers(changes).Start(t.Context(), q))
	take()

	changes.Notify()
	require.Eventually(t, func() bool { return q.Len() == 1 }, 5*time.Second, 10*time.Millisecond, "a reported change must queue a pass")
	take()

	idle := NewChanges()
	idle.Notify()
	idle.Notify()
	require.Len(t, idle, 1, "changes reported while no controller takes them must coalesce rather than block")
}

// The first kubelet restart for a policy waits for the node's turn in the
// fleet's restart window without charging the budget; a retry keeps its own
// backoff.
func TestBoundedRestartWaitsForNodeTurn(t *testing.T) {
	t.Parallel()

	r := &registryAuthReconciler{stateDir: t.TempDir()}
	active := &Active{Name: "kube1"}
	desired := registryAuthActivePolicy{active: true, policyHash: "h", restartAt: time.Now().Add(time.Hour), turnOffset: time.Hour}

	err := r.boundedRestartKubelet(t.Context(), active, nil, desired)
	wait, ok := restartSpreadWait(err)
	require.True(t, ok, "the first restart must wait for the node's turn: %v", err)
	require.InDelta(t, time.Hour.Seconds(), wait.Seconds(), 5)

	// The turn comes from the operator's clock. A node whose clock runs behind
	// waits no longer than its offset into the window from when it first saw
	// the policy.
	skewed := desired
	skewed.restartAt = time.Now().Add(5 * time.Hour)
	require.InDelta(t, time.Hour.Seconds(), restartTurnWait(skewed, &registryAuthBudget{FirstSeen: time.Now()}).Seconds(), 5)

	budget, err := loadRegistryAuthBudget(r.stateDir, "kube1")
	require.NoError(t, err)
	require.Zero(t, budget.Attempts, "waiting for the turn must not charge the restart budget")

	require.NoError(t, saveRegistryAuthBudget(r.stateDir, "kube1", &registryAuthBudget{PolicyHash: "h", Attempts: 1, LastAttempt: time.Now(), FirstSeen: time.Now()}))
	require.True(t, isBackoffPending(r.boundedRestartKubelet(t.Context(), active, nil, desired)))
}

func TestRegistryAuthPolicyHashStable(t *testing.T) {
	t.Parallel()

	p1 := authpolicy.Config{Mode: authpolicy.IdentityBindingMode, Registry: "r", ClientID: "c", TenantID: "t"}
	p2 := authpolicy.Config{Mode: authpolicy.IdentityBindingMode, Registry: "r", ClientID: "c", TenantID: "t"}
	p3 := authpolicy.Config{Mode: authpolicy.IdentityBindingMode, Registry: "other", ClientID: "c", TenantID: "t"}

	require.Equal(t, registryAuthPolicyHash(p1), registryAuthPolicyHash(p2))
	require.NotEqual(t, registryAuthPolicyHash(p1), registryAuthPolicyHash(p3))
}

func TestRegistryAuthBackoff(t *testing.T) {
	t.Parallel()

	require.Equal(t, registryAuthBaseBackoff, registryAuthBackoff(0))
	require.Equal(t, registryAuthBaseBackoff*2, registryAuthBackoff(1))
	require.Equal(t, registryAuthBaseBackoff*4, registryAuthBackoff(2))
	require.Equal(t, registryAuthMaxBackoff, registryAuthBackoff(20))
}

func TestLoadSaveRegistryAuthBudget(t *testing.T) {
	t.Parallel()

	dir := t.TempDir()
	slot := "kube1"

	b, err := loadRegistryAuthBudget(dir, slot)
	require.NoError(t, err)
	require.Equal(t, 0, b.Attempts)

	b.Attempts = 2
	b.PolicyHash = "abc"
	b.LastAttempt = time.Now().Truncate(time.Second)
	require.NoError(t, saveRegistryAuthBudget(dir, slot, b))

	reloaded, err := loadRegistryAuthBudget(dir, slot)
	require.NoError(t, err)
	require.Equal(t, 2, reloaded.Attempts)
	require.Equal(t, "abc", reloaded.PolicyHash)
}

func TestPendingWorkRecordRoundTrip(t *testing.T) {
	t.Parallel()

	r := &registryAuthReconciler{stateDir: t.TempDir()}
	slot := "kube1"

	pending, err := r.readPending(slot)
	require.NoError(t, err)
	require.False(t, pending.Work)

	require.NoError(t, r.savePending(slot, true))
	pending, err = r.readPending(slot)
	require.NoError(t, err)
	require.True(t, pending.Work)

	require.NoError(t, r.savePending(slot, false))
	pending, err = r.readPending(slot)
	require.NoError(t, err)
	require.False(t, pending.Work)

	path := registryAuthPendingPath(r.stateDir, slot)
	require.NoError(t, os.WriteFile(path, []byte("{not json"), 0o644))

	_, err = r.readPending(slot)
	require.Error(t, err)
}

func TestRegistryAuthFailureOutcome(t *testing.T) {
	t.Parallel()

	state, reason, message, after := registryAuthFailureOutcome(&registryAuthBudgetExhausted{budget: &registryAuthBudget{Attempts: registryAuthMaxAttempts}})
	require.Equal(t, authpolicy.StateFailed, state)
	require.Equal(t, "RestartBudgetExhausted", reason)
	require.Contains(t, message, "exhausted")
	require.Equal(t, time.Duration(0), after)

	state, reason, _, after = registryAuthFailureOutcome(&registryAuthBackoffPending{wait: 5 * time.Minute})
	require.Equal(t, authpolicy.StatePending, state)
	require.Equal(t, "RestartBackoff", reason)
	require.Equal(t, 5*time.Minute, after)

	state, reason, _, after = registryAuthFailureOutcome(os.ErrInvalid)
	require.Equal(t, authpolicy.StatePending, state)
	require.Equal(t, "RestartFailed", reason)
	require.Equal(t, registryAuthRequeue, after)
}

func TestWriteNodeFile(t *testing.T) {
	t.Parallel()

	root, err := isolation.NewDirRoot("slot1", t.TempDir())
	require.NoError(t, err)

	target := confine(root, "/etc/out", false)

	changed, err := writeNodeFile(target, []byte("one"), 0o644)
	require.NoError(t, err)
	require.True(t, changed)

	changed, err = writeNodeFile(target, []byte("one"), 0o644)
	require.NoError(t, err)
	require.False(t, changed)

	changed, err = writeNodeFile(target, []byte("two"), 0o644)
	require.NoError(t, err)
	require.True(t, changed)

	data, err := os.ReadFile(root.Path("/etc/out"))
	require.NoError(t, err)
	require.Equal(t, []byte("two"), data)
}

// TestApplyProviderToNodeConfig exercises the REAL apply path end to end:
// applyProviderToNodeConfig -> nodestart.RenderNodeConfigDropIn -> the file on
// disk under an isolation root. It uses isolation.NewDirRoot so the drop-in is
// written to a real temp directory, and it asserts on the rendered content (not
// a fake string callback) so a regression that writes an empty file, clobbers a
// customer provider, or fails to detect a change is caught.
func TestApplyProviderToNodeConfig(t *testing.T) {
	customerProvider := &goalstates.ImageCredentialProvider{
		ConfigPath: "/etc/customer/provider.json",
		BinDir:     "/opt/customer/providers",
	}

	tt := []struct {
		name       string
		policy     *authpolicy.Config
		customer   *goalstates.ImageCredentialProvider
		wantChange bool
		wantErr    bool
		wantFlags  bool
		// wantCustomer asserts the rendered drop-in still carries the customer
		// provider (external mode with a customer config) and NOT the managed pair.
		wantCustomer bool
	}{
		{
			name:       "attach with no customer provider adds managed flags",
			policy:     &authpolicy.Config{Mode: authpolicy.IdentityBindingMode},
			customer:   nil,
			wantChange: true,
			wantFlags:  true,
		},
		{
			name:       "attach rejects a different customer provider",
			policy:     &authpolicy.Config{Mode: authpolicy.IdentityBindingMode},
			customer:   customerProvider,
			wantChange: false,
			wantErr:    true,
		},
		{
			name:       "external with no customer provider leaves none",
			policy:     nil,
			customer:   nil,
			wantChange: true,
			wantFlags:  false,
		},
		{
			name:         "external preserves a customer provider",
			policy:       nil,
			customer:     customerProvider,
			wantChange:   true,
			wantFlags:    false,
			wantCustomer: true,
		},
	}

	for _, tc := range tt {
		t.Run(tc.name, func(t *testing.T) {
			rootDir := t.TempDir()
			root, err := isolation.NewDirRoot("slot1", rootDir)
			require.NoError(t, err)

			gs := &goalstates.MachineGoalState{
				NodeStart: &goalstates.NodeStart{
					NodeName: "node1",
					Kubelet: goalstates.Kubelet{
						NodeIP:                  "10.0.0.5",
						ImageCredentialProvider: tc.customer,
					},
				},
			}

			// The drop-in is written under the node-stack root at the mode-correct
			// path (nspawn -> kubelet.service.d/20-node-config.conf).
			path := filepath.Join(rootDir, goalstates.SystemdSystemDir, "kubelet.service.d", "20-node-config.conf")
			require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o755))

			changed, err := applyProviderToNodeConfig(root, isolation.ModeNSpawn, nil, gs, tc.policy)
			if tc.wantErr {
				require.Error(t, err)
				require.False(t, changed)

				return
			}

			require.NoError(t, err)
			require.Equal(t, tc.wantChange, changed)
			require.Equal(t, tc.customer, gs.NodeStart.Kubelet.ImageCredentialProvider, "applying provider flags must not mutate the configured provider")

			data, readErr := os.ReadFile(path)
			if !tc.wantChange {
				// No write happened when nothing changed; the file need not exist yet.
				require.True(t, os.IsNotExist(readErr) || readErr != nil, "no change expected but file may or may not exist")

				return
			}

			require.NoError(t, readErr)

			if tc.wantFlags {
				require.Contains(t, string(data), "--image-credential-provider-config="+goalstates.RegistryAuthCredentialConfigPath)
				require.Contains(t, string(data), "--image-credential-provider-bin-dir="+goalstates.RegistryAuthProviderBinDir)
			} else {
				require.NotContains(t, string(data), "--image-credential-provider-config="+goalstates.RegistryAuthCredentialConfigPath)
				require.NotContains(t, string(data), "--image-credential-provider-bin-dir="+goalstates.RegistryAuthProviderBinDir)
			}

			if tc.wantCustomer {
				// The customer provider must survive; the managed pair must not appear.
				require.Contains(t, string(data), "--image-credential-provider-config="+customerProvider.ConfigPath)
				require.Contains(t, string(data), "--image-credential-provider-bin-dir="+customerProvider.BinDir)
			}

			// The non-provider node args are always preserved by the template.
			require.Contains(t, string(data), "--hostname-override=node1")
			require.Contains(t, string(data), "--node-ip=10.0.0.5")
		})
	}
}

// TestApplyProviderToNodeConfigRoundtrip drives the real apply path through a
// full attach -> detach round trip on one root, asserting the on-disk content at
// each step and that detach removes only the managed pair (leaving a customer
// provider, if present, intact).
func TestApplyProviderToNodeConfigRoundtrip(t *testing.T) {
	rootDir := t.TempDir()
	root, err := isolation.NewDirRoot("slot1", rootDir)
	require.NoError(t, err)

	gs := &goalstates.MachineGoalState{
		NodeStart: &goalstates.NodeStart{
			NodeName: "node1",
			Kubelet: goalstates.Kubelet{
				NodeIP: "10.0.0.5",
			},
		},
	}
	path := filepath.Join(rootDir, goalstates.SystemdSystemDir, "kubelet.service.d", "20-node-config.conf")
	require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o755))

	// Step 1: attach. The managed pair appears.
	changed, err := applyProviderToNodeConfig(root, isolation.ModeNSpawn, nil, gs, &authpolicy.Config{Mode: authpolicy.IdentityBindingMode})
	require.NoError(t, err)
	require.True(t, changed)

	data, err := os.ReadFile(path)
	require.NoError(t, err)
	require.Contains(t, string(data), "--image-credential-provider-config="+goalstates.RegistryAuthCredentialConfigPath)
	require.Contains(t, string(data), "--image-credential-provider-bin-dir="+goalstates.RegistryAuthProviderBinDir)

	changed, err = applyProviderToNodeConfig(root, isolation.ModeNSpawn, nil, gs, &authpolicy.Config{Mode: authpolicy.IdentityBindingMode})
	require.NoError(t, err)
	require.False(t, changed, "reapplying the same provider must not require another restart")

	// Step 2: detach with no customer provider. The managed pair is removed.
	changed, err = applyProviderToNodeConfig(root, isolation.ModeNSpawn, nil, gs, nil)
	require.NoError(t, err)
	require.True(t, changed)

	data, err = os.ReadFile(path)
	require.NoError(t, err)
	require.NotContains(t, string(data), "--image-credential-provider-config="+goalstates.RegistryAuthCredentialConfigPath)
	require.NotContains(t, string(data), "--image-credential-provider-bin-dir="+goalstates.RegistryAuthProviderBinDir)

	// Step 3: attach again on a fresh goal state that carries a customer
	// provider -> must be rejected, and the on-disk content must be untouched.
	gs2 := &goalstates.MachineGoalState{
		NodeStart: &goalstates.NodeStart{
			NodeName: "node1",
			Kubelet: goalstates.Kubelet{
				NodeIP: "10.0.0.5",
				ImageCredentialProvider: &goalstates.ImageCredentialProvider{
					ConfigPath: "/etc/customer/provider.json",
					BinDir:     "/opt/customer/providers",
				},
			},
		},
	}
	before, err := os.ReadFile(path)
	require.NoError(t, err)

	changed, err = applyProviderToNodeConfig(root, isolation.ModeNSpawn, nil, gs2, &authpolicy.Config{Mode: authpolicy.IdentityBindingMode})
	require.Error(t, err)
	require.False(t, changed)

	after, err := os.ReadFile(path)
	require.NoError(t, err)
	require.Equal(t, before, after, "rejected attach must not modify the drop-in")
}

// The drop-in is rewritten only when its provider flags must change, so an
// agent-only upgrade that renders the node config differently restarts no
// kubelet.
func TestApplyProviderToNodeConfigLeavesCurrentDropIn(t *testing.T) {
	t.Parallel()

	gs := &goalstates.MachineGoalState{
		NodeStart: &goalstates.NodeStart{NodeName: "node1", Kubelet: goalstates.Kubelet{NodeIP: "10.0.0.5"}},
	}
	managed := &authpolicy.Config{Mode: authpolicy.IdentityBindingMode}
	withFlags := "[Service]\nEnvironment=\"OLD=1 " + strings.Join(registryAuthProviderFlags(), " ") + "\"\n"
	withoutFlags := "[Service]\nEnvironment=\"OLD=1\"\n"

	tests := []struct {
		name        string
		existing    string
		policy      *authpolicy.Config
		wantChanged bool
	}{
		{name: "external keeps a drop-in without managed flags", existing: withoutFlags},
		{name: "managed keeps a drop-in with managed flags", existing: withFlags, policy: managed},
		{name: "managed rewrites a drop-in without managed flags", existing: withoutFlags, policy: managed, wantChanged: true},
		{name: "external rewrites a drop-in with managed flags", existing: withFlags, wantChanged: true},
	}

	for i := range tests {
		tc := tests[i]
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			root, err := isolation.NewDirRoot("slot1", t.TempDir())
			require.NoError(t, err)

			path := registryAuthNodeConfigDropIn(root, isolation.ModeNSpawn)
			require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o755))
			require.NoError(t, os.WriteFile(path, []byte(tc.existing), 0o644))

			changed, err := applyProviderToNodeConfig(root, isolation.ModeNSpawn, nil, gs, tc.policy)
			require.NoError(t, err)
			require.Equal(t, tc.wantChanged, changed)

			data, err := os.ReadFile(path)
			require.NoError(t, err)

			if !tc.wantChanged {
				require.Equal(t, tc.existing, string(data))

				return
			}

			require.Equal(t, tc.policy != nil, hasManagedProviderFlags(data))
		})
	}
}

// The token proxy CA path is shared with other node tooling, so the agent
// creates, rotates, and removes only a certificate it wrote.
func TestProxyCAOwnership(t *testing.T) {
	t.Parallel()

	caA, caB, foreign := []byte("ca-a\n"), []byte("ca-b\n"), []byte("foreign\n")

	setup := func(t *testing.T, existing []byte) (isolation.DirRoot, string) {
		t.Helper()

		root, err := isolation.NewDirRoot("slot1", t.TempDir())
		require.NoError(t, err)

		caPath := root.Path(goalstates.RegistryAuthProxyCAPath)
		if existing != nil {
			require.NoError(t, os.MkdirAll(filepath.Dir(caPath), 0o755))
			require.NoError(t, os.WriteFile(caPath, existing, 0o644))
		}

		return root, caPath
	}

	requireContent := func(t *testing.T, path string, want []byte) {
		t.Helper()

		data, err := os.ReadFile(path)
		require.NoError(t, err)
		require.Equal(t, want, data)
	}

	t.Run("creates, rotates, and removes its own certificate", func(t *testing.T) {
		t.Parallel()

		root, caPath := setup(t, nil)

		require.NoError(t, installProxyCA(root, caA))
		requireContent(t, caPath, caA)
		require.NoError(t, installProxyCA(root, caB))
		requireContent(t, caPath, caB)

		require.NoError(t, releaseProxyCA(root))
		require.NoFileExists(t, caPath)
		require.NoFileExists(t, root.Path(goalstates.RegistryAuthOwnedProxyCAPath))
	})

	t.Run("keeps a matching certificate it did not write", func(t *testing.T) {
		t.Parallel()

		root, caPath := setup(t, caA)

		require.NoError(t, installProxyCA(root, caA))
		require.NoError(t, releaseProxyCA(root))
		requireContent(t, caPath, caA)
	})

	t.Run("refuses to overwrite a different certificate", func(t *testing.T) {
		t.Parallel()

		root, caPath := setup(t, foreign)

		require.ErrorContains(t, installProxyCA(root, caA), "refusing to overwrite")
		requireContent(t, caPath, foreign)
	})

	t.Run("keeps a certificate replaced after it was written", func(t *testing.T) {
		t.Parallel()

		root, caPath := setup(t, nil)

		require.NoError(t, installProxyCA(root, caA))
		require.NoError(t, os.WriteFile(caPath, foreign, 0o644))

		require.ErrorContains(t, installProxyCA(root, caA), "refusing to overwrite")
		require.NoError(t, releaseProxyCA(root))
		requireContent(t, caPath, foreign)
		require.NoFileExists(t, root.Path(goalstates.RegistryAuthOwnedProxyCAPath))
	})

	t.Run("refuses a symlinked path", func(t *testing.T) {
		t.Parallel()

		root, _ := setup(t, nil)
		outside := t.TempDir()

		require.NoError(t, os.MkdirAll(root.Path("/etc"), 0o755))
		require.NoError(t, os.Symlink(outside, root.Path("/etc/kubernetes")))

		require.ErrorContains(t, installProxyCA(root, caA), "symlink")

		entries, err := os.ReadDir(outside)
		require.NoError(t, err)
		require.Empty(t, entries)
	})
}

func TestEffectiveManagedFlags(t *testing.T) {
	t.Parallel()

	m0, m1 := registryAuthProviderFlags()[0], registryAuthProviderFlags()[1]

	tt := []struct {
		name string
		argv []string
		want bool
	}{
		{
			name: "managed flags effective",
			argv: []string{"kubelet", "--hostname-override=n1", m0, m1},
			want: true,
		},
		{
			name: "no provider flags",
			argv: []string{"kubelet", "--hostname-override=n1"},
			want: false,
		},
	}

	for _, tc := range tt {
		t.Run(tc.name, func(t *testing.T) {
			require.Equal(t, tc.want, registryAuthEffectiveManagedFlags(tc.argv))
		})
	}
}

// TestVerifyKubeletExternalSplitFormManagedFlags is the regression the review
// called out: the external-mode verifyKubelet check must NOT acknowledge a
// running kubelet whose argv carries the managed provider in SPLIT form
// (--flag value, two tokens), as produced by KUBELET_EXTRA_ARGS or an
// environment-sourced drop-in. A bare exact-inline-token match would miss the
// split form and falsely conclude the managed provider was removed. The check
// must detect the managed provider in effect from the split-form argv, whether
// both flags or a single remaining managed flag are present.
func TestVerifyKubeletExternalSplitFormManagedFlags(t *testing.T) {
	t.Parallel()

	cfg := goalstates.RegistryAuthCredentialConfigPath
	bin := goalstates.RegistryAuthProviderBinDir

	tt := []struct {
		name string
		argv []string
		// wantHasManaged is what registryAuthArgvHasManagedFlags (the external
		// check) must return. true == managed provider still in effect, so the
		// external acknowledgment must be rejected.
		wantHasManaged bool
	}{
		{
			name:           "split-form both managed flags in effect",
			argv:           []string{"kubelet", "--image-credential-provider-config", cfg, "--image-credential-provider-bin-dir", bin},
			wantHasManaged: true,
		},
		{
			name:           "split-form single remaining managed config flag",
			argv:           []string{"kubelet", "--image-credential-provider-config", cfg},
			wantHasManaged: true,
		},
		{
			name:           "split-form single remaining managed bin-dir flag",
			argv:           []string{"kubelet", "--image-credential-provider-bin-dir", bin},
			wantHasManaged: true,
		},
		{
			name:           "inline-form managed flags in effect",
			argv:           []string{"kubelet", "--image-credential-provider-config=" + cfg, "--image-credential-provider-bin-dir=" + bin},
			wantHasManaged: true,
		},
		{
			name:           "customer split-form provider is not the managed one",
			argv:           []string{"kubelet", "--image-credential-provider-config", "/etc/customer/provider.json", "--image-credential-provider-bin-dir", "/opt/customer/providers"},
			wantHasManaged: false,
		},
		{
			name:           "no provider flags at all",
			argv:           []string{"kubelet", "--hostname-override=n1", "--node-ip=10.0.0.5"},
			wantHasManaged: false,
		},
		{
			name:           "split-form repeated flag overridden to customer value",
			argv:           []string{"kubelet", "--image-credential-provider-config", cfg, "--image-credential-provider-config", "/etc/customer/provider.json"},
			wantHasManaged: false,
		},
	}

	for _, tc := range tt {
		t.Run(tc.name, func(t *testing.T) {
			require.Equal(t, tc.wantHasManaged, registryAuthArgvHasManagedFlags(tc.argv),
				"external-mode verifyKubelet must recognize the managed provider in this argv form")
		})
	}
}

// TestVerifyKubeletExternalSplitFormIsRegression exercises the full
// verifyKubelet method with a FakeBackend whose Exec returns a MainPID and a
// NUL-separated /proc/<pid>/cmdline carrying the managed provider flags in
// split form. This is the exact counterexample from the review: a kubelet
// running with KUBELET_EXTRA_ARGS supplying the managed provider in split form
// must NOT be acknowledged as external.
func TestVerifyKubeletExternalSplitFormIsRegression(t *testing.T) {
	t.Parallel()

	cfg := goalstates.RegistryAuthCredentialConfigPath
	bin := goalstates.RegistryAuthProviderBinDir
	argv := []string{
		"kubelet",
		"--image-credential-provider-config", cfg,
		"--image-credential-provider-bin-dir", bin,
	}

	// FakeBackend: first Exec call is systemctl show MainPID, second is
	// cat /proc/<pid>/cmdline.
	callCount := 0
	backend := &isolation.FakeBackend{
		FakeMode: isolation.ModeNSpawn,
		Dir:      t.TempDir(),
		ExecFunc: func(spec isolation.ExecSpec) (isolation.ExecResult, error) {
			callCount++

			switch {
			case len(spec.Args) > 0 && spec.Args[0] == "systemctl":
				return isolation.ExecResult{Stdout: "4242\n"}, nil
			case len(spec.Args) > 0 && spec.Args[0] == "cat":
				return isolation.ExecResult{Stdout: strings.Join(argv, "\x00")}, nil
			default:
				t.Fatalf("unexpected Exec: %v", spec.Args)
			}

			return isolation.ExecResult{}, nil
		},
	}

	r := &registryAuthReconciler{
		log:      slog.New(slog.NewTextHandler(os.Stderr, nil)),
		nodeName: "test-machine",
		executors: Executors{
			isolation.ModeNSpawn: func(*slog.Logger, *config.AgentConfig) Executor {
				return backend
			},
		},
	}

	active := &Active{
		Name: "test-machine",
		Mode: isolation.ModeNSpawn,
	}

	// External policy: active=false means we want to confirm no managed flags.
	desired := registryAuthActivePolicy{active: false}

	ready, err := r.verifyKubelet(context.Background(), active, desired)
	require.NoError(t, err)
	require.False(t, ready, "verifyKubelet must reject external acknowledgment when split-form managed flags are in the running kubelet argv")
}

// scriptedReader answers Get with errs in order, repeating the last one.
type scriptedReader struct {
	client.Reader
	errs  []error
	calls int
}

func (s *scriptedReader) Get(context.Context, client.ObjectKey, client.Object, ...client.GetOption) error {
	err := s.errs[min(s.calls, len(s.errs)-1)]
	s.calls++

	return err
}

// A node that may not read the policy, as in a cluster without Unbounded, keeps
// waiting without starting its controller, and starts once access appears.
func TestWaitForPolicyAccess(t *testing.T) {
	t.Parallel()

	resource := schema.GroupResource{Resource: "configmaps"}
	forbidden := apierrors.NewForbidden(resource, authpolicy.PolicyConfigMapName, errors.New("denied"))
	notFound := apierrors.NewNotFound(resource, authpolicy.PolicyConfigMapName)
	log := slog.New(slog.NewTextHandler(io.Discard, nil))

	reader := &scriptedReader{errs: []error{forbidden, forbidden, notFound}}
	require.True(t, waitForPolicyAccess(t.Context(), log, reader, time.Millisecond, time.Millisecond))
	require.Equal(t, 3, reader.calls)

	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Millisecond)
	defer cancel()

	require.False(t, waitForPolicyAccess(ctx, log, &scriptedReader{errs: []error{forbidden}}, time.Millisecond, time.Millisecond))

	for _, node := range []string{"flex-a", "flex-b"} {
		wait := staggered(accessRecheck, node)
		require.GreaterOrEqual(t, wait, accessRecheck*3/4)
		require.Less(t, wait, accessRecheck*5/4)
		require.Equal(t, wait, staggered(accessRecheck, node))
	}
}
