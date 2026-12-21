// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/envtest"
)

func TestEnvtestCachePrefillValidation(t *testing.T) {
	assets := os.Getenv("KUBEBUILDER_ASSETS")
	if assets == "" {
		t.Skip("set KUBEBUILDER_ASSETS for real API validation tests")
	}

	environment := &envtest.Environment{BinaryAssetsDirectory: assets, CRDDirectoryPaths: []string{"crd"}, ErrorIfCRDPathMissing: true}
	rc, err := environment.Start()
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, environment.Stop()) })

	scheme := runtime.NewScheme()
	require.NoError(t, corev1.AddToScheme(scheme))
	require.NoError(t, AddToScheme(scheme))
	c, err := client.New(rc, client.Options{Scheme: scheme})
	require.NoError(t, err)

	const ns = "default"

	n := 0
	create := func(spec map[string]any) (string, error) {
		n++
		name := fmt.Sprintf("prefill-%d", n)

		obj := &unstructured.Unstructured{Object: map[string]any{
			"apiVersion": GroupVersion.String(),
			"kind":       "CachePrefill",
			"metadata":   map[string]any{"name": name, "namespace": ns},
		}}
		if spec != nil {
			obj.Object["spec"] = spec
		}

		return name, c.Create(t.Context(), obj)
	}

	maxPrefixes := make([]any, 64)
	for i := range maxPrefixes {
		maxPrefixes[i] = fmt.Sprintf("prefix-%02d/", i)
	}

	tooManyPrefixes := make([]any, 65)
	for i := range tooManyPrefixes {
		tooManyPrefixes[i] = fmt.Sprintf("prefix-%02d/", i)
	}

	valid := map[string]map[string]any{
		"single prefix":      {"cache": "models", "prefixes": []any{"llama/"}},
		"max cache length":   {"cache": strings.Repeat("a", 82), "prefixes": []any{"a"}},
		"max prefix bytes":   {"cache": "models", "prefixes": []any{strings.Repeat("x", 1024)}},
		"max utf8 1024b":     {"cache": "models", "prefixes": []any{strings.Repeat("\u00e9", 512)}},
		"max 64 prefixes":    {"cache": "models", "prefixes": maxPrefixes},
		"special characters": {"cache": "models", "prefixes": []any{"weights/v1+alpha&beta=1/model.safetensors"}},
	}

	for name, spec := range valid {
		t.Run("accepts "+name, func(t *testing.T) {
			_, err := create(spec)
			require.NoError(t, err)
		})
	}

	invalid := map[string]struct {
		spec    map[string]any
		message string
	}{
		"missing spec":          {nil, "spec"},
		"missing cache":         {map[string]any{"prefixes": []any{"a/"}}, "spec.cache"},
		"empty cache":           {map[string]any{"cache": "", "prefixes": []any{"a/"}}, "spec.cache"},
		"cache too long":        {map[string]any{"cache": strings.Repeat("a", 83), "prefixes": []any{"a/"}}, "spec.cache"},
		"missing prefixes":      {map[string]any{"cache": "models"}, "spec.prefixes"},
		"empty prefixes":        {map[string]any{"cache": "models", "prefixes": []any{}}, "spec.prefixes"},
		"too many prefixes":     {map[string]any{"cache": "models", "prefixes": tooManyPrefixes}, "spec.prefixes"},
		"duplicate prefixes":    {map[string]any{"cache": "models", "prefixes": []any{"a/", "a/"}}, "Duplicate value"},
		"empty prefix item":     {map[string]any{"cache": "models", "prefixes": []any{""}}, "spec.prefixes[0]"},
		"ascii prefix too long": {map[string]any{"cache": "models", "prefixes": []any{strings.Repeat("x", 1025)}}, "spec.prefixes[0]"},
		"utf8 prefix > 1024B":   {map[string]any{"cache": "models", "prefixes": []any{strings.Repeat("\u00e9", 513)}}, "1024 UTF-8 bytes"},
	}

	for name, tc := range invalid {
		t.Run("rejects "+name, func(t *testing.T) {
			_, err := create(tc.spec)
			require.True(t, apierrors.IsInvalid(err), "%v", err)
			require.ErrorContains(t, err, tc.message)
		})
	}

	t.Run("spec is immutable while metadata and status remain updatable", func(t *testing.T) {
		name, err := create(map[string]any{"cache": "models", "prefixes": []any{"llama/", "mistral/"}})
		require.NoError(t, err)

		for label, mutate := range map[string]func(*CachePrefill){
			"cache change":  func(p *CachePrefill) { p.Spec.Cache = "other" },
			"prefix change": func(p *CachePrefill) { p.Spec.Prefixes = []KeyPrefix{"llama/"} },
			"prefix add":    func(p *CachePrefill) { p.Spec.Prefixes = []KeyPrefix{"llama/", "mistral/", "qwen/"} },
		} {
			current := &CachePrefill{}
			require.NoError(t, c.Get(t.Context(), client.ObjectKey{Namespace: ns, Name: name}, current))
			mutate(current)
			err := c.Update(t.Context(), current)
			require.True(t, apierrors.IsInvalid(err), "%s: %v", label, err)
			require.ErrorContains(t, err, "spec is immutable")
		}

		// Metadata updates keep working with identical spec.
		current := &CachePrefill{}
		require.NoError(t, c.Get(t.Context(), client.ObjectKey{Namespace: ns, Name: name}, current))
		current.Labels = map[string]string{"team": "ml"}
		require.NoError(t, c.Update(t.Context(), current))

		// Status updates enforce residentBytes <= totalBytes and persist conditions.
		require.NoError(t, c.Get(t.Context(), client.ObjectKey{Namespace: ns, Name: name}, current))
		current.Status = CachePrefillStatus{
			ObservedGeneration: current.Generation,
			Objects:            2,
			TotalBytes:         100,
			ResidentBytes:      200,
		}
		err = c.Status().Update(t.Context(), current)
		require.True(t, apierrors.IsInvalid(err), "%v", err)
		require.ErrorContains(t, err, "residentBytes must not exceed totalBytes")

		require.NoError(t, c.Get(t.Context(), client.ObjectKey{Namespace: ns, Name: name}, current))
		current.Status = CachePrefillStatus{
			ObservedGeneration: current.Generation,
			Objects:            2,
			TotalBytes:         100,
			ResidentBytes:      100,
			Conditions: []metav1.Condition{{
				Type:               CachePrefillConditionReady,
				Status:             metav1.ConditionTrue,
				ObservedGeneration: current.Generation,
				LastTransitionTime: metav1.NewTime(time.Now().UTC().Truncate(time.Second)),
				Reason:             CachePrefillReasonResident,
				Message:            "all objects resident",
			}},
		}
		require.NoError(t, c.Status().Update(t.Context(), current))

		loaded := &CachePrefill{}
		require.NoError(t, c.Get(t.Context(), client.ObjectKey{Namespace: ns, Name: name}, loaded))
		require.Equal(t, int64(2), loaded.Status.Objects)
		require.Equal(t, int64(100), loaded.Status.TotalBytes)
		require.Equal(t, int64(100), loaded.Status.ResidentBytes)
		require.Len(t, loaded.Status.Conditions, 1)
		require.Equal(t, metav1.ConditionTrue, loaded.Status.Conditions[0].Status)
	})
}
