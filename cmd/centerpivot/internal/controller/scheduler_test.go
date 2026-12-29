// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	"github.com/go-logr/logr/funcr"
	"github.com/prometheus/client_golang/prometheus/testutil"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/intstr"
	clocktesting "k8s.io/utils/clock/testing"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	"sigs.k8s.io/controller-runtime/pkg/log"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	netv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// checking returns the nodes the scheduler gave a slot.
func checking(t *testing.T, c client.Client, names ...string) []string {
	t.Helper()

	var got []string

	for _, name := range names {
		if stateOf(t, c, name).Phase == PhaseChecking {
			got = append(got, name)
		}
	}

	return got
}

func schedule(t *testing.T, objects ...client.Object) client.Client {
	t.Helper()

	c := testClient(t, objects...)
	scheduler := &Scheduler{Client: c, Clock: clocktesting.NewFakePassiveClock(start)}
	require.NoError(t, scheduler.Schedule(t.Context()))

	return c
}

func TestScheduleGivesFreeSlotsCanariesFirst(t *testing.T) {
	t.Parallel()

	checkedLongAgo := &State{Phase: PhaseIdle, LastCheck: start.Add(-3 * time.Hour)}
	checkedRecently := &State{Phase: PhaseIdle, LastCheck: start.Add(-10 * time.Minute)}

	notReady := testNode(t, "not-ready", "edge", running)
	notReady.Status.Conditions[0].Status = corev1.ConditionFalse

	canary := testNode(t, "canary", "edge", running)
	canary.Labels[names.CanaryLabel] = "true"

	paused := testNode(t, "paused", "edge", running)
	paused.Labels[names.PausedLabel] = "true"

	unmanaged := testNode(t, "unmanaged", "edge", running)
	delete(unmanaged.Labels, names.ManagedLabel)

	// 50% of 6 managed nodes is 3 slots. The node that isn't Ready uses one,
	// so two are free: the canary first, then the node checked longest ago.
	c := schedule(
		t,
		testSite("edge", ptr.To(intstr.FromString("50%"))),
		notReady, testMachine(t, "not-ready", nil),
		testNode(t, "old", "edge", running), testMachine(t, "old", checkedLongAgo),
		testNode(t, "new", "edge", running), testMachine(t, "new", nil),
		canary, testMachine(t, "canary", &State{Phase: PhaseIdle, LastCheck: start.Add(-2 * time.Hour)}),
		paused, testMachine(t, "paused", nil),
		testNode(t, "recent", "edge", running), testMachine(t, "recent", checkedRecently),
		unmanaged, testMachine(t, "unmanaged", nil),
	)

	assert.ElementsMatch(t, []string{"canary", "new"}, checking(t, c, "not-ready", "old", "new", "canary", "paused", "recent", "unmanaged"),
		"the canary, then the node never checked")
	assert.Equal(t, "edge", stateOf(t, c, "canary").Site, "the Site whose slot it took")
}

