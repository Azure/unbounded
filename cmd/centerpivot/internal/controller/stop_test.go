// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

func TestEmergencyStop(t *testing.T) {
	t.Parallel()

	for _, when := range []string{"idle", "checking", "staging", "drain", "after eviction", "finalized"} {
		t.Run(when, func(t *testing.T) {
			t.Parallel()
			h, cm, s := newPolicyHarness(t)

			stop := func() {
				cm.Data[rollout.PolicyKey] = "emergencyStop: true\npolicies: []"
				require.NoError(t, h.client.Update(t.Context(), cm))
			}
			if when == "idle" {
				stop()
				require.NoError(t, s.Schedule(t.Context()))
				assert.Empty(t, checking(t, h.client, "acl-1"))

				return
			}

			require.NoError(t, s.Schedule(t.Context()))

			switch when {
			case "checking":
				h.recordCheck()
			case "staging":
				h.runTo(PhaseStaging)
				h.agentAnswers(Keys.Status, contract.CodeSuccess)
			case "drain", "after eviction":
				h.runTo(PhaseDraining)
			case "finalized":
				h.runTo(PhaseFinalizing)
				request := h.request()

				stop()
				h.restart()
				assert.Equal(t, PhaseFinalizing, h.reconcile().Phase)
				assert.Equal(t, request, h.request())
				h.runTo(PhaseRecovering)

				return
			}

			if when == "after eviction" {
				h.r.Drainer = holdDuringEviction{h.drainer, stop}
			} else {
				stop()
				h.restart()
			}

			stopped := h.reconcile()
			require.Equal(t, PhaseIdle, stopped.Phase)
			assert.Zero(t, stopped.Attempts)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
			assert.False(t, h.tainted())

			if when == "after eviction" {
				assert.True(t, stopped.UsesSlot())
			} else {
				assert.Zero(t, h.drainer.evictions)
			}

			h.restart()
			assert.Nil(t, h.reconcile().EndGrant)
			assert.Len(t, h.nebraska.failures, 1)
		})
	}
}

func TestShutdownReleasesOnlySettledLocalHolds(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	h.runTo(PhaseStaging)
	h.wait(DefaultStatusDeadline)
	require.Equal(t, PhaseHeld, h.reconcile().Phase)
	h.setControl(false, nil)
	h.restart()
	require.Nil(t, h.reconcile().EndGrant)
	state := h.reconcile()
	assert.Equal(t, PhaseHeld, state.Phase)
	assert.True(t, state.diagnostic())
	assert.Contains(t, h.node().Annotations, names.DoNotDisruptAnnotation, "shutdown may still be blocked by another Machine")
	control := testControl(t, false, nil)
	require.NoError(t, h.client.Get(t.Context(), client.ObjectKeyFromObject(control), control))
	control.Data[rollout.ControlKey] = `{"enabled":false,"releaseDiagnostics":true}`
	require.NoError(t, h.client.Update(t.Context(), control))
	scheduler := Scheduler{Client: h.client, Policies: h.r.Policies, Clock: h.clock}
	require.NoError(t, scheduler.Schedule(t.Context()))
	h.reconcile()
	assert.NotContains(t, h.node().Annotations, names.DoNotDisruptAnnotation)
	assert.NotContains(t, h.node().Annotations, names.ScaleDownDisabledAnnotation)
	h.setControl(true, nil)
	require.NoError(t, scheduler.Schedule(t.Context()))
	h.restart()
	require.Equal(t, PhaseHeld, h.reconcile().Phase)
	assert.Contains(t, h.node().Annotations, names.DoNotDisruptAnnotation)

	state.HeldApp = "os"
	require.NoError(t, writeState(t.Context(), h.client, nil, machineOf(t, h.client, "acl-1"), state))
	h.setControl(false, nil)
	h.reconcile()
	assert.Contains(t, h.node().Annotations, names.DoNotDisruptAnnotation)
}

