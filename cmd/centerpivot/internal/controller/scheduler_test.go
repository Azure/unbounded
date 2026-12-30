// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/intstr"
	clocktesting "k8s.io/utils/clock/testing"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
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
	scheduler := &Scheduler{Policies: testStore(c), Client: c, Clock: clocktesting.NewFakePassiveClock(start)}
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
		policyConfig(t, testPolicy("edge", ptr.To(intstr.FromString("50%")))),
		notReady, testMachine(t, "not-ready", nil),
		testNode(t, "old", "edge", running), testMachine(t, "old", checkedLongAgo),
		testNode(t, "new", "edge", running), testMachine(t, "new", nil),
		canary, testMachine(t, "canary", &State{Phase: PhaseIdle, LastCheck: start.Add(-2 * time.Hour)}),
		paused, testMachine(t, "paused", nil),
		testNode(t, "recent", "edge", running), testMachine(t, "recent", checkedRecently),
		unmanaged, enrolled(testMachine(t, "unmanaged", nil), ""),
	)

	assert.ElementsMatch(t, []string{"canary", "new"}, checking(t, c, "not-ready", "old", "new", "canary", "paused", "recent", "unmanaged"),
		"the canary, then the node never checked")
	assert.Equal(t, "edge", stateOf(t, c, "canary").Policy, "the policy whose slot it took")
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

	unlabeled := enrolled(testMachine(t, "gone", &State{Phase: PhaseDraining, Policy: "edge"}), "")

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
		"no Node, mid-update":                         {testMachine(t, "gone", &State{Phase: PhaseDraining})},
		"no Node, mid-update, without a policy label": {unlabeled},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			c := schedule(t, append(unavailable, policyConfig(t, testPolicy("edge", nil)),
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
			c := schedule(t, policyConfig(t, testPolicy("edge", ptr.To(intstr.FromInt32(tt.slots)))),
				node, testMachine(t, "a", &State{Phase: PhaseIdle}),
				testNode(t, "due", "edge", running), testMachine(t, "due", nil))

			assert.Equal(t, tt.want, checking(t, c, "a", "due"))
		})
	}
}

