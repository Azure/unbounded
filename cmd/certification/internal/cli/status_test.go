// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/cli-runtime/pkg/genericclioptions"
	dynamicfake "k8s.io/client-go/dynamic/fake"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

func TestRunStatusFormatsRuns(t *testing.T) {
	t.Parallel()

	run := &certv1.CertificationRun{
		TypeMeta:   metav1.TypeMeta{APIVersion: certv1.GroupVersion.String(), Kind: "CertificationRun"},
		ObjectMeta: metav1.ObjectMeta{Name: "worker-0-gpu-v1", Namespace: "certification"},
		Spec: certv1.CertificationRunSpec{
			SuiteName:    "gpu-v1",
			Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "u0"}},
			Suite: certv1.CertificationSuiteSpec{
				Stages: []certv1.CertificationStage{
					{Name: "s1", Image: "img", Command: []string{"true"}},
					{Name: "s2", Image: "img", Command: []string{"true"}},
				},
			},
		},
		Status: certv1.CertificationRunStatus{
			Phase: certv1.RunPhaseRunning,
			Stages: []certv1.StageStatus{
				{Name: "s1", Phase: certv1.StagePhaseSucceeded, Verdict: certv1.StageVerdictPass},
				{Name: "s2", Phase: certv1.StagePhaseRunning},
			},
		},
	}
	raw, _ := runtime.DefaultUnstructuredConverter.ToUnstructured(run)
	client := dynamicfake.NewSimpleDynamicClientWithCustomListKinds(
		runtime.NewScheme(),
		map[schema.GroupVersionResource]string{certificationRunResource: "CertificationRunList"},
		&unstructured.Unstructured{Object: raw},
	)

	var out bytes.Buffer
	if err := runStatus(context.Background(), client, "certification", &out); err != nil {
		t.Fatal(err)
	}

	for _, want := range []string{"TYPE", "GROUP", "worker-0-gpu-v1", "gpu-v1", "single-node", "worker-0", "Running", "1/2"} {
		if !strings.Contains(out.String(), want) {
			t.Fatalf("status output missing %q:\n%s", want, out.String())
		}
	}

	// Verify multi-node bisected run shows type with bisect depth and topology group.
	mnRun := &certv1.CertificationRun{
		TypeMeta:   metav1.TypeMeta{APIVersion: certv1.GroupVersion.String(), Kind: "CertificationRun"},
		ObjectMeta: metav1.ObjectMeta{Name: "fabric-run-b1", Namespace: "certification"},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "fabric-v1", CertificationType: certv1.CertificationTypeMultiNode,
			TopologyGroup: "rack-01", BisectDepth: 1,
			Participants: []certv1.Participant{
				{Index: 0, NodeName: "n1", NodeUID: "u1"},
				{Index: 1, NodeName: "n2", NodeUID: "u2"},
			},
			Suite: certv1.CertificationSuiteSpec{Stages: []certv1.CertificationStage{{Name: "s1", Image: "img", Command: []string{"true"}}}},
		},
		Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseSucceeded, Stages: []certv1.StageStatus{{Name: "s1", Phase: certv1.StagePhaseSucceeded, Verdict: certv1.StageVerdictPass}}},
	}
	mnRaw, _ := runtime.DefaultUnstructuredConverter.ToUnstructured(mnRun)
	mnClient := dynamicfake.NewSimpleDynamicClientWithCustomListKinds(
		runtime.NewScheme(),
		map[schema.GroupVersionResource]string{certificationRunResource: "CertificationRunList"},
		&unstructured.Unstructured{Object: mnRaw},
	)

	out.Reset()

	if err := runStatus(context.Background(), mnClient, "certification", &out); err != nil {
		t.Fatal(err)
	}

	for _, want := range []string{"multi-node(b1)", "rack-01", "n1+1", "1/1"} {
		if !strings.Contains(out.String(), want) {
			t.Fatalf("multi-node status output missing %q:\n%s", want, out.String())
		}
	}
}

