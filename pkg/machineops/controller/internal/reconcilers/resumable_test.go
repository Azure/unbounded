// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package reconcilers

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	metav1validation "k8s.io/apimachinery/pkg/apis/meta/v1/validation"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/apimachinery/pkg/util/validation/field"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	publicmachineops "github.com/Azure/unbounded/pkg/machineops"
)

const testLongRunningProviderName = "TestResumable"

func TestLongRunningOperationPersistsHandleAndPollsToCompletion(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{
		beginResults: []publicmachineops.BeginResult{{
			Operation: publicmachineops.ProviderOperation{
				OperationID: "provider-op-1",
				ResumeToken: "resume-1",
			},
		}},
		pollResults: []publicmachineops.PollResult{
			{State: publicmachineops.ProviderOperationStateInProgress, Message: "still running"},
			{State: publicmachineops.ProviderOperationStateSucceeded, Message: "provider completed"},
		},
	}

	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)

	var submitted unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &submitted))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, submitted.Status.Phase)
	require.Len(t, submitted.Status.Targets, 1)
	require.Equal(t, unboundedv1alpha3.OperationStageWaitingProvider, submitted.Status.Targets[0].Stage)
	require.Equal(t, testLongRunningProviderName, submitted.Status.Targets[0].ProviderOperation.Provider)
	require.Equal(t, "provider-op-1", submitted.Status.Targets[0].ProviderOperation.OperationID)
	require.Equal(t, int32(1), submitted.Status.Targets[0].Attempts)
	require.NotNil(t, submitted.Status.Targets[0].LastAttemptAt)

	reconcileOperation(t, reconciler, op.Name)
	reconcileOperation(t, reconciler, op.Name)

	var completed unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &completed))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, completed.Status.Phase)
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, completed.Status.Targets[0].Phase)
	require.Equal(t, 1, provider.beginCalls)
	require.Equal(t, []string{"provider-op-1", "provider-op-1"}, provider.pollCalls)
}

func TestLongRunningOperationPollsCurrentMachineProviderID(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	machine.Spec.ProviderID = "test:///nodes/replacement-machine-1"
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		Stage:              unboundedv1alpha3.OperationStageWaitingProvider,
		ObservedGeneration: machine.Generation,
		ProviderOperation: &unboundedv1alpha3.ProviderOperationStatus{
			Provider:    testLongRunningProviderName,
			OperationID: "provider-op-1",
		},
	}}
	provider := &recordingLongRunningProvider{
		pollResults: []publicmachineops.PollResult{{State: publicmachineops.ProviderOperationStateInProgress}},
	}

	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)

	require.Equal(t, []string{machine.Spec.ProviderID}, provider.pollProviderIDs)
}

func TestLongRunningOperationRejectsPersistedHandleFromDifferentProvider(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		ObservedGeneration: machine.Generation,
		ProviderOperation: &unboundedv1alpha3.ProviderOperationStatus{
			Provider:    "DifferentProvider",
			OperationID: "provider-op-1",
		},
	}}
	provider := &recordingLongRunningProvider{}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "DifferentProvider")
	require.Empty(t, provider.pollCalls)
}

// newReplaceInProgressObjects returns a HostReplace whose provider handle is
// already persisted, with the Machine fields its bootstrap data is built from.
func newReplaceInProgressObjects() (*unboundedv1alpha3.Machine, *unboundedv1alpha3.MachineOperation, *unboundedv1alpha3.MachineOperationCredential) {
	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	machine.Spec.Kubernetes = &unboundedv1alpha3.KubernetesSpec{BootstrapTokenRef: &unboundedv1alpha3.LocalObjectReference{Name: "bootstrap-token-test"}}
	op.Spec.OperationKind = unboundedv1alpha3.OperationHostReplace
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		Stage:              unboundedv1alpha3.OperationStageWaitingProvider,
		ObservedGeneration: machine.Generation,
		StartedAt:          ptrTo(fixedOperationNow()),
		ProviderOperation: &unboundedv1alpha3.ProviderOperationStatus{
			Provider:    testLongRunningProviderName,
			OperationID: "provider-op-1",
		},
	}}

	return machine, op, credential
}

func newBootstrapTokenSecret(tokenSecret string) *corev1.Secret {
	return &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Namespace: metav1.NamespaceSystem, Name: "bootstrap-token-test"},
		Data: map[string][]byte{
			"token-id":     []byte("abc123"),
			"token-secret": []byte(tokenSecret),
		},
	}
}

