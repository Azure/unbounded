// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package registryauth

import (
	"context"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	authpolicy "github.com/Azure/unbounded/internal/registryauth"
	"github.com/Azure/unbounded/pkg/agent/config"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/isolation"
)

// fakeNodeStack models the systemd manager and kubelet of an nspawn node stack:
// a kubelet restart picks up the provider flags its drop-ins carry.
type fakeNodeStack struct {
	root     isolation.DirRoot
	argv     []string
	pid      int
	restarts int
	// rejectProvider makes a kubelet started with the provider flags exit at
	// startup, as one that cannot run the provider config does.
	rejectProvider bool
	crashing       bool
}

func (f *fakeNodeStack) Status(context.Context, isolation.SlotRef) (isolation.Status, error) {
	return isolation.Status{Running: true}, nil
}

func (f *fakeNodeStack) Exec(_ context.Context, _ isolation.SlotRef, spec isolation.ExecSpec) (isolation.ExecResult, error) {
	args := strings.Join(spec.Args, " ")

	switch {
	case args == "systemctl daemon-reload":
	case strings.HasPrefix(args, "systemctl restart "):
		f.restart()
	case strings.HasPrefix(args, "systemctl show -p MainPID --value"):
		if f.crashing {
			return isolation.ExecResult{Stdout: "0\n"}, nil
		}

		return isolation.ExecResult{Stdout: fmt.Sprintf("%d\n", f.pid)}, nil
	case strings.HasPrefix(args, "systemctl show -p ActiveState"):
		if f.crashing {
			return isolation.ExecResult{Stdout: fmt.Sprintf("ActiveState=activating\nSubState=auto-restart\nMainPID=0\nNRestarts=%d\n", f.restarts)}, nil
		}

		return isolation.ExecResult{Stdout: fmt.Sprintf("ActiveState=active\nSubState=running\nMainPID=%d\nNRestarts=0\n", f.pid)}, nil
	case args == fmt.Sprintf("cat /proc/%d/cmdline", f.pid):
		return isolation.ExecResult{Stdout: strings.Join(f.argv, "\x00")}, nil
	default:
		return isolation.ExecResult{}, fmt.Errorf("unexpected command %q", args)
	}

	return isolation.ExecResult{}, nil
}

func (f *fakeNodeStack) restart() {
	f.restarts++
	f.pid++
	f.argv = []string{"/usr/local/bin/kubelet", "--config=/var/lib/kubelet/config.yaml"}

	withProvider := false

	for _, dropIn := range []string{registryAuthNodeConfigDropInPath(isolation.ModeNSpawn), legacyInstallerDropInPath} {
		if data, err := os.ReadFile(f.root.Path(dropIn)); err == nil && hasManagedProviderFlags(data) {
			withProvider = true
		}
	}

	if withProvider {
		f.argv = append(f.argv, registryAuthProviderFlags()...)
	}

	f.crashing = withProvider && f.rejectProvider
}

type passHarness struct {
	r     *registryAuthReconciler
	node  *fakeNodeStack
	root  isolation.DirRoot
	slot  string
	nodes client.Client
}

