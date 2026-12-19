// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package centerpivot

import (
	"encoding/json"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/operatorapi"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
)

func TestShutdownAcrossOperatorRestarts(t *testing.T) {
	t.Parallel()

	now := time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC)
	ctl, err := json.Marshal(operatorapi.Control{ShutdownSince: now})
	require.NoError(t, err)

	cm := &corev1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: component.DefaultNamespace, Labels: map[string]string{ownerLabel: operatorOwner}}, Data: map[string]string{operatorapi.ControlKey: string(ctl)}}
	env := testEnv(t, cm)
	enabled := []unboundedv1alpha3.Site{site("edge", true)}
	run := func(sites []unboundedv1alpha3.Site) *component.Plan {
		t.Helper()

		c := Component{now: func() time.Time { return now }}
		plan, res, err := c.Plan(t.Context(), env, sites)
		require.NoError(t, err)
		_, err = plan.ExecutionOrder()
		require.NoError(t, err)

		if len(sites) == 0 {
			assert.Equal(t, "ShuttingDown", res.Reason)
			assert.Positive(t, res.RequeueAfter)
		}

		return plan
	}

	initial := run(nil)
	for _, operation := range initial.Operations {
		require.Equal(t, component.OpApply, operation.Kind)

		if operation.Object.GetKind() != "ConfigMap" {
			require.NoError(t, env.Client.Create(t.Context(), operation.Object.DeepCopy()))
		}
	}

	now = now.Add(shutdownFence)
	pod := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "still-running", Namespace: env.Namespace}, Spec: corev1.PodSpec{ServiceAccountName: name}}
	require.NoError(t, env.Client.Create(t.Context(), pod))

	first := run(nil)
	require.NotEmpty(t, first.Operations)

	for _, operation := range first.Operations {
		require.Equal(t, component.OpDelete, operation.Kind)
		assert.Contains(t, []string{"Deployment", "DaemonSet", "ClusterRoleBinding", "RoleBinding"}, operation.Object.GetKind())
		require.NoError(t, env.Client.Delete(t.Context(), operation.Object))
	}

	assert.Empty(t, run(nil).Operations, "admission remains until the last writer exits")

	for _, operation := range run(enabled).Operations {
		assert.Equal(t, component.OpApply, operation.Kind, "re-enabling restores the installation")
	}

	require.NoError(t, env.Client.Delete(t.Context(), pod))

	rest := run(nil)
	require.NotEmpty(t, rest.Operations)

	for _, operation := range rest.Operations {
		assert.Equal(t, component.OpDelete, operation.Kind)
		assert.NotEqual(t, "ConfigMap", operation.Object.GetKind())
		assert.NotEqual(t, operatorapi.StateProtection, operation.Object.GetName())
		require.NoError(t, env.Client.Delete(t.Context(), operation.Object))
	}

	last := run(nil)
	order, err := last.ExecutionOrder()
	require.NoError(t, err)
	assert.True(t, strings.HasSuffix(strings.TrimSpace(order), "ConfigMap/"+env.Namespace+"/centerpivot"), order)
	require.Len(t, last.Operations, 3)
	assert.Len(t, last.Operations[0].DependsOn, 2)

	for _, op := range last.Operations[1:] {
		assert.Equal(t, operatorapi.StateProtection, op.Object.GetName())
		assert.Equal(t, component.OpApply, op.Kind)
	}

	assert.Equal(t, name, last.Operations[0].Object.GetName())
	assert.Equal(t, "ConfigMap", last.Operations[0].Object.GetKind())

	for _, operation := range initial.Operations {
		if operation.Object.GetName() == operatorapi.StateProtection {
			obj := &unstructured.Unstructured{}
			obj.SetGroupVersionKind(operation.Object.GroupVersionKind())
			require.NoError(t, env.Client.Get(t.Context(), client.ObjectKeyFromObject(operation.Object), obj))
		}
	}

	require.NoError(t, env.Client.Get(t.Context(), client.ObjectKey{Namespace: env.Namespace, Name: operatorapi.PolicyConfigMap}, &corev1.ConfigMap{}))
}

