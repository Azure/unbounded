// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	dynamicfake "k8s.io/client-go/dynamic/fake"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

func TestBundledSuitesCompileCleanly(t *testing.T) {
	t.Parallel()

	repoRoot := filepath.Join("..", "..", "..", "..")

	for _, tt := range []struct {
		path       string
		enable     []string
		wantStages int
	}{
		{path: filepath.Join(repoRoot, "deploy/certification/suites/gpu-burnin.yaml"), wantStages: 7},
		{path: filepath.Join(repoRoot, "deploy/certification/suites/gpu-burnin.yaml"), enable: []string{"certification-storage"}, wantStages: 8},
		{path: filepath.Join(repoRoot, "deploy/certification/suites/gpu-recurring.yaml"), wantStages: 2},
		{path: filepath.Join(repoRoot, "deploy/certification/suites/gpu-fabric.yaml"), wantStages: 2},
		{path: filepath.Join(repoRoot, "deploy/certification/suites/gpu-extended.yaml"), wantStages: 20},
		{path: filepath.Join(repoRoot, "deploy/certification/suites/gpu-extended.yaml"), enable: []string{"certification-storage"}, wantStages: 25},
		{path: filepath.Join(repoRoot, "deploy/certification/examples/suite.yaml"), wantStages: 2},
	} {
		cfg, err := loadSuiteConfig(tt.path)
		if err != nil {
			t.Fatalf("load %s: %v", tt.path, err)
		}

		suites, err := compileSuiteConfigs(cfg, filepath.Dir(tt.path), suiteApplyOptions{
			filename: tt.path,
			enable:   tt.enable,
		})
		if err != nil {
			t.Fatalf("compile %s (enable=%v): %v", tt.path, tt.enable, err)
		}

		if len(suites) != 1 || len(suites[0].Spec.Stages) != tt.wantStages {
			t.Fatalf("%s: got %d suites, %d stages, want 1 suite with %d stages", tt.path, len(suites), len(suites[0].Spec.Stages), tt.wantStages)
		}
	}
}