// newPassHarness returns a reconciler for an eligible Linux Flex node whose
// kubelet runs without the provider, and the published policy.
func newPassHarness(t *testing.T, policy authpolicy.Config, mutate func(*corev1.Node)) *passHarness {
	t.Helper()

	root, err := isolation.NewDirRoot("kube1", t.TempDir())
	require.NoError(t, err)

	gs := &goalstates.MachineGoalState{
		NodeStart: &goalstates.NodeStart{NodeName: "node1", RootOverride: root, Kubelet: goalstates.Kubelet{NodeIP: "10.0.0.5"}},
		RootFS:    &goalstates.RootFS{HostArch: "amd64"},
	}
	_, err = applyProviderToNodeConfig(root, isolation.ModeNSpawn, nil, gs, nil)
	require.NoError(t, err)
	require.NoError(t, os.MkdirAll(root.Path("/var/lib/kubelet"), 0o755))
	require.NoError(t, os.WriteFile(root.Path("/var/lib/kubelet/config.yaml"), []byte("kind: KubeletConfiguration\n"), 0o644))

	node := &corev1.Node{
		ObjectMeta: metav1.ObjectMeta{Name: "node1", Labels: authpolicy.NodeSelector()},
		Status:     corev1.NodeStatus{NodeInfo: corev1.NodeSystemInfo{KubeletVersion: "v1.34.2"}},
	}
	if mutate != nil {
		mutate(node)
	}

	objects := []client.Object{node}
	if policy.Mode != "" {
		objects = append(objects, policyConfigMap(t, publicationJSON(t, authpolicy.NewPublication(policy, time.Now().Add(-time.Hour), 1))))
	}

	stack := &fakeNodeStack{root: root}
	stack.restart()
	stack.restarts = 0

	nodes := newFakeClient(t, objects...)

	return &passHarness{
		root:  root,
		slot:  "kube1",
		node:  stack,
		nodes: nodes,
		r: &registryAuthReconciler{
			log:       slog.New(slog.DiscardHandler),
			nodeName:  "node1",
			policyKey: policyKey,
			active: func(*slog.Logger) (*Active, error) {
				return &Active{Name: "kube1", Mode: isolation.ModeNSpawn}, nil
			},
			executors: Executors{isolation.ModeNSpawn: func(*slog.Logger, *config.AgentConfig) Executor { return stack }},
			client:    nodes,
			stateDir:  t.TempDir(),
			nodeStart: func(*slog.Logger, *Active) (*goalstates.MachineGoalState, error) {
				return gs, nil
			},
			ensureProvider: func(context.Context, *slog.Logger, *Active, *goalstates.MachineGoalState) error { return nil },
			kubeletStart:   10 * time.Millisecond,
		},
	}
}

func (h *passHarness) pass(t *testing.T) *corev1.Node {
	t.Helper()

	_, err := h.r.ReconcileRegistryAuth(t.Context())
	require.NoError(t, err)

	var node corev1.Node
	require.NoError(t, h.nodes.Get(t.Context(), client.ObjectKey{Name: "node1"}, &node))

	return &node
}

func (h *passHarness) dropInHasProvider(t *testing.T) bool {
	t.Helper()

	data, err := os.ReadFile(h.root.Path(registryAuthNodeConfigDropInPath(isolation.ModeNSpawn)))
	require.NoError(t, err)

	return hasManagedProviderFlags(data)
}

func TestReconcileAppliesManagedPolicy(t *testing.T) {
	t.Parallel()

	policy := testManagedPolicy(t)
	h := newPassHarness(t, policy, nil)

	node := h.pass(t)
	require.Equal(t, string(authpolicy.StateConfigured), node.Labels[authpolicy.StateLabel])
	require.Equal(t, policy.PolicyID(), node.Labels[authpolicy.PolicyLabel])
	require.True(t, h.dropInHasProvider(t))
	require.Equal(t, 1, h.node.restarts)

	h.pass(t)
	require.Equal(t, 1, h.node.restarts, "a converged node must not restart its kubelet again")
}

// The operator grants the token audience to, and counts, only Linux Flex
// nodes, so a managed policy leaves every other node's kubelet alone.
func TestReconcileSkipsIneligibleNode(t *testing.T) {
	t.Parallel()

	h := newPassHarness(t, testManagedPolicy(t), func(n *corev1.Node) { delete(n.Labels, authpolicy.FlexNodeLabel) })

	node := h.pass(t)
	require.False(t, h.dropInHasProvider(t))
	require.Zero(t, h.node.restarts)
	require.NotContains(t, node.Labels, authpolicy.PolicyLabel, "a node outside the policy's selector must not report it")
}