func TestLongRunningOperationPollReceivesReplacementBootstrapData(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine, op, credential := newReplaceInProgressObjects()
	secret := newBootstrapTokenSecret("secret456")
	provider := &recordingLongRunningProvider{}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential, secret).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)
	reconciler.ClusterInfo = testClusterInfo()

	reconcileOperation(t, reconciler, op.Name)

	require.Zero(t, provider.beginCalls)
	require.Equal(t, []string{"provider-op-1"}, provider.pollCalls)
	require.Len(t, provider.pollReplaceUserData, 1)
	require.Contains(t, provider.pollReplaceUserData[0], "#cloud-config")
	require.Contains(t, provider.pollReplaceUserData[0], "abc123.secret456")

	// The data is built again for every Poll, so a Poll that creates the
	// replacement host uses the bootstrap token as it is then.
	secret.Data["token-secret"] = []byte("rotated789")
	require.NoError(t, c.Update(context.Background(), secret))

	reconcileOperation(t, reconciler, op.Name)

	require.Len(t, provider.pollReplaceUserData, 2)
	require.Contains(t, provider.pollReplaceUserData[1], "abc123.rotated789")

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.NotContains(t, fmt.Sprintf("%+v", updated.Status), "secret456")
	require.NotContains(t, fmt.Sprintf("%+v", updated.Status), "rotated789")
}

func TestLongRunningOperationPollsWithoutReplacementBootstrapDataThatCannotBeBuilt(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	// The bootstrap token Secret is missing, so the data cannot be built. The
	// provider already accepted the operation, so it is still polled: here it
	// reports that the replacement host is ready.
	machine, op, credential := newReplaceInProgressObjects()
	provider := &recordingLongRunningProvider{
		pollErrs:    []error{errors.New("replacement user data is not available")},
		pollResults: []publicmachineops.PollResult{{}, {State: publicmachineops.ProviderOperationStateSucceeded}},
	}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)
	reconciler.ClusterInfo = testClusterInfo()

	// A Poll that needs the data fails and the operation keeps its handle.
	result := reconcileOperation(t, reconciler, op.Name)

	require.Equal(t, time.Millisecond, result.RequeueAfter)
	require.Equal(t, []string{""}, provider.pollReplaceUserData)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.NotNil(t, updated.Status.Targets[0].ProviderOperation)
	require.Contains(t, updated.Status.Targets[0].Message, "replacement user data is not available")
	require.Contains(t, updated.Status.Targets[0].Message, "bootstrap-token-test", "the status names why the data is missing")
	require.Equal(t, "test:///nodes/machine-1", provider.pollProviderIDs[0], "the rest of the request is intact")

	// A Poll that only observes completes the operation without it.
	reconcileOperation(t, reconciler, op.Name)

	require.Zero(t, provider.beginCalls)
	require.Equal(t, []string{"", ""}, provider.pollReplaceUserData)
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, updated.Status.Phase)
}

func TestLongRunningOperationFailsWhenReplacementBootstrapDataCannotBeBuiltBeforeBegin(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine, op, credential := newReplaceInProgressObjects()
	op.Status = unboundedv1alpha3.MachineOperationStatus{}
	provider := &recordingLongRunningProvider{}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)
	reconciler.ClusterInfo = testClusterInfo()

	reconcileOperation(t, reconciler, op.Name)

	require.Zero(t, provider.beginCalls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "bootstrap-token-test")
}

func TestLongRunningOperationRecoveryPollsWithoutBeginningAgain(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		Stage:              unboundedv1alpha3.OperationStageWaitingProvider,
		ObservedGeneration: machine.Generation,
		ProviderOperation: &unboundedv1alpha3.ProviderOperationStatus{
			Provider:    testLongRunningProviderName,
			OperationID: "provider-op-1",
			ResumeToken: "resume-1",
		},
	}}
	provider := &recordingLongRunningProvider{pollResults: []publicmachineops.PollResult{{State: publicmachineops.ProviderOperationStateSucceeded}}}

	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)

	require.Zero(t, provider.beginCalls)
	require.Equal(t, []string{"provider-op-1"}, provider.pollCalls)
}

func TestLongRunningOperationRetriesIdempotentBeginUntilHandleIsPersisted(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{
		beginErrs: []error{errors.New("connection reset")},
		beginResults: []publicmachineops.BeginResult{
			{},
			{Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"}},
		},
	}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)
	reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, 2, provider.beginCalls)
	require.Equal(t, []types.UID{op.UID, op.UID}, provider.beginOperationUIDs)
	require.Equal(t, int32(2), updated.Status.Targets[0].Attempts)
	require.Equal(t, "provider-op-1", updated.Status.Targets[0].ProviderOperation.OperationID)
	require.Equal(t, unboundedv1alpha3.OperationStageWaitingProvider, updated.Status.Targets[0].Stage)
}

func TestLongRunningOperationRetriesBeginWhenHandleStatusWriteFails(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{beginResults: []publicmachineops.BeginResult{
		{Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"}},
		{Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"}},
	}}
	injectedErr := errors.New("injected handle status update failure")
	failHandleWrite := true
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).WithInterceptorFuncs(interceptor.Funcs{
		SubResourceUpdate: func(ctx context.Context, c client.Client, subResourceName string, obj client.Object, opts ...client.SubResourceUpdateOption) error {
			updated, ok := obj.(*unboundedv1alpha3.MachineOperation)
			if subResourceName == "status" && ok && failHandleWrite && len(updated.Status.Targets) > 0 && updated.Status.Targets[0].ProviderOperation != nil {
				failHandleWrite = false
				return injectedErr
			}

			return c.SubResource(subResourceName).Update(ctx, obj, opts...)
		},
	}).Build()
	reconciler := newResumableTestReconciler(c, provider)

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.ErrorIs(t, err, injectedErr)

	var afterFailure unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &afterFailure))
	require.Nil(t, afterFailure.Status.Targets[0].ProviderOperation)

	reconcileOperation(t, reconciler, op.Name)

	var recovered unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &recovered))
	require.Equal(t, 2, provider.beginCalls)
	require.Equal(t, "provider-op-1", recovered.Status.Targets[0].ProviderOperation.OperationID)
}

