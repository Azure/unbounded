// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/agent/internal/installstate"
	"github.com/Azure/unbounded/internal/provision"
	"github.com/Azure/unbounded/pkg/agent/agentbinary"
	daemon "github.com/Azure/unbounded/pkg/agent/daemon"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/isolation"
	"github.com/Azure/unbounded/pkg/agent/registryauth"
)

const testAgentUpgradeSHA256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

type fakeNodeOperator struct {
	active  *ActiveMachine
	findErr error

	lifecycleCalls int
	lifecycleErrs  []error

	restartCalled bool
	restartActive *ActiveMachine
	restartErr    error

	resetCalled bool
	resetErr    error

	stopCalled bool
	stopErr    error

	bootID    string
	bootIDErr error

	rebootCalls int
	rebootErr   error
	// rebootDuring runs inside RebootHost, to simulate the daemon stopping.
	rebootDuring func()

	repaveActive *ActiveMachine
	repaveConfig *provision.UnboundedAgentConfig
	repaveErr    error

	stageUpgradeCalled bool
	stageUpgradeURL    string
	stageUpgradeSHA256 string
	stageUpgradeErr    error

	// restartRequests counts the target's restart requests; the test
	// reconciler wires them here.
	restartRequests int

	hostRootCalls     int
	hostRootActive    *ActiveMachine
	hostRootRestarted bool
	hostRootErr       error
	// hostRootDuring runs inside ReconcileHostRoot, to see what holds then.
	hostRootDuring func()
}

func (op *fakeNodeOperator) FindActiveMachine(*slog.Logger) (*ActiveMachine, error) {
	if op.findErr != nil {
		return nil, op.findErr
	}

	return op.active, nil
}

func (op *fakeNodeOperator) EnsureLifecycleMigration(context.Context, *slog.Logger, *ActiveMachine) error {
	op.lifecycleCalls++
	if len(op.lifecycleErrs) == 0 {
		return nil
	}

	err := op.lifecycleErrs[0]
	op.lifecycleErrs = op.lifecycleErrs[1:]

	return err
}

func (op *fakeNodeOperator) RestartNode(_ context.Context, _ *slog.Logger, active *ActiveMachine) error {
	op.restartCalled = true
	op.restartActive = active

	return op.restartErr
}

func (op *fakeNodeOperator) ResetAgentResources(context.Context, *slog.Logger) error {
	op.resetCalled = true

	return op.resetErr
}

func (op *fakeNodeOperator) StopDaemon(context.Context, *slog.Logger) error {
	op.stopCalled = true

	return op.stopErr
}

func (op *fakeNodeOperator) BootID() (string, error) {
	return op.bootID, op.bootIDErr
}

func (op *fakeNodeOperator) RebootHost(context.Context, *slog.Logger) error {
	op.rebootCalls++
	if op.rebootDuring != nil {
		op.rebootDuring()
	}

	return op.rebootErr
}

func (op *fakeNodeOperator) RepaveNode(
	_ context.Context,
	_ *slog.Logger,
	active *ActiveMachine,
	cfg *provision.UnboundedAgentConfig,
) error {
	op.repaveActive = active
	op.repaveConfig = cfg

	return op.repaveErr
}

func (op *fakeNodeOperator) StageAgentUpgrade(_ context.Context, _ *slog.Logger, request agentUpgradeRequest) error {
	op.stageUpgradeCalled = true
	op.stageUpgradeURL = request.downloadURL
	op.stageUpgradeSHA256 = request.sha256

	return op.stageUpgradeErr
}

func (op *fakeNodeOperator) ReconcileHostRoot(_ context.Context, _ *slog.Logger, active *ActiveMachine) (bool, error) {
	op.hostRootCalls++
	op.hostRootActive = active

	if op.hostRootDuring != nil {
		op.hostRootDuring()
	}

	return op.hostRootRestarted, op.hostRootErr
}

func fakeStatusClient(objs ...client.Object) client.Client {
	return fake.NewClientBuilder().
		WithScheme(fakeScheme()).
		WithStatusSubresource(&v1alpha3.Machine{}).
		WithStatusSubresource(&v1alpha3.MachineOperation{}).
		WithObjects(objs...).
		Build()
}

func newTestMachinaMachineOperationReconciler(t *testing.T, c client.Client, op nodeOperator) *daemon.MachinaMachineOperationReconciler {
	t.Helper()

	return newTestMachinaMachineOperationReconcilerWithLockPath(
		t,
		c,
		op,
		filepath.Join(t.TempDir(), "agent-upgrade.lock"),
	)
}

