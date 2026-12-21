// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"errors"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	apierrors "k8s.io/apimachinery/pkg/api/errors"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

func TestARecoveryReadErrorDoesntRepeatAConfirmation(t *testing.T) {
	t.Parallel()

	for name, result := range map[string]omaha.Result{
		"no update":                    {Kind: omaha.NoUpdate},
		"rollout policy refused":       {Kind: omaha.Refused, Status: "error-maxConcurrentUpdatesLimitReached"},
		"reported the update finished": {Kind: omaha.InProgress},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			want := h.runTo(PhaseRecovering)
			h.nebraska.result = result
			h.drainer.recoveredErr = assert.AnError
			require.ErrorIs(t, h.tryReconcile(), assert.AnError)

			machine := machineOf(t, h.client, "acl-1")
			want.Grant, want.Confirm = nil, nil
			assert.Equal(t, want, StateOf(machine))
			assert.NotContains(t, machine.Finalizers, names.GrantFinalizer)
			assert.Empty(t, h.r.Wake)

			// The next check could take a fresh grant. A new leader only needs
			// to retry the workload read.
			h.restart()
			h.nebraska.result = omaha.Result{Kind: omaha.Granted, Version: "202607.13.0"}
			h.wait(time.Minute)
			h.drainer.recoveredErr = nil
			h.drainer.recovered = true
			assert.Equal(t, h.clock.Now(), h.reconcile().RecoveredAt)
			h.wait(DefaultSettleTime)
			assert.Equal(t, PhaseIdle, h.reconcile().Phase)
			assert.Len(t, h.nebraska.checks, 2, "the original check and one confirmation")
			assert.Empty(t, h.nebraska.failures)
		})
	}
}

func TestAConfirmationWriteConflictCanLeaveANextGrantToEnd(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	before := h.runTo(PhaseRecovering)
	require.NotNil(t, before.Confirm)

	h.nebraska.result = omaha.Result{Kind: omaha.NoUpdate}
	h.drainer.recoveredErr = assert.AnError
	h.patchErr = machineConflict
	require.True(t, apierrors.IsConflict(h.tryReconcile()))
	machine := machineOf(t, h.client, "acl-1")
	require.Equal(t, before, StateOf(machine))
	assert.Contains(t, machine.Finalizers, names.GrantFinalizer)

	// The new leader sees the unsaved confirmation. This time there's an update.
	h.restart()
	h.patchErr = nil
	h.nebraska.result = omaha.Result{Kind: omaha.Granted, Version: "202607.13.0"}
	require.ErrorIs(t, h.tryReconcile(), assert.AnError)
	machine = machineOf(t, h.client, "acl-1")
	assert.Equal(t, before.Confirm, StateOf(machine).EndGrant)
	assert.Nil(t, StateOf(machine).Confirm)
	assert.Contains(t, machine.Finalizers, names.GrantFinalizer)

	require.ErrorIs(t, h.tryReconcile(), assert.AnError)
	machine = machineOf(t, h.client, "acl-1")
	assert.Nil(t, StateOf(machine).EndGrant)
	assert.NotContains(t, machine.Finalizers, names.GrantFinalizer)

	check := before.Confirm.check()
	assert.Equal(t, []omaha.Check{before.Grant.check(), check, check}, h.nebraska.checks)
	assert.Equal(t, []omaha.Check{check}, h.nebraska.failures)
}

func TestNextGrantSurvivesRecoveryReadErrorsAndAWriteConflict(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	before := h.runTo(PhaseRecovering)
	require.NotNil(t, before.Confirm)

	h.nebraska.result = omaha.Result{Kind: omaha.Granted, Version: "202607.13.0"}
	h.drainer.recoveredErr = assert.AnError
	h.wait(time.Minute)
	require.ErrorIs(t, h.tryReconcile(), assert.AnError)

	machine := machineOf(t, h.client, "acl-1")
	pending := StateOf(machine)
	require.Equal(t, before.Confirm, pending.EndGrant)
	assert.Equal(t, h.clock.Now(), pending.EndingSince)
	assert.Nil(t, pending.Grant)
	assert.Nil(t, pending.Confirm)
	assert.Contains(t, machine.Finalizers, names.GrantFinalizer)

	// Another writer changes the Machine before the grant's end is saved.
	h.cached = machine.DeepCopy()
	machine.Annotations["other"] = "keep"
	require.NoError(t, h.client.Update(t.Context(), machine))
	require.True(t, apierrors.IsConflict(h.tryReconcile()))
	assert.Equal(t, pending, stateOf(t, h.client, "acl-1"))

	h.cached = nil
	h.restart()
	require.ErrorIs(t, h.tryReconcile(), assert.AnError)
	machine = machineOf(t, h.client, "acl-1")
	assert.Equal(t, "keep", machine.Annotations["other"])
	assert.NotContains(t, machine.Finalizers, names.GrantFinalizer)

	before.Grant, before.Confirm = nil, nil
	assert.Equal(t, before, StateOf(machine))

	require.ErrorIs(t, h.tryReconcile(), assert.AnError)
	assert.Len(t, h.nebraska.checks, 2)

	check := pending.EndGrant.check()
	assert.Equal(t, []omaha.Check{check, check}, h.nebraska.failures, "only the conflict repeats the report")
}

