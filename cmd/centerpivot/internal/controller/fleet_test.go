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
	clocktesting "k8s.io/utils/clock/testing"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

type holdDuringEviction struct {
	*fakeDrainer
	hold func()
}

func (d holdDuringEviction) Evict(ctx context.Context, pods *drain.Pods) (int, error) {
	d.hold()
	return d.fakeDrainer.Evict(ctx, pods)
}

func TestHoldClosesDisruptionWindow(t *testing.T) {
	t.Parallel()

	for _, when := range []string{"stage success", "before eviction", "before finalize", "after finalize", "different app"} {
		t.Run(when, func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)

			app := strings.ToUpper(aclApp)
			if when == "different app" {
				app = nvidiaApp
			}

			hold := func() {
				require.NoError(t, h.client.Create(t.Context(), testMachine(t, "held", &State{Phase: PhaseHeld, Policy: "removed", HeldApp: app})))
			}

			switch when {
			case "after finalize":
				h.runTo(PhaseFinalizing)
				request := h.request()

				hold()
				h.restart()
				assert.Equal(t, PhaseFinalizing, h.reconcile().Phase)
				assert.Equal(t, request, h.request())
				h.runTo(PhaseRecovering)

				return
			case "stage success", "different app":
				h.runTo(PhaseStaging)
				h.agentAnswers(Keys.Status, contract.CodeSuccess)
				hold()

				if when == "different app" {
					h.runTo(PhaseFinalizing)
					return
				}
			case "before eviction":
				h.runTo(PhaseDraining)
				hold()
			case "before finalize":
				h.runTo(PhaseDraining)
				h.r.Drainer = holdDuringEviction{h.drainer, hold}
			}

			stopped := h.reconcile()
			require.Equal(t, PhaseIdle, stopped.Phase)
			assert.Zero(t, stopped.Attempts)
			assert.NotNil(t, stopped.EndGrant)
			assert.NotContains(t, h.node().Annotations, Keys.Request)
			assert.False(t, h.tainted())

			if when != "before finalize" {
				assert.Zero(t, h.drainer.evictions)
			} else {
				assert.True(t, stopped.UsesSlot())
			}

			h.restart()
			assert.Nil(t, h.reconcile().EndGrant)
			assert.Len(t, h.nebraska.failures, 1)
		})
	}
}

func TestProbeEvidence(t *testing.T) {
	t.Parallel()

	for _, scenario := range []string{"silent", "incompatible", "success", "in progress"} {
		t.Run(scenario, func(t *testing.T) {
			t.Parallel()
			h := newHarness(t)
			h.runTo(PhaseStaging)

			switch scenario {
			case "incompatible":
				h.publish(Keys.Status, contract.OperationStage, "PendingDownload", "1.1")
			case "in progress":
				h.agentAnswers(Keys.Status, contract.CodeInProgress)
			case "success":
				h.agentAnswers(Keys.Status, contract.CodeSuccess)
			}

			h.wait(DefaultStatusDeadline)
			state := h.reconcile()
			assert.Equal(t, scenario == "silent" || scenario == "incompatible", !state.ProbeFailedAt.IsZero())
			assert.Equal(t, scenario == "success", !state.ProbeSucceededAt.IsZero())
		})
	}
}

// Use the same small typed inventory as the scheduler benchmarks, but return
// each real patch to the next leader, including a completed no-update check.
type fleetCache struct{ *scheduleCache }

func (c *fleetCache) Patch(_ context.Context, obj client.Object, _ client.Patch, _ ...client.PatchOption) error {
	i := c.index[obj.GetName()]
	c.machines.Items[i].Annotations[names.StateAnnotation] = obj.GetAnnotations()[names.StateAnnotation]

	return nil
}