func TestLongRunningOperationRetriesMalformedIdempotentBeginResult(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{beginResults: []publicmachineops.BeginResult{
		{},
		{Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"}},
	}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)
	reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, 2, provider.beginCalls)
	require.Equal(t, int32(2), updated.Status.Targets[0].Attempts)
	require.Equal(t, "provider-op-1", updated.Status.Targets[0].ProviderOperation.OperationID)
}

func TestLongRunningOperationRecordsPermanentBeginFailure(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{beginErrs: []error{&publicmachineops.PermanentError{
		Reason: "InvalidRequest",
		Err:    errors.New("request was invalid"),
	}}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, int32(1), updated.Status.Targets[0].Attempts)
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
	require.Contains(t, updated.Status.Targets[0].Message, "InvalidRequest")
}

func TestLongRunningOperationSanitizesProviderDiagnostics(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{beginErrs: []error{&publicmachineops.PermanentError{
		Reason: "503 HTTP failure!",
		Err:    errors.New(strings.Repeat("é", 20000)),
	}}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))

	completed := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, completed)
	require.Empty(t, metav1validation.ValidateCondition(*completed, field.NewPath("status", "conditions")))

	// Target messages carry the same text as the Completed condition, so they
	// share its limit: maxMessageLen in k8s.io/apimachinery/pkg/apis/meta/v1/validation.
	require.LessOrEqual(t, len(updated.Status.Targets[0].Message), 32*1024)
	require.Equal(t, updated.Status.Targets[0].Message, strings.ToValidUTF8(updated.Status.Targets[0].Message, ""))
}

func TestLongRunningOperationRecoversWhenParentStatusWriteAfterPermanentBeginFailureFails(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{beginErrs: []error{&publicmachineops.PermanentError{
		Reason: "InvalidRequest",
		Err:    errors.New("request was invalid"),
	}}}
	injectedErr := errors.New("injected parent status update failure")
	failNextStatusUpdate := false
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).WithInterceptorFuncs(interceptor.Funcs{
		SubResourceUpdate: func(ctx context.Context, c client.Client, subResourceName string, obj client.Object, opts ...client.SubResourceUpdateOption) error {
			if subResourceName == "status" && failNextStatusUpdate {
				failNextStatusUpdate = false
				return injectedErr
			}

			if err := c.SubResource(subResourceName).Update(ctx, obj, opts...); err != nil {
				return err
			}

			updated, ok := obj.(*unboundedv1alpha3.MachineOperation)
			if !ok || len(updated.Status.Targets) == 0 {
				return nil
			}

			if updated.Status.Targets[0].Phase == unboundedv1alpha3.OperationPhaseFailed {
				failNextStatusUpdate = true
			}

			return nil
		},
	}).Build()
	reconciler := newResumableTestReconciler(c, provider)

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.ErrorIs(t, err, injectedErr)

	var afterFailure unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &afterFailure))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, afterFailure.Status.Targets[0].Phase)

	reconcileOperation(t, reconciler, op.Name)

	var recovered unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &recovered))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, recovered.Status.Phase)
	require.Equal(t, 1, provider.beginCalls)
}

func TestLongRunningOperationWaitsForOlderConflictingOperation(t *testing.T) {
	t.Parallel()

	machine, older, credential := newResumableTestObjects("machine-1", "op-a")
	older.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-time.Minute))
	older.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	newer := newMachineOperation("op-b", machine.Name, unboundedv1alpha3.OperationHostHardReboot)
	newer.CreationTimestamp = fixedOperationNow()
	provider := &recordingLongRunningProvider{}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, older, newer, credential).WithStatusSubresource(older, newer).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, newer.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhasePending, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "waiting for older host operation op-a")
	require.Empty(t, updated.Status.Targets)
	require.Zero(t, provider.beginCalls)
}