func TestScheduleCountsUnavailableNodes(t *testing.T) {
	t.Parallel()

	cordoned := testNode(t, "cordoned", "edge", running)
	cordoned.Spec.Unschedulable = true

	// The fake client keeps an object with a deletion timestamp only while
	// a finalizer holds it. Checked recently, it isn't due itself.
	deleting := testMachine(t, "deleting", &State{Phase: PhaseIdle, LastCheck: start})
	deleting.DeletionTimestamp = &metav1.Time{Time: start}
	deleting.Finalizers = []string{"unbounded-cloud.io/machineallocation"}

	// A Machine bootstrapped by an earlier kubectl-unbounded has no site
	// label, so only its state names the Site while its Node is gone.
	unlabeled := testMachine(t, "gone", &State{Phase: PhaseDraining, Site: "edge"})
	delete(unlabeled.Labels, unboundedv1alpha3.MachineSiteLabelKey)

	// Without an update under way, such a Machine counts against the Site
	// the labels kubelet will register its Node with name, or else the Site
	// its last update took a slot in.
	configuredUnlabeled := configuredMachine(t, "gone", "acl-nodes")
	delete(configuredUnlabeled.Labels, unboundedv1alpha3.MachineSiteLabelKey)

	idleUnlabeled := testMachine(t, "gone", &State{Phase: PhaseIdle, Site: "edge", LastCheck: start})
	delete(idleUnlabeled.Labels, unboundedv1alpha3.MachineSiteLabelKey)

	// Its registration labels name the Site by the deprecated key, which the
	// host agent still reads, and its last update was in another Site.
	deprecatedUnlabeled := configuredMachine(t, "gone", "acl-nodes")
	delete(deprecatedUnlabeled.Labels, unboundedv1alpha3.MachineSiteLabelKey)

	elsewhere, err := (State{Phase: PhaseIdle, Site: "core", LastCheck: start}).Marshal()
	require.NoError(t, err)

	deprecatedUnlabeled.Annotations = map[string]string{names.StateAnnotation: elsewhere}

	for name, unavailable := range map[string][]client.Object{
		"updating":  {testNode(t, "busy", "edge", running), testMachine(t, "busy", &State{Phase: PhaseRestarting})},
		"cordoned":  {cordoned, testMachine(t, "cordoned", nil)},
		"operation": {testNode(t, "busy", "edge", running), testMachine(t, "busy", nil), machineOperation("busy")},
		// A Machine whose Node is gone, as while it's rebuilt.
		"no Node": {testMachine(t, "gone", nil)},
		// A Machine being deleted, as when its host is released.
		"being deleted": {testNode(t, "deleting", "edge", running), deleting},
		// An update that stopped after its drain began, before its moved
		// workloads recovered.
		"stopped, its workloads recovering": {
			testNode(t, "busy", "edge", running),
			testMachine(t, "busy", &State{Phase: PhaseIdle, Workloads: []drain.Workload{{Kind: "Deployment", Name: "web"}}}),
		},
		"no Node, mid-update":                       {testMachine(t, "gone", &State{Phase: PhaseDraining})},
		"no Node, mid-update, without a site label": {unlabeled},
		"no Node, without a site label, its configuration naming the Site": {
			configuredUnlabeled, configurationVersion("acl-nodes", 2, map[string]string{
				names.ManagedLabel: "true", unboundedv1alpha3.MachineSiteLabelKey: "edge",
			}),
		},
		"no Node, without a site label, last updated in the Site": {idleUnlabeled},
		"no Node, without a site label, its configuration naming the Site by the deprecated key": {
			deprecatedUnlabeled, configurationVersion("acl-nodes", 2, map[string]string{
				names.ManagedLabel: "true", netv1alpha1.SiteLabelKey: "edge",
			}),
		},
		"no Node, managed by its MachineConfiguration": {
			configuredMachine(t, "gone", "acl-nodes"), configurationVersion("acl-nodes", 2, map[string]string{names.ManagedLabel: "true"}),
		},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			c := schedule(t, append(unavailable, testSite("edge", nil),
				testNode(t, "due", "edge", running), testMachine(t, "due", nil))...)

			assert.Empty(t, checking(t, c, "due"), "the only slot is in use")
		})
	}
}

func TestScheduleWaitsForTheUpdatingTaintToGo(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		slots int32
		want  []string
	}{
		"the taint still uses the only slot":      {slots: 1},
		"the tainted node can't take a free slot": {slots: 2, want: []string{"due"}},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			node := testNode(t, "a", "edge", running)
			setTaint(node, true)
			c := schedule(t, testSite("edge", ptr.To(intstr.FromInt32(tt.slots))),
				node, testMachine(t, "a", &State{Phase: PhaseIdle}),
				testNode(t, "due", "edge", running), testMachine(t, "due", nil))

			assert.Equal(t, tt.want, checking(t, c, "a", "due"))
		})
	}
}

// TestAHoldMatchesAppIDsRegardlessOfCase checks that a hold stops its app
// however a Site spells the app ID, as Nebraska matches app IDs.
func TestAHoldMatchesAppIDsRegardlessOfCase(t *testing.T) {
	t.Parallel()

	const app = "e96281a6-d1af-4bde-9a0a-97b76e56dc57"

	edge := testSite("edge", nil)
	edge.Spec.Components.CenterPivot.Apps[0].AppID = app

	core := testSite("core", nil)
	core.Spec.Components.CenterPivot.Apps[0].AppID = strings.ToUpper(app)

	c := schedule(t, edge, core,
		testNode(t, "due", "edge", running), testMachine(t, "due", nil),
		testNode(t, "held", "core", running),
		testMachine(t, "held", &State{Phase: PhaseHeld, Reason: "the node didn't boot", HeldApp: strings.ToUpper(app)}))

	assert.Empty(t, checking(t, c, "due"))
}

// TestAHeldNodeUsesASlotWhileItKeepsItsTaint checks that a node held with its
// taint, as when it may restart into the new version, uses a slot: it's out of
// service, drained and kept free of new pods, until a person looks. A node
// held without its taint uses none, once the workloads it moved have
// recovered.
func TestAHeldNodeUsesASlotWhileItKeepsItsTaint(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		keepTaint bool
		wantDue   []string
	}{
		"with its taint":    {keepTaint: true},
		"without its taint": {wantDue: []string{"due"}},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			held := &State{Phase: PhaseHeld, KeepTaint: tt.keepTaint, Reason: "finalizing failed"}
			heldNode := testNode(t, "held", "edge", running)

			if tt.keepTaint {
				heldNode.Spec.Taints = []corev1.Taint{{Key: names.UpdatingTaint, Effect: corev1.TaintEffectNoSchedule}}
			}

			c := schedule(t, testSite("edge", nil), heldNode, testMachine(t, "held", held),
				testNode(t, "due", "edge", running), testMachine(t, "due", nil))

			assert.Equal(t, tt.wantDue, checking(t, c, "due"))
		})
	}
}

