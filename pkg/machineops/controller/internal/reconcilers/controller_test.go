// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package reconcilers

import (
	"context"
	"fmt"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	netv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	publicmachineops "github.com/Azure/unbounded/pkg/machineops"
)

func TestMachineOperationReconciler_CompletesSupportedOperation(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Generation = 3
	machine.Spec.Provider = ""
	machine.Spec.ProviderID = ""
	machine.Spec.Host = &unboundedv1alpha3.HostSpec{Azure: &unboundedv1alpha3.AzureHostSpec{
		ResourceID: "azure:///subscriptions/sub/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/machine-1",
	}}
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := newWorkloadIdentityCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "ignored", Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, updated.Status.Phase)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
	require.Equal(t, machine.Generation, updated.Status.ObservedMachineGeneration)
	require.Equal(t, []string{"HostHardReboot:machine-1:azure:///subscriptions/sub/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/machine-1"}, provider.calls)

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, metav1.ConditionTrue, cond.Status)
}

func TestMachineOperationReconciler_SnapshotsProviderRefAndHostImage(t *testing.T) {
	t.Parallel()

	const (
		providerGroup = "infrastructure.example.io"
		providerKind  = "ExampleMachine"
	)

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine := newExternalMachine("machine-1", "ExampleCloud")
	machine.UID = "machine-uid"
	machine.Generation = 7
	machine.Spec.Provider = ""
	machine.Spec.ProviderID = ""
	machine.Spec.Host = &unboundedv1alpha3.HostSpec{
		Image: "image-v2",
		External: &unboundedv1alpha3.ExternalHostSpec{
			Provider: "ExampleCloud",
			MachineRef: &unboundedv1alpha3.ProviderMachineReference{
				APIGroup: providerGroup,
				Kind:     providerKind,
				Name:     "provider-machine-1",
			},
		},
	}
	machine.Spec.Kubernetes = &unboundedv1alpha3.KubernetesSpec{
		BootstrapTokenRef: &unboundedv1alpha3.LocalObjectReference{Name: "bootstrap-token-test"},
	}

	op := newMachineOperation("op-1", machine.Name, unboundedv1alpha3.OperationHostReplace)
	credential := newWorkloadIdentityCredential("cred-a", "site-a", machine.Spec.Host.External.Provider)
	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Namespace: metav1.NamespaceSystem, Name: "bootstrap-token-test"},
		Data: map[string][]byte{
			"token-id":     []byte("abc123"),
			"token-secret": []byte("secret456"),
		},
	}

	providerMachine := &unstructured.Unstructured{}
	providerMachine.SetAPIVersion(providerGroup + "/v1alpha1")
	providerMachine.SetKind(providerKind)
	providerMachine.SetName(machine.Spec.Host.External.MachineRef.Name)
	providerMachine.SetUID("provider-machine-uid")
	providerMachine.SetGeneration(4)

	groupVersion := schema.GroupVersion{Group: providerGroup, Version: "v1alpha1"}
	restMapper := apimeta.NewDefaultRESTMapper([]schema.GroupVersion{groupVersion})
	restMapper.AddSpecific(
		groupVersion.WithKind(providerKind),
		groupVersion.WithResource("examplemachines"),
		groupVersion.WithResource("examplemachine"),
		apimeta.RESTScopeRoot,
	)

	groupKind := schema.GroupKind{Group: providerGroup, Kind: providerKind}
	provider := &recordingProvider{
		provider:            machine.Spec.Host.External.Provider,
		providerMachineKind: &groupKind,
		supported:           map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostReplace: true},
	}

	c := fake.NewClientBuilder().
		WithScheme(s).
		WithObjects(machine, op, credential, secret, providerMachine).
		WithStatusSubresource(op).
		Build()
	reconciler := &MachineOperationReconciler{
		Client:      c,
		RESTMapper:  restMapper,
		Providers:   []*Provider{newRecordingProviderRegistration(provider)},
		Now:         fixedOperationNow,
		ClusterInfo: testClusterInfo(),
	}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Len(t, provider.requests, 1)

	request := provider.requests[0]
	require.Empty(t, request.ProviderID)
	require.Equal(t, machine.UID, request.MachineUID)
	require.Equal(t, machine.Generation, request.MachineGeneration)
	require.Equal(t, "image-v2", request.HostImage)
	require.Equal(t, &unboundedv1alpha3.ProviderMachineSnapshot{
		APIGroup:   providerGroup,
		Kind:       providerKind,
		Name:       providerMachine.GetName(),
		UID:        providerMachine.GetUID(),
		Generation: providerMachine.GetGeneration(),
	}, request.ProviderRef)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Len(t, updated.Status.Targets, 1)
	require.Equal(t, request.ProviderRef, updated.Status.Targets[0].Input.ProviderRef)
	require.Equal(t, request.HostImage, updated.Status.Targets[0].Input.HostImage)
}

func TestMachineOperationReconciler_RejectsMismatchedProviderRefKind(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", "ExampleCloud")
	machine.Spec.Provider = ""
	machine.Spec.ProviderID = ""
	machine.Spec.Host = &unboundedv1alpha3.HostSpec{
		External: &unboundedv1alpha3.ExternalHostSpec{
			Provider: "ExampleCloud",
			MachineRef: &unboundedv1alpha3.ProviderMachineReference{
				APIGroup: "infrastructure.other.io",
				Kind:     "OtherMachine",
				Name:     "machine-1",
			},
		},
	}

	op := newMachineOperation("op-1", machine.Name, unboundedv1alpha3.OperationHostHardReboot)
	groupKind := schema.GroupKind{Group: "infrastructure.example.io", Kind: "ExampleMachine"}
	provider := &recordingProvider{
		provider:            machine.Spec.Host.External.Provider,
		providerMachineKind: &groupKind,
		supported:           map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true},
	}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "not OtherMachine.infrastructure.other.io")
}

func TestMachineOperationReconciler_SkipsOperationForDifferentSite(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{
		Client:       c,
		Providers:    []*Provider{newRecordingProviderRegistration(provider)},
		SiteName:     "site-b",
		ProviderName: unboundedv1alpha3.ExternalProviderAzureVM,
		Now:          fixedOperationNow,
	}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Empty(t, updated.Status.Phase)
	require.Empty(t, updated.Status.Conditions)
}

