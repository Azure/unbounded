// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

const policyYAML = `policies:
- name: workers
  nebraskaURL: https://updates.example.com/v1/update
  apps:
  - name: standard
    appID: com.example.os
    defaultTrack: pin-202606.29.0+standard
  maxUnavailable: 1
  checkInterval: 20m
  movePodsWithNoController: true
`

func TestMachineOnlyAPI(t *testing.T) {
	t.Parallel()
	h, _, s := newPolicyHarness(t)
	h.r.Policies.NodeInfoSelector = map[string]string{"example.com/worker": "yes"}
	h.updateNode(func(node *corev1.Node) { delete(node.Labels, names.ManagedLabel) })
	limited := interceptor.NewClient(h.client.(client.WithWatch), interceptor.Funcs{
		List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
			switch list.(type) {
			case *corev1.NodeList, *unboundedv1alpha3.MachineList:
				return c.List(ctx, list, opts...)
			}

			return fmt.Errorf("unexpected List: %T", list)
		},
		Get: func(ctx context.Context, c client.WithWatch, key client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
			switch obj.(type) {
			case *corev1.Node, *corev1.ConfigMap, *unboundedv1alpha3.Machine:
				return c.Get(ctx, key, obj, opts...)
			}

			return fmt.Errorf("unexpected Get: %T", obj)
		},
	})
	s.Client = limited
	h.r.Client = limited
	h.r.Reader = limited
	h.r.Policies.Reader = limited

	require.NoError(t, s.Schedule(t.Context()))
	assert.Empty(t, checking(t, h.client, "acl-1"), "stale agent-info on an unselected Node is not enrollment")
	h.updateNode(func(node *corev1.Node) { node.Labels["example.com/worker"] = "yes" })

	s.Policies.MachineOperations = true
	require.ErrorContains(t, s.Schedule(t.Context()), "MachineOperationList")
	s.Policies.MachineOperations = false
	require.NoError(t, s.Schedule(t.Context()))
	h.runTo(PhaseRecovering)
}

func TestNodeInfoSelectionLost(t *testing.T) {
	t.Parallel()

	for _, phase := range []Phase{PhaseChecking, PhaseStaging, PhaseDraining, PhaseRestarting} {
		t.Run(string(phase), func(t *testing.T) {
			t.Parallel()
			h, _, s := newPolicyHarness(t)
			require.NoError(t, s.Schedule(t.Context()))
			h.runTo(phase)
			h.updateNode(func(n *corev1.Node) { delete(n.Labels, names.ManagedLabel) })

			if phase == PhaseRestarting {
				h.agentRestartsInto(newer, contract.CodeSuccess)
				h.wait(DefaultRestartDeadline)
				require.Equal(t, PhaseRestarting, h.reconcile().Phase)
				h.restart()
				h.wait(2 * time.Minute)
				held := h.reconcile()
				require.Equal(t, PhaseHeld, held.Phase)
				assert.Empty(t, held.HeldApp)
				assert.True(t, held.Tainted() && held.UsesSlot())
				assert.Contains(t, held.Reason, "node-info")

				return
			}

			stopped := h.reconcile()
			assert.Equal(t, PhaseIdle, stopped.Phase)
			assert.Contains(t, stopped.Reason, "node-info")
			assert.Zero(t, h.drainer.evictions)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
		})
	}
}

func newPolicyHarness(t *testing.T) (*harness, *corev1.ConfigMap, *Scheduler) {
	t.Helper()
	h := newHarness(t)
	cm := policyConfig(t)
	require.NoError(t, h.client.Get(t.Context(), client.ObjectKeyFromObject(cm), cm))
	cm.Data[rollout.PolicyKey] = policyYAML
	require.NoError(t, h.client.Update(t.Context(), cm))

	doc, err := rollout.Decode([]byte(policyYAML))
	require.NoError(t, err)
	sources, err := doc.Sources()
	require.NoError(t, err)
	h.setControl(true, sources)
	h.r.Policies.MachineOperations = false
	m := machineOf(t, h.client, "acl-1")
	delete(m.Annotations, names.StateAnnotation)
	m.Labels[names.PolicyLabel] = "workers"
	require.NoError(t, h.client.Update(t.Context(), m))
	scheduler := &Scheduler{Policies: h.r.Policies, Client: h.client, Clock: h.clock, RequestKey: Keys.Request, Writes: h.r.Writes}

	return h, cm, scheduler
}