// TestScheduleSkipsANodeTwoMachinesName checks that a Machine naming
// another Machine's Node, which the reconciler won't act on, neither takes a
// slot nor uses one.
func TestScheduleSkipsANodeTwoMachinesName(t *testing.T) {
	t.Parallel()

	forged := testMachine(t, "forged", nil)
	forged.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "shared"}

	c := schedule(t, testSite("edge", nil),
		testNode(t, "shared", "edge", running), testMachine(t, "shared", nil), forged,
		testNode(t, "due", "edge", running), testMachine(t, "due", &State{Phase: PhaseIdle, LastCheck: start.Add(-2 * time.Hour)}))

	assert.Equal(t, []string{"due"}, checking(t, c, "shared", "forged", "due"))
}

func TestScheduleCountsANodeTwoMachinesNameOnce(t *testing.T) {
	t.Parallel()

	held := &State{Phase: PhaseHeld, KeepTaint: true}
	recovering := &State{Phase: PhaseIdle, Workloads: []drain.Workload{{Kind: "Deployment", Name: "web"}}}
	updating := &State{Phase: PhaseRecovering}

	for name, tt := range map[string]struct {
		first, second *State
		operation     bool
	}{
		"held, then idle":                {first: held},
		"idle, then held":                {second: held},
		"workloads recovering":           {second: recovering},
		"both use a slot":                {first: held, second: recovering},
		"both updating":                  {first: updating, second: updating},
		"operation on the other Machine": {operation: true},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			other := testMachine(t, "other", tt.second)
			other.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "a"}

			objects := []client.Object{
				testSite("edge", ptr.To(intstr.FromInt32(2))),
				testNode(t, "a", "edge", running), testMachine(t, "a", tt.first), other,
				testNode(t, "b", "edge", running), testMachine(t, "b", nil),
				testNode(t, "c", "edge", running), testMachine(t, "c", nil),
			}
			if tt.operation {
				objects = append(objects, machineOperation("other"))
			}

			c := schedule(t, objects...)
			assert.Equal(t, []string{"b"}, checking(t, c, "a", "other", "b", "c"))
		})
	}
}

func TestScheduleCountsUnavailableNodesAcrossSites(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		phase                           Phase
		disabled, busy, deleting, stale bool
	}{
		"staging in the original Site": {phase: PhaseStaging},
		"staging in a disabled Site":   {phase: PhaseStaging, disabled: true},
		// A hold without a taint pins the original Site but uses no slot on its own.
		"busy in a disabled Site":     {phase: PhaseHeld, disabled: true, busy: true},
		"deleting in a disabled Site": {phase: PhaseHeld, disabled: true, deleting: true},
		"stale in a disabled Site":    {phase: PhaseHeld, disabled: true, stale: true},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			edge := testSite("edge", nil)
			edge.Spec.Components.CenterPivot.Enabled = ptr.To(!tt.disabled)
			owner := testMachine(t, "owner", &State{Phase: tt.phase, Site: "edge"})

			owner.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "shared"}
			if tt.deleting {
				owner.DeletionTimestamp = &metav1.Time{Time: start}
				owner.Finalizers = []string{"unbounded-cloud.io/machineallocation"}
			}

			objects := []client.Object{
				edge, owner, testNode(t, "edge-due", "edge", running), testMachine(t, "edge-due", nil),
				testSite("core", ptr.To(intstr.FromString("50%"))),
				testNode(t, "shared", "core", running), testMachine(t, "shared", nil),
			}
			for _, peer := range []string{"a", "b", "c"} {
				objects = append(objects, testNode(t, peer, "core", running), testMachine(t, peer, nil))
			}

			if tt.busy {
				objects = append(objects, machineOperation("owner"))
			}

			c := testClient(t, objects...)

			writes := &Writes{Now: func() time.Time { return start }}
			if tt.stale {
				writes.wrote("owner", machineOf(t, c, "owner").ResourceVersion)
			}

			scheduler := &Scheduler{Client: c, Clock: clocktesting.NewFakePassiveClock(start), Writes: writes}
			require.NoError(t, scheduler.Schedule(t.Context()))
			// The untainted shared Node uses one of core's two slots and edge's only slot.
			assert.Equal(t, []string{"a"}, checking(t, c, "a", "b", "c", "shared", "owner", "edge-due"))
		})
	}
}

func TestScheduleCountsASharedNodeOnceTowardAPercentage(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		percent string
		want    []string
	}{
		"doesn't inflate the denominator": {percent: "50%", want: []string{"b"}},
		"doesn't leave the node out":      {percent: "75%", want: []string{"b", "c"}},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			other := testMachine(t, "other", nil)
			other.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "a"}
			c := schedule(t, testSite("edge", ptr.To(intstr.FromString(tt.percent))),
				testNode(t, "a", "edge", running), testMachine(t, "a", nil), other,
				testNode(t, "b", "edge", running), testMachine(t, "b", nil),
				testNode(t, "c", "edge", running), testMachine(t, "c", nil))

			assert.Equal(t, tt.want, checking(t, c, "a", "other", "b", "c"))
		})
	}
}