func newTestMachinaMachineOperationReconcilerWithLockPath(
	t *testing.T,
	c client.Client,
	op nodeOperator,
	lockPath string,
	apiReader ...client.Reader,
) *daemon.MachinaMachineOperationReconciler {
	t.Helper()

	target := &machineOperationTarget{
		installation:         installstate.NewStore(filepath.Join(t.TempDir(), "state"), filepath.Join(t.TempDir(), "install.lock")),
		Client:               c,
		log:                  discardLogger(),
		machineName:          "test-machine",
		nodeOperator:         op,
		agentUpgradeLockPath: lockPath,
		apiReader:            firstReader(apiReader),
		requestRestart: func() {
			if fake, ok := op.(*fakeNodeOperator); ok {
				fake.restartRequests++
			}
		},
	}

	reconciler, err := daemon.NewMachinaMachineOperationReconciler(
		c,
		"test-machine",
		"test-node",
		target.handlers(),
	)
	require.NoError(t, err)

	return reconciler
}

func firstReader(readers []client.Reader) client.Reader {
	if len(readers) == 0 {
		return nil
	}

	return readers[0]
}

func setAgentUpgradeSignalPath(t *testing.T) string {
	t.Helper()

	dir := t.TempDir()
	agentUpgradeSignalPath := filepath.Join(dir, "agent-upgrade-signal")
	t.Setenv(goalstates.EnvDaemonAgentUpgradeSignalPath, agentUpgradeSignalPath)

	return agentUpgradeSignalPath
}

func TestReconcileNodeReboot_Complete(t *testing.T) {
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 7}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationNodeReboot,
		},
	}

	active := &ActiveMachine{Name: "kube1", Config: baseConfig()}
	op := &fakeNodeOperator{active: active}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)
	assert.True(t, op.restartCalled)
	assert.Same(t, active, op.restartActive)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
	assert.Equal(t, "NodeReboot completed", updated.Status.Message)
	assert.Equal(t, int64(7), updated.Status.ObservedMachineGeneration)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
}

func TestReconcileNodeReboot_Failed(t *testing.T) {
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 7}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationNodeReboot,
		},
	}

	op := &fakeNodeOperator{active: &ActiveMachine{Name: "kube1", Config: baseConfig()}, restartErr: errors.New("restart failed")}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	assert.Equal(t, "restart failed", updated.Status.Message)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
}

// A NodeReboot renders the node stack from the goal state, without the managed
// registry-auth provider, so it starts a registry-auth pass even when it fails
// partway.
func TestReconcileNodeReboot_StartsRegistryAuthPass(t *testing.T) {
	for name, restartErr := range map[string]error{"complete": nil, "failed": errors.New("restart failed")} {
		t.Run(name, func(t *testing.T) {
			machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine"}}
			machineOp := &v1alpha3.MachineOperation{
				ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
				Spec:       v1alpha3.MachineOperationSpec{MachineRef: "test-machine", OperationKind: v1alpha3.OperationNodeReboot},
			}

			op := &fakeNodeOperator{active: &ActiveMachine{Name: "kube1", Config: baseConfig()}, restartErr: restartErr}
			c := fakeStatusClient(machine, machineOp)
			changes := registryauth.NewChanges()
			target := &machineOperationTarget{
				installation: installstate.NewStore(filepath.Join(t.TempDir(), "state"), filepath.Join(t.TempDir(), "install.lock")),
				Client:       c,
				log:          discardLogger(),
				machineName:  "test-machine",
				nodeOperator: op,
				stackChanges: changes,
			}

			reconciler, err := daemon.NewMachinaMachineOperationReconciler(c, "test-machine", "test-node", target.handlers())
			require.NoError(t, err)

			_, err = reconciler.ReconcileMachineOperation(context.Background(), "op-1")
			require.NoError(t, err)
			require.True(t, op.restartCalled)
			require.Len(t, changes, 1)
		})
	}
}

func TestReconcileNodeReboot_FindActiveMachineFailed(t *testing.T) {
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 7}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationNodeReboot,
		},
	}

	op := &fakeNodeOperator{findErr: errors.New("no active machine")}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)
	assert.False(t, op.restartCalled)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	assert.Equal(t, "no active machine", updated.Status.Message)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
}

func TestReconcileAgentUpgrade_Complete(t *testing.T) {
	signalPath := setAgentUpgradeSignalPath(t)
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 9}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationAgentUpgrade,
			Parameters: map[string]string{
				agentUpgradeDownloadURLParameter: "https://example.com/unbounded-agent.tar.gz",
				agentUpgradeSHA256Parameter:      testAgentUpgradeSHA256,
			},
		},
	}

	op := &fakeNodeOperator{}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)
	assert.True(t, op.stageUpgradeCalled)
	assert.Equal(t, "https://example.com/unbounded-agent.tar.gz", op.stageUpgradeURL)
	assert.Equal(t, testAgentUpgradeSHA256, op.stageUpgradeSHA256)
	assert.Equal(t, 1, op.restartRequests, "the daemon stops once, to be restarted from the staged binary")

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.NotNil(t, updated.Status.StartedAt)
	assert.Nil(t, updated.Status.CompletedAt)

	data, err := os.ReadFile(signalPath)
	require.NoError(t, err)
	assert.JSONEq(t, `{"operationName":"op-1","observedMachineGeneration":9}`, string(data))

	require.NoError(t, publishAndClearAgentUpgradeSignals(context.Background(), discardLogger(), c))
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
	assert.Equal(t, "AgentUpgrade completed", updated.Status.Message)
	assert.Equal(t, int64(9), updated.Status.ObservedMachineGeneration)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
	assert.NoFileExists(t, signalPath)
}