func TestARecoveryReadErrorDoesntLoseAnUnacknowledgedGrant(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.runTo(PhaseFinalizing)
	h.agentAnswers(Keys.Status, contract.CodeOperationFailed)
	pending := h.reconcile()
	require.NotNil(t, pending.EndGrant)

	h.nebraska.reportErr = errors.New("report failed")
	h.drainer.recoveredErr = errors.New("workload read failed")
	err := h.tryReconcile()
	require.ErrorIs(t, err, h.nebraska.reportErr)
	require.ErrorIs(t, err, h.drainer.recoveredErr)
	assert.Equal(t, pending, stateOf(t, h.client, "acl-1"))

	h.wait(DefaultRecoveryDeadline + time.Second)
	require.ErrorIs(t, h.tryReconcile(), h.nebraska.reportErr)
	machine := machineOf(t, h.client, "acl-1")
	pending.Workloads = nil
	assert.Equal(t, pending, StateOf(machine))
	assert.Contains(t, machine.Finalizers, names.GrantFinalizer)
	assert.Len(t, h.r.Wake, 1)
}

func TestRecoveryReadErrorsDontExtendTheDeadline(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		code     contract.Code
		phase    Phase
		tainted  bool
		expired  bool
		readable bool
	}{
		"recovering":                     {code: contract.CodeAlreadyAtTarget, phase: PhaseRecovering},
		"idle":                           {code: contract.CodeOperationFailed, phase: PhaseIdle},
		"held with an expired grant":     {code: contract.CodeAgentInternalError, phase: PhaseHeld, tainted: true, expired: true},
		"recovering, last read succeeds": {code: contract.CodeAlreadyAtTarget, phase: PhaseRecovering, readable: true},
		"idle, last read succeeds":       {code: contract.CodeOperationFailed, phase: PhaseIdle, readable: true},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			h := newHarness(t)
			h.runTo(PhaseFinalizing)

			if tt.expired {
				h.wait(DefaultUpdateTimeout + time.Second)
				h.nebraska.reportErr = assert.AnError
			}

			if tt.code == contract.CodeAlreadyAtTarget {
				h.setVersion(newer)
			}

			h.agentAnswers(Keys.Status, tt.code)
			want := h.reconcile()
			require.Equal(t, tt.phase, want.Phase)
			require.NotNil(t, want.EndGrant)

			readErr := errors.New("private workload read details")
			h.drainer.recoveredErr = readErr
			h.wait(DefaultRecoveryDeadline - time.Second)
			require.ErrorIs(t, h.tryReconcile(), readErr)
			machine := machineOf(t, h.client, "acl-1")
			want.EndGrant, want.EndingSince = nil, time.Time{}
			assert.Equal(t, want, StateOf(machine))
			assert.NotContains(t, machine.Finalizers, names.GrantFinalizer)
			assert.Empty(t, h.r.Wake)

			reason := "couldn't verify workload recovery by the deadline"

			if tt.readable {
				h.drainer.recoveredErr = nil
				reason = "the workloads moved off the node didn't recover in time"
			}

			h.wait(time.Second)
			state := h.reconcile()
			assert.Empty(t, state.Workloads)
			assert.Zero(t, state.RecoveredAt)
			assert.Equal(t, tt.tainted, state.UsesSlot())
			assert.Equal(t, tt.tainted, h.tainted())
			assert.Len(t, h.nebraska.failures, 1)

			if tt.tainted {
				assert.Empty(t, h.r.Wake)
			} else {
				assert.Len(t, h.r.Wake, 1)
			}

			events := h.events()
			assert.NotContains(t, events, readErr.Error())

			if tt.phase == PhaseRecovering {
				assert.Equal(t, PhaseHeld, state.Phase)
				assert.Equal(t, aclApp, state.HeldApp)
				assert.Nil(t, state.LateReport)
				assert.Equal(t, reason, state.Reason)
			} else {
				assert.Equal(t, tt.phase, state.Phase)
				assert.Equal(t, want.Reason, state.Reason)
				assert.Empty(t, state.HeldApp)
				assert.Contains(t, events, "WorkloadsNotRecovered "+reason+"; ")
			}
		})
	}
}