// A kubelet that cannot run the managed provider config would exit at startup,
// so the agent reports why and never writes the flags.
func TestReconcileRefusesUnsupportedKubelet(t *testing.T) {
	t.Parallel()

	tests := map[string]struct {
		mutate  func(*corev1.Node)
		argv    []string
		dropIns map[string]string
		want    string
	}{
		"old kubelet": {
			mutate: func(n *corev1.Node) { n.Status.NodeInfo.KubeletVersion = "v1.33.5" },
			want:   "older than 1.34.0",
		},
		"gate disabled by flag": {
			argv: []string{"--feature-gates=Foo=true," + podTokenFeature + "=false"},
			want: "disables " + podTokenFeature,
		},
		"gate disabled by config drop-in": {
			argv: []string{"--config-dir=/etc/kubernetes/kubelet.conf.d"},
			dropIns: map[string]string{
				"/var/lib/kubelet/config.yaml":                         "featureGates:\n  " + podTokenFeature + ": true\n",
				"/etc/kubernetes/kubelet.conf.d/10-gates.conf":         "featureGates:\n  " + podTokenFeature + ": false\n",
				"/etc/kubernetes/kubelet.conf.d/notes.txt":             "featureGates:\n  " + podTokenFeature + ": true\n",
				"/etc/kubernetes/kubelet.conf.d/05-earlier-gates.conf": "featureGates:\n  " + podTokenFeature + ": true\n",
			},
			want: "disables " + podTokenFeature,
		},
	}

	for name, tc := range tests {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newPassHarness(t, testManagedPolicy(t), tc.mutate)
			h.node.argv = append(h.node.argv, tc.argv...)

			for file, content := range tc.dropIns {
				require.NoError(t, os.MkdirAll(filepath.Dir(h.root.Path(file)), 0o755))
				require.NoError(t, os.WriteFile(h.root.Path(file), []byte(content), 0o644))
			}

			node := h.pass(t)
			require.Equal(t, string(authpolicy.StateFailed), node.Labels[authpolicy.StateLabel])
			require.Contains(t, node.Annotations[authpolicy.MessageAnnotation], tc.want)
			require.False(t, h.dropInHasProvider(t))
			require.Zero(t, h.node.restarts)
		})
	}
}

// A kubelet that exits after restarting with the provider gets the provider
// rolled back at once, so the node does not stay NotReady, and once the budget
// is spent the provider stays off.
func TestReconcileRollsBackKubeletThatDoesNotStayRunning(t *testing.T) {
	t.Parallel()

	h := newPassHarness(t, testManagedPolicy(t), nil)
	h.node.rejectProvider = true

	node := h.pass(t)
	require.Equal(t, string(authpolicy.StatePending), node.Labels[authpolicy.StateLabel])
	require.Contains(t, node.Annotations[authpolicy.MessageAnnotation], "KubeletUnhealthy")
	require.Contains(t, node.Annotations[authpolicy.MessageAnnotation], "removed the managed provider")
	require.False(t, h.dropInHasProvider(t))
	require.False(t, h.node.crashing, "the rolled-back kubelet must run again")
	require.Equal(t, 2, h.node.restarts, "one charged restart and one rollback")

	budget, err := loadRegistryAuthBudget(h.r.stateDir, h.slot)
	require.NoError(t, err)
	require.Equal(t, 1, budget.Attempts)

	// While the backoff runs, the provider stays off the kubelet.
	node = h.pass(t)
	require.Contains(t, node.Annotations[authpolicy.MessageAnnotation], "RestartBackoff")
	require.False(t, h.dropInHasProvider(t))
	require.Equal(t, 2, h.node.restarts)

	budget.Attempts = registryAuthMaxAttempts
	require.NoError(t, saveRegistryAuthBudget(h.r.stateDir, h.slot, budget))

	node = h.pass(t)
	require.Equal(t, string(authpolicy.StateFailed), node.Labels[authpolicy.StateLabel])
	require.False(t, h.dropInHasProvider(t))
	require.Equal(t, 2, h.node.restarts, "a spent budget restarts nothing")
}

// A node whose budget was spent, but whose kubelet now runs the policy, has
// converged.
func TestReconcileVerifiesBeforeReportingBudgetSpent(t *testing.T) {
	t.Parallel()

	policy := testManagedPolicy(t)
	h := newPassHarness(t, policy, nil)
	_, err := applyProviderToNodeConfig(h.root, isolation.ModeNSpawn, nil, h.r.nodeStartFor(t), &policy)
	require.NoError(t, err)
	h.node.restart()

	desired := desiredFromPublication(authpolicy.NewPublication(policy, time.Now(), 1), "node1")
	require.NoError(t, saveRegistryAuthBudget(h.r.stateDir, h.slot, &registryAuthBudget{
		PolicyHash: desired.policyHash, Attempts: registryAuthMaxAttempts, LastAttempt: time.Now(), FirstSeen: time.Now(),
	}))

	node := h.pass(t)
	require.Equal(t, string(authpolicy.StateConfigured), node.Labels[authpolicy.StateLabel])

	budget, err := loadRegistryAuthBudget(h.r.stateDir, h.slot)
	require.NoError(t, err)
	require.Zero(t, budget.Attempts)
}