// agentUpgradeOperation returns a Pending AgentUpgrade for test-machine.
func agentUpgradeOperation(name string) *v1alpha3.MachineOperation {
	return &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: name},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationAgentUpgrade,
			Parameters: map[string]string{
				agentUpgradeDownloadURLParameter: "https://example.com/unbounded-agent.tar.gz",
				agentUpgradeSHA256Parameter:      testAgentUpgradeSHA256,
			},
		},
	}
}

// TestReconcileAgentUpgrade_NothingMoreOnceRestartRequested covers the moment
// between asking to be restarted and stopping: staging again would switch the
// slots back, so this daemon takes no further AgentUpgrade, and the restarted
// one reports the staged operation and picks up the rest.
func TestReconcileAgentUpgrade_NothingMoreOnceRestartRequested(t *testing.T) {
	signalPath := setAgentUpgradeSignalPath(t)
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 9}}
	op := &fakeNodeOperator{}
	c := fakeStatusClient(machine, agentUpgradeOperation("op-1"), agentUpgradeOperation("op-2"))
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(t.Context(), "op-1")
	require.NoError(t, err)
	require.True(t, op.stageUpgradeCalled)
	require.Equal(t, 1, op.restartRequests)

	for _, name := range []string{"op-1", "op-2"} {
		op.stageUpgradeCalled = false

		result, err := reconciler.ReconcileMachineOperation(t.Context(), name)
		require.NoError(t, err)
		assert.Zero(t, result, "%s: the restarted daemon handles it, so nothing is requeued here", name)
		assert.False(t, op.stageUpgradeCalled, "%s must not be staged before the daemon stops", name)
	}

	assert.Equal(t, 1, op.restartRequests, "no further restart is requested")

	var second v1alpha3.MachineOperation
	require.NoError(t, c.Get(t.Context(), client.ObjectKey{Name: "op-2"}, &second))
	assert.Equal(t, v1alpha3.OperationPhasePending, second.Status.Phase, "op-2 stays Pending, so the restarted daemon enqueues it")

	data, err := os.ReadFile(signalPath)
	require.NoError(t, err)
	assert.JSONEq(t, `{"operationName":"op-1","observedMachineGeneration":9}`, string(data))
}

func TestReconcileAgentUpgrade_WaitsForActivationLock(t *testing.T) {
	lockPath := filepath.Join(t.TempDir(), "agent-upgrade.lock")
	lock, err := agentbinary.AcquireHostActivationLock(lockPath)
	require.NoError(t, err)

	defer lock.Close() //nolint:errcheck // test cleanup

	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 9}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationAgentUpgrade,
			Parameters: map[string]string{
				agentUpgradeDownloadURLParameter: "https://example.com/unbounded-agent.tar.gz",
			},
		},
	}

	op := &fakeNodeOperator{}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconcilerWithLockPath(t, c, op, lockPath)

	result, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)
	assert.Equal(t, agentUpgradeLockRetryDelay, result.RequeueAfter)
	assert.False(t, op.stageUpgradeCalled)
	assert.Zero(t, op.restartRequests)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhasePending, updated.Status.Phase, "acknowledged, not started")
}

func TestReconcileAgentUpgrade_MissingDownloadURL(t *testing.T) {
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 9}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationAgentUpgrade,
		},
	}

	op := &fakeNodeOperator{}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)
	assert.False(t, op.stageUpgradeCalled)
	assert.Zero(t, op.restartRequests)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	assert.Contains(t, updated.Status.Message, agentUpgradeDownloadURLParameter)
}

func TestReconcileAgentUpgrade_Failed(t *testing.T) {
	signalPath := setAgentUpgradeSignalPath(t)
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 9}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationAgentUpgrade,
			Parameters: map[string]string{
				agentUpgradeDownloadURLParameter: "https://example.com/unbounded-agent.tar.gz",
				agentUpgradeSHA256Parameter:      testAgentUpgradeSHA256,
			},
		},
	}

	op := &fakeNodeOperator{stageUpgradeErr: errors.New("upgrade failed")}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	assert.Equal(t, "upgrade failed", updated.Status.Message)
	assert.Zero(t, op.restartRequests)
	assert.NoFileExists(t, signalPath)
}