// op-a was created first but released last, so it joined the queue after op-b
// started: it waits for op-b, and op-b does not wait for it.
func TestLongRunningOperationWaitsForOlderOperationByQueueTime(t *testing.T) {
	t.Parallel()

	machine, releasedLate, credential := newResumableTestObjects("machine-1", "op-a")
	releasedLate.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-2 * time.Minute))
	releasedLate.Annotations = map[string]string{
		unboundedv1alpha3.MachineOperationReleasedAtAnnotation: fixedOperationNow().Format(time.RFC3339),
	}
	createdInBetween := newMachineOperation("op-b", machine.Name, unboundedv1alpha3.OperationHostHardReboot)
	createdInBetween.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-time.Minute))
	createdInBetween.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	provider := &recordingLongRunningProvider{beginResults: []publicmachineops.BeginResult{{
		Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"},
	}}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, releasedLate, createdInBetween, credential).WithStatusSubresource(releasedLate, createdInBetween).Build()
	reconciler := newResumableTestReconciler(c, provider)

	// The operation released last waits for the one that started in the meantime.
	reconcileOperation(t, reconciler, releasedLate.Name)

	var waiting unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: releasedLate.Name}, &waiting))
	require.Equal(t, unboundedv1alpha3.OperationPhasePending, waiting.Status.Phase)
	require.Contains(t, waiting.Status.Message, "waiting for older host operation op-b")
	require.Empty(t, waiting.Status.Targets)
	require.Zero(t, provider.beginCalls)

	// The operation that started in the meantime does not wait for it.
	reconcileOperation(t, reconciler, createdInBetween.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: createdInBetween.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.NotContains(t, updated.Status.Message, "waiting for older host operation")
	require.Len(t, updated.Status.Targets, 1)
	require.Equal(t, unboundedv1alpha3.OperationStageWaitingProvider, updated.Status.Targets[0].Stage)
	require.Equal(t, 1, provider.beginCalls)
}

// operationBefore orders a machine's queue by queue time, not creation time:
// an operation created early and released late waits for one created in the
// meantime, the same queue time is broken by name, and without the released-at
// annotation the creation time decides.
func TestOperationBeforeUsesQueueTime(t *testing.T) {
	t.Parallel()

	createdEarly := newMachineOperation("op-early", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	createdEarly.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-2 * time.Minute))
	createdEarly.Annotations = map[string]string{
		unboundedv1alpha3.MachineOperationReleasedAtAnnotation: fixedOperationNow().Format(time.RFC3339),
	}
	createdInBetween := newMachineOperation("op-between", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	createdInBetween.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-time.Minute))

	require.True(t, operationBefore(createdInBetween, createdEarly), "the operation released later is behind the one created in the meantime")
	require.False(t, operationBefore(createdEarly, createdInBetween))

	tieA := newMachineOperation("op-tie-a", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	tieA.CreationTimestamp = createdInBetween.CreationTimestamp
	tieB := newMachineOperation("op-tie-b", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	tieB.CreationTimestamp = createdInBetween.CreationTimestamp

	require.True(t, operationBefore(tieA, tieB), "operations with the same queue time are ordered by name")
	require.False(t, operationBefore(tieB, tieA))

	withoutA := newMachineOperation("op-without-a", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	withoutA.CreationTimestamp = createdInBetween.CreationTimestamp
	withoutB := newMachineOperation("op-without-b", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	withoutB.CreationTimestamp = fixedOperationNow()

	require.True(t, operationBefore(withoutA, withoutB), "without the annotation the creation time decides")
	require.False(t, operationBefore(withoutB, withoutA))

	malformed := newMachineOperation("op-malformed", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	malformed.CreationTimestamp = createdInBetween.CreationTimestamp
	malformed.Annotations = map[string]string{
		unboundedv1alpha3.MachineOperationReleasedAtAnnotation: "not-a-time",
	}

	require.True(t, operationBefore(malformed, withoutB), "an unreadable released-at annotation falls back to the creation time")
}

// The operation is not terminal when Reconcile reads it, but the controller
// that created it fails it before the engine marks it InProgress: the engine
// must not start it and must not report an error.
func TestLongRunningOperationSkippedWhenItFinishedBeforeMarkingInProgress(t *testing.T) {
	t.Parallel()

	message := "NotPickedUp: no provider started the operation within the pickup timeout"
	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	provider := &recordingLongRunningProvider{}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).
		WithInterceptorFuncs(finishedOperationInterceptor(op.Name, message)).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, op.Name)

	require.Zero(t, provider.beginCalls)
	require.Empty(t, provider.pollCalls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, message, updated.Status.Message)
	require.Len(t, updated.Status.Targets, 1)
	require.Nil(t, updated.Status.Targets[0].ProviderOperation)
}

// A held operation is not started, so it never makes a newer operation on
// the same Machine wait for it, and it is not started itself.
func TestHeldOperationDoesNotDelayNewerOperation(t *testing.T) {
	t.Parallel()

	machine, older, credential := newResumableTestObjects("machine-1", "op-a")
	older.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-time.Minute))
	older.Spec.Suspend = true
	newer := newMachineOperation("op-b", machine.Name, unboundedv1alpha3.OperationHostHardReboot)
	newer.CreationTimestamp = fixedOperationNow()
	provider := &recordingLongRunningProvider{beginResults: []publicmachineops.BeginResult{{
		Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"},
	}}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, older, newer, credential).WithStatusSubresource(older, newer).Build()
	reconciler := newResumableTestReconciler(c, provider)

	reconcileOperation(t, reconciler, newer.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.NotContains(t, updated.Status.Message, "waiting for older host operation")
	require.Len(t, updated.Status.Targets, 1)
	require.Equal(t, unboundedv1alpha3.OperationStageWaitingProvider, updated.Status.Targets[0].Stage)
	require.Equal(t, 1, provider.beginCalls)

	var held unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: older.Name}, &held))
	require.Equal(t, unboundedv1alpha3.MachineOperationStatus{}, held.Status)
}

