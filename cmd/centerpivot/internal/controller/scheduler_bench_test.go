// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"
	"maps"
	"math/rand/v2"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/intstr"
	clocktesting "k8s.io/utils/clock/testing"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/identity"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

// BenchmarkSchedule measures one pass, except for NoUpdate, which measures five
// consecutive passes as each check immediately gives the only slot back.
//
// machines-listed/s counts Machine entries returned by List, including repeats,
// divided by total scheduling wall time, including sorting, patching and Writes
// bookkeeping. Each iteration starts with a fresh Writes tracker, so it misses
// the cost of write history accumulated in production. The small fixture objects
// and fresh tracker make these results unsuitable for production sizing.
func BenchmarkSchedule(b *testing.B) {
	percent := intstr.FromString("10%")
	held := &State{Phase: PhaseHeld, HeldApp: aclApp}
	server := testPolicy("edge", nil).NebraskaURL
	ending := &State{Phase: PhaseIdle, EndGrant: &Grant{Server: server, AppID: aclApp}}

	for _, size := range []int{100, 1000, 5000, 10000} {
		for _, tc := range []struct {
			name        string
			groups      int
			limit       *intstr.IntOrString
			first       *State
			missing     int
			passes      int
			wantPatches int
		}{
			{name: "OneSlot", groups: 1, passes: 1, wantPatches: 1},
			{name: "TenPercent", groups: 1, limit: &percent, passes: 1, wantPatches: min(size/10, rollout.DefaultStartsPerMinute)},
			{name: "TenPolicies/OneSlot", groups: 10, passes: 1, wantPatches: 10},
			{name: "TenPolicies/TenPercent", groups: 10, limit: &percent, passes: 1, wantPatches: min(size/10, 10*rollout.DefaultStartsPerMinute)},
			{name: "TenPolicies/HeldApp", groups: 10, first: held, passes: 1},
			{name: "TenPolicies/EndingGrant", groups: 10, first: ending, passes: 1},
			{name: "MissingNodes", groups: 1, limit: &percent, missing: size / 20, passes: 1, wantPatches: min(size/20, rollout.DefaultStartsPerMinute)},
			{name: "NoUpdate/5Passes", groups: 1, passes: 5, wantPatches: 5},
		} {
			b.Run(fmt.Sprintf("%d/%s", size, tc.name), func(b *testing.B) {
				c := newScheduleCache(b, size, tc.groups, tc.limit, tc.first, tc.missing)
				s := Scheduler{Policies: testStore(c), Client: c, Clock: clocktesting.NewFakePassiveClock(start)}

				b.ReportAllocs()

				for b.Loop() {
					s.Writes = &Writes{}
					c.patched = c.patched[:0]

					for range tc.passes {
						if err := s.Schedule(b.Context()); err != nil {
							b.Fatal(err)
						}
					}

					if len(c.patched) != tc.wantPatches {
						b.Fatalf("got %d patches, want %d", len(c.patched), tc.wantPatches)
					}
				}

				b.ReportMetric(float64(c.lists)/float64(b.N), "lists/op")
				b.ReportMetric(float64(c.listed)/float64(b.N), "machines-listed/op")
				b.ReportMetric(float64(c.listed)/b.Elapsed().Seconds(), "machines-listed/s")
				b.ReportMetric(float64(len(c.patched)), "patches/op")
			})
		}
	}
}

// scheduleCache approximates cached lists with typed deep copies of small
// objects. It omits informer/index overhead and API round trips, but includes
// merge patch generation. Only the scheduler runs, not the reconciler or Nebraska.
type scheduleCache struct {
	client.Client
	config        map[string]*corev1.ConfigMap
	nodes         corev1.NodeList
	machines      unboundedv1alpha3.MachineList
	index         map[string]int
	recent        string
	patched       []int
	lists, listed int
}

func (c *scheduleCache) Get(_ context.Context, key client.ObjectKey, obj client.Object, _ ...client.GetOption) error {
	cm := c.config[key.Name]
	if cm == nil {
		return fmt.Errorf("unexpected get %s", key.Name)
	}

	cm.DeepCopyInto(obj.(*corev1.ConfigMap))

	return nil
}