// A selector operation belongs to the fan-out controller, which creates a
// machineRef operation per Machine. The engine leaves it alone in every
// phase: no status, no provider call, and no TTL deletion.
func TestMachineOperationReconciler_IgnoresSelectorOperation(t *testing.T) {
	t.Parallel()

	selector := &metav1.LabelSelector{MatchLabels: map[string]string{"topology.unbounded-cloud.io/rack": "dc-a.rack-01"}}
	ttl := int32(0)
	completed := metav1.NewTime(fixedOperationNow().Add(-time.Hour))

	tests := []struct {
		name   string
		mutate func(*unboundedv1alpha3.MachineOperation)
	}{
		{name: "not started", mutate: func(*unboundedv1alpha3.MachineOperation) {}},
		{name: "in progress", mutate: func(op *unboundedv1alpha3.MachineOperation) {
			op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
		}},
		{name: "terminal with an expired TTL", mutate: func(op *unboundedv1alpha3.MachineOperation) {
			op.Spec.TTLSecondsAfterFinished = &ttl
			op.Status.Phase = unboundedv1alpha3.OperationPhaseComplete
			op.Status.CompletedAt = &completed
		}},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			s := newOperationTestScheme(t)
			machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
			machine.Labels["topology.unbounded-cloud.io/rack"] = "dc-a.rack-01"

			op := newMachineOperation("op-1", "", unboundedv1alpha3.OperationHostHardReboot)
			op.Spec.MachineSelector = selector
			tt.mutate(op)

			want := op.Status.DeepCopy()
			provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
			reconciler := &MachineOperationReconciler{
				Client:    c,
				Providers: []*Provider{newRecordingProviderRegistration(provider)},
				Now:       fixedOperationNow,
			}

			result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
			require.NoError(t, err)
			require.Equal(t, ctrl.Result{}, result)
			require.Empty(t, provider.calls)

			var updated unboundedv1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
			require.Equal(t, want.Phase, updated.Status.Phase)
			require.Empty(t, updated.Status.Targets)
			require.Empty(t, updated.Status.Conditions)
		})
	}
}

// A held machineRef operation is not started: while spec.suspend is set the
// engine writes no status, makes no provider call and adds no target, the
// same way it leaves a selector operation to the fan-out controller. An
// operation that has already started, or that is terminal, is not held.
func TestMachineOperationReconciler_IgnoresHeldOperation(t *testing.T) {
	t.Parallel()

	startedAt := fixedOperationNow()
	ttl := int32(0)
	completed := metav1.NewTime(fixedOperationNow().Add(-time.Hour))

	tests := []struct {
		name        string
		mutate      func(*unboundedv1alpha3.MachineOperation)
		wantGone    bool
		wantStarted bool
	}{
		{
			name:   "not started",
			mutate: func(*unboundedv1alpha3.MachineOperation) {},
		},
		{
			name: "pending",
			mutate: func(op *unboundedv1alpha3.MachineOperation) {
				op.Status.Phase = unboundedv1alpha3.OperationPhasePending
			},
		},
		{
			// Every agent may write any operation's status. A status that
			// claims the operation started does not release it.
			name: "forged in-progress status is still held",
			mutate: func(op *unboundedv1alpha3.MachineOperation) {
				op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
				op.Status.StartedAt = ptrTo(startedAt)
			},
		},
		{
			name: "forged terminal status is still held",
			mutate: func(op *unboundedv1alpha3.MachineOperation) {
				op.Spec.TTLSecondsAfterFinished = &ttl
				op.Status.Phase = unboundedv1alpha3.OperationPhaseComplete
				op.Status.CompletedAt = &completed
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			s := newOperationTestScheme(t)
			machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)

			op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
			op.Spec.Suspend = true
			tt.mutate(op)

			wantPhase := op.Status.Phase
			wantStartedAt := op.Status.StartedAt.DeepCopy()
			provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
			reconciler := &MachineOperationReconciler{
				Client:    c,
				Providers: []*Provider{newRecordingProviderRegistration(provider)},
				Now:       fixedOperationNow,
			}

			result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
			require.NoError(t, err)
			require.Empty(t, provider.calls)

			if tt.wantStarted {
				// The started operation keeps running as usual.
				require.Equal(t, ctrl.Result{}, result)

				var updated unboundedv1alpha3.MachineOperation
				require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
				require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
				require.True(t, updated.Status.StartedAt.Equal(&startedAt))
				require.Nil(t, updated.Status.CompletedAt)
				require.Len(t, updated.Status.Targets, 1)

				return
			}

			require.Equal(t, ctrl.Result{}, result)

			var updated unboundedv1alpha3.MachineOperation

			err = c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated)

			if tt.wantGone {
				require.True(t, apierrors.IsNotFound(err))

				return
			}

			require.NoError(t, err)
			require.Equal(t, wantPhase, updated.Status.Phase)
			require.True(t, wantStartedAt.Equal(updated.Status.StartedAt), "the engine writes nothing to a held operation")
			require.Empty(t, updated.Status.Targets)
			require.Empty(t, updated.Status.Conditions)
		})
	}
}

// The operation is not terminal when Reconcile reads it, but the controller
// that created it fails it before the engine marks it InProgress: the engine
// must not start it and must not report an error.
func TestMachineOperationReconcilerSkipsOperationThatFinishedBeforeMarkingInProgress(t *testing.T) {
	t.Parallel()

	message := "NotPickedUp: no agent started the operation within the pickup timeout"
	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Generation = 3
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostPowerOn)
	credential := newWorkloadIdentityCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostPowerOn: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).
		WithInterceptorFuncs(finishedOperationInterceptor(op.Name, message)).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Equal(t, message, updated.Status.Message)
}

// finishedOperationInterceptor fails the operation on the first read after the
// engine initialized its target, simulating the controller that created it
// giving up between the reconciler's read and its InProgress write. The first
// reads stay non-terminal.
func finishedOperationInterceptor(name, message string) interceptor.Funcs {
	return interceptor.Funcs{
		Get: func(ctx context.Context, c client.WithWatch, key client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
			if err := c.Get(ctx, key, obj, opts...); err != nil {
				return err
			}

			op, ok := obj.(*unboundedv1alpha3.MachineOperation)
			if !ok || key.Name != name || len(op.Status.Targets) == 0 || op.Status.IsTerminal() {
				return nil
			}

			latest := op.DeepCopy()
			latest.Status.Phase = unboundedv1alpha3.OperationPhaseFailed
			latest.Status.Message = message
			latest.Status.CompletedAt = ptrTo(fixedOperationNow())

			return c.Status().Update(ctx, latest)
		},
	}
}