// TestManagerExit: a daemon whose manager it stopped to be restarted exits for
// that reason, so the command layer exits cleanly and systemd restarts it.
// Anything else stops it as before.
func TestManagerExit(t *testing.T) {
	t.Parallel()

	managerErr := errors.New("manager failed")

	tests := []struct {
		name string
		// stop stops the manager's context, given it and its parent's cancel.
		stop func(stopManager context.CancelCauseFunc, cancelParent context.CancelFunc)
		err  error
		want error
	}{
		{
			name: "restart requested",
			stop: func(stopManager context.CancelCauseFunc, _ context.CancelFunc) { stopManager(ErrRestartRequested) },
			want: ErrRestartRequested,
		},
		{
			name: "stopped by its parent",
			stop: func(_ context.CancelCauseFunc, cancelParent context.CancelFunc) { cancelParent() },
		},
		{
			name: "the manager failed",
			stop: func(context.CancelCauseFunc, context.CancelFunc) {},
			err:  managerErr,
			want: managerErr,
		},
		{
			// It failed while stopping; systemd restarts a failed daemon too.
			name: "the manager failed after a restart was requested",
			stop: func(stopManager context.CancelCauseFunc, _ context.CancelFunc) { stopManager(ErrRestartRequested) },
			err:  managerErr,
			want: managerErr,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			parent, cancelParent := context.WithCancel(t.Context())
			defer cancelParent()

			mgrCtx, stopManager := context.WithCancelCause(parent)
			defer stopManager(nil)

			tt.stop(stopManager, cancelParent)

			err := managerExit(mgrCtx, tt.err)
			if tt.want == nil {
				require.NoError(t, err)

				return
			}

			require.ErrorIs(t, err, tt.want)
		})
	}
}

func TestPublishAndClearAgentUpgradeSignals_NoSignal(t *testing.T) {
	signalPath := setAgentUpgradeSignalPath(t)

	require.NoError(t, publishAndClearAgentUpgradeSignals(context.Background(), discardLogger(), fakeStatusClient()))
	assert.NoFileExists(t, signalPath)
}

func TestPublishAndClearAgentUpgradeSignals_Failure(t *testing.T) {
	signalPath := setAgentUpgradeSignalPath(t)

	const rollbackMessage = "rolled back to last good"

	tests := []struct {
		name          string
		initialStatus v1alpha3.MachineOperationStatus
		wantPhase     v1alpha3.OperationPhase
		wantMessage   string
	}{
		{
			name: "in-progress operation is marked failed",
			initialStatus: v1alpha3.MachineOperationStatus{
				Phase:   v1alpha3.OperationPhaseInProgress,
				Message: "staging upgraded host agent binary",
			},
			wantPhase:   v1alpha3.OperationPhaseFailed,
			wantMessage: rollbackMessage,
		},
		{
			// The upgraded daemon reported the operation complete and was
			// then rolled back. The failure replaces the completion.
			name: "completed operation is marked failed",
			initialStatus: v1alpha3.MachineOperationStatus{
				Phase:   v1alpha3.OperationPhaseComplete,
				Message: "AgentUpgrade completed",
			},
			wantPhase:   v1alpha3.OperationPhaseFailed,
			wantMessage: rollbackMessage,
		},
		{
			// A failure is never replaced.
			name: "failed operation is left unchanged",
			initialStatus: v1alpha3.MachineOperationStatus{
				Phase:   v1alpha3.OperationPhaseFailed,
				Message: "not picked up",
			},
			wantPhase:   v1alpha3.OperationPhaseFailed,
			wantMessage: "not picked up",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			machineOp := &v1alpha3.MachineOperation{
				ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
				Spec: v1alpha3.MachineOperationSpec{
					MachineRef:    "test-machine",
					OperationKind: v1alpha3.OperationAgentUpgrade,
				},
				Status: tt.initialStatus,
			}
			c := fakeStatusClient(machineOp)
			signals := newAgentUpgradeSignalOperatorForPath(signalPath)
			require.NoError(t, signals.RecordPending("op-1", 7))
			require.NoError(t, RecordAgentUpgradeFailureSignal(rollbackMessage))

			require.NoError(t, publishAndClearAgentUpgradeSignals(context.Background(), discardLogger(), c))

			var updated v1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
			assert.Equal(t, tt.wantPhase, updated.Status.Phase)
			assert.Equal(t, tt.wantMessage, updated.Status.Message)

			if tt.wantMessage == rollbackMessage {
				condition := apimeta.FindStatusCondition(updated.Status.Conditions, "Completed")
				require.NotNil(t, condition)
				assert.Equal(t, metav1.ConditionFalse, condition.Status)
				assert.Equal(t, "DaemonFailed", condition.Reason)
			}

			assert.NoFileExists(t, signalPath)
		})
	}
}

