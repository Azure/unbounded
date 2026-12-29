// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
)

func (h *harness) publish(key string, op contract.Operation, code contract.Code, version string) {
	h.t.Helper()
	req := h.request()
	data, err := json.Marshal(contract.Status{NodeUpdateID: req.NodeUpdateID, OperationID: req.OperationID, SchemaVersion: version, Operation: op, Code: code})
	require.NoError(h.t, err)
	h.updateNode(func(n *corev1.Node) { n.Annotations[key] = string(data) })
}

func TestRepairWrongOperation(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		phase       Phase
		key         string
		wrong, want contract.Operation
		next        Phase
	}{
		{PhaseStaging, Keys.Status, contract.OperationFinalize, contract.OperationStage, PhaseDraining},
		{PhaseFinalizing, Keys.Status, contract.OperationCommit, contract.OperationFinalize, PhaseRestarting},
		{PhaseRestarting, Keys.CommitStatus, contract.OperationFinalize, contract.OperationCommit, PhaseRecovering},
	} {
		t.Run(string(tc.phase), func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)

			s := h.runTo(tc.phase)
			if tc.phase == PhaseRestarting {
				h.setVersion(newer)
			}

			h.publish(tc.key, tc.wrong, contract.CodeSuccess, "1.0")
			bad := h.reconcile()
			require.Equal(t, tc.phase, bad.Phase)
			assert.Equal(t, s.UsesSlot(), bad.UsesSlot())
			assert.Equal(t, s.Tainted(), h.tainted())
			assert.Contains(t, bad.Reason, "expected "+string(tc.want))
			h.restart()
			assert.Equal(t, bad, h.reconcile())
			assert.Equal(t, 1, strings.Count(h.events(), "InvalidUpdateStatus"))
			h.publish(tc.key, tc.want, contract.CodeSuccess, "1.1")
			fixed := h.reconcile()
			assert.Equal(t, tc.next, fixed.Phase)
			assert.Empty(t, fixed.Reason)
			assert.Equal(t, s.Request, fixed.Request)
		})
	}
}

func TestBadStatusDiagnosticsPreferTheCurrentCommit(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.runTo(PhaseRestarting)
	h.updateNode(func(n *corev1.Node) {
		n.Annotations[Keys.CommitStatus] = `{"nodeUpdateId":"previous","operationId":"previous","code":7}`
	})
	assert.Empty(t, h.reconcile().Reason)
	h.publish(Keys.CommitStatus, contract.OperationFinalize, contract.CodeSuccess, "1.0")
	h.updateNode(func(n *corev1.Node) { n.Annotations[Keys.Status] = "{" })
	assert.Contains(t, h.reconcile().Reason, "expected commit")
}

func TestAlreadyAtTargetNeedsIndependentEvidence(t *testing.T) {
	t.Parallel()

	for _, phase := range []Phase{PhaseStaging, PhaseFinalizing} {
		t.Run(string(phase), func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)
			h.runTo(phase)
			h.agentAnswers(Keys.Status, contract.CodeAlreadyAtTarget)
			h.setVersion(newer + "+other")
			require.Equal(t, phase, h.reconcile().Phase)
			h.restart()
			h.setVersion(newer)

			if phase == PhaseStaging {
				assert.Equal(t, PhaseIdle, h.reconcile().Phase)
				return
			}

			n := h.node()
			n.Status.Conditions[0].Status = corev1.ConditionFalse
			require.NoError(t, h.client.Status().Update(t.Context(), n))
			require.Equal(t, phase, h.reconcile().Phase)
			assert.True(t, h.tainted())
			h.wait(h.settings().FinalizeDeadline())
			assert.Equal(t, PhaseHeld, h.reconcile().Phase)
			assert.True(t, h.tainted())
		})
	}
}
