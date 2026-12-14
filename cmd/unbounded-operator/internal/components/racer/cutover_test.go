// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
)

func cutoverDaemonSet(epoch string, generation, observed int64) *appsv1.DaemonSet {
	ds := &appsv1.DaemonSet{
		ObjectMeta: metav1.ObjectMeta{Name: dataplaneName, UID: "ds", Generation: generation},
		Status:     appsv1.DaemonSetStatus{ObservedGeneration: observed},
	}
	if epoch != "" {
		ds.Spec.Template.Annotations = map[string]string{protocolEpochAnnotation: epoch}
	}

	return ds
}

func cutoverPod(name, epoch string, owner types.UID) corev1.Pod {
	pod := corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: "unbounded-system", Labels: workload.Labels()}}
	if epoch != "" {
		pod.Annotations = map[string]string{protocolEpochAnnotation: epoch}
	}

	if owner != "" {
		pod.OwnerReferences = []metav1.OwnerReference{{APIVersion: "apps/v1", Kind: "DaemonSet", Name: dataplaneName, UID: owner, Controller: ptr.To(true)}}
	}

	return pod
}

func names(pods []corev1.Pod) []string {
	out := []string{}
	for _, p := range pods {
		out = append(out, p.Name)
	}

	return out
}

func TestPlanCutoverPods(t *testing.T) {
	terminating := cutoverPod("old-terminating", "", "ds")
	terminating.DeletionTimestamp = ptr.To(metav1.Now())

	mixed := []corev1.Pod{
		cutoverPod("old-b", "", "ds"),
		cutoverPod("new", protocolEpoch, "ds"),
		cutoverPod("old-a", "0", "ds"),
		cutoverPod("foreign", "", "other"),
		cutoverPod("orphan", "", ""),
		terminating,
	}

	for _, tc := range []struct {
		name    string
		ds      *appsv1.DaemonSet
		pods    []corev1.Pod
		remove  []string
		pending bool
	}{
		{name: "no daemonset", ds: nil, pods: mixed, remove: []string{}},
		{name: "template without epoch waits", ds: cutoverDaemonSet("", 2, 2), pods: mixed, remove: []string{}, pending: true},
		{name: "template of another epoch waits", ds: cutoverDaemonSet("0", 2, 2), pods: mixed, remove: []string{}, pending: true},
		{name: "unobserved template waits", ds: cutoverDaemonSet(protocolEpoch, 3, 2), pods: mixed, remove: []string{}, pending: true},
		{name: "mixed epochs replace all old pods at once", ds: cutoverDaemonSet(protocolEpoch, 3, 3), pods: mixed, remove: []string{"old-a", "old-b"}, pending: true},
		{name: "all current", ds: cutoverDaemonSet(protocolEpoch, 3, 3), pods: []corev1.Pod{cutoverPod("new", protocolEpoch, "ds"), terminating}, remove: []string{}},
		{name: "no pods", ds: cutoverDaemonSet(protocolEpoch, 1, 1), remove: []string{}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := planCutoverPods(tc.ds, tc.pods)
			require.Equal(t, tc.remove, names(got.remove))
			require.Equal(t, tc.pending, got.pending)
		})
	}

	deleting := cutoverDaemonSet(protocolEpoch, 1, 1)
	deleting.DeletionTimestamp = ptr.To(metav1.Now())
	require.Equal(t, cutoverPlan{}, planCutoverPods(deleting, mixed))
}

func podDeletes(plan *component.Plan) []string {
	out := []string{}

	for _, op := range plan.Operations {
		if op.Kind == component.OpDelete && op.Object.GetKind() == "Pod" {
			out = append(out, op.Object.GetName())
		}
	}

	return out
}

// An installation whose Pods predate the protocol epoch is cut over: the
// template carries the epoch, then every older Pod is deleted in one pass.
// Each pass decides from live objects only, so a pass that stops partway (an
// operator restart, a lost leader election, a failed delete) is finished by
// the next one, and the hourly resync returns once no older Pod remains.
func TestCutoverReplacesOlderEpochPods(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	ds := liveDataplane(t, env)
	require.Equal(t, protocolEpoch, ds.Spec.Template.Annotations[protocolEpochAnnotation])

	// The DaemonSet controller has not observed the template yet.
	ds.Status.ObservedGeneration = ds.Generation - 1
	require.NoError(t, env.Client.Status().Update(t.Context(), ds))

	ds = liveDataplane(t, env)
	for _, p := range []corev1.Pod{
		cutoverPod("racer-old1", "", ds.UID),
		cutoverPod("racer-old2", "", ds.UID),
		cutoverPod("racer-old3", "", ds.UID),
		cutoverPod("racer-new1", protocolEpoch, ds.UID),
		cutoverPod("unrelated", "", "someone-else"),
	} {
		p.Namespace = env.Namespace
		require.NoError(t, env.Client.Create(t.Context(), &p))
	}

	plan, result := planResult(t, env)
	require.Empty(t, podDeletes(plan))
	require.Equal(t, pendingRequeue, result.RequeueAfter)
	require.Contains(t, result.Message, "earlier protocol epoch")

	ds = liveDataplane(t, env)
	ds.Status.ObservedGeneration = ds.Generation
	require.NoError(t, env.Client.Status().Update(t.Context(), ds))

	plan, result = planResult(t, env)
	require.Equal(t, []string{"racer-old1", "racer-old2", "racer-old3"}, podDeletes(plan))
	require.Equal(t, pendingRequeue, result.RequeueAfter)

	// Only one delete lands before the operator restarts.
	require.NoError(t, env.Client.Delete(t.Context(), &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "racer-old1", Namespace: env.Namespace}}))

	plan, _ = planResult(t, env)
	require.Equal(t, []string{"racer-old2", "racer-old3"}, podDeletes(plan))
	persist(t, env, plan)

	pods := &corev1.PodList{}
	require.NoError(t, env.Client.List(t.Context(), pods, client.InNamespace(env.Namespace)))
	require.ElementsMatch(t, []string{"racer-new1", "unrelated"}, names(pods.Items))

	plan, result = planResult(t, env)
	require.Empty(t, podDeletes(plan))
	require.Equal(t, time.Hour, result.RequeueAfter)
}

// A same-epoch upgrade keeps the rolling update: no Pod is deleted, even
// when the template changes for another reason.
func TestSameEpochKeepsRollingUpdate(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	ds := liveDataplane(t, env)
	ds.Status.ObservedGeneration = ds.Generation
	require.NoError(t, env.Client.Status().Update(t.Context(), ds))

	ds = liveDataplane(t, env)
	for _, p := range []corev1.Pod{cutoverPod("racer-a", protocolEpoch, ds.UID), cutoverPod("racer-b", protocolEpoch, ds.UID)} {
		p.Namespace = env.Namespace
		require.NoError(t, env.Client.Create(t.Context(), &p))
	}

	plan, result := planResult(t, env)
	require.Empty(t, podDeletes(plan))
	require.Equal(t, time.Hour, result.RequeueAfter)

	op := dataplaneOp(t, plan)
	strategy, _, _ := unstructured.NestedString(op.Object.Object, "spec", "updateStrategy", "type")
	require.Equal(t, string(appsv1.RollingUpdateDaemonSetStrategyType), strategy)
}