func TestMixedOperationStrategiesSerializeConflicts(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name      string
		olderKind unboundedv1alpha3.OperationKind
		newerKind unboundedv1alpha3.OperationKind
	}{
		{
			name:      "long-running waits for immediate",
			olderKind: unboundedv1alpha3.OperationHostPowerOn,
			newerKind: unboundedv1alpha3.OperationHostHardReboot,
		},
		{
			name:      "immediate waits for long-running",
			olderKind: unboundedv1alpha3.OperationHostHardReboot,
			newerKind: unboundedv1alpha3.OperationHostPowerOn,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			machine, older, credential := newResumableTestObjects("machine-1", "op-a")
			older.Spec.OperationKind = tt.olderKind
			older.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-time.Minute))
			older.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
			newer := newMachineOperation("op-b", machine.Name, tt.newerKind)
			newer.CreationTimestamp = fixedOperationNow()

			immediateCalls := 0
			longRunning := &recordingLongRunningProvider{beginResults: []publicmachineops.BeginResult{{
				Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"},
			}}}
			registration, err := publicmachineops.NewProvider(
				testLongRunningProviderName,
				publicmachineops.WithImmediateOperation(
					unboundedv1alpha3.OperationHostPowerOn,
					func(context.Context, publicmachineops.OperationRequest) (publicmachineops.OperationResult, error) {
						immediateCalls++

						return publicmachineops.OperationResult{}, nil
					},
				),
				publicmachineops.WithLongRunningOperation(
					unboundedv1alpha3.OperationHostHardReboot,
					longRunning.Begin,
					longRunning.Poll,
				),
			)
			require.NoError(t, err)

			c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, older, newer, credential).WithStatusSubresource(older, newer).Build()
			reconciler := &MachineOperationReconciler{
				Client:                      c,
				Providers:                   []*Provider{registration},
				ProviderPollInterval:        time.Millisecond,
				ProviderStallAfter:          time.Hour,
				ProviderStalledPollInterval: 5 * time.Minute,
				Now:                         fixedOperationNow,
			}

			reconcileOperation(t, reconciler, newer.Name)

			var updated unboundedv1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
			require.Equal(t, unboundedv1alpha3.OperationPhasePending, updated.Status.Phase)
			require.Contains(t, updated.Status.Message, "waiting for older host operation op-a")
			require.Zero(t, immediateCalls)
			require.Zero(t, longRunning.beginCalls)
		})
	}
}

func TestImmediateConflictWaitPreservesUnknownInProgressOutcome(t *testing.T) {
	t.Parallel()

	machine, older, credential := newResumableTestObjects("machine-1", "op-a")
	older.Spec.OperationKind = unboundedv1alpha3.OperationHostHardReboot
	older.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-time.Minute))
	older.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	current := newMachineOperation("op-b", machine.Name, unboundedv1alpha3.OperationHostPowerOn)
	current.CreationTimestamp = fixedOperationNow()
	current.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress

	immediateCalls := 0
	longRunning := &recordingLongRunningProvider{}
	registration, err := publicmachineops.NewProvider(
		testLongRunningProviderName,
		publicmachineops.WithImmediateOperation(
			unboundedv1alpha3.OperationHostPowerOn,
			func(context.Context, publicmachineops.OperationRequest) (publicmachineops.OperationResult, error) {
				immediateCalls++

				return publicmachineops.OperationResult{}, nil
			},
		),
		publicmachineops.WithLongRunningOperation(
			unboundedv1alpha3.OperationHostHardReboot,
			longRunning.Begin,
			longRunning.Poll,
		),
	)
	require.NoError(t, err)

	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, older, current, credential).WithStatusSubresource(older, current).Build()
	reconciler := &MachineOperationReconciler{
		Client:               c,
		Providers:            []*Provider{registration},
		ProviderPollInterval: time.Millisecond,
		Now:                  fixedOperationNow,
	}

	reconcileOperation(t, reconciler, current.Name)

	var waiting unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: current.Name}, &waiting))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, waiting.Status.Phase)
	require.Zero(t, immediateCalls)

	var completedOlder unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: older.Name}, &completedOlder))
	completedOlder.Status.Phase = unboundedv1alpha3.OperationPhaseComplete
	require.NoError(t, c.Status().Update(context.Background(), &completedOlder))

	reconcileOperation(t, reconciler, current.Name)
	require.Zero(t, immediateCalls)
}

func TestLongRunningOperationStalledOperationRemainsInProgress(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	startedAt := metav1.NewTime(fixedOperationNow().Add(-2 * time.Hour))
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		Stage:              unboundedv1alpha3.OperationStageWaitingProvider,
		StartedAt:          &startedAt,
		ObservedGeneration: machine.Generation,
		ProviderOperation:  &unboundedv1alpha3.ProviderOperationStatus{Provider: testLongRunningProviderName, OperationID: "provider-op-1"},
		LastAttemptAt:      &startedAt,
	}}
	provider := &recordingLongRunningProvider{pollResults: []publicmachineops.PollResult{{State: publicmachineops.ProviderOperationStateInProgress}}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	result := reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Equal(t, 5*time.Minute, result.RequeueAfter)

	stalled := apimeta.FindStatusCondition(updated.Status.Targets[0].Conditions, unboundedv1alpha3.MachineOperationConditionProviderOperationStalled)
	require.NotNil(t, stalled)
	require.Equal(t, metav1.ConditionTrue, stalled.Status)
}