func (c *scheduleCache) List(_ context.Context, list client.ObjectList, _ ...client.ListOption) error {
	c.lists++

	switch out := list.(type) {
	case *corev1.NodeList:
		c.nodes.DeepCopyInto(out)
	case *unboundedv1alpha3.MachineList:
		c.machines.DeepCopyInto(out)
		c.listed += len(out.Items)

		// On the next pass, reflect a completed no-update check at a newer
		// resourceVersion so the scheduler sees the slot as free again.
		for _, i := range c.patched {
			out.Items[i].ResourceVersion = "2"
			out.Items[i].Annotations[names.StateAnnotation] = c.recent
		}
	case *unboundedv1alpha3.MachineOperationList:
		*out = unboundedv1alpha3.MachineOperationList{}
	default:
		return fmt.Errorf("unexpected list %T", list)
	}

	return nil
}

func (c *scheduleCache) Patch(_ context.Context, obj client.Object, patch client.Patch, _ ...client.PatchOption) error {
	if obj.GetResourceVersion() == "2" {
		return fmt.Errorf("scheduled %s again immediately after its check", obj.GetName())
	}

	if _, err := patch.Data(obj); err != nil {
		return err
	}

	c.patched = append(c.patched, c.index[obj.GetName()])

	return nil
}

func newScheduleCache(b testing.TB, size, groups int, limit *intstr.IntOrString, first *State, missing int) *scheduleCache {
	b.Helper()

	c := &scheduleCache{index: make(map[string]int, size)}
	c.machines.Items = make([]unboundedv1alpha3.Machine, size)
	c.nodes.Items = make([]corev1.Node, 0, size-missing)

	var specs []rollout.Spec
	for i := range groups {
		specs = append(specs, testPolicy(fmt.Sprintf("policy-%d", i), limit))
	}

	cm := policyConfig(b, specs...)
	control := testControl(b, true, []rollout.Source{{NebraskaURL: specs[0].NebraskaURL, AppID: aclApp}})
	c.config = map[string]*corev1.ConfigMap{cm.Name: cm, control.Name: control}
	recent, err := (State{Phase: PhaseIdle, Policy: specs[0].Name, LastCheck: start, Since: start}).Marshal()
	require.NoError(b, err)

	c.recent = recent

	// Keep candidate order reproducible without giving the sort ordered input.
	for i, id := range rand.New(rand.NewPCG(1, 2)).Perm(size) {
		name := fmt.Sprintf("acl-%05d", id)
		policyName := specs[i%groups].Name
		labels := map[string]string{names.ManagedLabel: "true", names.PolicyLabel: policyName}

		state := State{Phase: PhaseIdle, LastCheck: start.Add(-2 * time.Hour)}
		if i == 0 && first != nil {
			state = *first
		}

		state.Policy = policyName
		if state.outstanding() {
			state.Admission = &admission{Revision: "recorded"}
			state.Timing = timingFor(specs[0].Settings())
		}

		value, err := state.Marshal()
		require.NoError(b, err)

		c.index[name] = i
		c.machines.Items[i] = unboundedv1alpha3.Machine{
			ObjectMeta: metav1.ObjectMeta{Name: name, ResourceVersion: "1", Labels: labels, Annotations: map[string]string{names.StateAnnotation: value}},
			Spec:       unboundedv1alpha3.MachineSpec{Kubernetes: &unboundedv1alpha3.KubernetesSpec{NodeLabels: labels}},
		}

		if i < missing {
			continue
		}

		info, err := identity.NewAgentInfo(fmt.Sprintf("%032x", id+1), running)
		require.NoError(b, err)
		agent, err := info.Marshal()
		require.NoError(b, err)

		nodeLabels := maps.Clone(labels)
		nodeLabels[corev1.LabelArchStable] = "amd64"

		c.nodes.Items = append(c.nodes.Items, corev1.Node{
			ObjectMeta: metav1.ObjectMeta{Name: name, Labels: nodeLabels, Annotations: map[string]string{names.AgentInfoAnnotation: agent}},
			Status:     corev1.NodeStatus{Conditions: []corev1.NodeCondition{{Type: corev1.NodeReady, Status: corev1.ConditionTrue}}},
		})
	}

	return c
}