func TestMatrixExpansionAndApplyExport(t *testing.T) {
	t.Parallel()

	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "bench.sh"), []byte("#!/bin/sh\necho ok\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	suiteYAML := `name: matrix-suite-v1
gpus: 8
selector:
  nvidia.com/gpu.present: "true"
stages:
  - name: gemm
    script: bench.sh
    matrix:
      PRECISION: [fp8, bf16]
      gpus: [1, 4]
  - name: summary
    image: nvcr.io/nvidia/pytorch:25.01
    command: ["/bin/true"]
    dependsOn:
      - gemm:Completed
`

	suitePath := filepath.Join(dir, "suite.yaml")
	if err := os.WriteFile(suitePath, []byte(suiteYAML), 0o644); err != nil {
		t.Fatal(err)
	}

	scheme := runtime.NewScheme()
	_ = certv1.AddToScheme(scheme)
	client := dynamicfake.NewSimpleDynamicClientWithCustomListKinds(
		scheme,
		map[schema.GroupVersionResource]string{certificationSuiteResource: "CertificationSuiteList"},
	)

	var out bytes.Buffer
	if err := runSuiteApply(context.Background(), client, suiteApplyOptions{
		filename: suitePath,
		apply:    true,
		registry: "mirror.example.com",
	}, &out); err != nil {
		t.Fatalf("apply: %v", err)
	}

	if !strings.Contains(out.String(), "created") || !strings.Contains(out.String(), "5 stages") {
		t.Fatalf("unexpected apply output:\n%s", out.String())
	}

	var exported, errBuf bytes.Buffer
	if err := runSuiteExport(context.Background(), client, "matrix-suite-v1", "", &exported, &errBuf); err != nil {
		t.Fatalf("export: %v", err)
	}

	if !strings.Contains(exported.String(), "gemm-bf16-4") || !strings.Contains(exported.String(), "mirror.example.com/") {
		t.Fatalf("unexpected export output:\n%s", exported.String())
	}

	if !strings.Contains(errBuf.String(), "--scripts-dir") {
		t.Fatalf("expected stderr warning about --scripts-dir, got %q", errBuf.String())
	}
}

func TestExportApplyRoundTripAndMetadataPreservation(t *testing.T) {
	t.Parallel()

	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "check.sh"), []byte("#!/bin/sh\necho hi\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	suiteYAML := `name: roundtrip-v1
displayName: Round Trip Suite
gpus: 4
selector:
  nvidia.com/gpu.present: "true"
phases:
  - name: diagnostics
    stages:
      - name: inv
        script: check.sh
        timeout: 15m
        resources:
          requests:
            cpu: "2"
          limits:
            cpu: "4"
        security:
          hostNetwork: true
          ipcLock: true
        metrics:
          ecc: Count
          bw: Bandwidth:GB/s
        assertions:
          - name: max-ecc
            metric: ecc
            operator: Maximum
            expected: 0
`

	suitePath := filepath.Join(dir, "suite.yaml")
	if err := os.WriteFile(suitePath, []byte(suiteYAML), 0o644); err != nil {
		t.Fatal(err)
	}

	scheme := runtime.NewScheme()
	_ = certv1.AddToScheme(scheme)
	client := dynamicfake.NewSimpleDynamicClientWithCustomListKinds(
		scheme,
		map[schema.GroupVersionResource]string{certificationSuiteResource: "CertificationSuiteList"},
	)

	var out bytes.Buffer
	if err := runSuiteApply(context.Background(), client, suiteApplyOptions{filename: suitePath, apply: true}, &out); err != nil {
		t.Fatalf("initial apply: %v", err)
	}

	// Add external labels, annotations, and finalizers to verify reconcileSuite preserves them on update.
	live, err := client.Resource(certificationSuiteResource).Get(context.Background(), "roundtrip-v1", metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	live.SetLabels(map[string]string{"owner": "platform"})
	live.SetAnnotations(map[string]string{"note": "keep-me"})
	live.SetFinalizers([]string{"custom/finalizer"})

	if _, err := client.Resource(certificationSuiteResource).Update(context.Background(), live, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}

	// Export with --scripts-dir and re-apply to verify full round-trip fidelity!
	exportDir := t.TempDir()
	exportScripts := filepath.Join(exportDir, "scripts")

	var exported, errBuf bytes.Buffer
	if err := runSuiteExport(context.Background(), client, "roundtrip-v1", exportScripts, &exported, &errBuf); err != nil {
		t.Fatalf("export: %v", err)
	}

	if errBuf.Len() != 0 {
		t.Fatalf("unexpected stderr warning with --scripts-dir: %s", errBuf.String())
	}

	exportedPath := filepath.Join(exportDir, "suite.yaml")
	if err := os.WriteFile(exportedPath, exported.Bytes(), 0o644); err != nil {
		t.Fatal(err)
	}

	// Compile exported suite and compare with original live suite spec.
	origSuite := certv1.CertificationSuite{}
	if err := runtime.DefaultUnstructuredConverter.FromUnstructured(live.Object, &origSuite); err != nil {
		t.Fatal(err)
	}

	reloadedCfg, err := loadSuiteConfig(exportedPath)
	if err != nil {
		t.Fatalf("reload exported suite: %v", err)
	}

	recompiled, err := compileSuiteConfigs(reloadedCfg, exportDir, suiteApplyOptions{filename: exportedPath})
	if err != nil {
		t.Fatalf("recompile exported suite: %v", err)
	}

	if !reflect.DeepEqual(origSuite.Spec, recompiled[0].Spec) {
		t.Fatalf("round-trip spec mismatch:\norig:       %#v\nrecompiled: %#v", origSuite.Spec, recompiled[0].Spec)
	}

	// Update via runSuiteApply and confirm existing labels/annotations/finalizers preserved.
	out.Reset()

	if err := runSuiteApply(context.Background(), client, suiteApplyOptions{filename: exportedPath, apply: true}, &out); err != nil {
		t.Fatalf("re-apply: %v", err)
	}

	updated, err := client.Resource(certificationSuiteResource).Get(context.Background(), "roundtrip-v1", metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	if updated.GetLabels()["owner"] != "platform" || updated.GetAnnotations()["note"] != "keep-me" || len(updated.GetFinalizers()) != 1 {
		t.Fatalf("reconcileSuite wiped metadata: labels=%v annotations=%v finalizers=%v",
			updated.GetLabels(), updated.GetAnnotations(), updated.GetFinalizers())
	}
}

func TestFeatureFilterTransitiveRewiringMatrixAndScriptCollisions(t *testing.T) {
	t.Parallel()

	t.Run("transitive rewiring across disabled stages and error when all filtered", func(t *testing.T) {
		phases := []SuitePhaseConfig{{
			Name: "p",
			Stages: []SuiteStageConfig{
				{Name: "a", Command: []string{"true"}},
				{Name: "b", Command: []string{"true"}, Requires: []string{"feat-x"}, DependsOn: []string{"a"}},
				{Name: "c", Command: []string{"true"}, Requires: []string{"feat-y"}, DependsOn: []string{"b:Completed"}},
				{Name: "d", Command: []string{"true"}, DependsOn: []string{"c", "a:Completed"}},
			},
		}}

		out, err := filterPhasesByFeatures(phases, nil)
		if err != nil {
			t.Fatalf("filterPhasesByFeatures: %v", err)
		}

		if len(out[0].Stages) != 2 {
			t.Fatalf("expected 2 remaining stages, got %d", len(out[0].Stages))
		}

		depsD := out[0].Stages[1].DependsOn
		if len(depsD) != 1 || depsD[0] != "a:Completed" {
			t.Fatalf("expected deduplicated transitive dep [a:Completed], got %v", depsD)
		}

		// All filtered out must error.
		if _, err := filterPhasesByFeatures([]SuitePhaseConfig{{
			Name:   "only",
			Stages: []SuiteStageConfig{{Name: "x", Requires: []string{"missing"}}},
		}}, nil); err == nil {
			t.Fatal("expected error when all stages filtered out")
		}
	})

	t.Run("matrix edge cases and long name bounding", func(t *testing.T) {
		// Case-colliding gpus axes rejected.
		if _, err := expandStageMatrices([]SuitePhaseConfig{{
			Name: "p",
			Stages: []SuiteStageConfig{{
				Name:   "m",
				Matrix: map[string][]any{"gpus": {1}, "GPUs": {2}},
			}},
		}}); err == nil {
			t.Fatal("expected error for case-colliding gpus axes")
		}
		// Nil or duplicate matrix value rejected.
		if _, err := expandStageMatrices([]SuitePhaseConfig{{
			Name:   "p",
			Stages: []SuiteStageConfig{{Name: "m", Matrix: map[string][]any{"A": {nil}}}},
		}}); err == nil {
			t.Fatal("expected error for nil matrix value")
		}

		if _, err := expandStageMatrices([]SuitePhaseConfig{{
			Name:   "p",
			Stages: []SuiteStageConfig{{Name: "m", Matrix: map[string][]any{"A": {"x", "x"}}}},
		}}); err == nil {
			t.Fatal("expected error for duplicate matrix value")
		}
		// Long expanded stage name bounded <= 63 chars.
		longOut, err := expandStageMatrices([]SuitePhaseConfig{{
			Name: "p",
			Stages: []SuiteStageConfig{{
				Name:   strings.Repeat("a", 50),
				Matrix: map[string][]any{"PREC": {"very-long-precision-token-value"}},
			}},
		}})
		if err != nil {
			t.Fatal(err)
		}

		if len(longOut[0].Stages[0].Name) > 63 {
			t.Fatalf("expanded name exceeds 63 chars: %s", longOut[0].Stages[0].Name)
		}
	})

	t.Run("script key sanitization and collision disambiguation", func(t *testing.T) {
		scripts := map[string]string{}
		k1 := allocateScriptKey("dir1/my script (1).py", "print(1)", scripts)

		scripts[k1] = "print(1)"
		if !strings.HasSuffix(k1, ".py") {
			t.Fatalf("expected .py extension preserved, got %q", k1)
		}

		k2 := allocateScriptKey("dir2/my script (1).py", "print(2)", scripts)
		if k2 == k1 || !strings.HasSuffix(k2, ".py") {
			t.Fatalf("expected distinct disambiguated .py key, got k1=%q k2=%q", k1, k2)
		}
	})

	t.Run("validation, gpus=0 override, registry trim, EXPECTED_GPU_COUNT, float64 maxInt64, schema JSON", func(t *testing.T) {
		// Reject both stages and phases.
		_, err := compileSuiteConfigs(&SuiteConfig{
			Name:   "both",
			Stages: []SuiteStageConfig{{Name: "a", Command: []string{"true"}}},
			Phases: []SuitePhaseConfig{{Name: "p", Stages: []SuiteStageConfig{{Name: "b", Command: []string{"true"}}}}},
		}, t.TempDir(), suiteApplyOptions{})
		if err == nil {
			t.Fatal("expected error when both stages and phases specified")
		}

		// Reject whitespace --registry.
		_, err = compileSuiteConfigs(&SuiteConfig{
			Name:   "reg",
			Stages: []SuiteStageConfig{{Name: "a", Command: []string{"true"}}},
		}, t.TempDir(), suiteApplyOptions{registry: "   ", registrySet: true})
		if err == nil {
			t.Fatal("expected error for whitespace --registry")
		}

		// Explicit --gpus 0 overrides suite.yaml gpus: 8; gpus: 4 injects EXPECTED_GPU_COUNT=4.
		cfg := &SuiteConfig{
			Name:   "gpu-check",
			GPUs:   8,
			Stages: []SuiteStageConfig{{Name: "a", Command: []string{"true"}}},
		}

		sZero, err := compileSuiteConfigs(cfg, t.TempDir(), suiteApplyOptions{gpus: 0, gpusSet: true})
		if err != nil {
			t.Fatal(err)
		}

		if _, hasGPU := sZero[0].Spec.Stages[0].Resources.Limits["nvidia.com/gpu"]; hasGPU {
			t.Fatal("expected --gpus 0 to override suite gpus: 8")
		}

		sFour, err := compileSuiteConfigs(cfg, t.TempDir(), suiteApplyOptions{gpus: 4, gpusSet: true})
		if err != nil {
			t.Fatal(err)
		}

		if sFour[0].Spec.Stages[0].Env["EXPECTED_GPU_COUNT"] != "4" {
			t.Fatalf("expected EXPECTED_GPU_COUNT=4, got %v", sFour[0].Spec.Stages[0].Env)
		}

		// --queue and --priority-class override Kueue config cleanly.
		sKueue, err := compileSuiteConfigs(cfg, t.TempDir(), suiteApplyOptions{
			queue: "gpu-queue", queueSet: true, priorityClass: "high-priority", priorityClassSet: true,
		})
		if err != nil {
			t.Fatal(err)
		}

		if sKueue[0].Spec.Kueue == nil || sKueue[0].Spec.Kueue.LocalQueue != "gpu-queue" || sKueue[0].Spec.Kueue.WorkloadPriorityClass != "high-priority" {
			t.Fatalf("unexpected Kueue override: %+v", sKueue[0].Spec.Kueue)
		}

		// plainToTypedValue float64(math.MaxInt64) must NOT overflow to math.MinInt64.
		tv, err := plainToTypedValue(float64(math.MaxInt64))
		if err != nil {
			t.Fatal(err)
		}

		if tv.Type == certv1.TypedValueTypeInteger && *tv.IntegerValue < 0 {
			t.Fatalf("float64(MaxInt64) overflowed to negative integer %d", *tv.IntegerValue)
		}

		// Schema is valid JSON containing $defs and topology.
		var parsed map[string]any
		if err := json.Unmarshal([]byte(suiteConfigJSONSchema), &parsed); err != nil {
			t.Fatalf("invalid suiteConfigJSONSchema JSON: %v", err)
		}

		defs, ok := parsed["$defs"].(map[string]any)
		if !ok || defs["topology"] == nil {
			t.Fatal("suiteConfigJSONSchema missing $defs.topology")
		}

		// Topology compile & export round-trip.
		reqNode := true
		topoCfg := &SuiteConfig{
			Name: "fabric-v1",
			Topology: &SuiteTopologyConfig{
				LabelKey:                 "unbounded-cloud.io/topology-group",
				MinParticipants:          2,
				MaxParticipants:          18,
				SettleWindow:             "90s",
				MaxWaitWindow:            "10m",
				RequireNodeCertification: &reqNode,
				ContinuousFabricPolicy:   "IdleAnchor",
				MinAnchors:               1,
				FailureIsolation:         "Bisect",
				MaxBisectDepth:           4,
			},
			Stages: []SuiteStageConfig{{Name: "check", Command: []string{"true"}}},
		}

		topoSuites, err := compileSuiteConfigs(topoCfg, t.TempDir(), suiteApplyOptions{})
		if err != nil {
			t.Fatalf("compile topology suite: %v", err)
		}

		exp := exportTopologyConfig(topoSuites[0].Spec.Topology)
		if exp == nil || exp.LabelKey != "unbounded-cloud.io/topology-group" || exp.MaxParticipants != 18 || exp.SettleWindow != "1m30s" || exp.FailureIsolation != "Bisect" {
			t.Fatalf("unexpected exported topology: %+v", exp)
		}
	})

	t.Run("audit regressions: matrix condition/non-matrix isolation, feature order-independence, 0s TTL, empty kueue, long ext", func(t *testing.T) {
		// Matrix dedup preserves stricter Succeeded regardless of order, and does NOT silently dedup non-matrix deps.
		matPhases := []SuitePhaseConfig{{
			Name: "p",
			Stages: []SuiteStageConfig{
				{Name: "plain", Command: []string{"true"}},
				{Name: "m", Command: []string{"true"}, Matrix: map[string][]any{" A ": {"1", "2"}}},
				{Name: "after", Command: []string{"true"}, DependsOn: []string{"m:Completed", "m"}},
			},
		}}

		expanded, err := expandStageMatrices(matPhases)
		if err != nil {
			t.Fatalf("expandStageMatrices: %v", err)
		}

		if got := expanded[0].Stages[3].DependsOn; !reflect.DeepEqual(got, []string{"m-1", "m-2"}) {
			t.Fatalf("expected stricter Succeeded deps [m-1 m-2], got %v", got)
		}

		if expanded[0].Stages[1].Env["A"] != "1" {
			t.Fatalf("expected trimmed matrix axis key 'A', got %v", expanded[0].Stages[1].Env)
		}
		// Non-matrix duplicate dep must NOT be silently dropped during matrix expansion.
		dupNonMatrix := []SuitePhaseConfig{{
			Name: "p",
			Stages: []SuiteStageConfig{
				{Name: "plain", Command: []string{"true"}},
				{Name: "m", Command: []string{"true"}, Matrix: map[string][]any{"A": {"1"}}},
				{Name: "bad", Command: []string{"true"}, DependsOn: []string{"plain", "plain"}},
			},
		}}

		expDup, err := expandStageMatrices(dupNonMatrix)
		if err != nil {
			t.Fatal(err)
		}

		if len(expDup[0].Stages[2].DependsOn) != 2 {
			t.Fatalf("non-matrix duplicate dep was silently dropped: %v", expDup[0].Stages[2].DependsOn)
		}
		// Non-scalar matrix value rejected.
		if _, err := expandStageMatrices([]SuitePhaseConfig{{
			Name:   "p",
			Stages: []SuiteStageConfig{{Name: "m", Matrix: map[string][]any{"A": {map[string]any{"k": "v"}}}}},
		}}); err == nil {
			t.Fatal("expected error for map matrix value")
		}

		// filterPhasesByFeatures is order-independent when two disabled paths have Completed vs Succeeded.
		mkOrder := func(deps []string) []SuitePhaseConfig {
			return []SuitePhaseConfig{{
				Name: "p",
				Stages: []SuiteStageConfig{
					{Name: "a", Command: []string{"true"}},
					{Name: "b", Command: []string{"true"}, Requires: []string{"off"}, DependsOn: []string{"a:Completed"}},
					{Name: "c", Command: []string{"true"}, Requires: []string{"off"}, DependsOn: []string{"a"}},
					{Name: "d", Command: []string{"true"}, DependsOn: deps},
				},
			}}
		}
		o1, err1 := filterPhasesByFeatures(mkOrder([]string{"b", "c"}), nil)

		o2, err2 := filterPhasesByFeatures(mkOrder([]string{"c", "b"}), nil)
		if err1 != nil || err2 != nil || !reflect.DeepEqual(o1[0].Stages[1].DependsOn, []string{"a"}) || !reflect.DeepEqual(o2[0].Stages[1].DependsOn, []string{"a"}) {
			t.Fatalf("expected order-independent [a], got o1=%v (%v) o2=%v (%v)", o1[0].Stages[1].DependsOn, err1, o2[0].Stages[1].DependsOn, err2)
		}

		// completedRunTTL: 0s allowed for export -> apply round-trip.
		suites0, err := compileSuiteConfigs(&SuiteConfig{
			Name:            "ttl-zero",
			CompletedRunTTL: "0s",
			Stages:          []SuiteStageConfig{{Name: "a", Command: []string{"true"}}},
		}, t.TempDir(), suiteApplyOptions{})
		if err != nil || suites0[0].Spec.Retention == nil || suites0[0].Spec.Retention.CompletedRunTTL.Duration != 0 {
			t.Fatalf("expected completedRunTTL: 0s compiled cleanly, got err=%v suites=%#v", err, suites0)
		}

		// Empty kueue.localQueue rejected instead of silently dropped.
		if _, err := compileSuiteConfigs(&SuiteConfig{
			Name:   "bad-kueue",
			Kueue:  &SuiteKueueConfig{LocalQueue: "   "},
			Stages: []SuiteStageConfig{{Name: "a", Command: []string{"true"}}},
		}, t.TempDir(), suiteApplyOptions{}); err == nil {
			t.Fatal("expected error for empty kueue.localQueue")
		}

		// >253-byte extension clamped to valid ConfigMap key <= 253 bytes.
		longKey := allocateScriptKey("run."+strings.Repeat("x", 300), "echo hi", map[string]string{})
		if len(longKey) > 253 {
			t.Fatalf("allocateScriptKey exceeded 253 bytes: len=%d", len(longKey))
		}
	})
}