// TestScheduleIgnoresMachinesTheirConfigurationDoesntManage checks that a
// Machine without its Node isn't counted when the labels its
// MachineConfigurationVersion gives kubelet, which replace the Machine's own,
// don't mark it managed.
func TestScheduleIgnoresMachinesTheirConfigurationDoesntManage(t *testing.T) {
	t.Parallel()

	gone := configuredMachine(t, "gone", "ubuntu-nodes")
	gone.Spec.Kubernetes = &unboundedv1alpha3.KubernetesSpec{NodeLabels: map[string]string{names.ManagedLabel: "true"}}

	c := schedule(t, testSite("edge", nil),
		gone, configurationVersion("ubuntu-nodes", 1, map[string]string{"pool": "ubuntu"}),
		testNode(t, "due", "edge", running), testMachine(t, "due", nil))

	assert.Equal(t, []string{"due"}, checking(t, c, "due"))
}

func TestScheduleIsolatesConfigurationErrors(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		pinned, unlabeled, notFound bool
		want                        []string
	}{
		"latest version": {want: []string{"core-due"}},
		"pinned version": {pinned: true, want: []string{"core-due"}},
		"unknown Site even with a previous update":               {unlabeled: true},
		"not found falls back to the Machine's unmanaged labels": {notFound: true, want: []string{"edge-due", "core-due"}},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			gone := testMachine(t, "gone", &State{Phase: PhaseIdle, Site: "edge"})

			gone.Spec.Kubernetes = nil
			gone.Spec.ConfigurationRef = &unboundedv1alpha3.MachineConfigurationRef{Name: "acl-nodes"}

			if tt.pinned {
				gone.Spec.ConfigurationRef.Version = ptr.To(int32(1))
			}

			if tt.unlabeled {
				gone.Labels = nil
			}

			c := testClientWith(t, interceptor.Funcs{
				List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
					if _, ok := list.(*unboundedv1alpha3.MachineConfigurationVersionList); ok && !tt.notFound {
						return assert.AnError
					}

					return c.List(ctx, list, opts...)
				},
				Get: func(ctx context.Context, c client.WithWatch, key client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
					if _, ok := obj.(*unboundedv1alpha3.MachineConfigurationVersion); ok {
						return assert.AnError
					}

					return c.Get(ctx, key, obj, opts...)
				},
			}, gone, testSite("edge", ptr.To(intstr.FromInt32(2))), testSite("core", nil),
				testNode(t, "edge-due", "edge", running), testMachine(t, "edge-due", nil),
				testNode(t, "core-due", "core", running), testMachine(t, "core-due", nil))

			scheduler := &Scheduler{Client: c, Clock: clocktesting.NewFakePassiveClock(start)}

			err := scheduler.Schedule(t.Context())
			if tt.unlabeled {
				require.ErrorIs(t, err, assert.AnError)
			} else {
				require.NoError(t, err)
			}

			assert.Equal(t, tt.want, checking(t, c, "edge-due", "core-due"))
		})
	}
}

func TestScheduleBoundsConfigurationReadsTogether(t *testing.T) {
	t.Parallel()

	synctest.Test(t, func(t *testing.T) {
		var errors []string

		logger := funcr.New(func(_, message string) {
			if strings.Contains(message, "Can't count managed nodes") {
				errors = append(errors, message)
			}
		}, funcr.Options{})
		ctx := log.IntoContext(t.Context(), logger)
		c := testClientWith(t, interceptor.Funcs{
			List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
				if _, ok := list.(*unboundedv1alpha3.MachineConfigurationVersionList); ok {
					// An informer that never syncs waits until its caller gives up.
					_, bounded := ctx.Deadline()
					require.True(t, bounded)
					<-ctx.Done()

					return ctx.Err()
				}

				return c.List(ctx, list, opts...)
			},
			Patch: func(ctx context.Context, c client.WithWatch, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
				require.NoError(t, ctx.Err(), "the lookup deadline must not cancel writes")

				return c.Patch(ctx, obj, patch, opts...)
			},
		}, testSite("edge", nil), testSite("core", nil),
			configuredMachine(t, "gone-1", "acl-nodes"), configuredMachine(t, "gone-2", "acl-nodes"),
			testNode(t, "edge-due", "edge", running), testMachine(t, "edge-due", nil),
			testNode(t, "core-due", "core", running), testMachine(t, "core-due", nil))

		scheduler := &Scheduler{Client: c, Clock: clocktesting.NewFakePassiveClock(start)}
		before := time.Now()

		require.NoError(t, scheduler.Schedule(ctx))
		assert.Equal(t, configurationTimeout, time.Since(before), "one budget for both Machines")
		assert.Len(t, errors, 1, "one read error per Site per pass")
		assert.Equal(t, []string{"core-due"}, checking(t, c, "edge-due", "core-due"))
	})
}