func TestReconcileAgentReset_Complete(t *testing.T) {
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 7}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationAgentReset,
		},
	}

	op := &fakeNodeOperator{}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)
	assert.True(t, op.resetCalled)
	assert.True(t, op.stopCalled)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseComplete, updated.Status.Phase)
	assert.Equal(t, "AgentReset completed", updated.Status.Message)
	assert.Equal(t, int64(7), updated.Status.ObservedMachineGeneration)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
}

func TestReconcileAgentReset_Failed(t *testing.T) {
	machine := &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 7}}
	machineOp := &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationAgentReset,
		},
	}

	op := &fakeNodeOperator{resetErr: errors.New("reset failed")}
	c := fakeStatusClient(machine, machineOp)
	reconciler := newTestMachinaMachineOperationReconciler(t, c, op)

	_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
	require.NoError(t, err)
	assert.True(t, op.resetCalled)
	assert.False(t, op.stopCalled)

	var updated v1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	assert.Equal(t, v1alpha3.OperationPhaseFailed, updated.Status.Phase)
	assert.Equal(t, "reset failed", updated.Status.Message)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
}

func TestReconcileRepave_UsesDesiredMachineConfigurationVersion(t *testing.T) {
	version := int32(2)
	machine := &v1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 8},
		Spec: v1alpha3.MachineSpec{
			ConfigurationRef: &v1alpha3.MachineConfigurationRef{
				Name:    "config-a",
				Version: ptr.To(version),
			},
		},
	}
	mcv := machineConfigurationVersion("config-a", version, v1alpha3.MachineConfigurationTemplate{
		Kubernetes: &v1alpha3.MachineConfigurationKubernetes{
			Version: "v1.34.1",
			NodeLabels: map[string]string{
				"env": "prod",
			},
			RegisterWithTaints: []corev1.Taint{{
				Key:    "dedicated",
				Value:  "prod",
				Effect: corev1.TaintEffectNoSchedule,
			}},
		},
		Agent: &v1alpha3.MachineConfigurationAgent{Image: "ghcr.io/test/image:v2"},
	})

	active := &ActiveMachine{Name: "kube1", Config: baseConfig()}
	op := &fakeNodeOperator{active: active}
	c := fakeStatusClient(machine, mcv)
	changes := registryauth.NewChanges()
	reconciler := &repaveReconciler{
		installation: installstate.NewStore(filepath.Join(t.TempDir(), "state"), filepath.Join(t.TempDir(), "install.lock")),
		env:          testMigrationEnv(t),
		Client:       c,
		log:          discardLogger(),
		machineName:  "test-machine",
		nodeOperator: op,
		stackChanges: changes,
	}

	_, err := reconciler.ReconcileRepave(context.Background(), "node-delete")
	require.NoError(t, err)
	require.Same(t, active, op.repaveActive)
	require.NotNil(t, op.repaveConfig)
	require.Len(t, changes, 1, "a repave must start a registry-auth pass")
	assert.Equal(t, "1.34.1", op.repaveConfig.Cluster.Version)
	assert.Equal(t, "ghcr.io/test/image:v2", op.repaveConfig.OCIImage)
	assert.Equal(t, map[string]string{"env": "prod"}, op.repaveConfig.Kubelet.Labels)
	assert.Equal(t, []string{"dedicated=prod:NoSchedule"}, op.repaveConfig.Kubelet.RegisterWithTaints)
	assert.Equal(t, active.Config.Kubelet.ApiServer, op.repaveConfig.Kubelet.ApiServer)
	assert.Equal(t, active.Config.Kubelet.Auth.BootstrapToken, op.repaveConfig.Kubelet.Auth.BootstrapToken)

	var updated v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "test-machine"}, &updated))
	require.NotNil(t, updated.Status.Configuration)
	assert.Equal(t, "config-a", updated.Status.Configuration.Name)
	assert.Equal(t, int32(2), updated.Status.Configuration.Version)
	assert.Equal(t, "config-a-v2", updated.Status.Configuration.VersionName)

	condition := apimeta.FindStatusCondition(
		updated.Status.Conditions,
		v1alpha3.MachineConditionRepavePending,
	)
	require.NotNil(t, condition)
	assert.Equal(t, metav1.ConditionFalse, condition.Status)
	assert.Equal(t, "Applied", condition.Reason)
}