func TestLongRunningOperationStallTimerStartsAtProviderAcceptance(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	targetStartedAt := metav1.NewTime(fixedOperationNow().Add(-2 * time.Hour))
	acceptedAt := metav1.NewTime(fixedOperationNow().Add(-time.Minute))
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		Stage:              unboundedv1alpha3.OperationStageWaitingProvider,
		StartedAt:          &targetStartedAt,
		ObservedGeneration: machine.Generation,
		ProviderOperation:  &unboundedv1alpha3.ProviderOperationStatus{Provider: testLongRunningProviderName, OperationID: "provider-op-1"},
		LastAttemptAt:      &acceptedAt,
	}}
	provider := &recordingLongRunningProvider{pollResults: []publicmachineops.PollResult{{State: publicmachineops.ProviderOperationStateInProgress}}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	result := reconcileOperation(t, reconciler, op.Name)

	require.Equal(t, time.Millisecond, result.RequeueAfter)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	stalled := apimeta.FindStatusCondition(updated.Status.Targets[0].Conditions, unboundedv1alpha3.MachineOperationConditionProviderOperationStalled)
	require.NotNil(t, stalled)
	require.Equal(t, metav1.ConditionFalse, stalled.Status)
}

func TestLongRunningOperationPollFailureDoesNotPrematurelyMarkOperationStalled(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	startedAt := metav1.NewTime(fixedOperationNow().Add(-time.Minute))
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		Stage:              unboundedv1alpha3.OperationStageWaitingProvider,
		StartedAt:          &startedAt,
		ObservedGeneration: machine.Generation,
		ProviderOperation:  &unboundedv1alpha3.ProviderOperationStatus{Provider: testLongRunningProviderName, OperationID: "provider-op-1"},
		LastAttemptAt:      &startedAt,
	}}
	provider := &recordingLongRunningProvider{pollErrs: []error{errors.New("temporary poll failure")}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	result := reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, time.Millisecond, result.RequeueAfter)

	stalled := apimeta.FindStatusCondition(updated.Status.Targets[0].Conditions, unboundedv1alpha3.MachineOperationConditionProviderOperationStalled)
	require.NotNil(t, stalled)
	require.Equal(t, metav1.ConditionFalse, stalled.Status)
}

func TestLongRunningOperationPermanentPollFailureFailsOperation(t *testing.T) {
	t.Parallel()

	machine, op, credential := newResumableTestObjects("machine-1", "op-1")
	startedAt := metav1.NewTime(fixedOperationNow().Add(-time.Minute))
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
		MachineRef:         machine.Name,
		Phase:              unboundedv1alpha3.OperationPhaseInProgress,
		Stage:              unboundedv1alpha3.OperationStageWaitingProvider,
		StartedAt:          &startedAt,
		ObservedGeneration: machine.Generation,
		ProviderOperation:  &unboundedv1alpha3.ProviderOperationStatus{Provider: testLongRunningProviderName, OperationID: "provider-op-1"},
		LastAttemptAt:      &startedAt,
	}}
	provider := &recordingLongRunningProvider{pollErrs: []error{fmt.Errorf("provider context: %w", &publicmachineops.PermanentError{Err: errors.New("persisted handle is invalid")})}}
	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := newResumableTestReconciler(c, provider)

	result := reconcileOperation(t, reconciler, op.Name)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, ctrl.Result{}, result)
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Targets[0].Phase)
	require.Contains(t, updated.Status.Message, "persisted handle is invalid")
	require.NotNil(t, updated.Status.Targets[0].ProviderOperation)
}

func newResumableTestObjects(machineName, operationName string) (*unboundedv1alpha3.Machine, *unboundedv1alpha3.MachineOperation, *unboundedv1alpha3.MachineOperationCredential) {
	machine := newExternalMachine(machineName, testLongRunningProviderName)
	machine.Spec.ProviderID = "test:///nodes/" + machineName
	machine.Generation = 4
	op := newMachineOperation(operationName, machineName, unboundedv1alpha3.OperationHostHardReboot)
	op.UID = types.UID(operationName + "-uid")
	credential := newWorkloadIdentityCredential("test-credential", "site-a", testLongRunningProviderName)

	return machine, op, credential
}

func newResumableTestReconciler(c client.Client, provider *recordingLongRunningProvider) *MachineOperationReconciler {
	registration, err := publicmachineops.NewProvider(
		testLongRunningProviderName,
		publicmachineops.WithLongRunningOperation(
			unboundedv1alpha3.OperationHostHardReboot,
			provider.Begin,
			provider.Poll,
		),
		publicmachineops.WithLongRunningOperation(
			unboundedv1alpha3.OperationHostReplace,
			provider.Begin,
			provider.Poll,
			publicmachineops.RequiresReplaceUserData(),
		),
	)
	if err != nil {
		panic(err)
	}

	return &MachineOperationReconciler{
		Client:                      c,
		Providers:                   []*Provider{registration},
		ProviderPollInterval:        time.Millisecond,
		ProviderStallAfter:          time.Hour,
		ProviderStalledPollInterval: 5 * time.Minute,
		Now:                         fixedOperationNow,
	}
}