func TestFleetAdmissionAcrossLeaders(t *testing.T) {
	t.Parallel()

	for _, size := range []int{5000, 10000} {
		t.Run(fmt.Sprint(size), func(t *testing.T) {
			t.Parallel()
			h, cm, s := newPolicyHarness(t)
			policy := strings.ReplaceAll(policyYAML, "maxUnavailable: 1", "maxUnavailable: 10%\n  maxStartsPerMinute: 7")
			cm.Data[rollout.PolicyKey] = policy + strings.ReplaceAll(strings.TrimPrefix(policy, "policies:\n"), "workers", "healthy")
			require.NoError(t, h.client.Update(t.Context(), cm))
			c := &fleetCache{newScheduleCache(t, size, 2, nil, nil, 0)}
			clock := clocktesting.NewFakePassiveClock(start)

			for i := range c.machines.Items {
				group := "workers"
				if i%2 == 1 {
					group = "healthy"
					c.nodes.Items[i].Labels[corev1.LabelArchStable] = "arm64"
				}

				c.machines.Items[i].Labels[names.PolicyLabel] = group
				if i%2 == 0 && i < 6 {
					state := State{Policy: group, ReservedApp: "com.example.os", Phase: PhaseIdle, ProbeFailedAt: start.Add(-time.Minute), RetryAt: start.Add(time.Hour)}
					value, err := state.Marshal()
					require.NoError(t, err)

					c.machines.Items[i].Annotations[names.StateAnnotation] = value
				}
			}

			run := func(wantProbes, wantHealthy int, complete bool) {
				t.Helper()

				leader := Scheduler{Client: c, Clock: clock, Policies: s.Policies, Writes: &Writes{}}
				require.NoError(t, leader.Schedule(t.Context()))

				counts := map[string]int{}

				for i := range c.machines.Items {
					m := &c.machines.Items[i]

					state := StateOf(m)
					if state.Phase != PhaseChecking {
						continue
					}

					counts[state.Policy]++
					if complete {
						state.LastCheck = clock.Now()
						if state.Policy == "workers" {
							state.ProbeSucceededAt = clock.Now()
						}

						value, err := state.idle(clock.Now(), "").Marshal()
						require.NoError(t, err)

						m.Annotations[names.StateAnnotation] = value
					}
				}

				assert.Equal(t, wantProbes, counts["workers"])
				assert.Equal(t, wantHealthy, counts["healthy"])
			}
			run(1, 7, false)
			run(1, 7, true)
			run(1, 0, true)
			clock.SetTime(start.Add(time.Minute))
			run(3, 7, true)
			clock.SetTime(start.Add(2 * time.Minute))
			run(6, 7, true)
			clock.SetTime(start.Add(3 * time.Minute))
			run(7, 7, true)
		})
	}
}

func TestFleetProbeThreshold(t *testing.T) {
	t.Parallel()

	var f fleet

	const app = "os"
	for range 3 {
		f.observe(State{ReservedApp: app, ProbeFailedAt: start.Add(-time.Minute)}, false, start)
	}

	for range 12 {
		f.observe(State{ReservedApp: app, ProbeSucceededAt: start.Add(-2 * time.Minute)}, false, start)
	}

	assert.Equal(t, 1, f.probeLimits()[app], "exactly 20 percent")
	f.observe(State{ReservedApp: app, ProbeSucceededAt: start}, false, start)
	assert.NotContains(t, f.probeLimits(), app, "scattered failures")
	f.observe(State{ReservedApp: app, ProbeFailedAt: start}, false, start)
	assert.Equal(t, 1, f.probeLimits()[app], "a new failure resets recovery")

	var expired fleet
	for range 3 {
		expired.observe(State{ReservedApp: app, ProbeFailedAt: start.Add(-time.Hour)}, false, start)
	}

	assert.Empty(t, expired.probeLimits())
}