// TestAHoldMatchesAppIDsRegardlessOfCase checks that a hold stops its app
// however a policy spells the app ID, as Nebraska matches app IDs.
func TestAHoldMatchesAppIDsRegardlessOfCase(t *testing.T) {
	t.Parallel()

	const app = "e96281a6-d1af-4bde-9a0a-97b76e56dc57"

	edge := testPolicy("edge", nil)
	edge.Apps[0].AppID = app

	core := testPolicy("core", nil)
	core.Apps[0].AppID = strings.ToUpper(app)

	c := schedule(t, policyConfig(t, edge, core),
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

			c := schedule(t, policyConfig(t, testPolicy("edge", nil)), heldNode, testMachine(t, "held", held),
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

	c := schedule(t, policyConfig(t, testPolicy("edge", nil)),
		testNode(t, "shared", "edge", running), enrolled(testMachine(t, "shared", nil), "core"), forged,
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
				policyConfig(t, testPolicy("edge", ptr.To(intstr.FromInt32(2)))),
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

func TestScheduleCountsUnavailableNodesAcrossPolicies(t *testing.T) {
	t.Parallel()

	for name, tt := range map[string]struct {
		phase                           Phase
		disabled, busy, deleting, stale bool
	}{
		"staging in the original policy": {phase: PhaseStaging},
		"staging in a disabled policy":   {phase: PhaseStaging, disabled: true},
		// A hold without a taint pins the original policy but uses no slot on its own.
		"busy in a disabled policy":     {phase: PhaseHeld, disabled: true, busy: true},
		"deleting in a disabled policy": {phase: PhaseHeld, disabled: true, deleting: true},
		"stale in a disabled policy":    {phase: PhaseHeld, disabled: true, stale: true},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			edge := testPolicy("edge", nil)
			if tt.disabled {
				edge.MaxUnavailable = ptr.To(intstr.FromInt32(0))
			}

			owner := testMachine(t, "owner", &State{Phase: tt.phase, Policy: "edge"})

			owner.Spec.Kubernetes.NodeRef = &unboundedv1alpha3.LocalObjectReference{Name: "shared"}
			if tt.deleting {
				owner.DeletionTimestamp = &metav1.Time{Time: start}
				owner.Finalizers = []string{"unbounded-cloud.io/machineallocation"}
			}

			objects := []client.Object{
				policyConfig(t, edge, testPolicy("core", ptr.To(intstr.FromString("50%")))), owner, testNode(t, "edge-due", "edge", running), testMachine(t, "edge-due", nil),
				testNode(t, "shared", "core", running), enrolled(testMachine(t, "shared", nil), "core"),
			}
			for _, peer := range []string{"a", "b", "c"} {
				objects = append(objects, testNode(t, peer, "core", running), enrolled(testMachine(t, peer, nil), "core"))
			}

			if tt.busy {
				objects = append(objects, machineOperation("owner"))
			}

			c := testClient(t, objects...)

			writes := &Writes{Now: func() time.Time { return start }}
			if tt.stale {
				writes.wrote("owner", machineOf(t, c, "owner").ResourceVersion)
			}

			scheduler := &Scheduler{Policies: testStore(c), Client: c, Clock: clocktesting.NewFakePassiveClock(start), Writes: writes}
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
			c := schedule(t, policyConfig(t, testPolicy("edge", ptr.To(intstr.FromString(tt.percent)))),
				testNode(t, "a", "edge", running), testMachine(t, "a", nil), other,
				testNode(t, "b", "edge", running), testMachine(t, "b", nil),
				testNode(t, "c", "edge", running), testMachine(t, "c", nil))

			assert.Equal(t, tt.want, checking(t, c, "a", "other", "b", "c"))
		})
	}
}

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

			c := schedule(t, policyConfig(t, testPolicy("edge", nil)), testNode(t, "due", "edge", running), testMachine(t, "due", nil), tt.operation)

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

	for _, tt := range []struct {
		name             string
		held             *State
		removed, checked bool
	}{
		{"another policy", appHold, false, false},
		{"removed policy", appHold, true, false},
		{"node only", &State{Phase: PhaseHeld}, false, true},
		{"another app", &State{Phase: PhaseHeld, HeldApp: nvidiaApp}, false, true},
	} {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			edge := testPolicy("edge", nil)
			core := testPolicy("core", nil)
			core.NebraskaURL = "https://other.example.com/v1/update"

			cm := policyConfig(t, edge, core)
			if tt.removed {
				cm = policyConfig(t, edge)
			}

			c := schedule(t, cm, testNode(t, "due", "edge", running), testMachine(t, "due", nil), testNode(t, "held", "core", running), enrolled(testMachine(t, "held", tt.held), "core"))
			assert.Equal(t, tt.checked, len(checking(t, c, "due")) == 1)
		})
	}
}

func TestScheduleWaitsForAGrantToEnd(t *testing.T) {
	t.Parallel()

	c := schedule(t, policyConfig(t, testPolicy("edge", nil)),
		testNode(t, "due", "edge", running), testMachine(t, "due", &State{Phase: PhaseIdle, EndGrant: &Grant{AppID: aclApp}}))

	assert.Empty(t, checking(t, c, "due"))
}