func TestPolicyChangesBeforeCheck(t *testing.T) {
	t.Parallel()

	for _, action := range []string{"pause", "delete", "reassign", "deny source", "unrelated policy"} {
		t.Run(action, func(t *testing.T) {
			t.Parallel()
			h, cm, s := newPolicyHarness(t)
			require.NoError(t, s.Schedule(t.Context()))

			state := h.recordCheck()
			require.Equal(t, "workers", state.Policy)
			assert.Equal(t, 20*time.Minute, state.Timing.CheckInterval)
			assert.True(t, state.Admission.Drain.Force)

			switch action {
			case "pause":
				cm.Data[rollout.PolicyKey] = strings.ReplaceAll(policyYAML, "maxUnavailable: 1", "maxUnavailable: 0")
				require.NoError(t, h.client.Update(t.Context(), cm))
			case "delete":
				require.NoError(t, h.client.Delete(t.Context(), cm))
			case "reassign":
				m := machineOf(t, h.client, "acl-1")
				m.Labels[names.PolicyLabel] = "another"
				require.NoError(t, h.client.Update(t.Context(), m))
			case "deny source":
				h.setControl(true, []rollout.Source{{NebraskaURL: "https://updates.example.com/v1/update", AppID: "COM.EXAMPLE.OS"}})
			case "unrelated policy":
				cm.Data[rollout.PolicyKey] += "- name: broken\n  nebraskaURL: http://bad\n"
				require.NoError(t, h.client.Update(t.Context(), cm))
				require.Equal(t, PhaseStaging, h.reconcile().Phase)
				assert.Equal(t, "pin-202606.29.0+standard", h.request().Track)

				return
			}

			require.Equal(t, PhaseIdle, h.reconcile().Phase)
			assert.Empty(t, h.nebraska.checks)
			assert.Empty(t, h.nebraska.failures)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
		})
	}
}

type changeDuringCheck struct {
	*fakeNebraska
	change func()
}

func (c changeDuringCheck) UpdateCheck(ctx context.Context, ca string, check omaha.Check) (omaha.Result, error) {
	c.change()
	return c.fakeNebraska.UpdateCheck(ctx, ca, check)
}

func TestPolicyRemovedDuringGrant(t *testing.T) {
	t.Parallel()
	h, cm, s := newPolicyHarness(t)
	require.NoError(t, s.Schedule(t.Context()))
	h.recordCheck()
	h.r.Nebraska = changeDuringCheck{h.nebraska, func() { require.NoError(t, h.client.Delete(t.Context(), cm)) }}
	state := h.reconcile()
	require.Equal(t, PhaseIdle, state.Phase)
	require.NotNil(t, state.EndGrant)
	assert.NotContains(t, h.node().Annotations, Keys.Request)
	h.restart()
	assert.Nil(t, h.reconcile().EndGrant)
	assert.Len(t, h.nebraska.failures, 1)
	assert.NotContains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
}

func TestPolicyRemovalDoesNotStrandStagedWork(t *testing.T) {
	t.Parallel()
	h, cm, s := newPolicyHarness(t)
	require.NoError(t, s.Schedule(t.Context()))
	h.runTo(PhaseStaging)

	cm.Data[rollout.PolicyKey] = "policies: []"
	require.NoError(t, h.client.Update(t.Context(), cm))
	h.restart()
	require.NoError(t, s.Schedule(t.Context()))
	h.runTo(PhaseRecovering)
	h.drainer.recovered = true
	h.reconcile()
	h.wait(DefaultSettleTime)
	assert.Equal(t, PhaseIdle, h.reconcile().Phase)
	assert.Empty(t, h.nebraska.failures)
	assert.Equal(t, "com.example.os", h.nebraska.checks[1].AppID)
}

func TestIsolateUnreadablePolicyState(t *testing.T) {
	// Reads process-wide gauges.
	h, cm, s := newPolicyHarness(t)
	cm.Data[rollout.PolicyKey] += strings.ReplaceAll(strings.TrimPrefix(policyYAML, "policies:\n"), "workers", "another")
	require.NoError(t, h.client.Update(t.Context(), cm))
	bad := testMachine(t, "bad", nil)
	bad.Labels[names.PolicyLabel] = "workers"
	bad.Annotations = map[string]string{names.StateAnnotation: "{"}
	peer := testMachine(t, "peer", nil)

	peer.Labels[names.PolicyLabel] = "another"
	for _, m := range []client.Object{bad, peer, testNode(t, "bad", "edge", running), testNode(t, "peer", "edge", running)} {
		require.NoError(t, h.client.Create(t.Context(), m))
	}

	require.NoError(t, s.Schedule(t.Context()))
	assert.Equal(t, []string{"peer"}, checking(t, h.client, "acl-1", "bad", "peer"))
	assert.Equal(t, 1.0, testutil.ToFloat64(blockedGauge.WithLabelValues("workers", "invalid_state")))
}