func TestReconcileRepave_NoDriftMarksDesiredConfigurationApplied(t *testing.T) {
	version := int32(2)
	machine := &v1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 8},
		Spec: v1alpha3.MachineSpec{
			ConfigurationRef: &v1alpha3.MachineConfigurationRef{
				Name:    "config-a",
				Version: ptr.To(version),
			},
		},
	}
	base := baseConfig()
	mcv := machineConfigurationVersion("config-a", version, v1alpha3.MachineConfigurationTemplate{
		Kubernetes: &v1alpha3.MachineConfigurationKubernetes{
			Version: base.Cluster.Version,
		},
		Agent: &v1alpha3.MachineConfigurationAgent{Image: base.OCIImage},
	})

	op := &fakeNodeOperator{active: &ActiveMachine{Name: "kube1", Config: base}}
	c := fakeStatusClient(machine, mcv)
	reconciler := &repaveReconciler{
		installation: installstate.NewStore(filepath.Join(t.TempDir(), "state"), filepath.Join(t.TempDir(), "install.lock")),
		env:          testMigrationEnv(t),
		Client:       c,
		log:          discardLogger(),
		machineName:  "test-machine",
		nodeOperator: op,
	}

	_, err := reconciler.ReconcileRepave(context.Background(), "node-delete")
	require.NoError(t, err)
	assert.Nil(t, op.repaveActive)
	assert.Nil(t, op.repaveConfig)

	var updated v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "test-machine"}, &updated))
	require.NotNil(t, updated.Status.Configuration)
	assert.Equal(t, "config-a", updated.Status.Configuration.Name)
	assert.Equal(t, int32(2), updated.Status.Configuration.Version)
	assert.Equal(t, "config-a-v2", updated.Status.Configuration.VersionName)

	condition := apimeta.FindStatusCondition(
		updated.Status.Conditions,
		v1alpha3.MachineConditionRepavePending,
	)
	require.NotNil(t, condition)
	assert.Equal(t, metav1.ConditionFalse, condition.Status)
	assert.Equal(t, "Applied", condition.Reason)
}

func TestResolveDesiredRepaveConfig_UsesLatestWhenVersionOmitted(t *testing.T) {
	machine := &v1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{Name: "test-machine"},
		Spec: v1alpha3.MachineSpec{
			ConfigurationRef: &v1alpha3.MachineConfigurationRef{Name: "config-a"},
		},
	}
	mcv1 := machineConfigurationVersion("config-a", 1, v1alpha3.MachineConfigurationTemplate{
		Kubernetes: &v1alpha3.MachineConfigurationKubernetes{Version: "v1.33.1"},
	})
	mcv3 := machineConfigurationVersion("config-a", 3, v1alpha3.MachineConfigurationTemplate{
		Kubernetes: &v1alpha3.MachineConfigurationKubernetes{Version: "v1.35.0"},
	})
	c := fakeStatusClient(machine, mcv1, mcv3)

	desired, appliedRef, err := resolveDesiredRepaveConfig(
		context.Background(),
		c,
		"test-machine",
		baseConfig(),
	)
	require.NoError(t, err)
	assert.Equal(t, "1.35.0", desired.Cluster.Version)
	require.NotNil(t, appliedRef)
	assert.Equal(t, int32(3), appliedRef.Version)
	assert.Equal(t, "config-a-v3", appliedRef.VersionName)
}

func TestResolveDesiredRepaveConfig_TakesTheDownloadSourcesFromTheMachine(t *testing.T) {
	tests := []struct {
		name  string
		agent *v1alpha3.AgentSpec
		want  *provision.AgentDownloads
	}{
		{name: "no agent spec", agent: nil, want: nil},
		{name: "no downloads", agent: &v1alpha3.AgentSpec{Image: "img"}, want: nil},
		{name: "empty downloads", agent: &v1alpha3.AgentSpec{Downloads: &v1alpha3.AgentDownloadsSpec{}}, want: nil},
		{
			name: "a mirror",
			agent: &v1alpha3.AgentSpec{Downloads: &v1alpha3.AgentDownloadsSpec{
				Kubernetes: &v1alpha3.DownloadSource{BaseURL: "https://mirror.example/k8s"},
			}},
			want: &provision.AgentDownloads{Kubernetes: &provision.AgentDownloadSource{BaseURL: "https://mirror.example/k8s"}},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			machine := &v1alpha3.Machine{
				ObjectMeta: metav1.ObjectMeta{Name: "test-machine"},
				Spec:       v1alpha3.MachineSpec{Agent: tt.agent},
			}

			desired, _, err := resolveDesiredRepaveConfig(context.Background(), fakeStatusClient(machine), "test-machine", baseConfig())
			require.NoError(t, err)
			assert.Equal(t, tt.want, desired.Downloads)
		})
	}
}