// This test reads process-wide gauges, so it runs apart from parallel passes.
func TestSchedulePublishesOnlyCompleteCounts(t *testing.T) {
	gone := configuredMachine(t, "gone", "acl-nodes")
	other := testMachine(t, "other", &State{Phase: PhaseRecovering})
	other.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "busy"}
	c := testClientWith(t, interceptor.Funcs{
		List: func(ctx context.Context, c client.WithWatch, list client.ObjectList, opts ...client.ListOption) error {
			if _, ok := list.(*unboundedv1alpha3.MachineConfigurationVersionList); ok {
				return assert.AnError
			}

			return c.List(ctx, list, opts...)
		},
	}, gone, testSite("edge", nil), testSite("core", nil),
		testNode(t, "busy", "edge", running), testMachine(t, "busy", &State{Phase: PhaseRecovering}), other,
		testNode(t, "due", "edge", running), testMachine(t, "due", nil),
		testNode(t, "elsewhere", "core", running), testMachine(t, "elsewhere", nil))
	scheduler := &Scheduler{Client: c, Clock: clocktesting.NewFakePassiveClock(start)}
	require.NoError(t, scheduler.Schedule(t.Context()))

	checkCounts := func() {
		t.Helper()
		assert.Equal(t, 2.0, testutil.ToFloat64(nodesGauge.WithLabelValues("edge", "acl", running)))
		assert.Equal(t, 1.0, testutil.ToFloat64(nodesGauge.WithLabelValues("core", "acl", running)))
		assert.Equal(t, 1.0, testutil.ToFloat64(updatingGauge.WithLabelValues("edge", string(PhaseRecovering))))
		assert.Equal(t, 1.0, testutil.ToFloat64(blockedGauge.WithLabelValues("edge", "configuration_error")))
	}
	checkCounts()

	// Without a Site the same error stops the pass. Keep the last counts.
	gone = machineOf(t, c, "gone")
	gone.Labels = nil
	require.NoError(t, c.Update(t.Context(), gone))
	require.ErrorIs(t, scheduler.Schedule(t.Context()), assert.AnError)
	checkCounts()
}

// configuredMachine returns a Machine in Site edge whose labels come from the
// latest version of MachineConfiguration configuration.
func configuredMachine(t *testing.T, name, configuration string) *unboundedv1alpha3.Machine {
	t.Helper()

	machine := testMachine(t, name, nil)
	machine.Spec.Kubernetes = nil
	machine.Spec.ConfigurationRef = &unboundedv1alpha3.MachineConfigurationRef{Name: configuration}

	return machine
}

func configurationVersion(configuration string, version int32, nodeLabels map[string]string) *unboundedv1alpha3.MachineConfigurationVersion {
	return &unboundedv1alpha3.MachineConfigurationVersion{
		ObjectMeta: metav1.ObjectMeta{
			Name:   unboundedv1alpha3.MachineConfigurationVersionName(configuration, version),
			Labels: map[string]string{unboundedv1alpha3.MCVConfigurationLabelKey: configuration},
		},
		Spec: unboundedv1alpha3.MachineConfigurationVersionSpec{
			Version: version,
			Template: unboundedv1alpha3.MachineConfigurationTemplate{
				Kubernetes: &unboundedv1alpha3.MachineConfigurationKubernetes{NodeLabels: nodeLabels},
			},
		},
	}
}

// TestScheduleIgnoresOperationsThatDontRun checks that only a MachineOperation
// that may run keeps its Machine from updating. A selector operation creates
// a held operation for every Machine it targets, so counting held ones would
// stop updates across a Site until its rollout finished.
func TestScheduleIgnoresOperationsThatDontRun(t *testing.T) {
	t.Parallel()

	held := machineOperation("due")
	held.Spec.Suspend = true
	held.Status = unboundedv1alpha3.MachineOperationStatus{}

	finished := machineOperation("due")
	finished.Status.Phase = unboundedv1alpha3.OperationPhaseComplete

	released := machineOperation("due")
	released.Status = unboundedv1alpha3.MachineOperationStatus{}

	for name, tt := range map[string]struct {
		operation   *unboundedv1alpha3.MachineOperation
		wantChecked bool
	}{
		"held until a rollout releases it": {operation: held, wantChecked: true},
		"finished":                         {operation: finished, wantChecked: true},
		"released, not yet started":        {operation: released},
		"running":                          {operation: machineOperation("due")},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			c := schedule(t, testSite("edge", nil), testNode(t, "due", "edge", running), testMachine(t, "due", nil), tt.operation)

			if tt.wantChecked {
				assert.Equal(t, []string{"due"}, checking(t, c, "due"))
			} else {
				assert.Empty(t, checking(t, c, "due"))
			}
		})
	}
}