func TestRunStatusPassCountPrecedenceSortTieBreakAndFutureAge(t *testing.T) {
	t.Parallel()

	future := metav1.NewTime(time.Now().Add(10 * time.Minute))

	mkRun := func(name string, stages []certv1.StageStatus) *unstructured.Unstructured {
		r := &certv1.CertificationRun{
			TypeMeta:   metav1.TypeMeta{APIVersion: certv1.GroupVersion.String(), Kind: "CertificationRun"},
			ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: "certification", CreationTimestamp: future},
			Spec: certv1.CertificationRunSpec{
				SuiteName:    "s1",
				Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "u0"}},
				Suite: certv1.CertificationSuiteSpec{
					Stages: []certv1.CertificationStage{
						{Name: "a", Image: "img", Command: []string{"true"}},
						{Name: "b", Image: "img", Command: []string{"true"}},
					},
				},
			},
			Status: certv1.CertificationRunStatus{
				Phase:  certv1.RunPhaseFailed,
				Stages: stages,
			},
		}
		raw, _ := runtime.DefaultUnstructuredConverter.ToUnstructured(r)

		return &unstructured.Unstructured{Object: raw}
	}

	// Stage a has Phase=Succeeded but Verdict=Fail -> must NOT count as passed!
	runB := mkRun("run-b", []certv1.StageStatus{
		{Name: "a", Phase: certv1.StagePhaseSucceeded, Verdict: certv1.StageVerdictFail},
		{Name: "b", Phase: certv1.StagePhaseSucceeded, Verdict: certv1.StageVerdictPass},
	})
	runA := mkRun("run-a", []certv1.StageStatus{
		{Name: "a", Phase: certv1.StagePhaseSucceeded},
	})

	client := dynamicfake.NewSimpleDynamicClientWithCustomListKinds(
		runtime.NewScheme(),
		map[schema.GroupVersionResource]string{certificationRunResource: "CertificationRunList"},
		runB, runA,
	)

	var out bytes.Buffer
	if err := runStatus(context.Background(), client, "certification", &out); err != nil {
		t.Fatal(err)
	}

	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 3 {
		t.Fatalf("expected 3 lines, got:\n%s", out.String())
	}
	// Tie-break by Name ascending: run-a before run-b.
	if !strings.HasPrefix(lines[1], "run-a") || !strings.HasPrefix(lines[2], "run-b") {
		t.Fatalf("expected deterministic tie-break sort (run-a before run-b):\n%s", out.String())
	}
	// run-b should report 1/2 (not 2/2) and clamped 0s age (not negative).
	if !strings.Contains(lines[2], "1/2") || strings.Contains(lines[2], "-") && strings.Contains(lines[2], "-9m") {
		t.Fatalf("unexpected run-b status line: %s", lines[2])
	}

	if !strings.HasSuffix(strings.TrimSpace(lines[2]), "0s") {
		t.Fatalf("expected future creationTimestamp clamped to 0s, got: %s", lines[2])
	}
}

func TestResolveStatusNamespace(t *testing.T) {
	kubeconfig := filepath.Join(t.TempDir(), "kubeconfig")

	raw := `apiVersion: v1
kind: Config
current-context: ctx-custom
contexts:
  - name: ctx-custom
    context:
      cluster: c
      user: u
      namespace: custom-signal
  - name: ctx-default
    context:
      cluster: c
      user: u
clusters:
  - name: c
    cluster:
      server: https://127.0.0.1:6443
users:
  - name: u
    user: {}
`
	if err := os.WriteFile(kubeconfig, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}

	flags1 := genericclioptions.NewConfigFlags(true)

	flags1.KubeConfig = &kubeconfig
	if got := resolveStatusNamespace(flags1); got != "custom-signal" {
		t.Fatalf("kubeconfig context namespace = %q, want custom-signal", got)
	}

	flags2 := genericclioptions.NewConfigFlags(true)
	flags2.KubeConfig = &kubeconfig
	ctxDefault := "ctx-default"

	flags2.Context = &ctxDefault
	if got := resolveStatusNamespace(flags2); got != "certification" {
		t.Fatalf("unset kubeconfig context namespace = %q, want certification", got)
	}

	flags3 := genericclioptions.NewConfigFlags(true)
	flags3.KubeConfig = &kubeconfig
	explicit := "default"

	flags3.Namespace = &explicit
	if got := resolveStatusNamespace(flags3); got != "default" {
		t.Fatalf("explicit --namespace = %q, want default", got)
	}
}