func reconcileOperation(t *testing.T, reconciler *MachineOperationReconciler, name string) ctrl.Result {
	t.Helper()

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: name}})
	require.NoError(t, err)

	return result
}

type recordingLongRunningProvider struct {
	beginResults       []publicmachineops.BeginResult
	beginErrs          []error
	beginOperationUIDs []types.UID
	pollResults        []publicmachineops.PollResult
	pollErrs           []error
	beginCalls         int
	pollCalls          []string
	pollProviderIDs    []string
	// pollReplaceUserData holds request.ReplaceUserData of each Poll.
	pollReplaceUserData []string
}

func (p *recordingLongRunningProvider) Begin(_ context.Context, request OperationRequest) (publicmachineops.BeginResult, error) {
	call := p.beginCalls

	p.beginCalls++

	p.beginOperationUIDs = append(p.beginOperationUIDs, request.OperationUID)
	if call < len(p.beginErrs) && p.beginErrs[call] != nil {
		return publicmachineops.BeginResult{}, p.beginErrs[call]
	}

	if call < len(p.beginResults) {
		return p.beginResults[call], nil
	}

	return publicmachineops.BeginResult{}, nil
}

func (p *recordingLongRunningProvider) Poll(_ context.Context, request OperationRequest, operation publicmachineops.ProviderOperation) (publicmachineops.PollResult, error) {
	call := len(p.pollCalls)

	p.pollCalls = append(p.pollCalls, operation.OperationID)

	p.pollProviderIDs = append(p.pollProviderIDs, request.ProviderID)
	p.pollReplaceUserData = append(p.pollReplaceUserData, request.ReplaceUserData)

	if call < len(p.pollErrs) && p.pollErrs[call] != nil {
		return publicmachineops.PollResult{}, p.pollErrs[call]
	}

	if call < len(p.pollResults) {
		return p.pollResults[call], nil
	}

	return publicmachineops.PollResult{State: publicmachineops.ProviderOperationStateInProgress}, nil
}

func TestHostOperationDoesNotWaitForAllocationOperation(t *testing.T) {
	t.Parallel()

	for _, kind := range []unboundedv1alpha3.OperationKind{
		unboundedv1alpha3.OperationHostAllocate,
		unboundedv1alpha3.OperationHostRelease,
	} {
		t.Run(string(kind), func(t *testing.T) {
			t.Parallel()

			machine, newer, credential := newResumableTestObjects("machine-1", "op-b")
			newer.CreationTimestamp = fixedOperationNow()
			older := newAllocationOperation("op-a", machine.Name, kind)
			older.CreationTimestamp = metav1.NewTime(fixedOperationNow().Add(-time.Minute))
			older.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress

			allocation := &allocationCallRecorder{}
			hostReboot := &recordingLongRunningProvider{beginResults: []publicmachineops.BeginResult{{
				Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"},
			}}}
			registration, err := publicmachineops.NewProvider(
				testLongRunningProviderName,
				publicmachineops.WithCapacity(allocation.ResolveClass, allocation.PlanAllocation),
				publicmachineops.WithLongRunningOperation(unboundedv1alpha3.OperationHostAllocate, allocation.Begin, allocation.Poll),
				publicmachineops.WithLongRunningOperation(unboundedv1alpha3.OperationHostRelease, allocation.Begin, allocation.Poll),
				publicmachineops.WithLongRunningOperation(unboundedv1alpha3.OperationHostHardReboot, hostReboot.Begin, hostReboot.Poll),
			)
			require.NoError(t, err)

			c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, older, newer, credential).WithStatusSubresource(older, newer).Build()
			reconciler := &MachineOperationReconciler{
				Client:                      c,
				Providers:                   []*Provider{registration},
				ProviderPollInterval:        time.Millisecond,
				ProviderStallAfter:          time.Hour,
				ProviderStalledPollInterval: 5 * time.Minute,
				Now:                         fixedOperationNow,
			}

			reconcileOperation(t, reconciler, newer.Name)

			var updated unboundedv1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: newer.Name}, &updated))
			require.Equal(t, 1, hostReboot.beginCalls)
			require.NotContains(t, updated.Status.Message, "waiting for older host operation")
			require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
			require.Zero(t, allocation.beginCalls)
			require.Zero(t, allocation.pollCalls)
			require.Zero(t, allocation.resolveCalls)
			require.Zero(t, allocation.planCalls)
		})
	}
}