// A held machineRef operation is not started. The release clears
// spec.suspend, which bumps the generation; the update predicate then
// re-enqueues the operation and the engine runs it as usual.
func TestMachineOperationReconciler_ExecutesHeldOperationOnceReleased(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Generation = 3
	machine.Spec.Provider = ""
	machine.Spec.ProviderID = ""
	machine.Spec.Host = &unboundedv1alpha3.HostSpec{Azure: &unboundedv1alpha3.AzureHostSpec{
		ResourceID: "azure:///subscriptions/sub/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/machine-1",
	}}
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	op.Spec.Suspend = true
	credential := newWorkloadIdentityCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}
	req := ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}}

	// Held: no status write, no provider call.
	result, err := reconciler.Reconcile(context.Background(), req)
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var held unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &held))
	require.Equal(t, unboundedv1alpha3.MachineOperationStatus{}, held.Status)

	// Release.
	held.Spec.Suspend = false
	require.NoError(t, c.Update(context.Background(), &held))

	result, err = reconciler.Reconcile(context.Background(), req)
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Equal(t, []string{"HostHardReboot:machine-1:azure:///subscriptions/sub/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/machine-1"}, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, updated.Status.Phase)
	require.NotNil(t, updated.Status.StartedAt)
	require.NotNil(t, updated.Status.CompletedAt)
}

func TestMachineOperationReconciler_SkipsOperationForDifferentProviderScope(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", "ExampleCloud")
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{
		Client:       c,
		Providers:    []*Provider{newRecordingProviderRegistration(provider)},
		SiteName:     "site-a",
		ProviderName: unboundedv1alpha3.ExternalProviderAzureVM,
		Now:          fixedOperationNow,
	}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Empty(t, updated.Status.Phase)
	require.Empty(t, updated.Status.Conditions)
}

func TestMachineOperationReconciler_ResolvesSiteCredential(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := &unboundedv1alpha3.MachineOperationCredential{
		ObjectMeta: metav1ObjectMeta("site-a-azure"),
		Spec: unboundedv1alpha3.MachineOperationCredentialSpec{
			SiteName: "site-a",
			Provider: unboundedv1alpha3.ExternalProviderAzureVM,
			Auth: unboundedv1alpha3.MachineOperationCredentialAuth{
				Mode: unboundedv1alpha3.MachineOperationCredentialAuthExternalPlugin,
				SecretRef: &unboundedv1alpha3.NamespacedSecretReference{
					Namespace: "unbounded-system",
					Name:      "site-a-azure-sp",
				},
			},
		},
	}
	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Namespace: "unbounded-system", Name: "site-a-azure-sp"},
		Data: map[string][]byte{
			"tenantID":     []byte("tenant"),
			"clientID":     []byte("client"),
			"clientSecret": []byte("secret"),
		},
	}
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential, secret).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Equal(t, []unboundedv1alpha3.MachineOperationCredentialAuthMode{unboundedv1alpha3.MachineOperationCredentialAuthExternalPlugin}, provider.authModes)
	require.Equal(t, "tenant", provider.authData[0]["tenantID"])
	require.Equal(t, "client", provider.authData[0]["clientID"])
	require.Equal(t, "secret", provider.authData[0]["clientSecret"])
}

func TestOperationAuthTargetForUsesNetSiteLabel(t *testing.T) {
	t.Parallel()

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Labels = map[string]string{netv1alpha1.SiteLabelKey: "site-a"}

	target, failure := operationAuthTargetFor(machine)

	require.Nil(t, failure)
	require.Equal(t, "site-a", target.SiteName)
	require.Equal(t, unboundedv1alpha3.ExternalProviderAzureVM, target.Provider)
}

func TestOperationAuthTargetForAcceptsMatchingSiteLabels(t *testing.T) {
	t.Parallel()

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Labels = map[string]string{
		unboundedv1alpha3.MachineSiteLabelKey: "site-a",
		netv1alpha1.SiteLabelKey:              "site-a",
	}

	target, failure := operationAuthTargetFor(machine)

	require.Nil(t, failure)
	require.Equal(t, "site-a", target.SiteName)
}

func TestOperationAuthTargetForRejectsConflictingSiteLabels(t *testing.T) {
	t.Parallel()

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Labels = map[string]string{
		unboundedv1alpha3.MachineSiteLabelKey: "site-a",
		netv1alpha1.SiteLabelKey:              "site-b",
	}

	_, failure := operationAuthTargetFor(machine)

	require.NotNil(t, failure)
	require.Equal(t, authReasonInvalid, failure.Reason)
	require.Contains(t, failure.Message, "conflicting site labels")
}

func TestMachineOperationReconciler_FailsMachineWithoutSiteLabel(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Labels = nil
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, authReasonInvalid, cond.Reason)
	require.Contains(t, updated.Status.Message, "missing site label")
}

func TestMachineOperationReconciler_FailsMissingSiteCredential(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, authReasonNotFound, cond.Reason)
}

func TestMachineOperationReconciler_PassesWorkloadIdentityCredentialToProvider(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := newWorkloadIdentityCredential("site-a-azure", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Equal(t, []unboundedv1alpha3.MachineOperationCredentialAuthMode{unboundedv1alpha3.MachineOperationCredentialAuthWorkloadIdentity}, provider.authModes)
	require.Nil(t, provider.authData[0])
}

func TestMachineOperationReconciler_FailsAmbiguousSiteCredential(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credentialA := newMachineOperationCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	credentialB := newMachineOperationCredential("cred-b", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credentialA, credentialB).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "multiple MachineOperationCredentials")

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, authReasonAmbiguous, cond.Reason)
}

func TestMachineOperationReconciler_FailsMissingCredentialSecret(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := newMachineOperationCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, authReasonSecretNotFound, cond.Reason)
}

func TestMachineOperationReconciler_FailsExternalPluginWithoutSecretRef(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := newMachineOperationCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	credential.Spec.Auth.SecretRef = nil
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, authReasonInvalid, cond.Reason)
}

