// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	policyv1 "k8s.io/api/policy/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/kubernetes/fake"
	k8stesting "k8s.io/client-go/testing"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// Start with two due Machines so the scheduler, rather than the harness,
// gives acl-1 the policy's only slot.
func startSingleSlotUpdate(t *testing.T) *harness {
	t.Helper()

	h := newHarness(t)
	machine := machineOf(t, h.client, "acl-1")
	delete(machine.Annotations, names.StateAnnotation)
	require.NoError(t, h.client.Update(t.Context(), machine))
	require.NoError(t, h.client.Create(t.Context(), testMachine(t, "acl-2", nil)))
	require.NoError(t, h.client.Create(t.Context(), testNode(t, "acl-2", "edge", running)))
	h.scheduleWithPeer(PhaseIdle)
	require.Equal(t, PhaseChecking, stateOf(t, h.client, "acl-1").Phase)

	return h
}

func (h *harness) scheduleWithPeer(wantPeer Phase) {
	h.t.Helper()

	scheduler := Scheduler{Policies: h.r.Policies, Client: h.client, Clock: h.clock, Writes: h.r.Writes, Wake: h.r.Wake}
	require.NoError(h.t, scheduler.Schedule(h.t.Context()))
	require.Equal(h.t, wantPeer, stateOf(h.t, h.client, "acl-2").Phase, "while acl-1 is %s", stateOf(h.t, h.client, "acl-1").Phase)
}

// Check that a scheduler pass still leaves acl-1 alone in the slot, even
// before a new leader has reconciled it once.
func (h *harness) checkSlot(phase Phase, grant *Grant) State {
	h.t.Helper()
	h.scheduleWithPeer(PhaseIdle)

	machine := machineOf(h.t, h.client, "acl-1")
	s := StateOf(machine)
	require.Equal(h.t, phase, s.Phase, s.Reason)
	require.Equal(h.t, grant, s.Grant)
	require.Nil(h.t, s.EndGrant)

	if grant != nil {
		require.Contains(h.t, machine.Finalizers, names.GrantFinalizer)
	} else {
		require.NotContains(h.t, machine.Finalizers, names.GrantFinalizer)
	}

	node := h.node()
	if phase == PhaseDraining || phase == PhaseFinalizing || phase == PhaseRestarting {
		require.Contains(h.t, node.Spec.Taints, corev1.Taint{Key: names.UpdatingTaint, Effect: corev1.TaintEffectNoSchedule})
	} else {
		require.False(h.t, hasTaint(node))
	}

	for _, p := range autoscalerProtections {
		require.Equal(h.t, "true", node.Annotations[p.annotation], p.annotation)
		require.Equal(h.t, "true", node.Annotations[p.marker], p.marker)
	}

	return s
}

// A timeout after the API server applied the patch leaves the old leader
// unsure whether the request reached the Machine or the Node.
type lostPatchReply[T client.Object] struct {
	client.Client
}

func (c lostPatchReply[T]) Patch(ctx context.Context, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
	if _, target := obj.(T); !target || obj.GetName() != "acl-1" {
		return c.Client.Patch(ctx, obj, patch, opts...)
	}

	// The caller never receives the new resourceVersion.
	if err := c.Client.Patch(ctx, obj.DeepCopyObject().(client.Object), patch, opts...); err != nil {
		return err
	}

	return context.DeadlineExceeded
}

func (h *harness) checkFinalize(stage contract.Request) contract.Request {
	h.t.Helper()

	finalize := h.request()
	require.NoError(h.t, finalize.Validate())
	require.NotEqual(h.t, stage.OperationID, finalize.OperationID)

	want := stage
	want.Operation, want.OperationID = contract.OperationFinalize, finalize.OperationID
	require.Equal(h.t, want, finalize)

	return finalize
}