// When the API server supports the spec.machineRef field selector, the engine
// lists only the machine's operations and considers only what is returned.
func TestListOperationsForMachineUsesFieldSelector(t *testing.T) {
	t.Parallel()

	machineOps := []client.Object{
		newMachineOperation("op-machine-1-a", "machine-1", unboundedv1alpha3.OperationHostHardReboot),
		newMachineOperation("op-machine-1-b", "machine-1", unboundedv1alpha3.OperationHostHardReboot),
		newMachineOperation("op-other-machine", "other-machine", unboundedv1alpha3.OperationHostHardReboot),
	}
	selectors := []string{}
	c := fake.NewClientBuilder().
		WithScheme(newOperationTestScheme(t)).
		WithIndex(&unboundedv1alpha3.MachineOperation{}, unboundedv1alpha3.MachineOperationMachineRefField, machineRefIndexer).
		WithObjects(machineOps...).
		WithInterceptorFuncs(interceptor.Funcs{
			List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
				var options client.ListOptions
				for _, opt := range opts {
					opt.ApplyToList(&options)
				}

				if options.FieldSelector != nil {
					selectors = append(selectors, options.FieldSelector.String())
				}

				return c.List(ctx, list, opts...)
			},
		}).
		Build()
	reconciler := &MachineOperationReconciler{Client: c}

	operations, err := reconciler.listOperationsForMachine(context.Background(), "machine-1")
	require.NoError(t, err)
	require.ElementsMatch(t, []string{"op-machine-1-a", "op-machine-1-b"}, operationNames(operations))
	require.Equal(t, []string{"spec.machineRef=machine-1"}, selectors)
}

// An API server that rejects the spec.machineRef field selector gets an
// unfiltered list, filtered in memory; the selector is never tried again, so
// the cost stays proportional to the machine count instead of the fleet.
func TestListOperationsForMachineFallsBackWhenSelectorIsRejected(t *testing.T) {
	t.Parallel()

	machine1 := newMachineOperation("op-machine-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	other := newMachineOperation("op-other-machine", "other-machine", unboundedv1alpha3.OperationHostHardReboot)
	useSelector := []bool{}
	c := fake.NewClientBuilder().
		WithScheme(newOperationTestScheme(t)).
		WithObjects(machine1, other).
		WithInterceptorFuncs(interceptor.Funcs{
			List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
				var options client.ListOptions
				for _, opt := range opts {
					opt.ApplyToList(&options)
				}

				useSelector = append(useSelector, options.FieldSelector != nil)

				if options.FieldSelector != nil {
					return apierrors.NewBadRequest("field label not supported: spec.machineRef")
				}

				return c.List(ctx, list, opts...)
			},
		}).
		Build()
	reconciler := &MachineOperationReconciler{Client: c}

	operations, err := reconciler.listOperationsForMachine(context.Background(), "machine-1")
	require.NoError(t, err)
	require.Equal(t, []string{"op-machine-1"}, operationNames(operations))
	require.Equal(t, []bool{true, false}, useSelector, "the selector list is rejected and the fallback lists everything")

	// The fallback latches: the selector is not tried again.
	operations, err = reconciler.listOperationsForMachine(context.Background(), "machine-1")
	require.NoError(t, err)
	require.Equal(t, []string{"op-machine-1"}, operationNames(operations))
	require.Equal(t, []bool{true, false, false}, useSelector)
}

// An error that is not a selector rejection is returned as is: the fallback is
// not used and the selector is tried again on the next list.
func TestListOperationsForMachineReturnsOtherErrors(t *testing.T) {
	machineOperations := schema.GroupResource{Group: unboundedv1alpha3.GroupVersion.Group, Resource: "machineoperations"}

	for _, tc := range []struct {
		name string
		err  error
	}{
		{name: "forbidden", err: apierrors.NewForbidden(machineOperations, "machine-1", errors.New("list MachineOperations is forbidden"))},
		{name: "generic", err: errors.New("connection reset")},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			machine1 := newMachineOperation("op-machine-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
			other := newMachineOperation("op-other-machine", "other-machine", unboundedv1alpha3.OperationHostHardReboot)
			useSelector := []bool{}
			c := fake.NewClientBuilder().
				WithScheme(newOperationTestScheme(t)).
				WithObjects(machine1, other).
				WithInterceptorFuncs(interceptor.Funcs{
					List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
						var options client.ListOptions
						for _, opt := range opts {
							opt.ApplyToList(&options)
						}

						useSelector = append(useSelector, options.FieldSelector != nil)

						if options.FieldSelector != nil {
							return tc.err
						}

						return c.List(ctx, list, opts...)
					},
				}).
				Build()
			reconciler := &MachineOperationReconciler{Client: c}

			operations, err := reconciler.listOperationsForMachine(context.Background(), "machine-1")
			require.Error(t, err)
			require.Empty(t, operations)
			require.Equal(t, []bool{true}, useSelector, "the error is returned and the fallback is not used")

			_, err = reconciler.listOperationsForMachine(context.Background(), "machine-1")
			require.Error(t, err)
			require.Equal(t, []bool{true, true}, useSelector, "the selector is tried again")
		})
	}
}

func machineRefIndexer(obj client.Object) []string {
	op, ok := obj.(*unboundedv1alpha3.MachineOperation)
	if !ok || op.Spec.MachineRef == "" {
		return nil
	}

	return []string{op.Spec.MachineRef}
}

func operationNames(operations []unboundedv1alpha3.MachineOperation) []string {
	names := make([]string, 0, len(operations))
	for _, operation := range operations {
		names = append(names, operation.Name)
	}

	return names
}