func TestMachineOperationReconciler_FailsCredentialWithEmptyAuthMode(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := newMachineOperationCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	credential.Spec.Auth.Mode = ""
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, authReasonInvalid, cond.Reason)
}

func TestMachineOperationReconciler_FailsCredentialSecretOutsideAllowedNamespace(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := newMachineOperationCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	credential.Spec.Auth.SecretRef.Namespace = "other"
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{
		Client:                    c,
		Providers:                 []*Provider{newRecordingProviderRegistration(provider)},
		Now:                       fixedOperationNow,
		CredentialSecretNamespace: "unbounded-system",
	}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)

	cond := apimeta.FindStatusCondition(updated.Status.Conditions, OperationConditionCompleted)
	require.NotNil(t, cond)
	require.Equal(t, authReasonSecretForbidden, cond.Reason)
}

func TestOperationAuthRequiredSecretValuePreservesOpaqueValue(t *testing.T) {
	t.Parallel()

	auth := &OperationAuth{SecretData: map[string]string{"clientSecret": " secret-with-padding\n"}}

	value, err := auth.RequiredSecretValue("clientSecret")

	require.NoError(t, err)
	require.Equal(t, " secret-with-padding\n", value)
}

func TestMachineOperationReconciler_BuildsReplaceUserData(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Spec.Kubernetes = &unboundedv1alpha3.KubernetesSpec{BootstrapTokenRef: &unboundedv1alpha3.LocalObjectReference{Name: "bootstrap-token-test"}}
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostReplace)
	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Namespace: metav1.NamespaceSystem, Name: "bootstrap-token-test"},
		Data: map[string][]byte{
			"token-id":     []byte("abc123"),
			"token-secret": []byte("secret456"),
		},
	}
	credential := newWorkloadIdentityCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostReplace: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, secret, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{
		Client:      c,
		Providers:   []*Provider{newRecordingProviderRegistration(provider)},
		Now:         fixedOperationNow,
		ClusterInfo: testClusterInfo(),
	}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Len(t, provider.replaceUserData, 1)
	require.Contains(t, provider.replaceUserData[0], "#cloud-config")
	require.Contains(t, provider.replaceUserData[0], "abc123.secret456")
	require.Contains(t, provider.replaceUserData[0], `"NodeName": "machine-1"`)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, updated.Status.Phase)
}

func TestMachineOperationReconciler_DoesNotReexecuteInProgressOperation(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.StartedAt = ptrTo(fixedOperationNow())
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Nil(t, updated.Status.CompletedAt)
}

func TestMachineOperationReconciler_DoesNotResolveAuthForSkippedInProgressOperation(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.StartedAt = ptrTo(fixedOperationNow())
	credentialA := newMachineOperationCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	credentialB := newMachineOperationCredential("cred-b", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, credentialA, credentialB).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseInProgress, updated.Status.Phase)
	require.Nil(t, updated.Status.CompletedAt)
}

func TestMachineOperationReconciler_ReexecutesInProgressHostReplace(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	machine.Spec.Kubernetes = &unboundedv1alpha3.KubernetesSpec{BootstrapTokenRef: &unboundedv1alpha3.LocalObjectReference{Name: "bootstrap-token-test"}}
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostReplace)
	op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
	op.Status.StartedAt = ptrTo(fixedOperationNow())
	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Namespace: metav1.NamespaceSystem, Name: "bootstrap-token-test"},
		Data: map[string][]byte{
			"token-id":     []byte("abc123"),
			"token-secret": []byte("secret456"),
		},
	}
	credential := newWorkloadIdentityCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostReplace: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, secret, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow, ClusterInfo: testClusterInfo()}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Len(t, provider.calls, 1)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, updated.Status.Phase)
}

func TestMachineOperationReconciler_PatchesReplacementProviderIDBeforeCleanup(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	require.NoError(t, corev1.AddToScheme(s))

	machine := newExternalMachine("machine-1", "ExampleCloud")
	machine.Spec.Provider = ""
	machine.Spec.ProviderID = ""
	machine.Spec.Host = &unboundedv1alpha3.HostSpec{External: &unboundedv1alpha3.ExternalHostSpec{
		Provider:   "ExampleCloud",
		ProviderID: "example://old-instance",
	}}
	machine.Spec.Kubernetes = &unboundedv1alpha3.KubernetesSpec{BootstrapTokenRef: &unboundedv1alpha3.LocalObjectReference{Name: "bootstrap-token-test"}}
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostReplace)
	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Namespace: metav1.NamespaceSystem, Name: "bootstrap-token-test"},
		Data: map[string][]byte{
			"token-id":     []byte("abc123"),
			"token-secret": []byte("secret456"),
		},
	}
	credential := newWorkloadIdentityCredential("cred-a", "site-a", "ExampleCloud")
	provider := &recordingProvider{
		provider:  "ExampleCloud",
		supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostReplace: true},
		result:    OperationResult{ProviderID: "example://new-instance", CleanupProviderID: "example://old-instance"},
	}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op, secret, credential).WithStatusSubresource(op).WithInterceptorFuncs(interceptor.Funcs{
		Patch: func(ctx context.Context, c client.WithWatch, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
			if err := c.Patch(ctx, obj, patch, opts...); err != nil {
				return err
			}

			if updated, ok := obj.(*unboundedv1alpha3.Machine); ok {
				updated.Generation = 2
				return c.Update(ctx, updated)
			}

			return nil
		},
	}).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow, ClusterInfo: testClusterInfo()}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)

	var updatedMachine unboundedv1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "machine-1"}, &updatedMachine))
	require.Equal(t, "example://new-instance", updatedMachine.Spec.Host.External.ProviderID)
	require.Equal(t, []string{"HostReplace:machine-1:example://old-instance"}, provider.calls)
	require.Equal(t, []string{"HostReplace:machine-1:example://old-instance"}, provider.cleanupCalls)

	var updatedOp unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updatedOp))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, updatedOp.Status.Phase)
	require.Equal(t, int64(2), updatedOp.Status.ObservedMachineGeneration)
}