func TestHolds(t *testing.T) {
	t.Parallel()

	appHold := &State{Phase: PhaseHeld, Reason: "the node didn't boot", HeldApp: aclApp}

	// Each subtest builds its own Sites, since the fake client changes the
	// objects it's given.
	otherSite := func() *unboundedv1alpha3.Site { return testSite("core", nil) }
	otherNebraska := func() *unboundedv1alpha3.Site {
		site := testSite("core", nil)
		site.Spec.Components.CenterPivot.NebraskaURL = "https://nebraska.other.example.com/v1/update"

		return site
	}
	disabledSite := func() *unboundedv1alpha3.Site {
		site := testSite("core", nil)
		site.Spec.Components.CenterPivot.Enabled = ptr.To(false)

		return site
	}

	tests := []struct {
		name string
		held *State
		// site is the held node's Site, other than edge.
		site    func() *unboundedv1alpha3.Site
		checked bool
	}{
		{name: "a hold on the app, in another Site", held: appHold, site: otherSite},
		// Sites that name one app ID share its holds, whichever Nebraska
		// serves it.
		{name: "a hold on the app, in a Site with another Nebraska", held: appHold, site: otherNebraska},
		{name: "a hold on the node only", held: &State{Phase: PhaseHeld, Reason: "3 attempts failed"}, checked: true},
		{name: "a hold on another app", held: &State{Phase: PhaseHeld, HeldApp: nvidiaApp}, site: otherSite, checked: true},
		{name: "a hold in a Site without centerpivot", held: appHold, site: disabledSite, checked: true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			heldSite := "edge"
			objects := []client.Object{
				testSite("edge", ptr.To(intstr.FromInt32(2))),
				testNode(t, "due", "edge", running), testMachine(t, "due", nil),
			}

			if tt.site != nil {
				site := tt.site()
				heldSite = site.Name
				objects = append(objects, site)
			}

			objects = append(objects, testNode(t, "held", heldSite, running), testMachine(t, "held", tt.held))

			c := schedule(t, objects...)

			if tt.checked {
				assert.Equal(t, []string{"due"}, checking(t, c, "due"))
			} else {
				assert.Empty(t, checking(t, c, "due"))
			}
		})
	}
}

func TestScheduleWaitsForAGrantToEnd(t *testing.T) {
	t.Parallel()

	c := schedule(t, testSite("edge", nil),
		testNode(t, "due", "edge", running), testMachine(t, "due", &State{Phase: PhaseIdle, EndGrant: &Grant{AppID: aclApp}}))

	assert.Empty(t, checking(t, c, "due"))
}

// TestScheduleStartsNothingFromANebraskaWithAGrantToEnd checks that a grant
// left to end on a Site's Nebraska, which may mean it isn't answering, keeps
// any node from starting an update from it, but not from another Nebraska,
// so an outage doesn't leave a grant to end on every node in turn.
func TestScheduleStartsNothingFromANebraskaWithAGrantToEnd(t *testing.T) {
	t.Parallel()

	core := testSite("core", ptr.To(intstr.FromInt32(2)))
	core.Spec.Components.CenterPivot.NebraskaURL = "https://nebraska.other.example.com/v1/update"

	c := schedule(t, testSite("edge", ptr.To(intstr.FromInt32(2))), core,
		testNode(t, "ending", "edge", running), testMachine(t, "ending", &State{
			Phase: PhaseIdle, LastCheck: start, EndGrant: &Grant{Server: "https://nebraska.example.com/v1/update", AppID: aclApp},
		}),
		testNode(t, "due", "edge", running), testMachine(t, "due", nil),
		testNode(t, "elsewhere", "core", running), testMachine(t, "elsewhere", nil))

	assert.Equal(t, []string{"elsewhere"}, checking(t, c, "due", "elsewhere"))
}

func TestScheduleStopsWaitingOnlyForAnAmbiguousGrant(t *testing.T) {
	t.Parallel()

	const timeout = 3 * time.Hour

	for name, tt := range map[string]struct {
		age       time.Duration
		duplicate bool
		want      []string
	}{
		"older than the waiting Site's timeout": {age: DefaultUpdateTimeout + time.Second, duplicate: true},
		"at the grant Site's timeout":           {age: timeout, duplicate: true},
		"past the grant Site's timeout":         {age: timeout + time.Second, duplicate: true, want: []string{"due"}},
		"a unique Machine still needs cleanup":  {age: timeout + time.Second},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			edge := testSite("edge", nil)
			edge.Spec.Components.CenterPivot.UpdateTimeout = &metav1.Duration{Duration: timeout}
			ending := testMachine(t, "ending", &State{
				Phase: PhaseIdle, Site: "edge", EndingSince: start,
				EndGrant: &Grant{Server: edge.Spec.Components.CenterPivot.NebraskaURL, AppID: aclApp, At: start.Add(-tt.age)},
			})
			ending.Finalizers = []string{names.GrantFinalizer}

			objects := []client.Object{
				edge, testSite("core", nil), ending, testNode(t, "ending", "edge", running),
				testNode(t, "due", "core", running), testMachine(t, "due", nil),
			}
			if tt.duplicate {
				other := testMachine(t, "other", nil)
				other.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "ending"}
				objects = append(objects, other)
			}

			c := schedule(t, objects...)
			assert.Equal(t, tt.want, checking(t, c, "ending", "due"))
			got := machineOf(t, c, "ending")
			assert.Equal(t, ending.Annotations, got.Annotations)
			assert.Equal(t, ending.Finalizers, got.Finalizers)

			if tt.duplicate {
				assert.Empty(t, machineOf(t, c, "other").Annotations)
			}
		})
	}
}

