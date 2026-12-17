// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
)

func TestCachePrefillRegistrationJSONAndDeepCopy(t *testing.T) {
	scheme := runtime.NewScheme()
	require.NoError(t, AddToScheme(scheme))

	for kind, expected := range map[string]runtime.Object{
		"CachePrefill":     &CachePrefill{},
		"CachePrefillList": &CachePrefillList{},
	} {
		object, err := scheme.New(GroupVersion.WithKind(kind))
		require.NoError(t, err)
		require.IsType(t, expected, object)
	}

	now := metav1.NewTime(time.Unix(1_700_000_000, 0).Local())
	prefill := &CachePrefill{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "weights",
			Namespace: "workloads",
			Labels:    map[string]string{"app": "inference"},
		},
		Spec: CachePrefillSpec{
			Cache:    "models",
			Prefixes: []KeyPrefix{"llama/", "mistral/"},
		},
	}

	data, err := json.Marshal(prefill)
	require.NoError(t, err)

	var raw map[string]any
	require.NoError(t, json.Unmarshal(data, &raw))
	require.NotContains(t, raw, "status")

	prefill.Status = CachePrefillStatus{
		ObservedGeneration: 1,
		Objects:            4,
		TotalBytes:         1024,
		ResidentBytes:      512,
		Conditions: []metav1.Condition{{
			Type:               CachePrefillConditionReady,
			Status:             metav1.ConditionFalse,
			ObservedGeneration: 1,
			LastTransitionTime: now,
			Reason:             CachePrefillReasonFilling,
			Message:            "filling pages",
		}},
	}

	data, err = json.Marshal(prefill)
	require.NoError(t, err)

	decoded := &CachePrefill{}
	require.NoError(t, json.Unmarshal(data, decoded))
	require.Equal(t, prefill, decoded)

	copied := prefill.DeepCopy()
	copied.Labels["app"] = "changed"
	copied.Spec.Prefixes[0] = "other/"
	copied.Status.Conditions[0].Reason = CachePrefillReasonResident

	require.Equal(t, "inference", prefill.Labels["app"])
	require.Equal(t, KeyPrefix("llama/"), prefill.Spec.Prefixes[0])
	require.Equal(t, CachePrefillReasonFilling, prefill.Status.Conditions[0].Reason)

	list := &CachePrefillList{Items: []CachePrefill{*prefill}}
	listCopy := list.DeepCopy()
	listCopy.Items[0].Spec.Prefixes[1] = "mutated/"
	require.Equal(t, KeyPrefix("mistral/"), list.Items[0].Spec.Prefixes[1])
}