func TestMachineOperationReconciler_UnsupportedOperationIsIgnored(t *testing.T) {
	t.Parallel()

	for _, kind := range []unboundedv1alpha3.OperationKind{
		unboundedv1alpha3.OperationNodeReboot,
		// HostSoftReboot is executed by the in-host agent, not the provider.
		unboundedv1alpha3.OperationHostSoftReboot,
	} {
		t.Run(string(kind), func(t *testing.T) {
			t.Parallel()

			s := newOperationTestScheme(t)
			machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
			op := newMachineOperation("op-1", "machine-1", kind)
			provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

			c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
			reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

			result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
			require.NoError(t, err)
			require.Equal(t, ctrl.Result{}, result)
			require.Empty(t, provider.calls)

			var updated unboundedv1alpha3.MachineOperation
			require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
			require.Empty(t, updated.Status.Phase)
		})
	}
}

func TestMachineOperationReconciler_FailsUnsupportedExternalOperation(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", "ExampleCloud")
	machine.Spec.ProviderID = "example://instance-1"
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostReplace)
	provider := &recordingProvider{provider: "ExampleCloud", supported: map[unboundedv1alpha3.OperationKind]bool{}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "HostReplace is not supported for ExampleCloud")
}

func TestMachineOperationReconciler_IgnoresOperationForUnregisteredProvider(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	machine := newExternalMachine("machine-1", "OCIInstance")
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostPowerOff)
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostPowerOff: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(machine, op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Empty(t, updated.Status.Phase)
	require.Empty(t, updated.Status.Conditions)
}

func TestMachineOperationReconciler_SelectorOperationIsIgnored(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	op := newMachineOperation("op-1", "", unboundedv1alpha3.OperationHostHardReboot)
	op.Spec.MachineSelector = &metav1.LabelSelector{MatchLabels: map[string]string{"rack": "a"}}
	provider := &recordingProvider{provider: unboundedv1alpha3.ExternalProviderAzureVM, supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true}}

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)
	require.Empty(t, provider.calls)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Empty(t, updated.Status.Phase)
}

func TestMachineOperationReconciler_FailsMissingMachine(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	op := newMachineOperation("op-1", "missing", unboundedv1alpha3.OperationHostHardReboot)
	c := fake.NewClientBuilder().WithScheme(s).WithObjects(op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Now: fixedOperationNow}

	_, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	_, err = reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseFailed, updated.Status.Phase)
	require.Contains(t, updated.Status.Message, "not found")
}

func TestMachineOperationReconciler_DeletesExpiredTerminalOperation(t *testing.T) {
	t.Parallel()

	s := newOperationTestScheme(t)
	completedAt := metav1.NewTime(time.Date(2026, 4, 28, 10, 0, 0, 0, time.UTC))
	ttl := int32(30)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	op.Spec.TTLSecondsAfterFinished = &ttl
	op.Status.Phase = unboundedv1alpha3.OperationPhaseComplete
	op.Status.CompletedAt = &completedAt

	c := fake.NewClientBuilder().WithScheme(s).WithObjects(op).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Now: func() metav1.Time {
		return metav1.NewTime(completedAt.Add(31 * time.Second))
	}}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)

	var updated unboundedv1alpha3.MachineOperation

	err = c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated)
	require.Error(t, err)
}

func TestShouldReconcileOperation(t *testing.T) {
	t.Parallel()

	completedAt := metav1.Now()
	ttl := int32(30)

	tests := []struct {
		name string
		op   *unboundedv1alpha3.MachineOperation
		want bool
	}{
		{
			name: "non terminal",
			op:   newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot),
			want: true,
		},
		{
			name: "terminal without ttl",
			op: &unboundedv1alpha3.MachineOperation{
				Status: unboundedv1alpha3.MachineOperationStatus{Phase: unboundedv1alpha3.OperationPhaseComplete},
			},
			want: false,
		},
		{
			name: "terminal with ttl and completion time",
			op: &unboundedv1alpha3.MachineOperation{
				Spec: unboundedv1alpha3.MachineOperationSpec{TTLSecondsAfterFinished: &ttl},
				Status: unboundedv1alpha3.MachineOperationStatus{
					Phase:       unboundedv1alpha3.OperationPhaseComplete,
					CompletedAt: &completedAt,
				},
			},
			want: true,
		},
		{
			name: "terminal with ttl but no completion time",
			op: &unboundedv1alpha3.MachineOperation{
				Spec:   unboundedv1alpha3.MachineOperationSpec{TTLSecondsAfterFinished: &ttl},
				Status: unboundedv1alpha3.MachineOperationStatus{Phase: unboundedv1alpha3.OperationPhaseComplete},
			},
			want: false,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			require.Equal(t, tt.want, shouldReconcileOperation(tt.op))
		})
	}
}

func TestShouldReconcileOperationUpdateIgnoresNonterminalStatusWrites(t *testing.T) {
	t.Parallel()

	oldOperation := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	oldOperation.Generation = 3
	oldOperation.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress

	statusUpdate := oldOperation.DeepCopy()
	statusUpdate.Status.Message = "provider operation is still running"
	require.False(t, shouldReconcileOperationUpdate(oldOperation, statusUpdate))

	specUpdate := statusUpdate.DeepCopy()
	specUpdate.Generation++
	require.True(t, shouldReconcileOperationUpdate(statusUpdate, specUpdate))

	ttl := int32(30)
	completedAt := fixedOperationNow()
	terminalUpdate := statusUpdate.DeepCopy()
	terminalUpdate.Spec.TTLSecondsAfterFinished = &ttl
	terminalUpdate.Status.Phase = unboundedv1alpha3.OperationPhaseComplete
	terminalUpdate.Status.CompletedAt = &completedAt
	require.True(t, shouldReconcileOperationUpdate(statusUpdate, terminalUpdate))
}

// Clearing spec.suspend is a spec change, so it bumps the generation and the
// update predicate re-enqueues the operation: the release is reconciled.
func TestShouldReconcileOperationUpdateReconcilesHeldOperationRelease(t *testing.T) {
	t.Parallel()

	held := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	held.Generation = 1
	held.Spec.Suspend = true
	require.True(t, shouldReconcileOperation(held), "the create event enqueues the held operation; Reconcile skips it while it is held")

	released := held.DeepCopy()
	released.Generation = 2
	released.Spec.Suspend = false
	require.True(t, shouldReconcileOperationUpdate(held, released), "the release bumps the generation")

	reHeld := released.DeepCopy()
	reHeld.Generation = 3
	reHeld.Spec.Suspend = true
	require.True(t, shouldReconcileOperationUpdate(released, reHeld), "re-holding is a spec change too")
}