func TestGrantCleanupResumesAfterCorrectingADuplicate(t *testing.T) {
	t.Parallel()

	h := newHarness(t)
	h.nebraska.result = omaha.Result{Kind: omaha.InProgress}
	h.recordCheck()
	before := h.reconcile()
	require.NotNil(t, before.EndGrant)

	other := testMachine(t, "other", nil)
	other.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "acl-1"}
	require.NoError(t, h.client.Create(t.Context(), other))
	require.NoError(t, h.client.Create(t.Context(), testNode(t, "due", "edge", running)))
	require.NoError(t, h.client.Create(t.Context(), testMachine(t, "due", nil)))

	h.wait(DefaultUpdateTimeout + time.Second)
	scheduler := &Scheduler{Client: h.client, Clock: h.clock, Writes: h.r.Writes}
	require.NoError(t, scheduler.Schedule(t.Context()))
	assert.Equal(t, PhaseChecking, stateOf(t, h.client, "due").Phase)
	assert.Equal(t, before, h.reconcile())
	assert.Empty(t, h.nebraska.failures)
	assert.Contains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)

	require.NoError(t, h.client.Delete(t.Context(), other))
	assert.Nil(t, h.reconcile().EndGrant)
	require.Len(t, h.nebraska.failures, 1)
	assert.Equal(t, h.nebraska.checks[0], h.nebraska.failures[0])
	assert.NotContains(t, machineOf(t, h.client, "acl-1").Finalizers, names.GrantFinalizer)
}

func TestSiteOf(t *testing.T) {
	t.Parallel()

	node := func(labels map[string]string) *corev1.Node {
		return &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "acl-1", Labels: labels}}
	}
	machine := func(labels map[string]string) *unboundedv1alpha3.Machine {
		return &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "acl-1", Labels: labels}}
	}
	site := unboundedv1alpha3.MachineSiteLabelKey
	deprecated := netv1alpha1.SiteLabelKey

	tests := []struct {
		name    string
		node    *corev1.Node
		machine *unboundedv1alpha3.Machine
		state   State
		want    string
	}{
		{name: "the Node's label", node: node(map[string]string{site: "edge"}), machine: machine(map[string]string{site: "core"}), want: "edge"},
		{name: "the Node's deprecated label", node: node(map[string]string{deprecated: " edge "}), machine: machine(nil), want: "edge"},
		{name: "the site label before the deprecated one", node: node(map[string]string{site: "edge", deprecated: "core"}), machine: machine(nil), want: "edge"},
		{name: "the Machine's label", node: node(nil), machine: machine(map[string]string{site: "edge"}), want: "edge"},
		{name: "the Machine's label while the Node is gone", machine: machine(map[string]string{site: "edge"}), want: "edge"},
		{
			name: "the Site whose slot an update took", node: node(map[string]string{site: "core"}), machine: machine(nil),
			state: State{Phase: PhaseDraining, Site: "edge"}, want: "edge",
		},
		{name: "no label, after an update in a Site", node: node(nil), machine: machine(nil), state: State{Phase: PhaseIdle, Site: "edge"}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			state := tt.state
			if state.Phase == "" {
				state.Phase = PhaseIdle
			}

			assert.Equal(t, tt.want, siteOf(tt.node, tt.machine, state))
		})
	}
}

// TestScheduleLeavesOutANodeNoLabelPutsInASite checks that a Node whose labels,
// and its Machine's, name no Site gets no slot, even where its last update
// took one: it has left the Site.
func TestScheduleLeavesOutANodeNoLabelPutsInASite(t *testing.T) {
	t.Parallel()

	unassigned := testMachine(t, "unassigned", &State{Phase: PhaseIdle, Site: "edge", LastCheck: start.Add(-2 * time.Hour)})
	delete(unassigned.Labels, unboundedv1alpha3.MachineSiteLabelKey)

	c := schedule(t, testSite("edge", ptr.To(intstr.FromInt32(2))),
		testNode(t, "unassigned", "", running), unassigned,
		testNode(t, "due", "edge", running), testMachine(t, "due", nil))

	assert.Equal(t, []string{"due"}, checking(t, c, "unassigned", "due"))
}

