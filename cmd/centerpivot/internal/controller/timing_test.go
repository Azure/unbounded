// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"fmt"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
)

func TestAcknowledgementSurvivesCorruptionAndFailover(t *testing.T) {
	t.Parallel()

	for _, phase := range []Phase{PhaseStaging, PhaseFinalizing} {
		t.Run(string(phase), func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)
			before := h.runTo(phase)
			h.agentAnswers(Keys.Status, contract.CodeInProgress)
			require.True(t, h.reconcile().Acknowledged)
			h.wait(DefaultStatusDeadline + time.Minute)
			h.restart()
			h.updateNode(func(n *corev1.Node) { n.Annotations[Keys.Status] = "{" })
			waiting := h.reconcile()
			require.Equal(t, phase, waiting.Phase)
			assert.Contains(t, waiting.Reason, "unreadable")
			assert.Equal(t, before.Request, waiting.Request)
			assert.Equal(t, before.RequestedAt, waiting.RequestedAt)
			h.agentAnswers(Keys.Status, contract.CodeSuccess)

			after := h.reconcile()
			if phase == PhaseStaging {
				assert.Equal(t, PhaseDraining, after.Phase)
				assert.False(t, h.runTo(PhaseFinalizing).Acknowledged)
			} else {
				assert.Equal(t, PhaseRestarting, after.Phase)
			}

			assert.Empty(t, after.Reason)
		})
	}
}

func TestLateStageCannotAuthorizeDrain(t *testing.T) {
	t.Parallel()

	for _, delta := range []time.Duration{-time.Second, 0, time.Second} {
		t.Run(delta.String(), func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)
			h.runTo(PhaseStaging)
			h.agentAnswers(Keys.Status, contract.CodeInProgress)
			require.True(t, h.reconcile().Acknowledged)
			limit := h.settings().StageDeadline()

			var site unboundedv1alpha3.Site
			require.NoError(t, h.client.Get(t.Context(), client.ObjectKey{Name: "edge"}, &site))
			site.Spec.Components.CenterPivot.StatusDeadline = &metav1.Duration{Duration: 8 * time.Minute}
			require.NoError(t, h.client.Update(t.Context(), &site))
			h.restart()
			h.wait(limit + delta)
			h.agentAnswers(Keys.Status, contract.CodeSuccess)

			s := h.reconcile()
			if delta < 0 {
				require.Equal(t, PhaseDraining, s.Phase)
				return
			}

			require.Equal(t, PhaseIdle, s.Phase)
			assert.Zero(t, s.Attempts)
			assert.False(t, h.tainted())
			assert.NotNil(t, s.EndGrant)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
		})
	}
}

func TestCompatibilityRetry(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		version string
		code    contract.Code
	}{{"1.1", "PendingDownload"}, {"2.0", contract.CodeSuccess}} {
		t.Run(tc.version, func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)
			h.runTo(PhaseStaging)
			h.publish(Keys.Status, contract.OperationStage, tc.code, tc.version)
			require.Equal(t, PhaseStaging, h.reconcile().Phase)
			h.wait(DefaultStatusDeadline)
			s := h.reconcile()
			require.Equal(t, PhaseIdle, s.Phase)
			assert.Equal(t, 1, s.CompatibilityRetries)
			assert.Zero(t, s.Attempts)
			require.NotNil(t, s.EndGrant)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
			h.restart()
			require.Nil(t, h.reconcile().EndGrant)
			assert.False(t, due(h.node(), s, h.settings(), s.RetryAt.Add(-time.Second)))
			assert.True(t, due(h.node(), s, h.settings(), s.RetryAt))
			assert.Equal(t, s.RetryAt, stateOf(t, h.client, "acl-1").RetryAt)
		})
	}
}

func TestCompatibilityJitterIsStableAndSpread(t *testing.T) {
	t.Parallel()

	p := pass{machine: &unboundedv1alpha3.Machine{}, now: start, settings: Settings{CheckInterval: time.Minute}}
	seen := map[time.Time]bool{}

	for i := range 5000 {
		p.machine.Name = fmt.Sprintf("node-%d", i)
		retry := p.retryCompatibility()
		require.Equal(t, retry.RetryAt, p.retryCompatibility().RetryAt)
		seen[retry.RetryAt] = true
	}

	assert.Greater(t, len(seen), 150)

	first := p.retryCompatibility()
	p.state = first
	assert.True(t, p.retryCompatibility().RetryAt.After(first.RetryAt))
}