type recordingProvider struct {
	provider            string
	providerMachineKind *schema.GroupKind
	supported           map[unboundedv1alpha3.OperationKind]bool
	calls               []string
	requests            []OperationRequest
	cleanupCalls        []string
	replaceUserData     []string
	authModes           []unboundedv1alpha3.MachineOperationCredentialAuthMode
	authData            []map[string]string
	result              OperationResult
	err                 error
	cleanupErr          error
}

func (p *recordingProvider) Execute(_ context.Context, request OperationRequest) (OperationResult, error) {
	p.requests = append(p.requests, request)

	p.calls = append(p.calls, fmt.Sprintf("%s:%s:%s", request.Operation, request.MachineName, request.ProviderID))
	if request.ReplaceUserData != "" {
		p.replaceUserData = append(p.replaceUserData, request.ReplaceUserData)
	}

	if request.Auth != nil {
		p.authModes = append(p.authModes, request.Auth.Mode)
		p.authData = append(p.authData, request.Auth.SecretData)
	}

	return p.result, p.err
}

func (p *recordingProvider) Cleanup(_ context.Context, request OperationRequest, result OperationResult) error {
	p.cleanupCalls = append(p.cleanupCalls, fmt.Sprintf("%s:%s:%s", request.Operation, request.MachineName, result.CleanupProviderID))
	return p.cleanupErr
}

func newRecordingProviderRegistration(provider *recordingProvider) *Provider {
	options := make([]publicmachineops.ProviderOption, 0, len(provider.supported)+1)
	if provider.providerMachineKind != nil {
		options = append(options, publicmachineops.WithProviderMachineKind(*provider.providerMachineKind))
	}

	for _, kind := range []unboundedv1alpha3.OperationKind{
		unboundedv1alpha3.OperationNodeReboot,
		unboundedv1alpha3.OperationHostHardReboot,
		unboundedv1alpha3.OperationHostPowerOff,
		unboundedv1alpha3.OperationHostPowerOn,
		unboundedv1alpha3.OperationHostReplace,
	} {
		if !provider.supported[kind] {
			continue
		}

		operationOptions := []publicmachineops.OperationOption(nil)
		if kind == unboundedv1alpha3.OperationHostReplace {
			operationOptions = append(
				operationOptions,
				publicmachineops.ReplaySafe(),
				publicmachineops.RequiresReplaceUserData(),
				publicmachineops.WithCleanup(provider.Cleanup),
			)
		}

		options = append(options, publicmachineops.WithImmediateOperation(kind, provider.Execute, operationOptions...))
	}

	if len(options) == 0 {
		options = append(options, publicmachineops.WithImmediateOperation(unboundedv1alpha3.OperationHostHardReboot, provider.Execute))
	}

	name := provider.provider
	if name == "" {
		name = "TestProvider"
	}

	registration, err := publicmachineops.NewProvider(name, options...)
	if err != nil {
		panic(err)
	}

	return registration
}

func newOperationTestScheme(t *testing.T) *runtime.Scheme {
	t.Helper()

	s := runtime.NewScheme()
	require.NoError(t, unboundedv1alpha3.AddToScheme(s))

	return s
}

func newMachineOperation(name, machineRef string, operation unboundedv1alpha3.OperationKind) *unboundedv1alpha3.MachineOperation {
	return &unboundedv1alpha3.MachineOperation{
		ObjectMeta: metav1ObjectMeta(name),
		Spec: unboundedv1alpha3.MachineOperationSpec{
			MachineRef:    machineRef,
			OperationKind: operation,
		},
	}
}

func newExternalMachine(name, provider string) *unboundedv1alpha3.Machine {
	return &unboundedv1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{
			Name:   name,
			Labels: map[string]string{unboundedv1alpha3.MachineSiteLabelKey: "site-a"},
		},
		Spec: unboundedv1alpha3.MachineSpec{
			Provider:   provider,
			ProviderID: "azure:///subscriptions/sub/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/" + name,
		},
	}
}

func newWorkloadIdentityCredential(name, site, provider string) *unboundedv1alpha3.MachineOperationCredential {
	return &unboundedv1alpha3.MachineOperationCredential{
		ObjectMeta: metav1ObjectMeta(name),
		Spec: unboundedv1alpha3.MachineOperationCredentialSpec{
			SiteName: site,
			Provider: provider,
			Auth: unboundedv1alpha3.MachineOperationCredentialAuth{
				Mode: unboundedv1alpha3.MachineOperationCredentialAuthWorkloadIdentity,
			},
		},
	}
}

func newMachineOperationCredential(name, site, provider string) *unboundedv1alpha3.MachineOperationCredential {
	return &unboundedv1alpha3.MachineOperationCredential{
		ObjectMeta: metav1ObjectMeta(name),
		Spec: unboundedv1alpha3.MachineOperationCredentialSpec{
			SiteName: site,
			Provider: provider,
			Auth: unboundedv1alpha3.MachineOperationCredentialAuth{
				Mode: unboundedv1alpha3.MachineOperationCredentialAuthExternalPlugin,
				SecretRef: &unboundedv1alpha3.NamespacedSecretReference{
					Namespace: "unbounded-system",
					Name:      name,
				},
			},
		},
	}
}

func fixedOperationNow() metav1.Time {
	return metav1.NewTime(time.Date(2026, 4, 28, 12, 0, 0, 0, time.UTC))
}

func ptrTo[T any](value T) *T {
	return &value
}

func testClusterInfo() *ClusterInfo {
	return &ClusterInfo{
		APIServer:    "api.example.com:443",
		CACertBase64: "Y2E=",
		ClusterDNS:   "10.0.0.10",
		KubeVersion:  "v1.34.0",
	}
}

func metav1ObjectMeta(name string) metav1.ObjectMeta {
	return metav1.ObjectMeta{Name: name}
}

// allocationCallRecorder counts provider callbacks registered for an
// allocation operation kind.
type allocationCallRecorder struct {
	executeCalls int
	beginCalls   int
	pollCalls    int
	cleanupCalls int
	resolveCalls int
	planCalls    int
}