// nspawn and container slots alternate across repaves, so the records of a
// slot that is not active are dropped: it starts afresh when it runs again.
func TestReconcileForgetsInactiveSlots(t *testing.T) {
	t.Parallel()

	h := newPassHarness(t, testManagedPolicy(t), nil)
	require.NoError(t, saveRegistryAuthBudget(h.r.stateDir, "kube2", &registryAuthBudget{PolicyHash: "h", Attempts: registryAuthMaxAttempts}))
	require.NoError(t, writeJSONFile(registryAuthPendingPath(h.r.stateDir, "kube2"), &registryAuthPending{Work: true}))

	h.pass(t)

	for _, path := range []string{registryAuthBudgetPath(h.r.stateDir, "kube2"), registryAuthPendingPath(h.r.stateDir, "kube2")} {
		_, err := os.Stat(path)
		require.True(t, os.IsNotExist(err), "%s must be removed", path)
	}

	_, err := os.Stat(registryAuthBudgetPath(h.r.stateDir, h.slot))
	require.NoError(t, err, "the active slot keeps its records")
}

// Nodes the retired per-node installer configured keep its drop-in, which
// forces the provider flags, until the agent removes it and restarts the
// kubelet without it.
func TestReconcileRemovesLegacyInstallerDropIn(t *testing.T) {
	t.Parallel()

	h := newPassHarness(t, authpolicy.Config{}, nil)

	legacyDropIn := legacyInstallerMarker + "[Service]\nExecStart=\nExecStart=/usr/local/bin/kubelet " + strings.Join(registryAuthProviderFlags(), " ") + "\n"
	for file, content := range map[string]string{
		legacyInstallerOwnerPath:   legacyInstallerMarker,
		legacyInstallerRestartPath: legacyInstallerMarker,
		legacyInstallerDropInPath:  legacyDropIn,
	} {
		require.NoError(t, os.MkdirAll(filepath.Dir(h.root.Path(file)), 0o755))
		require.NoError(t, os.WriteFile(h.root.Path(file), []byte(content), 0o644))
	}

	h.node.restart()
	h.node.restarts = 0

	node := h.pass(t)
	require.Equal(t, 1, h.node.restarts)
	require.False(t, registryAuthArgvHasManagedFlags(h.node.argv))
	require.NotContains(t, node.Labels, authpolicy.PolicyLabel)

	for _, file := range []string{legacyInstallerDropInPath, legacyInstallerOwnerPath, legacyInstallerRestartPath} {
		_, err := os.Stat(h.root.Path(file))
		require.True(t, os.IsNotExist(err), "%s must be removed", file)
	}
}

// A drop-in at the legacy path that the retired installer did not write is
// left alone.
func TestReconcileKeepsUnownedLegacyDropIn(t *testing.T) {
	t.Parallel()

	h := newPassHarness(t, authpolicy.Config{}, nil)
	path := h.root.Path(legacyInstallerDropInPath)
	require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o755))
	require.NoError(t, os.WriteFile(path, []byte(legacyInstallerMarker+"[Service]\n"), 0o644))

	h.pass(t)
	require.FileExists(t, path)
	require.Zero(t, h.node.restarts)
}

// A pass that fails before changing anything the kubelet reads owes no restart,
// and a change only to what the provider reads on each pull, such as the token
// proxy CA, restarts no kubelet.
func TestReconcileOwesRestartOnlyForKubeletInputs(t *testing.T) {
	t.Parallel()

	policy := testManagedPolicy(t)
	h := newPassHarness(t, policy, nil)
	h.r.ensureProvider = func(context.Context, *slog.Logger, *Active, *goalstates.MachineGoalState) error {
		return fmt.Errorf("mirror unavailable")
	}

	node := h.pass(t)
	require.Contains(t, node.Annotations[authpolicy.MessageAnnotation], "mirror unavailable")

	pending, err := h.r.readPending(h.slot)
	require.NoError(t, err)
	require.False(t, pending.Work, "a failed download must not owe a kubelet restart")

	h.r.ensureProvider = func(context.Context, *slog.Logger, *Active, *goalstates.MachineGoalState) error { return nil }
	h.pass(t)
	require.Equal(t, 1, h.node.restarts)

	rotated := policy
	rotated.CACert = testCACert(t)

	var cm corev1.ConfigMap
	require.NoError(t, h.nodes.Get(t.Context(), policyKey, &cm))
	cm.Data[authpolicy.PolicyKey] = publicationJSON(t, authpolicy.NewPublication(rotated, time.Now().Add(-time.Hour), 1))
	require.NoError(t, h.nodes.Update(t.Context(), &cm))

	node = h.pass(t)
	require.Equal(t, rotated.PolicyID(), node.Labels[authpolicy.PolicyLabel])
	require.Equal(t, string(authpolicy.StateConfigured), node.Labels[authpolicy.StateLabel])
	require.Equal(t, 1, h.node.restarts, "rotating the token proxy CA must not restart the kubelet")

	ca, err := os.ReadFile(h.root.Path(goalstates.RegistryAuthProxyCAPath))
	require.NoError(t, err)
	require.Equal(t, rotated.CACert, string(ca))
}