func machineConfigurationVersion(
	configurationName string,
	version int32,
	template v1alpha3.MachineConfigurationTemplate,
) *v1alpha3.MachineConfigurationVersion {
	return &v1alpha3.MachineConfigurationVersion{
		ObjectMeta: metav1.ObjectMeta{
			Name: v1alpha3.MachineConfigurationVersionName(configurationName, version),
			Labels: map[string]string{
				v1alpha3.MCVConfigurationLabelKey: configurationName,
			},
		},
		Spec: v1alpha3.MachineConfigurationVersionSpec{
			Version:  version,
			Template: template,
		},
	}
}

func newAllocationMachineOperationReconciler(
	t *testing.T,
	c client.Client,
	reader client.Reader,
	op nodeOperator,
) *daemon.MachinaMachineOperationReconciler {
	t.Helper()

	target := &machineOperationTarget{
		installation:         installstate.NewStore(filepath.Join(t.TempDir(), "state"), filepath.Join(t.TempDir(), "install.lock")),
		Client:               c,
		apiReader:            reader,
		allocationLaunch:     testAllocationLaunchOptions(t),
		log:                  discardLogger(),
		machineName:          "test-machine",
		nodeOperator:         op,
		agentUpgradeLockPath: filepath.Join(t.TempDir(), "agent-upgrade.lock"),
		requestRestart:       func() {},
	}

	reconciler, err := daemon.NewMachinaMachineOperationReconciler(c, "test-machine", "test-node", target.handlers())
	require.NoError(t, err)

	return reconciler
}

func nodeRebootOperation() *v1alpha3.MachineOperation {
	return &v1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "op-1"},
		Spec: v1alpha3.MachineOperationSpec{
			MachineRef:    "test-machine",
			OperationKind: v1alpha3.OperationNodeReboot,
		},
	}
}

func fencedAllocationMachine() *v1alpha3.Machine {
	machine := allocationMachine(testAllocationUID)
	machine.Spec.Fenced = true

	return machine
}

func TestReconcileNodeReboot_AllocationLaunch(t *testing.T) {
	for _, tc := range []struct {
		name string
		// cached is the Machine the manager's cache serves.
		cached *v1alpha3.Machine
		// reader is the live API reader; nil serves the cached Machine.
		reader      func(t *testing.T) client.Reader
		cfg         func(t *testing.T) *provision.AgentConfig
		restartErr  error
		wantRestart bool
		wantPhase   v1alpha3.OperationPhase
		wantReason  string
	}{
		{
			name:       "fenced allocation Machine",
			cached:     fencedAllocationMachine(),
			cfg:        func(t *testing.T) *provision.AgentConfig { return allocationConfig(t, testAllocationUID) },
			wantPhase:  v1alpha3.OperationPhaseFailed,
			wantReason: AllocationLaunchRefusedReason,
		},
		{
			name:   "stale cache shows the Machine unfenced",
			cached: allocationMachine(testAllocationUID),
			reader: func(*testing.T) client.Reader {
				return fakeStatusClient(fencedAllocationMachine())
			},
			cfg:        func(t *testing.T) *provision.AgentConfig { return allocationConfig(t, testAllocationUID) },
			wantPhase:  v1alpha3.OperationPhaseFailed,
			wantReason: AllocationLaunchRefusedReason,
		},
		{
			name:        "allowed allocation host",
			cached:      allocationMachine(testAllocationUID),
			cfg:         func(t *testing.T) *provision.AgentConfig { return allocationConfig(t, testAllocationUID) },
			wantRestart: true,
			wantPhase:   v1alpha3.OperationPhaseComplete,
			wantReason:  "Succeeded",
		},
		{
			name:        "non-allocation host never reads live",
			cached:      &v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine", Generation: 3}},
			reader:      func(t *testing.T) client.Reader { return failingReader{t: t} },
			cfg:         func(*testing.T) *provision.AgentConfig { return baseConfig() },
			wantRestart: true,
			wantPhase:   v1alpha3.OperationPhaseComplete,
			wantReason:  "Succeeded",
		},
		{
			// The check allowed, then the fence landed and the restarted
			// machine's pre-start refused for good, so the restart failed.
			name:        "restart refused after the check allowed",
			cached:      allocationMachine(testAllocationUID),
			cfg:         func(t *testing.T) *provision.AgentConfig { return allocationConfig(t, testAllocationUID) },
			restartErr:  errors.New("systemctl restart systemd-nspawn@kube1.service: exit status 1"),
			wantRestart: true,
			wantPhase:   v1alpha3.OperationPhaseFailed,
			wantReason:  "ExecutionFailed",
		},
	} {
		// The check runs before RestartNode whatever the active mode is; the
		// dispatcher then sends the restart to that mode's operator.
		for _, mode := range []isolation.Mode{isolation.ModeNSpawn, isolation.ModeNone} {
			t.Run(string(mode)+"/"+tc.name, func(t *testing.T) {
				c := fakeStatusClient(tc.cached, nodeRebootOperation())

				var reader client.Reader = c
				if tc.reader != nil {
					reader = tc.reader(t)
				}

				op := &fakeNodeOperator{active: &ActiveMachine{Name: "kube1", Config: tc.cfg(t), Mode: mode}, restartErr: tc.restartErr}
				reconciler := newAllocationMachineOperationReconciler(t, c, reader, op)

				_, err := reconciler.ReconcileMachineOperation(context.Background(), "op-1")
				require.NoError(t, err)
				assert.Equal(t, tc.wantRestart, op.restartCalled)

				var updated v1alpha3.MachineOperation
				require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
				assert.Equal(t, tc.wantPhase, updated.Status.Phase)
				completed := apimeta.FindStatusCondition(updated.Status.Conditions, "Completed")
				require.NotNil(t, completed)
				assert.Equal(t, tc.wantReason, completed.Reason)

				if tc.wantReason == AllocationLaunchRefusedReason {
					assert.Contains(t, updated.Status.Message, ErrAllocationLaunchRefused.Error())
					assert.Contains(t, updated.Status.Message, errAllocationMachineFenced.Error())
				}

				if tc.restartErr != nil {
					assert.Equal(t, tc.restartErr.Error(), updated.Status.Message)
				}
			})
		}
	}
}