func TestLeaderChangeAfterRecordingCheck(t *testing.T) {
	t.Parallel()

	h := startSingleSlotUpdate(t)
	grant := h.recordCheck().Grant
	h.wait(time.Minute)
	h.updateNode(func(node *corev1.Node) { node.Labels[names.TrackLabel] = "preview" })
	h.restart()
	h.checkSlot(PhaseChecking, grant)

	// The new leader must send the recorded check, even though a fresh
	// check would now name a different track. Its staging write lands, but
	// it loses the reply before it can publish the request to the Node.
	h.r.Client = lostPatchReply[*unboundedv1alpha3.Machine]{Client: h.client}
	require.ErrorIs(t, h.tryReconcile(), context.DeadlineExceeded)
	require.Equal(t, []omaha.Check{grant.check()}, h.nebraska.checks)
	require.NotContains(t, h.node().Annotations, Keys.Request)
	h.r.Client = h.client
	h.restart()

	staging := h.checkSlot(PhaseStaging, grant)
	require.NotNil(t, staging.Request)
	require.NoError(t, staging.Request.Validate())
	require.Equal(t, contract.OperationStage, staging.Request.Operation)
	require.Equal(t, "stable", staging.Request.Track)
	h.wait(time.Minute)
	require.Equal(t, staging, h.reconcile())
	require.Equal(t, *staging.Request, h.request())
	require.Len(t, h.nebraska.checks, 1)

	h.runTo(PhaseFinalizing)
	h.checkFinalize(*staging.Request)
	h.finishAfterFailover(grant, func() { h.drainer.recovered = true })
}

func TestLeaderChangeDuringDrain(t *testing.T) {
	t.Parallel()

	h := startSingleSlotUpdate(t)
	set := &appsv1.StatefulSet{
		ObjectMeta: metav1.ObjectMeta{Name: "db", Namespace: "apps"},
		Spec:       appsv1.StatefulSetSpec{Replicas: ptr.To[int32](2)},
		Status:     appsv1.StatefulSetStatus{AvailableReplicas: 2},
	}
	pod := func(name string) *corev1.Pod {
		return &corev1.Pod{
			ObjectMeta: metav1.ObjectMeta{
				Name: name, Namespace: set.Namespace, UID: types.UID(name + "-uid"),
				OwnerReferences: []metav1.OwnerReference{*metav1.NewControllerRef(set, appsv1.SchemeGroupVersion.WithKind("StatefulSet"))},
			},
			Spec: corev1.PodSpec{NodeName: "acl-1"},
		}
	}
	kube := fake.NewClientset(set, pod("db-0"), pod("db-1"))
	h.r.Drainer = &drain.Drainer{Client: kube}
	blocked := true
	refused := 0

	var evicted []string

	pods := corev1.SchemeGroupVersion.WithResource("pods")

	kube.PrependReactor("create", "pods/eviction", func(action k8stesting.Action) (bool, runtime.Object, error) {
		eviction := action.(k8stesting.CreateAction).GetObject().(*policyv1.Eviction)

		opts := ptr.Deref(eviction.DeleteOptions, metav1.DeleteOptions{})
		if pre := opts.Preconditions; pre != nil && pre.UID != nil {
			stored, err := kube.Tracker().Get(pods, eviction.Namespace, eviction.Name)
			require.NoError(t, err)
			require.Equal(t, stored.(*corev1.Pod).UID, *pre.UID, eviction.Name)
		}

		if len(opts.DryRun) > 0 {
			return true, nil, nil
		}

		require.True(t, h.tainted())

		if blocked && eviction.Name == "db-1" {
			refused++

			return true, nil, apierrors.NewTooManyRequests("disruption budget", 0)
		}

		evicted = append(evicted, eviction.Name)

		return true, nil, kube.Tracker().Delete(pods, eviction.Namespace, eviction.Name)
	})

	availability := func(n int32) {
		t.Helper()

		set.Status.AvailableReplicas = n
		_, err := kube.AppsV1().StatefulSets(set.Namespace).UpdateStatus(t.Context(), set, metav1.UpdateOptions{})
		require.NoError(t, err)
	}

	grant := h.recordCheck().Grant
	draining := h.runTo(PhaseDraining)
	stage := h.request()

	require.Equal(t, []drain.Workload{{Kind: "StatefulSet", Namespace: "apps", Name: "db", Available: 2}}, draining.Workloads)

	// The eviction took effect, but the pass couldn't record its progress.
	h.patchErr = machineConflict
	err := h.tryReconcile()
	require.True(t, apierrors.IsConflict(err), "expected a Machine conflict, got %v", err)

	h.patchErr = nil

	require.Equal(t, []string{"db-0"}, evicted)
	require.Equal(t, 1, refused)
	availability(1)
	h.restart()
	require.Equal(t, draining, h.checkSlot(PhaseDraining, grant))
	h.wait(drainInterval)
	require.Equal(t, draining.Since, h.reconcile().Since, "the drain deadline didn't start over")
	require.Equal(t, 2, refused, "the new leader retried the pod still on the node")
	h.checkSlot(PhaseDraining, grant)
	require.Equal(t, stage, h.request())

	blocked = false

	h.wait(drainInterval)
	require.Equal(t, draining.Workloads, h.reconcile().Workloads, "keep the availability from before the first eviction")
	require.Equal(t, []string{"db-0", "db-1"}, evicted)
	h.checkSlot(PhaseDraining, grant)
	require.Equal(t, stage, h.request())

	// The Node got the finalize, but the leader never saw the reply.
	h.r.Client = lostPatchReply[*corev1.Node]{Client: h.client}
	require.ErrorIs(t, h.tryReconcile(), context.DeadlineExceeded)
	finalize := h.checkFinalize(stage)

	rv := h.node().ResourceVersion
	h.r.Client = h.client
	h.restart()

	finalizing := h.checkSlot(PhaseFinalizing, grant)
	require.Equal(t, &finalize, finalizing.Request)
	h.wait(time.Minute)
	require.Equal(t, finalizing, h.reconcile())
	require.Equal(t, rv, h.node().ResourceVersion, "the new leader didn't write a second finalize")
	require.Equal(t, finalize, h.request())
	h.finishAfterFailover(grant, func() { availability(2) })
}