func TestPolicyIncludesAbsentHostAfterRestart(t *testing.T) {
	// Reads process-wide gauges, apart from parallel passes.
	h, _, s := newPolicyHarness(t)
	peer := testMachine(t, "peer", nil)
	peer.Labels[names.PolicyLabel] = "workers"
	peer.Spec.Kubernetes = nil
	require.NoError(t, h.client.Create(t.Context(), peer))
	require.NoError(t, s.Schedule(t.Context()))
	assert.Empty(t, checking(t, h.client, "acl-1"))
	n := testNode(t, "peer", "different", running)
	delete(n.Annotations, names.AgentInfoAnnotation)
	require.NoError(t, h.client.Create(t.Context(), n))
	require.NoError(t, s.Schedule(t.Context()))
	assert.Equal(t, 1.0, testutil.ToFloat64(blockedGauge.WithLabelValues("workers", "missing_identity")))
	assert.Empty(t, checking(t, h.client, "acl-1"))
	n.Annotations = testNode(t, "peer", "different", running).Annotations
	require.NoError(t, h.client.Update(t.Context(), n))
	require.NoError(t, s.Schedule(t.Context()))
	h.runTo(PhaseFinalizing)
	h.deleteNode()
	h.restart()
	h.reconcile()
	require.NoError(t, s.Schedule(t.Context()))
	assert.Empty(t, checking(t, h.client, "peer"))
	h.rebuildNode()
	require.Equal(t, PhaseFinalizing, h.reconcile().Phase)
	assert.NotContains(t, h.node().Annotations, Keys.Request)
}

func TestPolicyReassignmentCountsBothBudgets(t *testing.T) {
	t.Parallel()
	h, cm, s := newPolicyHarness(t)
	require.NoError(t, s.Schedule(t.Context()))
	h.runTo(PhaseFinalizing)

	cm.Data[rollout.PolicyKey] += strings.ReplaceAll(strings.TrimPrefix(policyYAML, "policies:\n"), "workers", "another")
	require.NoError(t, h.client.Update(t.Context(), cm))
	m := machineOf(t, h.client, "acl-1")
	m.Labels[names.PolicyLabel] = "another"
	require.NoError(t, h.client.Update(t.Context(), m))

	for _, name := range []string{"workers", "another"} {
		peer := testMachine(t, name, nil)
		peer.Labels[names.PolicyLabel] = name
		require.NoError(t, h.client.Create(t.Context(), peer))
		require.NoError(t, h.client.Create(t.Context(), testNode(t, name, "edge", running)))
	}

	h.restart()
	require.NoError(t, s.Schedule(t.Context()))
	assert.Empty(t, checking(t, h.client, "workers", "another"))
	h.runTo(PhaseRecovering)
	h.drainer.recovered = true
	h.reconcile()
	h.wait(DefaultSettleTime)
	require.Equal(t, PhaseIdle, h.reconcile().Phase)
	require.NoError(t, s.Schedule(t.Context()))
	assert.ElementsMatch(t, []string{"workers", "another"}, checking(t, h.client, "workers", "another"))
}

func TestShorterPolicyAuthorizationSurvivesRemoval(t *testing.T) {
	t.Parallel()
	h, cm, s := newPolicyHarness(t)
	require.NoError(t, s.Schedule(t.Context()))
	h.runTo(PhaseStaging)

	cm.Data[rollout.PolicyKey] += "  updateTimeout: 110m\n"
	require.NoError(t, h.client.Update(t.Context(), cm))
	staged := h.reconcile()
	require.Equal(t, 110*time.Minute, staged.Timing.Authorization)
	assert.Equal(t, DefaultUpdateTimeout, staged.Timing.Update, "grant cleanup still has the full budget")

	cm.Data[rollout.PolicyKey] = "policies: []"
	require.NoError(t, h.client.Update(t.Context(), cm))
	h.restart()
	assert.Equal(t, staged.Timing, h.reconcile().Timing)
}

func TestPolicyReservationPinsTiming(t *testing.T) {
	t.Parallel()
	c := schedule(t, policyConfig(t, testPolicy("edge", nil)), testMachine(t, "worker", nil), testNode(t, "worker", "edge", running))
	state := stateOf(t, c, "worker")
	require.Equal(t, PhaseChecking, state.Phase)
	require.NotNil(t, state.Timing)
	assert.Equal(t, DefaultCheckInterval, state.Timing.CheckInterval)
	assert.NotNil(t, state.Admission)
}