func TestReconcileRepave_AllocationLaunch(t *testing.T) {
	version := int32(2)
	desiredMachine := func(machine *v1alpha3.Machine) *v1alpha3.Machine {
		machine.Spec.ConfigurationRef = &v1alpha3.MachineConfigurationRef{Name: "config-a", Version: ptr.To(version)}

		return machine
	}
	// The desired version differs from the applied config, so there is drift.
	newMCV := func() *v1alpha3.MachineConfigurationVersion {
		return machineConfigurationVersion("config-a", version, v1alpha3.MachineConfigurationTemplate{
			Kubernetes: &v1alpha3.MachineConfigurationKubernetes{Version: "v1.34.1"},
		})
	}

	for _, tc := range []struct {
		name        string
		machine     *v1alpha3.Machine
		reader      func(t *testing.T) client.Reader
		cfg         func(t *testing.T) *provision.AgentConfig
		wantRepave  bool
		wantRequeue bool
	}{
		{
			name:    "fenced Machine",
			machine: desiredMachine(fencedAllocationMachine()),
			cfg:     func(t *testing.T) *provision.AgentConfig { return allocationConfig(t, testAllocationUID) },
		},
		{
			name:    "API unavailable for the whole budget",
			machine: desiredMachine(allocationMachine(testAllocationUID)),
			reader: func(*testing.T) client.Reader {
				var reads atomic.Int32

				return countingReader(nil, &reads, repeat(apierrors.NewServiceUnavailable("down"), 100000))
			},
			cfg:         func(t *testing.T) *provision.AgentConfig { return allocationConfig(t, testAllocationUID) },
			wantRequeue: true,
		},
		{
			name:       "allowed allocation host",
			machine:    desiredMachine(allocationMachine(testAllocationUID)),
			cfg:        func(t *testing.T) *provision.AgentConfig { return allocationConfig(t, testAllocationUID) },
			wantRepave: true,
		},
		{
			name:       "non-allocation host never reads live",
			machine:    desiredMachine(&v1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "test-machine"}}),
			reader:     func(t *testing.T) client.Reader { return failingReader{t: t} },
			cfg:        func(*testing.T) *provision.AgentConfig { return baseConfig() },
			wantRepave: true,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c := fakeStatusClient(tc.machine, newMCV())

			var reader client.Reader = c
			if tc.reader != nil {
				reader = tc.reader(t)
			}

			op := &fakeNodeOperator{active: &ActiveMachine{Name: "kube1", Config: tc.cfg(t)}}
			reconciler := &repaveReconciler{
				installation:     installstate.NewStore(filepath.Join(t.TempDir(), "state"), filepath.Join(t.TempDir(), "install.lock")),
				Client:           c,
				apiReader:        reader,
				allocationLaunch: testAllocationLaunchOptions(t),
				log:              discardLogger(),
				machineName:      "test-machine",
				nodeOperator:     op,
			}

			result, err := reconciler.ReconcileRepave(context.Background(), "node-delete")
			require.NoError(t, err)
			assert.Equal(t, tc.wantRepave, op.repaveActive != nil, "RepaveNode called")

			if tc.wantRequeue {
				assert.Positive(t, result.RequeueAfter)
			} else {
				assert.Zero(t, result.RequeueAfter)
			}

			if !tc.wantRepave {
				var updated v1alpha3.Machine
				require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "test-machine"}, &updated))
				assert.Nil(t, updated.Status.Configuration, "a refused repave must not mark the configuration applied")
			}
		})
	}
}