func (h *harness) finishAfterFailover(grant *Grant, recoverWorkloads func()) {
	h.t.Helper()

	for _, phase := range []Phase{PhaseRestarting, PhaseRecovering} {
		h.runTo(phase)
		h.checkSlot(phase, grant)
	}

	require.Len(h.t, h.nebraska.checks, 1)

	// Confirmation releases the grant, but not the policy's slot.
	require.Zero(h.t, h.reconcile().RecoveredAt)
	require.Nil(h.t, h.checkSlot(PhaseRecovering, nil).Confirm)
	recoverWorkloads()
	require.Equal(h.t, h.clock.Now(), h.reconcile().RecoveredAt)
	h.checkSlot(PhaseRecovering, nil)
	h.wait(DefaultSettleTime)

	idle := h.reconcile()
	require.Equal(h.t, PhaseIdle, idle.Phase)
	assert.Empty(h.t, idle.Workloads)
	assert.Nil(h.t, idle.Grant)
	assert.Nil(h.t, idle.Confirm)
	assert.Nil(h.t, idle.EndGrant)
	assert.NotContains(h.t, machineOf(h.t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
	node := h.node()
	assert.False(h.t, hasTaint(node))
	assert.NotContains(h.t, node.Annotations, Keys.Request)

	for _, p := range autoscalerProtections {
		assert.NotContains(h.t, node.Annotations, p.annotation)
		assert.NotContains(h.t, node.Annotations, p.marker)
	}

	confirm := grant.check()
	confirm.Version = newer
	assert.Equal(h.t, []omaha.Check{grant.check(), confirm}, h.nebraska.checks)
	assert.Empty(h.t, h.nebraska.failures)
	assert.Empty(h.t, h.nebraska.successes)
	h.scheduleWithPeer(PhaseChecking)
}