// TestScheduleIgnoresGrantsToEndInASiteTurnedOff checks that a grant left to
// end in a Site that no longer enables the service, which nothing ends, doesn't
// keep other Sites from updating from the same Nebraska.
func TestScheduleIgnoresGrantsToEndInASiteTurnedOff(t *testing.T) {
	t.Parallel()

	core := testSite("core", nil)
	core.Spec.Components.CenterPivot.Enabled = ptr.To(false)

	ending := testMachine(t, "ending", &State{
		Phase: PhaseIdle, Site: "core", LastCheck: start,
		EndGrant: &Grant{Server: "https://nebraska.example.com/v1/update", AppID: aclApp},
	})
	ending.Labels[unboundedv1alpha3.MachineSiteLabelKey] = "core"

	c := schedule(t, testSite("edge", nil), core,
		testNode(t, "ending", "core", running), ending,
		testNode(t, "due", "edge", running), testMachine(t, "due", nil))

	assert.Equal(t, []string{"due"}, checking(t, c, "due"))
}

func TestScheduleGivesNoSlotsWithSettingsThatDontFit(t *testing.T) {
	t.Parallel()

	site := testSite("edge", nil)
	site.Spec.Components.CenterPivot.UpdateTimeout = &metav1.Duration{Duration: time.Hour}

	c := schedule(t, site, testNode(t, "due", "edge", running), testMachine(t, "due", nil))

	assert.Empty(t, checking(t, c, "due"))
}

func TestScheduleIgnoresSitesWithoutCenterPivot(t *testing.T) {
	t.Parallel()

	site := testSite("edge", nil)
	site.Spec.Components.CenterPivot.Enabled = ptr.To(false)

	c := schedule(t, site, testNode(t, "due", "edge", running), testMachine(t, "due", nil))

	assert.Empty(t, checking(t, c, "due"))
}

// TestScheduleCountsAStateFromBeforeItsWriteAsUnavailable checks that a
// Machine the cache shows from before the service's last write of it, which
// may have started its update, uses a slot, and isn't given one.
func TestScheduleCountsAStateFromBeforeItsWriteAsUnavailable(t *testing.T) {
	t.Parallel()

	c := testClient(t, testSite("edge", nil),
		testNode(t, "written", "edge", running), testMachine(t, "written", nil),
		testNode(t, "due", "edge", running), testMachine(t, "due", &State{Phase: PhaseIdle, LastCheck: start.Add(-2 * time.Hour)}))

	writes := &Writes{Now: func() time.Time { return start }}
	written := machineOf(t, c, "written")
	writes.wrote(written.Name, written.ResourceVersion)

	scheduler := &Scheduler{Client: c, Clock: clocktesting.NewFakePassiveClock(start), Writes: writes}
	require.NoError(t, scheduler.Schedule(t.Context()))

	assert.Empty(t, checking(t, c, "written", "due"), "the written Machine uses the only slot")
}

// TestWritesRemembersEachVersionAWriteReplaced checks that a Machine read at a
// resourceVersion a write replaced is stale until the write is forgotten,
// even after a later version was read, as by a pass that read the Machine
// before another pass saw the write, and after a second write.
func TestWritesRemembersEachVersionAWriteReplaced(t *testing.T) {
	t.Parallel()

	now := start
	writes := &Writes{Now: func() time.Time { return now }}
	at := func(resourceVersion string) *unboundedv1alpha3.Machine {
		return &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "acl-1", ResourceVersion: resourceVersion}}
	}

	assert.False(t, writes.Stale(at("7")), "nothing written")

	writes.wrote("acl-1", "7")
	assert.True(t, writes.Stale(at("7")))
	assert.False(t, writes.Stale(at("8")), "the cache has seen the write")
	assert.True(t, writes.Stale(at("7")), "a pass that read the Machine before then")

	writes.wrote("acl-1", "8")
	assert.True(t, writes.Stale(at("7")), "after a second write")
	assert.True(t, writes.Stale(at("8")))
	assert.False(t, writes.Stale(at("9")))
	assert.False(t, writes.Stale(&unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "acl-2", ResourceVersion: "7"}}))

	now = now.Add(staleFor)

	assert.False(t, writes.Stale(at("7")), "a cache that far behind isn't waited for")

	writes.wrote("acl-2", "3")
	assert.NotContains(t, writes.written, "acl-1", "forgotten")

	assert.False(t, (*Writes)(nil).Stale(at("7")))
}

func machineOperation(machine string) *unboundedv1alpha3.MachineOperation {
	return &unboundedv1alpha3.MachineOperation{
		ObjectMeta: metav1.ObjectMeta{Name: "reboot-" + machine},
		Spec:       unboundedv1alpha3.MachineOperationSpec{MachineRef: machine, OperationKind: "Reboot"},
		Status:     unboundedv1alpha3.MachineOperationStatus{Phase: unboundedv1alpha3.OperationPhaseInProgress},
	}
}