// TestScheduleStartsNothingFromANebraskaWithAGrantToEnd checks that a grant
// left to end on a policy's Nebraska, which may mean it isn't answering, keeps
// any node from starting an update from it, but not from another Nebraska,
// so an outage doesn't leave a grant to end on every node in turn.
func TestScheduleStartsNothingFromANebraskaWithAGrantToEnd(t *testing.T) {
	t.Parallel()

	core := testPolicy("core", ptr.To(intstr.FromInt32(2)))
	core.NebraskaURL = "https://nebraska.other.example.com/v1/update"

	c := schedule(t, policyConfig(t, testPolicy("edge", ptr.To(intstr.FromInt32(2))), core),
		testNode(t, "ending", "edge", running), testMachine(t, "ending", &State{
			Phase: PhaseIdle, LastCheck: start, EndGrant: &Grant{Server: "https://nebraska.example.com/v1/update", AppID: aclApp},
		}),
		testNode(t, "due", "edge", running), testMachine(t, "due", nil),
		testNode(t, "elsewhere", "core", running), enrolled(testMachine(t, "elsewhere", nil), "core"))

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
		"older than the waiting policy's timeout": {age: DefaultUpdateTimeout + time.Second, duplicate: true},
		"at the grant policy's timeout":           {age: timeout, duplicate: true},
		"past the grant policy's timeout":         {age: timeout + time.Second, duplicate: true, want: []string{"due"}},
		"a unique Machine still needs cleanup":    {age: timeout + time.Second},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			edge := testPolicy("edge", nil)
			edge.UpdateTimeout = &metav1.Duration{Duration: timeout}
			ending := testMachine(t, "ending", &State{
				Phase: PhaseIdle, Policy: "edge", EndingSince: start,
				EndGrant: &Grant{Server: edge.NebraskaURL, AppID: aclApp, At: start.Add(-tt.age)},
			})
			ending.Finalizers = []string{names.GrantFinalizer}

			objects := []client.Object{
				policyConfig(t, edge, testPolicy("core", nil)), ending, testNode(t, "ending", "edge", running),
				testNode(t, "due", "core", running), enrolled(testMachine(t, "due", nil), "core"),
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
	scheduler := &Scheduler{Policies: h.r.Policies, Client: h.client, Clock: h.clock, Writes: h.r.Writes}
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

func TestEnrollmentIgnoresNetworkingLabels(t *testing.T) {
	t.Parallel()
	c := schedule(t, policyConfig(t, testPolicy("edge", nil)), testNode(t, "other", "edge", running), enrolled(testMachine(t, "other", nil), ""), testNode(t, "worker", "different", running), testMachine(t, "worker", nil))
	assert.Equal(t, []string{"worker"}, checking(t, c, "other", "worker"))
}

func TestScheduleGivesNoSlotsWithSettingsThatDontFit(t *testing.T) {
	t.Parallel()

	spec := testPolicy("edge", nil)
	spec.UpdateTimeout = &metav1.Duration{Duration: time.Hour}

	c := schedule(t, policyConfig(t, spec), testNode(t, "due", "edge", running), testMachine(t, "due", nil))

	assert.Empty(t, checking(t, c, "due"))
}

func TestScheduleIgnoresMissingPolicy(t *testing.T) {
	t.Parallel()
	c := schedule(t, policyConfig(t, testPolicy("other", nil)), testNode(t, "due", "other", running), testMachine(t, "due", nil))
	assert.Empty(t, checking(t, c, "due"))
}

// TestScheduleCountsAStateFromBeforeItsWriteAsUnavailable checks that a
// Machine the cache shows from before the service's last write of it, which
// may have started its update, uses a slot, and isn't given one.
func TestScheduleCountsAStateFromBeforeItsWriteAsUnavailable(t *testing.T) {
	t.Parallel()

	c := testClient(t, policyConfig(t, testPolicy("edge", nil)),
		testNode(t, "written", "edge", running), testMachine(t, "written", nil),
		testNode(t, "due", "edge", running), testMachine(t, "due", &State{Phase: PhaseIdle, LastCheck: start.Add(-2 * time.Hour)}))

	writes := &Writes{Now: func() time.Time { return start }}
	written := machineOf(t, c, "written")
	writes.wrote(written.Name, written.ResourceVersion)

	scheduler := &Scheduler{Policies: testStore(c), Client: c, Clock: clocktesting.NewFakePassiveClock(start), Writes: writes}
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