func (r *allocationCallRecorder) Execute(context.Context, OperationRequest) (OperationResult, error) {
	r.executeCalls++
	return OperationResult{}, nil
}

func (r *allocationCallRecorder) Begin(context.Context, OperationRequest) (publicmachineops.BeginResult, error) {
	r.beginCalls++
	return publicmachineops.BeginResult{Operation: publicmachineops.ProviderOperation{OperationID: "provider-op-1"}}, nil
}

func (r *allocationCallRecorder) Poll(context.Context, OperationRequest, publicmachineops.ProviderOperation) (publicmachineops.PollResult, error) {
	r.pollCalls++
	return publicmachineops.PollResult{State: publicmachineops.ProviderOperationStateSucceeded}, nil
}

func (r *allocationCallRecorder) Cleanup(context.Context, OperationRequest, OperationResult) error {
	r.cleanupCalls++
	return nil
}

func (r *allocationCallRecorder) ResolveClass(context.Context, publicmachineops.ClassRequest) (publicmachineops.ClassResolution, error) {
	r.resolveCalls++
	return publicmachineops.ClassResolution{}, nil
}

func (r *allocationCallRecorder) PlanAllocation(context.Context, publicmachineops.AllocationPlanRequest) (publicmachineops.AllocationPlan, error) {
	r.planCalls++
	return publicmachineops.AllocationPlan{}, nil
}

func newAllocationOperation(name, machineRef string, kind unboundedv1alpha3.OperationKind) *unboundedv1alpha3.MachineOperation {
	op := newMachineOperation(name, machineRef, kind)
	op.UID = types.UID(name + "-uid")
	op.Spec.AllocationRef = &unboundedv1alpha3.UIDReference{Name: "alloc-1", UID: "alloc-1-uid"}

	return op
}

func TestMachineOperationReconciler_IgnoresAllocationOperations(t *testing.T) {
	t.Parallel()

	kinds := []unboundedv1alpha3.OperationKind{
		unboundedv1alpha3.OperationHostAllocate,
		unboundedv1alpha3.OperationHostRelease,
	}

	capacityBundle := func(recorder *allocationCallRecorder) []publicmachineops.ProviderOption {
		return []publicmachineops.ProviderOption{
			publicmachineops.WithCapacity(recorder.ResolveClass, recorder.PlanAllocation),
			publicmachineops.WithLongRunningOperation(unboundedv1alpha3.OperationHostAllocate, recorder.Begin, recorder.Poll),
			publicmachineops.WithLongRunningOperation(unboundedv1alpha3.OperationHostRelease, recorder.Begin, recorder.Poll),
		}
	}

	registrations := []struct {
		name    string
		options func(*allocationCallRecorder) []publicmachineops.ProviderOption
	}{
		{
			name: "kind not registered",
			options: func(recorder *allocationCallRecorder) []publicmachineops.ProviderOption {
				return []publicmachineops.ProviderOption{
					publicmachineops.WithLongRunningOperation(unboundedv1alpha3.OperationHostHardReboot, recorder.Begin, recorder.Poll),
				}
			},
		},
		{
			name:    "capacity bundle registered",
			options: capacityBundle,
		},
		{
			name: "capacity bundle with immediate host operation",
			options: func(recorder *allocationCallRecorder) []publicmachineops.ProviderOption {
				return append(
					capacityBundle(recorder),
					publicmachineops.WithImmediateOperation(
						unboundedv1alpha3.OperationHostHardReboot,
						recorder.Execute,
						publicmachineops.WithCleanup(recorder.Cleanup),
					),
				)
			},
		},
	}

	ttl := int32(0)
	startedAt := metav1.NewTime(fixedOperationNow().Add(-time.Hour))
	completedAt := metav1.NewTime(fixedOperationNow().Add(-time.Minute))

	states := []struct {
		name   string
		mutate func(*unboundedv1alpha3.MachineOperation)
	}{
		{name: "new", mutate: func(*unboundedv1alpha3.MachineOperation) {}},
		{
			name: "in progress with provider operation",
			mutate: func(op *unboundedv1alpha3.MachineOperation) {
				op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
				op.Status.StartedAt = &startedAt
				op.Status.Targets = []unboundedv1alpha3.MachineOperationTargetStatus{{
					MachineRef:        op.Spec.MachineRef,
					Phase:             unboundedv1alpha3.OperationPhaseInProgress,
					Stage:             unboundedv1alpha3.OperationStageWaitingProvider,
					StartedAt:         &startedAt,
					LastAttemptAt:     &startedAt,
					Attempts:          1,
					ProviderOperation: &unboundedv1alpha3.ProviderOperationStatus{Provider: testLongRunningProviderName, OperationID: "provider-op-1"},
				}}
			},
		},
		{
			name: "complete with expired ttl",
			mutate: func(op *unboundedv1alpha3.MachineOperation) {
				op.Spec.TTLSecondsAfterFinished = &ttl
				op.Status.Phase = unboundedv1alpha3.OperationPhaseComplete
				op.Status.StartedAt = &startedAt
				op.Status.CompletedAt = &completedAt
			},
		},
		{
			name:   "new without machineRef",
			mutate: func(op *unboundedv1alpha3.MachineOperation) { op.Spec.MachineRef = "" },
		},
		{
			name:   "machineRef names a missing Machine",
			mutate: func(op *unboundedv1alpha3.MachineOperation) { op.Spec.MachineRef = "missing-machine" },
		},
	}

	for _, kind := range kinds {
		for _, registration := range registrations {
			for _, state := range states {
				t.Run(fmt.Sprintf("%s/%s/%s", kind, registration.name, state.name), func(t *testing.T) {
					t.Parallel()

					machine, _, credential := newResumableTestObjects("machine-1", "op-1")
					op := newAllocationOperation("op-1", machine.Name, kind)
					state.mutate(op)

					recorder := &allocationCallRecorder{}
					provider, err := publicmachineops.NewProvider(testLongRunningProviderName, registration.options(recorder)...)
					require.NoError(t, err)

					writes := 0
					countWrite := func() { writes++ }
					c := fake.NewClientBuilder().
						WithScheme(newOperationTestScheme(t)).
						WithObjects(machine, op, credential).
						WithStatusSubresource(op).
						WithInterceptorFuncs(interceptor.Funcs{
							Create: func(ctx context.Context, c client.WithWatch, obj client.Object, opts ...client.CreateOption) error {
								countWrite()
								return c.Create(ctx, obj, opts...)
							},
							Update: func(ctx context.Context, c client.WithWatch, obj client.Object, opts ...client.UpdateOption) error {
								countWrite()
								return c.Update(ctx, obj, opts...)
							},
							Patch: func(ctx context.Context, c client.WithWatch, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
								countWrite()
								return c.Patch(ctx, obj, patch, opts...)
							},
							Delete: func(ctx context.Context, c client.WithWatch, obj client.Object, opts ...client.DeleteOption) error {
								countWrite()
								return c.Delete(ctx, obj, opts...)
							},
							SubResourceUpdate: func(ctx context.Context, c client.Client, subResourceName string, obj client.Object, opts ...client.SubResourceUpdateOption) error {
								countWrite()
								return c.SubResource(subResourceName).Update(ctx, obj, opts...)
							},
							SubResourcePatch: func(ctx context.Context, c client.Client, subResourceName string, obj client.Object, patch client.Patch, opts ...client.SubResourcePatchOption) error {
								countWrite()
								return c.SubResource(subResourceName).Patch(ctx, obj, patch, opts...)
							},
						}).
						Build()
					reconciler := &MachineOperationReconciler{
						Client:                      c,
						Providers:                   []*Provider{provider},
						ProviderPollInterval:        time.Millisecond,
						ProviderStallAfter:          time.Hour,
						ProviderStalledPollInterval: 5 * time.Minute,
						Now:                         fixedOperationNow,
					}

					var before unboundedv1alpha3.MachineOperation
					require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &before))

					var machineBefore unboundedv1alpha3.Machine
					require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &machineBefore))

					result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: op.Name}})
					require.NoError(t, err)
					require.Equal(t, ctrl.Result{}, result)

					require.Zero(t, recorder.executeCalls, "Execute calls")
					require.Zero(t, recorder.beginCalls, "Begin calls")
					require.Zero(t, recorder.pollCalls, "Poll calls")
					require.Zero(t, recorder.cleanupCalls, "Cleanup calls")
					require.Zero(t, recorder.resolveCalls, "ResolveClass calls")
					require.Zero(t, recorder.planCalls, "PlanAllocation calls")
					require.Zero(t, writes, "API writes")

					var after unboundedv1alpha3.MachineOperation
					require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: op.Name}, &after))
					require.Equal(t, before.Status, after.Status)
					require.Equal(t, before.ResourceVersion, after.ResourceVersion)

					var machineAfter unboundedv1alpha3.Machine
					require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &machineAfter))
					require.Equal(t, machineBefore, machineAfter)
				})
			}
		}
	}
}