func TestGracefulStopAcrossRestart(t *testing.T) {
	t.Parallel()

	for _, when := range []string{"recorded check", "staged", "channel moved"} {
		t.Run(when, func(t *testing.T) {
			t.Parallel()
			h, _, s := newPolicyHarness(t)
			require.NoError(t, s.Schedule(t.Context()))

			if when == "recorded check" {
				h.recordCheck()
			} else {
				h.runTo(PhaseStaging)
			}

			ctl, err := s.Policies.control(t.Context())
			require.NoError(t, err)
			h.setControl(false, ctl.Allowed)
			h.restart()

			switch when {
			case "recorded check":
				require.Equal(t, PhaseIdle, h.reconcile().Phase)
				assert.Empty(t, h.nebraska.checks)
			case "channel moved":
				h.agentAnswers(Keys.Status, contract.CodeInvalidRequest)
				require.Equal(t, PhaseIdle, h.reconcile().Phase)
				assert.Len(t, h.nebraska.checks, 1)
			case "staged":
				h.runTo(PhaseRecovering)
				h.drainer.recovered = true
				h.reconcile()
				h.wait(DefaultSettleTime)
				require.Equal(t, PhaseIdle, h.reconcile().Phase)
			}

			h.reconcile()
			h.wait(time.Hour)
			require.NoError(t, s.Schedule(t.Context()))
			assert.Empty(t, checking(t, h.client, "acl-1"))
		})
	}
}

func TestUnreadablePolicyBoundsDisruption(t *testing.T) {
	t.Parallel()

	for _, repair := range []bool{true, false} {
		t.Run(fmt.Sprint(repair), func(t *testing.T) {
			t.Parallel()
			h, cm, s := newPolicyHarness(t)
			require.NoError(t, s.Schedule(t.Context()))
			h.runTo(PhaseDraining)

			cm.Data[rollout.PolicyKey] = "policies: ["
			require.NoError(t, h.client.Update(t.Context(), cm))
			h.restart()
			require.Error(t, h.tryReconcile())
			assert.Zero(t, h.drainer.evictions)

			if repair {
				cm.Data[rollout.PolicyKey] = policyYAML
				require.NoError(t, h.client.Update(t.Context(), cm))
				h.runTo(PhaseFinalizing)

				return
			}

			h.wait(DefaultDrainDeadline)
			assert.Equal(t, PhaseIdle, h.reconcile().Phase)
			assert.Zero(t, h.drainer.evictions)
			assert.Nil(t, h.reconcile().EndGrant)
		})
	}
}

type shutdownCache struct {
	*fleetCache
	count int
	stop  func()
}

func (c *shutdownCache) Patch(ctx context.Context, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
	c.count++
	if c.count == 1 {
		c.stop()
	}

	return c.fleetCache.Patch(ctx, obj, patch, opts...)
}

func TestShutdownDuringFleetSweep(t *testing.T) {
	t.Parallel()

	for _, size := range []int{5000, 10000} {
		t.Run(fmt.Sprint(size), func(t *testing.T) {
			t.Parallel()
			h, cm, s := newPolicyHarness(t)
			cm.Data[rollout.PolicyKey] = strings.ReplaceAll(policyYAML, "maxUnavailable: 1", "maxUnavailable: 100%\n  maxStartsPerMinute: 10000")
			require.NoError(t, h.client.Update(t.Context(), cm))

			c := &shutdownCache{fleetCache: &fleetCache{newScheduleCache(t, size, 1, nil, nil, 0)}, stop: func() { h.setControl(false, nil) }}
			for i := range c.machines.Items {
				c.machines.Items[i].Labels[names.PolicyLabel] = "workers"
			}

			s.Client = c
			require.NoError(t, s.Schedule(t.Context()))
			require.LessOrEqual(t, c.count, 16)
			require.Positive(t, c.count)
			leader := Scheduler{Client: c, Policies: s.Policies, Clock: h.clock}
			count := c.count

			require.NoError(t, leader.Schedule(t.Context()))
			assert.Equal(t, count, c.count)

			for i := range c.machines.Items {
				m := &c.machines.Items[i]

				state := StateOf(m)
				if state.Phase == PhaseChecking {
					_, err := s.Policies.current(t.Context(), m, state)
					assert.Error(t, err)
					assert.Nil(t, state.Grant)
				}
			}
		})
	}
}
