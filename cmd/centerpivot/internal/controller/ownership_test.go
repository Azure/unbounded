// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
)

func TestCustomKeyConflictBlocksScheduling(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.r.Keys = contract.KeysFor("updates.example.com")
	m := machineOf(t, h.client, "acl-1")
	delete(m.Annotations, names.StateAnnotation)
	require.NoError(t, h.client.Update(t.Context(), m))
	require.NoError(t, h.client.Create(t.Context(), testMachine(t, "acl-2", nil)))
	require.NoError(t, h.client.Create(t.Context(), testNode(t, "acl-2", "edge", running)))
	h.updateNode(func(n *corev1.Node) { n.Annotations[h.r.Keys.Request] = "unreadable" })
	scheduler := Scheduler{Client: h.client, Clock: h.clock, RequestKey: h.r.Keys.Request}
	require.NoError(t, scheduler.Schedule(t.Context()))
	assert.Empty(t, checking(t, h.client, "acl-1", "acl-2"))
	assert.Equal(t, PhaseIdle, h.reconcile().Phase)
	assert.Equal(t, "unreadable", h.node().Annotations[h.r.Keys.Request])
	h.updateNode(func(n *corev1.Node) { delete(n.Annotations, h.r.Keys.Request) })
	require.NoError(t, scheduler.Schedule(t.Context()))
	assert.Equal(t, []string{"acl-1"}, checking(t, h.client, "acl-1", "acl-2"))
}

func TestCleanupSurvivesRepeatedConflicts(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.r.Keys = contract.KeysFor("updates.example.com")
	h.runTo(PhaseStaging)
	h.agentAnswers(h.r.Keys.Status, contract.CodeOperationFailed)
	h.patchErr = nodeConflict
	require.Equal(t, PhaseIdle, h.reconcile().Phase)
	require.Nil(t, h.reconcile().EndGrant)
	require.Contains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
	h.restart()
	h.patchErr = nil
	h.reconcile()
	assert.NotContains(t, h.node().Annotations, h.r.Keys.Request)
	assert.NotContains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
}

func TestForeignRequestHoldsActiveUpdate(t *testing.T) {
	t.Parallel()

	for _, phase := range []Phase{PhaseChecking, PhaseStaging, PhaseDraining, PhaseFinalizing, PhaseRestarting, PhaseRecovering} {
		t.Run(string(phase), func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)
			h.r.Keys = contract.KeysFor("updates.example.com")
			before := h.runTo(phase)
			value := "foreign"

			if before.Request != nil {
				changed := *before.Request
				changed.Track = "other"

				var err error

				value, err = changed.Marshal()
				require.NoError(t, err)
			}

			h.updateNode(func(n *corev1.Node) { n.Annotations[h.r.Keys.Request] = value })
			state := h.reconcile()
			require.Equal(t, PhaseHeld, state.Phase)
			assert.Equal(t, before.Tainted(), h.tainted())
			assert.Equal(t, value, h.node().Annotations[h.r.Keys.Request])
			h.updateNode(func(n *corev1.Node) { delete(n.Annotations, h.r.Keys.Request) })
			assert.Equal(t, PhaseHeld, h.reconcile().Phase)
			assert.NotContains(t, h.node().Annotations, h.r.Keys.Request)
		})
	}
}

func TestCustomKeyReplacementSurvivesConflict(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.r.Keys = contract.KeysFor("updates.example.com")

	var site unboundedv1alpha3.Site
	require.NoError(t, h.client.Get(t.Context(), client.ObjectKey{Name: "edge"}, &site))
	app := &site.Spec.Components.CenterPivot.Apps[0]
	app.AppID = "com.example.os.updates"
	app.DefaultTrack = "pin-202610.30.0+gpu"

	require.NoError(t, h.client.Update(t.Context(), &site))
	h.runTo(PhaseStaging)
	old := h.request()
	h.agentAnswers(h.r.Keys.Status, contract.CodeInvalidRequest)
	h.nebraska.result.Version = "202610.30.0+gpu"
	h.patchErr = nodeConflict
	s := h.reconcile()
	require.Equal(t, PhaseStaging, s.Phase)
	require.Equal(t, old, h.request())
	h.patchErr = nil
	h.restart()
	require.Equal(t, PhaseStaging, h.reconcile().Phase)
	assert.NotEqual(t, old.NodeUpdateID, h.request().NodeUpdateID)
	h.runTo(PhaseFinalizing)
	assert.Equal(t, app.AppID, h.request().AppID)
	assert.Equal(t, app.DefaultTrack, h.request().Track)
	assert.Equal(t, "202610.30.0+gpu", h.request().TargetVersion)
	h.agentRestartsInto(h.request().TargetVersion, contract.CodeSuccess)
	require.Equal(t, PhaseRestarting, h.reconcile().Phase)
	require.Equal(t, PhaseRecovering, h.reconcile().Phase)
	assert.Nil(t, h.reconcile().Grant)
	assert.Equal(t, app.DefaultTrack, h.nebraska.checks[len(h.nebraska.checks)-1].Track)
}