// A publication from a newer operator that this agent cannot fully read is
// reported against the policy it names, and nothing is applied.
func TestReconcileReportsUnreadablePolicy(t *testing.T) {
	t.Parallel()

	h := newPassHarness(t, authpolicy.Config{}, nil)
	require.NoError(t, h.nodes.Create(t.Context(), policyConfigMap(t, `{"policy":{"mode":"external"},"policyID":"0123456789abcdef","futureField":1}`)))

	node := h.pass(t)
	require.Equal(t, "0123456789abcdef", node.Labels[authpolicy.PolicyLabel])
	require.Equal(t, string(authpolicy.StateFailed), node.Labels[authpolicy.StateLabel])
	require.Contains(t, node.Annotations[authpolicy.MessageAnnotation], "PolicyUnreadable")
	require.Zero(t, h.node.restarts)
}

func (r *registryAuthReconciler) nodeStartFor(t *testing.T) *goalstates.MachineGoalState {
	t.Helper()

	gs, err := r.nodeStart(r.log, nil)
	require.NoError(t, err)

	return gs
}

// A kubelet that crash-loops on the provider after an interrupted rollback has
// it rolled back on the next pass, although the kubelet support check cannot
// read a kubelet that is not running.
func TestReconcileRollsBackCrashLoopAfterInterruptedRollback(t *testing.T) {
	t.Parallel()

	policy := testManagedPolicy(t)
	h := newPassHarness(t, policy, nil)
	h.node.rejectProvider = true

	_, err := applyProviderToNodeConfig(h.root, isolation.ModeNSpawn, nil, h.r.nodeStartFor(t), &policy)
	require.NoError(t, err)
	h.node.restart()
	require.True(t, h.node.crashing)

	desired := desiredFromPublication(authpolicy.NewPublication(policy, time.Now(), 1), "node1")
	require.NoError(t, saveRegistryAuthBudget(h.r.stateDir, h.slot, &registryAuthBudget{
		PolicyHash: desired.policyHash, Attempts: 1, LastAttempt: time.Now(), FirstSeen: time.Now(),
	}))

	node := h.pass(t)
	require.False(t, h.dropInHasProvider(t))
	require.False(t, h.node.crashing, "the kubelet must run again without the provider")
	require.Contains(t, node.Annotations[authpolicy.MessageAnnotation], "RestartBackoff")
}

// Every managed policy sets the same flags, so a kubelet that has not restarted
// since the restart for a new policy was charged still runs the old provider
// config and has not converged.
func TestReconcileDoesNotTakeAnUnrestartedKubeletForANewPolicy(t *testing.T) {
	t.Parallel()

	policy := testManagedPolicy(t)
	h := newPassHarness(t, policy, nil)

	_, err := applyProviderToNodeConfig(h.root, isolation.ModeNSpawn, nil, h.r.nodeStartFor(t), &policy)
	require.NoError(t, err)
	h.node.restart()

	desired := desiredFromPublication(authpolicy.NewPublication(policy, time.Now(), 1), "node1")
	require.NoError(t, saveRegistryAuthBudget(h.r.stateDir, h.slot, &registryAuthBudget{
		PolicyHash: desired.policyHash, Attempts: 1, LastAttempt: time.Now(), FirstSeen: time.Now(), ChargedPID: h.node.pid,
	}))
	require.NoError(t, h.r.savePending(h.slot, true))

	node := h.pass(t)
	require.NotEqual(t, string(authpolicy.StateConfigured), node.Labels[authpolicy.StateLabel])

	pending, err := h.r.readPending(h.slot)
	require.NoError(t, err)
	require.True(t, pending.Work, "the restart stays owed until a kubelet started since runs the policy")
}