func TestUnfamiliarCommitRetainsCapacity(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name, version string
		change        func(*harness)
		serve         bool
	}{
		{"healthy host", "1.1", nil, true},
		{"new major schema", "2.0", nil, false},
		{"wrong version", "1.0", func(h *harness) { h.setVersion(newer + "+other") }, false},
		{"different host", "1.0", (*harness).replaceHost, false},
		{"not ready", "1.0", func(h *harness) {
			n := h.node()
			n.Status.Conditions[0].Status = corev1.ConditionFalse
			require.NoError(h.t, h.client.Status().Update(h.t.Context(), n))
		}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			h := startSingleSlotUpdate(t)
			h.runTo(PhaseRestarting)
			h.setVersion(newer)

			if tc.change != nil {
				tc.change(h)
			}

			h.publish(Keys.CommitStatus, contract.OperationCommit, "NewOutcome", tc.version)
			require.Equal(t, PhaseRestarting, h.reconcile().Phase)
			h.wait(DefaultRestartDeadline)

			held := h.reconcile()
			if tc.change != nil {
				require.Equal(t, PhaseRestarting, held.Phase)
				h.wait(held.VerificationUntil.Sub(h.clock.Now()))
				held = h.reconcile()
				assert.Equal(t, aclApp, held.HeldApp, "independent evidence of an unhealthy update still stops the app")
			} else {
				assert.Empty(t, held.HeldApp)
			}

			require.Equal(t, PhaseHeld, held.Phase)
			assert.Equal(t, !tc.serve, h.tainted())
			require.NotNil(t, held.LateReport)
			h.restart()
			h.drainer.recovered = true
			h.reconcile()
			h.wait(DefaultSettleTime)
			held = h.reconcile()
			require.Empty(t, held.Workloads)
			assert.True(t, held.UsesSlot())
			h.scheduleWithPeer(PhaseIdle)
		})
	}
}

func TestFirstObservationAfterFailover(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.runTo(PhaseStaging)
	h.wait(DefaultStatusDeadline + time.Minute)
	h.restart()
	h.agentAnswers(Keys.Status, contract.CodeInProgress)
	require.True(t, h.reconcile().Acknowledged)
	h.runTo(PhaseFinalizing)
	h.wait(12 * time.Minute)
	h.restart()
	h.agentAnswers(Keys.Status, contract.CodeSuccess)
	started := h.reconcile()
	require.Equal(t, PhaseRestarting, started.Phase)
	assert.Equal(t, h.clock.Now(), started.Since)
	h.wait(20 * time.Minute)
	require.Equal(t, PhaseRestarting, h.reconcile().Phase)
	h.agentRestartsInto(newer, contract.CodeSuccess)
	assert.Equal(t, PhaseRecovering, h.reconcile().Phase)
}

func TestBudgetAfterDelayedCheck(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.recordCheck()
	s := h.settings()
	h.wait(s.UpdateTimeout - s.updateBudget() + time.Second)
	h.restart()
	next := h.reconcile()
	assert.Empty(t, h.nebraska.checks)
	assert.Equal(t, PhaseIdle, next.Phase)
	assert.NotNil(t, next.EndGrant, "the previous leader may have sent the recorded check")
}

func TestNewMajorCommitBeforeFinalizeResult(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.runTo(PhaseFinalizing)
	h.publish(Keys.CommitStatus, contract.OperationCommit, contract.CodeSuccess, "2.0")
	h.setVersion(newer)
	h.wait(time.Hour)
	require.Equal(t, PhaseRestarting, h.reconcile().Phase)
	s := h.reconcile()
	require.Equal(t, PhaseHeld, s.Phase)
	assert.True(t, h.tainted())
	assert.Empty(t, s.HeldApp)
}

func TestIncompatibleFinalizeDoesNotExplainMissingCommit(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.runTo(PhaseRestarting)
	h.agentAnswers(Keys.Status, "OtherOutcome")
	h.wait(DefaultRestartDeadline)
	state := h.reconcile()
	require.Equal(t, PhaseHeld, state.Phase)
	assert.Equal(t, aclApp, state.HeldApp)
	assert.True(t, h.tainted())
}

func TestPostOutageVerification(t *testing.T) {
	t.Parallel()

	for _, tc := range []string{"complete", "converges", "still missing"} {
		t.Run(tc, func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)
			h.runTo(PhaseRestarting)
			h.agentAnswers(Keys.CommitStatus, contract.CodeSuccess)
			h.wait(DefaultRestartDeadline + time.Minute)
			h.restart()

			if tc != "complete" {
				first := h.reconcile()
				require.Equal(t, PhaseRestarting, first.Phase)
				require.True(t, first.VerificationUntil.After(h.clock.Now()))
				h.wait(time.Second)
				h.restart()
				assert.Equal(t, first.VerificationUntil, h.reconcile().VerificationUntil)

				if tc == "still missing" {
					h.wait(first.VerificationUntil.Sub(h.clock.Now()))
					assert.Equal(t, PhaseHeld, h.reconcile().Phase)

					return
				}
			}

			h.setVersion(newer)
			s := h.reconcile()
			require.Equal(t, PhaseRecovering, s.Phase)
			assert.Equal(t, h.clock.Now(), s.Since)
			assert.False(t, h.tainted())
			assert.NotNil(t, s.Confirm)
		})
	}
}