// Read process-wide gauges apart from parallel passes.
func TestFleetLimitsIsolateApps(t *testing.T) {
	h, cm, s := newPolicyHarness(t)
	cm.Data[rollout.PolicyKey] = strings.ReplaceAll(policyYAML, "  maxUnavailable: 1", "  - name: other\n    appID: com.example.other\n    defaultTrack: stable\n  maxUnavailable: 10\n  maxStartsPerMinute: 2")
	require.NoError(t, h.client.Update(t.Context(), cm))

	doc, err := h.r.Policies.document(t.Context())
	require.NoError(t, err)
	sources, err := doc.Sources()
	require.NoError(t, err)
	h.setControl(true, sources)

	h.updateNode(func(n *corev1.Node) { n.Labels[names.AppLabel] = "standard" })

	for i := range 6 {
		name := fmt.Sprintf("peer-%d", i)

		var state *State
		if i < 3 {
			state = &State{Policy: "workers", ReservedApp: "com.example.os", Phase: PhaseIdle, ProbeFailedAt: start, RetryAt: start.Add(time.Hour)}
		}

		m := testMachine(t, name, state)
		m.Labels[names.PolicyLabel] = "workers"
		n := testNode(t, name, "edge", running)

		n.Labels[names.AppLabel] = "standard"
		if i >= 4 {
			n.Labels[names.AppLabel] = "other"
		}

		require.NoError(t, h.client.Create(t.Context(), m))
		require.NoError(t, h.client.Create(t.Context(), n))
	}

	require.NoError(t, s.Schedule(t.Context()))
	assert.Equal(t, []string{"acl-1", "peer-4"}, checking(t, h.client, "acl-1", "peer-3", "peer-4", "peer-5"))
	assert.Equal(t, 1.0, testutil.ToFloat64(blockedGauge.WithLabelValues("workers", "probing")))
	assert.Equal(t, 1.0, testutil.ToFloat64(blockedGauge.WithLabelValues("workers", "rate_limit")))
	h.wait(time.Second)
	state := h.runTo(PhaseDraining)
	assert.Equal(t, h.clock.Now(), state.ProbeSucceededAt)
	require.NoError(t, s.Schedule(t.Context()))
	assert.Equal(t, 1.0, testutil.ToFloat64(blockedGauge.WithLabelValues("workers", "rate_limit")))
}

func TestChangedAppNeedsNewReservation(t *testing.T) {
	t.Parallel()
	h, cm, s := newPolicyHarness(t)
	cm.Data[rollout.PolicyKey] = strings.ReplaceAll(policyYAML, "  maxUnavailable: 1", "  - name: other\n    appID: com.example.other\n    defaultTrack: stable\n  maxUnavailable: 1")
	require.NoError(t, h.client.Update(t.Context(), cm))

	doc, err := h.r.Policies.document(t.Context())
	require.NoError(t, err)
	sources, err := doc.Sources()
	require.NoError(t, err)
	h.setControl(true, sources)

	h.updateNode(func(n *corev1.Node) { n.Labels[names.AppLabel] = "standard" })
	require.NoError(t, s.Schedule(t.Context()))
	h.updateNode(func(n *corev1.Node) { n.Labels[names.AppLabel] = "other" })
	assert.Equal(t, PhaseIdle, h.reconcile().Phase)
	require.NoError(t, s.Schedule(t.Context()))
	assert.Empty(t, checking(t, h.client, "acl-1"))
	h.wait(time.Minute)
	require.NoError(t, s.Schedule(t.Context()))
	assert.Equal(t, "com.example.other", h.recordCheck().Grant.AppID)
}

func TestRateOnlyEditsKeepChecks(t *testing.T) {
	t.Parallel()
	h, cm, s := newPolicyHarness(t)

	for _, bad := range []string{"0", "-1"} {
		doc, err := rollout.Decode([]byte(policyYAML + "  maxStartsPerMinute: " + bad + "\n"))
		require.NoError(t, err)
		_, err = doc.Sources()
		require.ErrorContains(t, err, "maxStartsPerMinute")
	}

	require.NoError(t, s.Schedule(t.Context()))

	state := h.recordCheck()
	cm.Data[rollout.PolicyKey] += "  maxStartsPerMinute: 1\n"
	require.NoError(t, h.client.Update(t.Context(), cm))
	assert.Equal(t, PhaseStaging, h.reconcile().Phase)
	assert.False(t, due(h.node(), state, Settings{}, state.ReservedAt.Add(time.Minute-time.Second)))
	assert.True(t, due(h.node(), state, Settings{}, state.ReservedAt.Add(time.Minute)))
}

func TestHoldWhileIndexCatchesUp(t *testing.T) {
	t.Parallel()
	h := newHarness(t)
	state := h.runTo(PhaseDraining)
	app := strings.ToLower(state.Request.AppID)
	h.r.Writes.held(app, "late")
	h.r.Writes.held(app, "cleared")
	h.r.Reader = testClient(t, testMachine(t, "late", &State{Phase: PhaseHeld, HeldApp: app}))
	stopped, ok, err := h.r.allowDisruption(t.Context(), state)
	require.NoError(t, err)
	assert.False(t, ok)
	assert.Equal(t, PhaseIdle, stopped.Phase)
	h.r.Reader = testClient(t, testMachine(t, "late", nil))
	_, ok, err = h.r.allowDisruption(t.Context(), state)
	require.NoError(t, err)
	assert.True(t, ok)
}