func TestShouldReconcileOperationIgnoresAllocationOperations(t *testing.T) {
	t.Parallel()

	ttl := int32(30)
	completedAt := fixedOperationNow()

	for _, kind := range []unboundedv1alpha3.OperationKind{
		unboundedv1alpha3.OperationHostAllocate,
		unboundedv1alpha3.OperationHostRelease,
	} {
		t.Run(string(kind), func(t *testing.T) {
			t.Parallel()

			op := newAllocationOperation("op-1", "machine-1", kind)
			require.False(t, shouldReconcileOperation(op), "non-terminal")

			op.Status.Phase = unboundedv1alpha3.OperationPhaseInProgress
			require.False(t, shouldReconcileOperation(op), "in progress")

			terminal := op.DeepCopy()
			terminal.Spec.TTLSecondsAfterFinished = &ttl
			terminal.Status.Phase = unboundedv1alpha3.OperationPhaseComplete
			terminal.Status.CompletedAt = &completedAt
			require.False(t, shouldReconcileOperation(terminal), "terminal with ttl and completion time")
			require.False(t, shouldReconcileOperationUpdate(op, terminal), "update to terminal with ttl")
		})
	}
}

func TestIsHostOperation(t *testing.T) {
	t.Parallel()

	tests := []struct {
		kind unboundedv1alpha3.OperationKind
		want bool
	}{
		{
			kind: unboundedv1alpha3.OperationHostSoftReboot,
			want: false,
		},
		{
			kind: unboundedv1alpha3.OperationHostHardReboot,
			want: true,
		},
		{
			kind: unboundedv1alpha3.OperationHostPowerOff,
			want: true,
		},
		{
			kind: unboundedv1alpha3.OperationHostPowerOn,
			want: true,
		},
		{
			kind: unboundedv1alpha3.OperationHostReplace,
			want: true,
		},
	}

	for _, tt := range tests {
		require.Equal(t, tt.want, isHostOperation(tt.kind), "isHostOperation(%s)", tt.kind)
	}
}

func TestMachineOperationReconciler_LeavesAllocationFieldsUnsetForHostOperations(t *testing.T) {
	t.Parallel()

	machine := newExternalMachine("machine-1", unboundedv1alpha3.ExternalProviderAzureVM)
	op := newMachineOperation("op-1", "machine-1", unboundedv1alpha3.OperationHostHardReboot)
	credential := newWorkloadIdentityCredential("cred-a", "site-a", unboundedv1alpha3.ExternalProviderAzureVM)
	provider := &recordingProvider{
		provider:  unboundedv1alpha3.ExternalProviderAzureVM,
		supported: map[unboundedv1alpha3.OperationKind]bool{unboundedv1alpha3.OperationHostHardReboot: true},
		result:    OperationResult{Allocation: &publicmachineops.AllocationResult{ProviderResourceID: "x"}},
	}

	c := fake.NewClientBuilder().WithScheme(newOperationTestScheme(t)).WithObjects(machine, op, credential).WithStatusSubresource(op).Build()
	reconciler := &MachineOperationReconciler{Client: c, Providers: []*Provider{newRecordingProviderRegistration(provider)}, Now: fixedOperationNow}

	result, err := reconciler.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "op-1"}})
	require.NoError(t, err)
	require.Equal(t, ctrl.Result{}, result)

	require.Len(t, provider.requests, 1)
	require.Nil(t, provider.requests[0].Allocation)

	var updated unboundedv1alpha3.MachineOperation
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: "op-1"}, &updated))
	require.Equal(t, unboundedv1alpha3.OperationPhaseComplete, updated.Status.Phase)
	require.Nil(t, updated.Status.Allocation)
}