func TestReleaseDiagnosticsOnlyAfterOtherBlockersClear(t *testing.T) {
	t.Parallel()

	now := time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC)

	c := Component{now: func() time.Time { return now }}
	for _, active := range []bool{true, false} {
		control, err := json.Marshal(operatorapi.Control{ShutdownSince: now.Add(-shutdownFence)})
		require.NoError(t, err)

		cm := &corev1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: component.DefaultNamespace, Labels: map[string]string{ownerLabel: operatorOwner}}, Data: map[string]string{operatorapi.ControlKey: string(control)}}
		node := &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "worker", Annotations: map[string]string{"centerpivot.unbounded-cloud.io/scale-down-disabled": "true"}}}
		m := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "worker", Annotations: map[string]string{operatorapi.StateAnnotation: `{"phase":"Held","policy":"workers","admission":{"revision":"v"},"timing":{"update":10}}`}}}

		other := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "other"}}
		if active {
			other.Finalizers = []string{operatorapi.GrantFinalizer}
		}

		env := testEnv(t, cm, m, node, other)
		plan, _, err := c.Plan(t.Context(), env, nil)
		require.NoError(t, err)

		found := false

		for _, op := range plan.Operations {
			if op.Object.GetKind() == "ConfigMap" {
				found = true
				raw, _, err := unstructured.NestedString(op.Object.Object, "data", operatorapi.ControlKey)
				require.NoError(t, err)
				got, err := operatorapi.ReadControl(raw)
				require.NoError(t, err)
				assert.Equal(t, !active, got.ReleaseDiagnostics)
			}
		}

		require.True(t, found)
	}
}

func TestShutdownChecksBothSides(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		state                             string
		finalizer, marker, taint, request bool
		reason                            string
	}{
		{state: "{", reason: "unreadable"},
		{state: `{"phase":"Held","heldApp":"os"}`, reason: "application hold"},
		{state: `{"phase":"Idle","workloads":[{}]}`, reason: "workload recovery"},
		{state: `{"phase":"Held","lateReport":{}}`, reason: "uncertain reboot"},
		{state: `{"phase":"Held","keepSlot":true}`, reason: "retained slot"},
		{state: `{"phase":"Idle","endGrant":{}}`, reason: "grant"},
		{state: `{"phase":"Idle","confirm":{}}`, reason: "grant"},
		{state: `{"phase":"Idle","grant":{}}`, reason: "grant"},
		{state: `{"phase":"Checking"}`, reason: "Checking"},
		{state: `{"phase":"Held","keepTaint":true}`, reason: "retained slot"},
		{state: `{"phase":"Held"}`, reason: "unreadable"},
		{state: `{"phase":"Unknown"}`, reason: "unreadable"},
		{state: `{"phase":"Finalizing"}`, reason: "Finalizing"},
		{finalizer: true, reason: "finalizer"},
		{marker: true, reason: "autoscaler protection"},
		{taint: true, reason: "updating taint"},
		{request: true, reason: "update request"},
		{state: `{"phase":"Held","policy":"workers","admission":{"revision":"v"},"timing":{"update":10}}`},
	} {
		t.Run(tc.reason, func(t *testing.T) {
			t.Parallel()

			m := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Name: "worker"}}
			if tc.state != "" {
				m.Annotations = map[string]string{operatorapi.StateAnnotation: tc.state}
			}

			if tc.finalizer {
				m.Finalizers = []string{operatorapi.GrantFinalizer}
			}

			n := &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "worker", Annotations: map[string]string{"karpenter.sh/do-not-disrupt": "true"}}}
			if tc.marker {
				n.Annotations["centerpivot.unbounded-cloud.io/do-not-disrupt"] = "true"
			}

			if tc.taint {
				n.Spec.Taints = []corev1.Taint{{Key: "centerpivot.unbounded-cloud.io/updating"}}
			}

			if tc.request {
				n.Annotations["centerpivot.unbounded-cloud.io/update-request"] = "pending"
			}

			b, err := inspect(t.Context(), testEnv(t, m, n).LiveReader())
			require.NoError(t, err)

			if tc.reason == "" {
				assert.Empty(t, b.first)
			} else {
				assert.Equal(t, 1, b.counts[tc.reason])
			}
		})
	}
}
