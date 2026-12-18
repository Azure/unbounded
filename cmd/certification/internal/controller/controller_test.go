// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/base64"
	"encoding/json"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

func newTestScheme(t *testing.T) *runtime.Scheme {
	t.Helper()

	s := runtime.NewScheme()
	if err := clientgoscheme.AddToScheme(s); err != nil {
		t.Fatal(err)
	}

	if err := certv1.AddToScheme(s); err != nil {
		t.Fatal(err)
	}

	return s
}

func readyNode(name string, uid types.UID, labels map[string]string) *corev1.Node {
	return &corev1.Node{
		ObjectMeta: metav1.ObjectMeta{
			Name:   name,
			UID:    uid,
			Labels: labels,
		},
		Status: corev1.NodeStatus{
			Conditions: []corev1.NodeCondition{{Type: corev1.NodeReady, Status: corev1.ConditionTrue}},
		},
	}
}

func sampleSuite(name string) *certv1.CertificationSuite {
	zero := int64(0)
	pass := "Pass"

	return &certv1.CertificationSuite{
		ObjectMeta: metav1.ObjectMeta{Name: name, Generation: 1},
		Spec: certv1.CertificationSuiteSpec{
			Selector:     metav1.LabelSelector{MatchLabels: map[string]string{"nvidia.com/gpu.present": "true"}},
			Participants: 1,
			Kueue:        &certv1.KueueConfig{LocalQueue: "gpu-cert", WorkloadPriorityClass: "high-priority"},
			Scripts: map[string]string{
				"inv.sh":  "#!/usr/bin/env bash\necho ok\n",
				"nccl.sh": "#!/usr/bin/env bash\necho ok\n",
			},
			Stages: []certv1.CertificationStage{
				{
					Name:   "gpu-inventory",
					Image:  "nvcr.io/nvidia/pytorch:25.01",
					Script: "inv.sh",
					Env:    map[string]string{"MAX_UNCORRECTABLE_ECC": "0"},
					Resources: corev1.ResourceRequirements{
						Requests: corev1.ResourceList{"nvidia.com/gpu": resource.MustParse("8")},
						Limits:   corev1.ResourceList{"nvidia.com/gpu": resource.MustParse("8")},
					},
					Assertions: []certv1.StageAssertion{
						{Name: "pass", Metric: "scriptResult", Operator: certv1.AssertionOperatorStatusEquals, Expected: &certv1.TypedValue{Type: certv1.TypedValueTypeString, StringValue: &pass}},
						{Name: "ecc", Metric: "eccUncorrectableCount", Operator: certv1.AssertionOperatorMaximum, Expected: &certv1.TypedValue{Type: certv1.TypedValueTypeInteger, IntegerValue: &zero}},
					},
				},
				{
					Name:      "nccl-all-reduce",
					Image:     "nvcr.io/nvidia/pytorch:25.01",
					Script:    "nccl.sh",
					DependsOn: []certv1.StageDependency{{Stage: "gpu-inventory", Condition: certv1.StageDependencyConditionCompleted}},
					Security: certv1.StageSecurity{
						IPCLock:     true,
						HostNetwork: true,
						HostPaths:   []certv1.HostPathMount{{Path: "/var/lib/data", MountPath: "/data", ReadOnly: true}},
					},
				},
			},
		},
	}
}

func TestEndToEndAdmissionAndWorkflowSuccess(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC)

	node := readyNode("worker-0", "uid-worker-0", map[string]string{
		"nvidia.com/gpu.present": "true",
		RequestLabel:             "gpu-suite-v1",
	})
	suite := sampleSuite("gpu-suite-v1")

	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&certv1.CertificationRun{}).
		WithObjects(node, suite).
		Build()

	admission := &AdmissionReconciler{Client: kube, Namespace: "certification", Now: func() time.Time { return now }}
	if _, err := admission.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "worker-0"}}); err != nil {
		t.Fatalf("admission reconcile: %v", err)
	}

	var runs certv1.CertificationRunList
	if err := kube.List(ctx, &runs, client.InNamespace("certification")); err != nil || len(runs.Items) != 1 {
		t.Fatalf("expected 1 run, got %d (err=%v)", len(runs.Items), err)
	}

	run := &runs.Items[0]

	var reserved corev1.Node
	if err := kube.Get(ctx, types.NamespacedName{Name: "worker-0"}, &reserved); err != nil {
		t.Fatal(err)
	}

	if !reserved.Spec.Unschedulable || reserved.Annotations[ReservationLabel] != run.Name {
		t.Fatalf("node not reserved/cordoned: unsched=%v annot=%v", reserved.Spec.Unschedulable, reserved.Annotations)
	}

	runRec := &RunReconciler{
		Client:                 kube,
		APIReader:              kube,
		WorkflowServiceAccount: "certification-workflow",
		Now:                    func() time.Time { return now.Add(time.Minute) },
	}

	req := ctrl.Request{NamespacedName: types.NamespacedName{Namespace: run.Namespace, Name: run.Name}}
	if _, err := runRec.Reconcile(ctx, req); err != nil {
		t.Fatalf("start workflow reconcile: %v", err)
	}

	// Verify script ConfigMap & Argo Workflow created.
	var cm corev1.ConfigMap
	if err := kube.Get(ctx, types.NamespacedName{Namespace: run.Namespace, Name: scriptConfigMapName(run.Name)}, &cm); err != nil {
		t.Fatalf("script ConfigMap not created: %v", err)
	}

	if cm.Data["inv.sh"] == "" || cm.Data["nccl.sh"] == "" {
		t.Fatalf("unexpected script ConfigMap data: %v", cm.Data)
	}

	wf := &unstructured.Unstructured{}
	wf.SetGroupVersionKind(workflowGVK)

	if err := kube.Get(ctx, types.NamespacedName{Namespace: run.Namespace, Name: workflowName(run.Name)}, wf); err != nil {
		t.Fatalf("workflow not created: %v", err)
	}

	// Simulate Argo Workflow succeeding with stage output parameters.
	wf.Object["status"] = map[string]any{
		"phase": "Succeeded",
		"nodes": map[string]any{
			"node-inv": map[string]any{
				"type":         "Pod",
				"displayName":  "s00-gpu-inventory",
				"templateName": "s00-gpu-inventory",
				"phase":        "Succeeded",
				"startedAt":    now.Add(10 * time.Second).Format(time.RFC3339),
				"finishedAt":   now.Add(30 * time.Second).Format(time.RFC3339),
				"outputs": map[string]any{
					"exitCode": "0",
					"parameters": []any{
						map[string]any{"name": "verdict", "value": "Pass"},
						map[string]any{"name": "reason", "value": "GPUInventoryVerified"},
						map[string]any{"name": "measurements", "value": `{"scriptResult":"Pass","eccUncorrectableCount":0,"observedGPUCount":8,"visibleDevices":["gpu-index-0"]}`},
					},
				},
			},
			"node-nccl": map[string]any{
				"type":         "Pod",
				"displayName":  "s01-nccl-all-reduce",
				"templateName": "s01-nccl-all-reduce",
				"phase":        "Succeeded",
				"startedAt":    now.Add(35 * time.Second).Format(time.RFC3339),
				"finishedAt":   now.Add(55 * time.Second).Format(time.RFC3339),
				"outputs": map[string]any{
					"exitCode": "0",
					"parameters": []any{
						map[string]any{"name": "verdict", "value": "Pass"},
						map[string]any{"name": "reason", "value": "NCCLPassed"},
						map[string]any{"name": "measurements", "value": `{"peakBusBandwidthGBps":412.5}`},
					},
				},
			},
		},
	}
	if err := kube.Update(ctx, wf); err != nil {
		t.Fatal(err)
	}

	if _, err := runRec.Reconcile(ctx, req); err != nil {
		t.Fatalf("terminal reconcile: %v", err)
	}

	var updated certv1.CertificationRun
	if err := kube.Get(ctx, req.NamespacedName, &updated); err != nil {
		t.Fatal(err)
	}

	if updated.Status.Phase != certv1.RunPhaseSucceeded {
		t.Fatalf("run phase = %s, want Succeeded (stages=%#v)", updated.Status.Phase, updated.Status.Stages)
	}

	if len(updated.Finalizers) != 0 {
		t.Fatalf("expected finalizer removed, got %v", updated.Finalizers)
	}

	if len(updated.Status.Stages) != 2 || updated.Status.Stages[0].Verdict != certv1.StageVerdictPass || updated.Status.Stages[1].Verdict != certv1.StageVerdictPass {
		t.Fatalf("unexpected stage verdicts: %#v", updated.Status.Stages)
	}

	var finalNode corev1.Node
	if err := kube.Get(ctx, types.NamespacedName{Name: "worker-0"}, &finalNode); err != nil {
		t.Fatal(err)
	}

	if finalNode.Spec.Unschedulable {
		t.Fatal("node should be uncordoned after pass")
	}

	if finalNode.Labels[CertifiedLabel] != "true" || finalNode.Labels[StateLabel] != "passed" {
		t.Fatalf("unexpected node labels: %v", finalNode.Labels)
	}

	if finalNode.Labels[RequestLabel] != "" {
		t.Fatalf("request label should be cleared: %v", finalNode.Labels)
	}
}

func TestAssertionFailureAndHoldOnFailure(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC)

	node := readyNode("worker-0", "uid-0", map[string]string{"nvidia.com/gpu.present": "true", RequestLabel: "gpu-suite-v1"})
	suite := sampleSuite("gpu-suite-v1")
	suite.Spec.Stages = suite.Spec.Stages[:1] // single stage

	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&certv1.CertificationRun{}).
		WithObjects(node, suite).
		Build()

	admission := &AdmissionReconciler{Client: kube, Namespace: "certification", Now: func() time.Time { return now }}
	if _, err := admission.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "worker-0"}}); err != nil {
		t.Fatal(err)
	}

	var runs certv1.CertificationRunList

	_ = kube.List(ctx, &runs)
	run := &runs.Items[0]

	runRec := &RunReconciler{Client: kube, APIReader: kube, HoldOnFailure: true, Now: func() time.Time { return now }}

	req := ctrl.Request{NamespacedName: types.NamespacedName{Namespace: run.Namespace, Name: run.Name}}
	if _, err := runRec.Reconcile(ctx, req); err != nil {
		t.Fatal(err)
	}

	wf := &unstructured.Unstructured{}
	wf.SetGroupVersionKind(workflowGVK)
	_ = kube.Get(ctx, types.NamespacedName{Namespace: run.Namespace, Name: workflowName(run.Name)}, wf)
	wf.Object["status"] = map[string]any{
		"phase": "Succeeded",
		"nodes": map[string]any{
			"n1": map[string]any{
				"type":         "Pod",
				"displayName":  "s00-gpu-inventory",
				"templateName": "s00-gpu-inventory",
				"phase":        "Succeeded",
				"outputs": map[string]any{
					"exitCode": "0",
					"parameters": []any{
						map[string]any{"name": "verdict", "value": "Pass"},
						map[string]any{"name": "measurements", "value": `{"scriptResult":"Pass","eccUncorrectableCount":3}`},
					},
				},
			},
		},
	}
	_ = kube.Update(ctx, wf)

	if _, err := runRec.Reconcile(ctx, req); err != nil {
		t.Fatal(err)
	}

	var updated certv1.CertificationRun

	_ = kube.Get(ctx, req.NamespacedName, &updated)
	if updated.Status.Phase != certv1.RunPhaseFailed {
		t.Fatalf("phase = %s, want Failed due to ecc assertion", updated.Status.Phase)
	}

	// Node must remain cordoned because HoldOnFailure=true and Spec.Release=false.
	var held corev1.Node

	_ = kube.Get(ctx, types.NamespacedName{Name: "worker-0"}, &held)
	if !held.Spec.Unschedulable || held.Labels[CertifiedLabel] != "false" {
		t.Fatalf("expected held failed node: unsched=%v labels=%v", held.Spec.Unschedulable, held.Labels)
	}

	// Setting spec.release=true releases the node.
	updated.Spec.Release = true

	_ = kube.Update(ctx, &updated)
	if _, err := runRec.Reconcile(ctx, req); err != nil {
		t.Fatal(err)
	}

	_ = kube.Get(ctx, types.NamespacedName{Name: "worker-0"}, &held)
	if held.Spec.Unschedulable {
		t.Fatal("expected node uncordoned after spec.release=true")
	}
}

func TestAutoAndRecurringCertifyScheduling(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC)

	burnin := sampleSuite("burnin-v1")
	recurring := sampleSuite("recurring-v1")
	uncertified := readyNode("node-new", "uid-new", map[string]string{"nvidia.com/gpu.present": "true"})
	certifiedFresh := readyNode("node-fresh", "uid-fresh", map[string]string{"nvidia.com/gpu.present": "true", CertifiedLabel: "true"})
	certifiedFresh.Annotations = map[string]string{LastRunAtAnnotation: now.Add(-1 * time.Hour).Format(time.RFC3339)}
	certifiedDue := readyNode("node-due", "uid-due", map[string]string{"nvidia.com/gpu.present": "true", CertifiedLabel: "true"})
	certifiedDue.Annotations = map[string]string{LastRunAtAnnotation: now.Add(-25 * time.Hour).Format(time.RFC3339)}

	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&certv1.CertificationRun{}).
		WithObjects(burnin, recurring, uncertified, certifiedFresh, certifiedDue).
		Build()

	rec := &AdmissionReconciler{
		Client:                   kube,
		Namespace:                "certification",
		AutoCertifySuite:         "burnin-v1",
		RecurringCertifySuite:    "recurring-v1",
		RecurringCertifyInterval: 24 * time.Hour,
		Now:                      func() time.Time { return now },
	}

	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-new"}}); err != nil {
		t.Fatal(err)
	}

	resFresh, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-fresh"}})
	if err != nil {
		t.Fatal(err)
	}

	if resFresh.RequeueAfter <= 0 {
		t.Fatalf("expected RequeueAfter > 0 for fresh certified node, got %v", resFresh.RequeueAfter)
	}

	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-due"}}); err != nil {
		t.Fatal(err)
	}

	var runs certv1.CertificationRunList

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 2 {
		t.Fatalf("expected 2 runs (auto + recurring), got %d", len(runs.Items))
	}
}

func TestBuildWorkflowMultiParticipantAndKueue(t *testing.T) {
	t.Parallel()

	suite := sampleSuite("multi-v1")
	suite.Spec.Participants = 2
	suite.Spec.Stages[0].Participants = 1
	suite.Spec.Stages[1].Participants = 2

	run := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "run-1", Namespace: "certification", UID: "run-uid-1"},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "multi-v1",
			Suite:     suite.Spec,
			Participants: []certv1.Participant{
				{Index: 0, NodeName: "worker-0", NodeUID: "u0"},
				{Index: 1, NodeName: "worker-1", NodeUID: "u1"},
			},
		},
	}

	wf, err := buildWorkflow(run, "certification-workflow")
	if err != nil {
		t.Fatalf("buildWorkflow: %v", err)
	}

	templates, _, _ := unstructured.NestedSlice(wf.Object, "spec", "templates")
	// 1 entrypoint DAG + 2 parameterized stage templates + 1 multi-participant sub-DAG (stage 1) = 4 templates.
	if len(templates) != 4 {
		t.Fatalf("templates = %d, want 4", len(templates))
	}

	dagTasks, _, _ := unstructured.NestedSlice(templates[0].(map[string]any), "dag", "tasks")
	if len(dagTasks) != 2 {
		t.Fatalf("entrypoint dag tasks = %d, want 2 (1 single-node stage + 1 multi-node group task)", len(dagTasks))
	}

	groupDAG, _, _ := unstructured.NestedMap(templates[3].(map[string]any), "dag")
	if groupDAG["failFast"] != true {
		t.Fatalf("expected multi-participant sub-DAG failFast=true, got %v", groupDAG)
	}

	subTasks, _ := groupDAG["tasks"].([]any)
	if len(subTasks) != 2 {
		t.Fatalf("multi-participant sub-DAG tasks = %d, want 2", len(subTasks))
	}

	podGCStrategy, _, _ := unstructured.NestedString(wf.Object, "spec", "podGC", "strategy")
	if podGCStrategy != "OnWorkflowSuccess" {
		t.Fatalf("podGC.strategy = %q, want OnWorkflowSuccess", podGCStrategy)
	}

	stage0Sec, _, _ := unstructured.NestedMap(templates[1].(map[string]any), "container", "securityContext")
	if stage0Sec["allowPrivilegeEscalation"] != false {
		t.Fatalf("expected unprivileged stage allowPrivilegeEscalation=false, got %v", stage0Sec)
	}

	stage1Tmpl := templates[2].(map[string]any)
	meta := stage1Tmpl["metadata"].(map[string]any)

	labels := meta["labels"].(map[string]any)
	if labels[kueueQueueNameLabel] != "gpu-cert" || labels[kueuePriorityClassLabel] != "high-priority" {
		t.Fatalf("missing kueue labels: %v", labels)
	}
	// Multi-participant Kueue stage must set pod-group-name label and pod-group-total-count annotation.
	if labels[kueuePodGroupNameLabel] == "" {
		t.Fatalf("missing %s label on multi-participant stage: %v", kueuePodGroupNameLabel, labels)
	}

	annots, _ := meta["annotations"].(map[string]any)
	if annots[kueuePodGroupTotalCountAnnot] != "2" {
		t.Fatalf("unexpected %s annotation: %v", kueuePodGroupTotalCountAnnot, annots)
	}
	// HostNetwork must be rendered via podSpecPatch, never top-level hostNetwork.
	if _, bad := stage1Tmpl["hostNetwork"]; bad {
		t.Fatalf("template must not set invalid Argo field hostNetwork")
	}

	if stage1Tmpl["podSpecPatch"] != hostNetworkPodSpecPatch {
		t.Fatalf("podSpecPatch = %v, want %s", stage1Tmpl["podSpecPatch"], hostNetworkPodSpecPatch)
	}
	// Tolerations must tolerate NoSchedule and PreferNoSchedule with operator: Exists.
	tols := stage1Tmpl["tolerations"].([]any)

	var hasNoSched, hasPrefer bool

	for _, rawTol := range tols {
		tol := rawTol.(map[string]any)
		if tol["operator"] == "Exists" && tol["key"] == nil && tol["effect"] == "NoSchedule" {
			hasNoSched = true
		}

		if tol["operator"] == "Exists" && tol["key"] == nil && tol["effect"] == "PreferNoSchedule" {
			hasPrefer = true
		}
	}

	if !hasNoSched || !hasPrefer {
		t.Fatalf("expected NoSchedule and PreferNoSchedule Exists tolerations, got %v", tols)
	}
	// Stage 0 has 8 GPUs -> EXPECTED_GPU_COUNT=8 injected, and user cannot override CERTIFICATION_RESULTS_DIR.
	suite.Spec.Stages[0].Env["CERTIFICATION_RESULTS_DIR"] = "/evil"
	run.Spec.Suite = suite.Spec

	wf2, err := buildWorkflow(run, "certification-workflow")
	if err != nil {
		t.Fatal(err)
	}

	t0 := wf2.Object["spec"].(map[string]any)["templates"].([]any)[1].(map[string]any)
	envList := t0["container"].(map[string]any)["env"].([]any)

	var (
		resultsDirs []string
		expectedGPU string
	)

	for _, rawEnv := range envList {
		em := rawEnv.(map[string]any)
		if em["name"] == "CERTIFICATION_RESULTS_DIR" {
			resultsDirs = append(resultsDirs, em["value"].(string))
		}

		if em["name"] == "EXPECTED_GPU_COUNT" {
			expectedGPU = em["value"].(string)
		}
	}

	if len(resultsDirs) != 1 || resultsDirs[0] != "/results" {
		t.Fatalf("CERTIFICATION_RESULTS_DIR overridden: %v", resultsDirs)
	}

	if expectedGPU != "8" {
		t.Fatalf("EXPECTED_GPU_COUNT = %q, want 8", expectedGPU)
	}
}

func TestParseWorkflowStagesMultiParticipantRetryCompressedAndSkipped(t *testing.T) {
	t.Parallel()

	now := time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC)
	zero := int64(0)
	run := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "run-mp", Namespace: "certification"},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "mp-suite",
			Participants: []certv1.Participant{
				{Index: 0, NodeName: "worker-0", NodeUID: "u0"},
				{Index: 1, NodeName: "worker-1", NodeUID: "u1"},
			},
			Suite: certv1.CertificationSuiteSpec{
				Participants: 2,
				Stages: []certv1.CertificationStage{
					{
						Name:         "check",
						Image:        "img:1",
						Command:      []string{"true"},
						Participants: 2,
						Retries:      1,
						Assertions: []certv1.StageAssertion{
							{Name: "zero-err", Metric: "errs", Operator: certv1.AssertionOperatorMaximum, Expected: &certv1.TypedValue{Type: certv1.TypedValueTypeInteger, IntegerValue: &zero}},
						},
					},
					{
						Name:         "followup",
						Image:        "img:1",
						Command:      []string{"true"},
						Participants: 1,
					},
				},
			},
		},
	}

	t.Run("non-terminal waits when one participant missing or Retry active or TaskResult unsynced", func(t *testing.T) {
		wf := &unstructured.Unstructured{Object: map[string]any{
			"status": map[string]any{
				"phase": "Running",
				"taskResultsCompletionStatus": map[string]any{
					"pod-p0-0": true,
				},
				"nodes": map[string]any{
					"retry-p0": map[string]any{
						"type": "Retry", "displayName": "s00-check-p0", "templateName": "s00-check-p0",
						"phase": "Running", "children": []any{"pod-p0-0"},
					},
					"pod-p0-0": map[string]any{
						"type": "Pod", "displayName": "s00-check-p0(0)", "templateName": "s00-check-p0",
						"phase": "Failed", "startedAt": now.Format(time.RFC3339), "finishedAt": now.Add(time.Second).Format(time.RFC3339),
					},
				},
			},
		}}

		stages, _ := parseWorkflowStages(wf, run, false)
		if stages[0].Phase != certv1.StagePhaseRunning || stages[0].Verdict != "" || stages[0].FinishedAt != nil {
			t.Fatalf("expected Running with empty verdict while retry active and p1 missing, got %#v", stages[0])
		}

		// When TaskResultSynced is false, don't evaluate assertions prematurely.
		wf2 := &unstructured.Unstructured{Object: map[string]any{
			"status": map[string]any{
				"phase": "Running",
				"taskResultsCompletionStatus": map[string]any{
					"pod-p0": false,
					"pod-p1": false,
				},
				"nodes": map[string]any{
					"pod-p0": map[string]any{"type": "Pod", "displayName": "s00-check-p0", "templateName": "s00-check-p0", "phase": "Succeeded", "startedAt": now.Format(time.RFC3339), "finishedAt": now.Add(time.Second).Format(time.RFC3339)},
					"pod-p1": map[string]any{"type": "Pod", "displayName": "s00-check-p1", "templateName": "s00-check-p1", "phase": "Succeeded", "startedAt": now.Format(time.RFC3339), "finishedAt": now.Add(time.Second).Format(time.RFC3339)},
				},
			},
		}}

		stages2, _ := parseWorkflowStages(wf2, run, false)
		if stages2[0].Phase != certv1.StagePhaseRunning || stages2[0].Verdict != "" || len(stages2[0].Assertions) != 0 {
			t.Fatalf("expected Running with no assertions before TaskResultSynced, got %#v", stages2[0])
		}
	})

	t.Run("compressedNodes decoded and required Skipped stage fails Succeeded workflow", func(t *testing.T) {
		nodes := map[string]any{
			"pod-p0": map[string]any{
				"type": "Pod", "displayName": "s00-check-p0", "templateName": "s00-check-p0", "phase": "Succeeded",
				"outputs": map[string]any{"parameters": []any{
					map[string]any{"name": "verdict", "value": "Pass"},
					map[string]any{"name": "measurements", "value": `{"errs":0}`},
				}},
			},
			"pod-p1": map[string]any{
				"type": "Pod", "displayName": "s00-check-p1", "templateName": "s00-check-p1", "phase": "Succeeded",
				"outputs": map[string]any{"parameters": []any{
					map[string]any{"name": "verdict", "value": "Pass"},
					map[string]any{"name": "measurements", "value": `{"errs":0}`},
				}},
			},
			// s01-followup intentionally omitted -> Skipped on terminal workflow!
		}
		rawJSON, _ := json.Marshal(nodes)

		var gzBuf bytes.Buffer

		gz := gzip.NewWriter(&gzBuf)
		_, _ = gz.Write(rawJSON)
		_ = gz.Close()

		wf := &unstructured.Unstructured{Object: map[string]any{
			"status": map[string]any{
				"phase":           "Succeeded",
				"compressedNodes": base64.StdEncoding.EncodeToString(gzBuf.Bytes()),
			},
		}}

		stages, phase := parseWorkflowStages(wf, run, true)
		if stages[0].Verdict != certv1.StageVerdictPass {
			t.Fatalf("expected stage 0 Pass from compressedNodes, got %#v", stages[0])
		}

		if stages[1].Verdict != certv1.StageVerdictSkipped {
			t.Fatalf("expected stage 1 Skipped, got %#v", stages[1])
		}

		if phase != certv1.RunPhaseFailed {
			t.Fatalf("expected RunPhaseFailed when required stage Skipped even on Succeeded workflow, got %s", phase)
		}
	})

	t.Run("errored node without measurements keeps Error verdict and skips assertions", func(t *testing.T) {
		wf := &unstructured.Unstructured{Object: map[string]any{
			"status": map[string]any{
				"phase": "Error",
				"nodes": map[string]any{
					"pod-p0": map[string]any{
						"type": "Pod", "displayName": "s00-check-p0", "templateName": "s00-check-p0", "phase": "Error",
						"message": "deadline exceeded",
						"outputs": map[string]any{"parameters": []any{
							map[string]any{"name": "verdict", "value": "Pass"},
						}},
					},
					"pod-p1": map[string]any{
						"type": "Pod", "displayName": "s00-check-p1", "templateName": "s00-check-p1", "phase": "Succeeded",
						"outputs": map[string]any{"parameters": []any{
							map[string]any{"name": "verdict", "value": "Pass"},
							map[string]any{"name": "measurements", "value": `{"errs":0}`},
						}},
					},
				},
			},
		}}

		stages, phase := parseWorkflowStages(wf, run, true)
		if stages[0].Phase != certv1.StagePhaseError || stages[0].Verdict != certv1.StageVerdictError {
			t.Fatalf("Error node was downgraded: %#v", stages[0])
		}

		if phase != certv1.RunPhaseError {
			t.Fatalf("phase = %s, want Error", phase)
		}
	})

	t.Run("merges failed assertions across participants without losing failure", func(t *testing.T) {
		wf := &unstructured.Unstructured{Object: map[string]any{
			"status": map[string]any{
				"phase": "Succeeded",
				"nodes": map[string]any{
					"pod-p0": map[string]any{
						"type": "Pod", "displayName": "s00-check-p0", "templateName": "s00-check-p0", "phase": "Succeeded",
						"outputs": map[string]any{"parameters": []any{
							map[string]any{"name": "verdict", "value": "Pass"},
							map[string]any{"name": "measurements", "value": `{"errs":5}`},
						}},
					},
					"pod-p1": map[string]any{
						"type": "Pod", "displayName": "s00-check-p1", "templateName": "s00-check-p1", "phase": "Succeeded",
						"outputs": map[string]any{"parameters": []any{
							map[string]any{"name": "verdict", "value": "Pass"},
							map[string]any{"name": "measurements", "value": `{"errs":0}`},
						}},
					},
				},
			},
		}}

		stages, _ := parseWorkflowStages(wf, run, true)
		if stages[0].Verdict != certv1.StageVerdictFail {
			t.Fatalf("expected Fail verdict, got %#v", stages[0])
		}

		if len(stages[0].Assertions) != 1 || stages[0].Assertions[0].Passed {
			t.Fatalf("expected merged failed assertion, got %#v", stages[0].Assertions)
		}
	})
}

func TestOwnershipLossDeletionFinalizerAndAlreadyExistsControl(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC)

	t.Run("ownership loss deletes workflow and marks running/pending stages", func(t *testing.T) {
		node := readyNode("worker-0", "uid-0", nil)
		// Uncordoned / lost reservation annotation!
		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-lost", Namespace: "certification", UID: "run-uid-lost", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName:    "s1",
				Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "uid-0"}},
				Suite: certv1.CertificationSuiteSpec{
					Stages: []certv1.CertificationStage{
						{Name: "st-running", Image: "img", Command: []string{"true"}},
						{Name: "st-pending", Image: "img", Command: []string{"true"}},
					},
				},
			},
			Status: certv1.CertificationRunStatus{
				Phase:    certv1.RunPhaseRunning,
				Workflow: certv1.WorkflowStatus{Name: workflowName("run-lost")},
				Stages: []certv1.StageStatus{
					{Name: "st-running", Phase: certv1.StagePhaseRunning},
					{Name: "st-pending", Phase: certv1.StagePhasePending},
				},
			},
		}
		wf := &unstructured.Unstructured{Object: map[string]any{
			"apiVersion": workflowGVK.GroupVersion().String(),
			"kind":       workflowGVK.Kind,
			"metadata":   map[string]any{"name": workflowName("run-lost"), "namespace": "certification"},
		}}
		wf.SetOwnerReferences([]metav1.OwnerReference{*metav1.NewControllerRef(run, certv1.GroupVersion.WithKind("CertificationRun"))})

		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(node, run, wf).Build()

		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: run.Namespace, Name: run.Name}}); err != nil {
			t.Fatal(err)
		}

		// Workflow must be deleted.
		checkWF := &unstructured.Unstructured{}
		checkWF.SetGroupVersionKind(workflowGVK)

		if err := kube.Get(ctx, types.NamespacedName{Namespace: run.Namespace, Name: workflowName("run-lost")}, checkWF); !apierrors.IsNotFound(err) {
			t.Fatalf("expected workflow deleted on ownership loss, got err=%v", err)
		}

		var updated certv1.CertificationRun

		_ = kube.Get(ctx, types.NamespacedName{Namespace: run.Namespace, Name: run.Name}, &updated)
		if updated.Status.Phase != certv1.RunPhaseError {
			t.Fatalf("phase = %s, want Error", updated.Status.Phase)
		}

		if updated.Status.Stages[0].Phase != certv1.StagePhaseError || updated.Status.Stages[1].Phase != certv1.StagePhaseSkipped {
			t.Fatalf("unexpected stages after ownership loss: %#v", updated.Status.Stages)
		}
	})

	t.Run("deleting run waits for workflow finalizer and projects canceled", func(t *testing.T) {
		node := readyNode("worker-0", "uid-0", nil)
		node.Spec.Unschedulable = true
		node.Annotations = map[string]string{ReservationLabel: "run-del"}
		node.Labels = map[string]string{certv1.ReservationNodeUIDLabel: "uid-0"}

		delTime := metav1.NewTime(now)
		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{
				Name: "run-del", Namespace: "certification", UID: "run-uid-del",
				Finalizers: []string{RunFinalizer}, DeletionTimestamp: &delTime,
			},
			Spec: certv1.CertificationRunSpec{
				SuiteName:    "s1",
				Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "uid-0"}},
				Suite:        certv1.CertificationSuiteSpec{Stages: []certv1.CertificationStage{{Name: "s", Image: "img", Command: []string{"true"}}}},
			},
			// Status.Workflow.Name intentionally empty to test fallback to workflowName(run.Name)!
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseRunning},
		}
		wf := &unstructured.Unstructured{Object: map[string]any{
			"apiVersion": workflowGVK.GroupVersion().String(),
			"kind":       workflowGVK.Kind,
			"metadata": map[string]any{
				"name":       workflowName("run-del"),
				"namespace":  "certification",
				"finalizers": []any{"argo/test-finalizer"},
			},
		}}
		wf.SetOwnerReferences([]metav1.OwnerReference{*metav1.NewControllerRef(run, certv1.GroupVersion.WithKind("CertificationRun"))})

		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(node, run, wf).Build()
		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}

		res, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: run.Namespace, Name: run.Name}})
		if err != nil {
			t.Fatal(err)
		}

		if res.RequeueAfter <= 0 {
			t.Fatalf("expected requeue while workflow has finalizer, got %v", res)
		}
		// Node must still be cordoned while workflow is terminating!
		var stillCordoned corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "worker-0"}, &stillCordoned)
		if !stillCordoned.Spec.Unschedulable {
			t.Fatal("node was uncordoned before workflow finished deleting")
		}

		// Clear workflow finalizer (simulating Argo cleanup finishing) and reconcile again.
		checkWF := &unstructured.Unstructured{}
		checkWF.SetGroupVersionKind(workflowGVK)
		_ = kube.Get(ctx, types.NamespacedName{Namespace: run.Namespace, Name: workflowName("run-del")}, checkWF)
		checkWF.SetFinalizers(nil)
		_ = kube.Update(ctx, checkWF)

		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: run.Namespace, Name: run.Name}}); err != nil {
			t.Fatal(err)
		}

		var releasedNode corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "worker-0"}, &releasedNode)
		if releasedNode.Spec.Unschedulable {
			t.Fatal("expected node uncordoned after workflow deleted")
		}

		if releasedNode.Labels[StateLabel] != "canceled" || releasedNode.Labels[CertifiedLabel] != "false" {
			t.Fatalf("expected canceled projection on deleting non-terminal run, got %v", releasedNode.Labels)
		}
	})

	t.Run("startWorkflow rejects foreign AlreadyExists workflow", func(t *testing.T) {
		node := readyNode("worker-0", "uid-0", nil)
		node.Spec.Unschedulable = true
		node.Annotations = map[string]string{ReservationLabel: "run-collide"}
		node.Labels = map[string]string{certv1.ReservationNodeUIDLabel: "uid-0"}

		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-collide", Namespace: "certification", UID: "uid-mine", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName:    "s1",
				Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "uid-0"}},
				Suite:        certv1.CertificationSuiteSpec{Stages: []certv1.CertificationStage{{Name: "s", Image: "img", Command: []string{"true"}}}},
			},
		}
		foreignWF := &unstructured.Unstructured{Object: map[string]any{
			"apiVersion": workflowGVK.GroupVersion().String(),
			"kind":       workflowGVK.Kind,
			"metadata":   map[string]any{"name": workflowName("run-collide"), "namespace": "certification"},
		}}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(node, run, foreignWF).Build()

		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: run.Namespace, Name: run.Name}}); err == nil || !strings.Contains(err.Error(), "not controlled") {
			t.Fatalf("expected ownership error on foreign workflow AlreadyExists, got %v", err)
		}
	})
}

func TestAdmissionOrphanedUIDLabelUnreadyRequestAndNoOpPatch(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC)

	t.Run("cleans orphaned ReservationNodeUIDLabel when ReservationLabel absent", func(t *testing.T) {
		node := readyNode("worker-orphan", "uid-orphan", map[string]string{
			certv1.ReservationNodeUIDLabel: "uid-orphan",
		})
		kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(node).Build()

		rec := &AdmissionReconciler{Client: kube, APIReader: kube, Namespace: "certification"}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "worker-orphan"}}); err != nil {
			t.Fatal(err)
		}

		var updated corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "worker-orphan"}, &updated)
		if updated.Labels[certv1.ReservationNodeUIDLabel] != "" {
			t.Fatalf("expected orphaned reservation UID label removed, got %v", updated.Labels)
		}
	})

	t.Run("skips unready node even when RequestLabel is present", func(t *testing.T) {
		node := &corev1.Node{
			ObjectMeta: metav1.ObjectMeta{Name: "worker-notready", UID: "uid-nr", Labels: map[string]string{RequestLabel: "missing-suite"}},
		}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(node).Build()

		rec := &AdmissionReconciler{Client: kube, APIReader: kube, Namespace: "certification"}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "worker-notready"}}); err != nil {
			t.Fatalf("expected unready node with RequestLabel to be skipped without error, got %v", err)
		}
	})

	t.Run("projectParticipants short-circuits no-op patches", func(t *testing.T) {
		node := readyNode("worker-noop", "uid-noop", map[string]string{
			SuiteLabel:             "s1",
			StateLabel:             "testing",
			CertificationTypeLabel: "single-node",
		})
		node.Annotations = map[string]string{
			ReservationLabel:          "run-1",
			SuiteNameAnnotation:       "s1",
			SuiteGenerationAnnotation: "1",
		}
		patches := 0
		kube := fake.NewClientBuilder().
			WithScheme(scheme).
			WithObjects(node).
			WithInterceptorFuncs(interceptor.Funcs{
				Patch: func(ctx context.Context, c client.WithWatch, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
					patches++
					return c.Patch(ctx, obj, patch, opts...)
				},
			}).Build()

		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-1"},
			Spec: certv1.CertificationRunSpec{
				SuiteName:       "s1",
				SuiteGeneration: 1,
				Participants:    []certv1.Participant{{Index: 0, NodeName: "worker-noop", NodeUID: "uid-noop"}},
			},
		}
		if err := projectTesting(ctx, kube, kube, run); err != nil {
			t.Fatal(err)
		}

		if patches != 0 {
			t.Fatalf("expected 0 patches for no-op projection, got %d", patches)
		}
	})

	t.Run("makeRunName appends random suffix and boundedText is UTF-8 safe", func(t *testing.T) {
		n1 := makeRunName("worker-0", "gpu-suite", now)

		n2 := makeRunName("worker-0", "gpu-suite", now)
		if n1 == n2 || len(n1) > 63 || len(n2) > 63 {
			t.Fatalf("expected distinct bounded run names, got %q and %q", n1, n2)
		}

		multiByte := "héllo🌍world"
		for limit := 0; limit <= len(multiByte)+2; limit++ {
			got := boundedText(multiByte, limit)
			if len(got) > limit || !utf8.ValidString(got) {
				t.Fatalf("boundedText(%q, %d) = %q (len=%d, valid=%v)", multiByte, limit, got, len(got), utf8.ValidString(got))
			}
		}
	})
}

func TestAuditRegressionsRetryChildrenLiveAPIReaderAndStageConsistency(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC)

	t.Run("findTaskNode ignores downstream DAG stages in Retry.children", func(t *testing.T) {
		nodes := map[string]any{
			"retry-s00": map[string]any{
				"type": "Retry", "displayName": "s00-check", "templateName": "s00-check",
				"phase":    "Succeeded",
				"children": []any{"pod-s00-0", "pod-s00-1", "pod-s01-downstream"},
			},
			"pod-s00-0": map[string]any{
				"type": "Pod", "displayName": "s00-check(0)", "templateName": "s00-check",
				"phase": "Failed", "startedAt": now.Format(time.RFC3339),
			},
			"pod-s00-1": map[string]any{
				"type": "Pod", "displayName": "s00-check(1)", "templateName": "s00-check",
				"phase": "Succeeded", "startedAt": now.Add(time.Minute).Format(time.RFC3339),
			},
			"pod-s01-downstream": map[string]any{
				"type": "Pod", "displayName": "s01-followup", "templateName": "s01-followup",
				"phase": "Failed", "startedAt": now.Add(2 * time.Minute).Format(time.RFC3339),
			},
		}

		gotID, gotNode, retryActive := findTaskNode(nodes, "s00-check")
		if gotID != "pod-s00-1" || gotNode == nil || retryActive {
			t.Fatalf("findTaskNode = (%q, %v, %v), want (pod-s00-1, non-nil, false)", gotID, gotNode != nil, retryActive)
		}
	})

	t.Run("releaseParticipants and projectParticipants read from live APIReader", func(t *testing.T) {
		staleNode := readyNode("worker-0", "uid-0", nil)
		freshNode := readyNode("worker-0", "uid-0", map[string]string{
			certv1.ReservationNodeUIDLabel: "uid-0",
			RequestLabel:                   "suite-1",
		})
		freshNode.Spec.Unschedulable = true
		freshNode.Annotations = map[string]string{ReservationLabel: "run-live"}

		live := fake.NewClientBuilder().WithScheme(scheme).WithObjects(freshNode).Build()
		// Intercept Patch on stale-read client to write through to live store, simulating cached reads vs live writes.
		clientWithStaleRead := fake.NewClientBuilder().
			WithScheme(scheme).
			WithObjects(staleNode).
			WithInterceptorFuncs(interceptor.Funcs{
				Patch: func(ctx context.Context, _ client.WithWatch, obj client.Object, patch client.Patch, opts ...client.PatchOption) error {
					return live.Patch(ctx, obj, patch, opts...)
				},
			}).Build()

		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-live"},
			Spec: certv1.CertificationRunSpec{
				SuiteName:       "suite-1",
				SuiteGeneration: 1,
				Participants:    []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "uid-0"}},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseSucceeded},
		}
		if err := projectTerminal(ctx, live, clientWithStaleRead, run, "", now); err != nil {
			t.Fatalf("projectTerminal: %v", err)
		}

		if err := releaseParticipants(ctx, live, clientWithStaleRead, run.Spec.Participants, run.Name, run.Spec.SuiteName); err != nil {
			t.Fatalf("releaseParticipants: %v", err)
		}

		var after corev1.Node
		if err := live.Get(ctx, types.NamespacedName{Name: "worker-0"}, &after); err != nil {
			t.Fatal(err)
		}

		if after.Spec.Unschedulable || after.Annotations[ReservationLabel] != "" || after.Labels[CertifiedLabel] != "true" || after.Labels[StateLabel] != "passed" {
			t.Fatalf("expected live APIReader projection and release to succeed, got unsched=%v labels=%v annots=%v", after.Spec.Unschedulable, after.Labels, after.Annotations)
		}
	})

	t.Run("workflow NotFound marks running stages Error and pending stages Skipped", func(t *testing.T) {
		node := readyNode("worker-0", "uid-0", map[string]string{certv1.ReservationNodeUIDLabel: "uid-0"})
		node.Spec.Unschedulable = true
		node.Annotations = map[string]string{ReservationLabel: "run-gone"}
		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-gone", Namespace: "certification", UID: "uid-gone", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName:    "s1",
				Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "uid-0"}},
				Suite: certv1.CertificationSuiteSpec{
					Stages: []certv1.CertificationStage{
						{Name: "st-run", Image: "img", Command: []string{"true"}},
						{Name: "st-pend", Image: "img", Command: []string{"true"}},
					},
				},
			},
			Status: certv1.CertificationRunStatus{
				Phase:    certv1.RunPhaseRunning,
				Workflow: certv1.WorkflowStatus{Name: "missing-wf"},
				Stages: []certv1.StageStatus{
					{Name: "st-run", Phase: certv1.StagePhaseRunning},
					{Name: "st-pend", Phase: certv1.StagePhasePending},
				},
			},
		}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(node, run).Build()

		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: run.Namespace, Name: run.Name}}); err != nil {
			t.Fatal(err)
		}

		var updated certv1.CertificationRun

		_ = kube.Get(ctx, types.NamespacedName{Namespace: run.Namespace, Name: run.Name}, &updated)
		if updated.Status.Phase != certv1.RunPhaseError || updated.Status.Stages[0].Phase != certv1.StagePhaseError || updated.Status.Stages[1].Phase != certv1.StagePhaseSkipped {
			t.Fatalf("expected running->Error, pending->Skipped on workflow NotFound, got phase=%s stages=%#v", updated.Status.Phase, updated.Status.Stages)
		}
	})

	t.Run("multi-participant Succeeded+Skipped phase consistency and huge float decimal guard", func(t *testing.T) {
		stage := certv1.CertificationStage{Name: "mp", Image: "img", Command: []string{"true"}, Participants: 2}
		nodes := map[string]any{
			"p0": map[string]any{"type": "Pod", "displayName": "s00-mp-p0", "templateName": "s00-mp-p0", "phase": "Succeeded"},
			"p1": map[string]any{"type": "Skipped", "displayName": "s00-mp-p1", "templateName": "s00-mp-p1", "phase": "Skipped"},
		}

		st := evaluateStageFromNodes(stage, []certv1.Participant{{Index: 0, NodeName: "w0"}, {Index: 1, NodeName: "w1"}}, []string{"s00-mp-p0", "s00-mp-p1"}, nodes, nil, true)
		if st.Phase != certv1.StagePhaseSkipped || st.Verdict != certv1.StageVerdictSkipped {
			t.Fatalf("expected consistent Skipped phase+verdict, got %#v", st)
		}

		meas := decodeMeasurementsJSON(`{"ok":12.5,"huge":1e300,"tiny":1e-200}`)
		if _, hasOK := meas["ok"]; !hasOK {
			t.Fatalf("expected valid decimal 'ok' decoded, got %v", meas)
		}

		if _, hasHuge := meas["huge"]; hasHuge {
			t.Fatalf("expected >128-char decimal 'huge' skipped, got %v", meas["huge"])
		}

		if _, hasTiny := meas["tiny"]; hasTiny {
			t.Fatalf("expected >128-char decimal 'tiny' skipped, got %v", meas["tiny"])
		}
	})
}

func TestTwoTierTruthTableAndRoleAwareProjection(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC)

	const topoKey = "unbounded-cloud.io/topology-group"

	t.Run("isolated node Tier-1 pass sets certified=true immediately", func(t *testing.T) {
		n := readyNode("iso-0", "uid-iso-0", map[string]string{certv1.ReservationNodeUIDLabel: "uid-iso-0"})
		n.Annotations = map[string]string{ReservationLabel: "run-iso"}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(n).Build()

		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-iso"},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "single-v1", CertificationType: certv1.CertificationTypeSingleNode,
				Participants: []certv1.Participant{{Index: 0, NodeName: "iso-0", NodeUID: "uid-iso-0"}},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseSucceeded},
		}
		if err := projectTerminal(ctx, kube, kube, run, topoKey, now); err != nil {
			t.Fatal(err)
		}

		var got corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "iso-0"}, &got)
		if got.Labels[NodeCertifiedLabel] != "true" || got.Labels[CertifiedLabel] != "true" || got.Labels[StateLabel] != "passed" || got.Labels[CertificationTypeLabel] != "single-node" {
			t.Fatalf("unexpected isolated labels: %v", got.Labels)
		}
	})

	t.Run("topology node Tier-1 pass enters waiting-for-peers without certified=true", func(t *testing.T) {
		n := readyNode("rack-n1", "uid-n1", map[string]string{topoKey: "rack-01", certv1.ReservationNodeUIDLabel: "uid-n1"})
		n.Annotations = map[string]string{ReservationLabel: "run-t1"}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(n).Build()

		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-t1"},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "single-v1", CertificationType: certv1.CertificationTypeSingleNode,
				Participants: []certv1.Participant{{Index: 0, NodeName: "rack-n1", NodeUID: "uid-n1"}},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseSucceeded},
		}
		if err := projectTerminal(ctx, kube, kube, run, topoKey, now); err != nil {
			t.Fatal(err)
		}

		var got corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "rack-n1"}, &got)
		if got.Labels[NodeCertifiedLabel] != "true" || got.Labels[CertifiedLabel] != "" || got.Labels[StateLabel] != StateWaitingForPeers {
			t.Fatalf("expected Tier-1 pass on topology node to wait for peers, got labels=%v", got.Labels)
		}
	})

	t.Run("Tier-2 fail marks Candidate failed preserving Tier-1 and restores Anchor state=passed", func(t *testing.T) {
		anchor := readyNode("rack-a1", "uid-a1", map[string]string{
			topoKey: "rack-01", NodeCertifiedLabel: "true", FabricCertifiedLabel: "true",
			CertifiedLabel: "true", StateLabel: "testing", certv1.ReservationNodeUIDLabel: "uid-a1",
		})
		anchor.Annotations = map[string]string{ReservationLabel: "run-t2", FabricGroupAnnotation: "rack-01"}
		cand := readyNode("rack-c4", "uid-c4", map[string]string{
			topoKey: "rack-01", NodeCertifiedLabel: "true", StateLabel: "testing", certv1.ReservationNodeUIDLabel: "uid-c4",
		})
		cand.Annotations = map[string]string{ReservationLabel: "run-t2"}

		kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(anchor, cand).Build()

		run := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-t2"},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "fabric-v1", CertificationType: certv1.CertificationTypeMultiNode, TopologyGroup: "rack-01",
				Suite: certv1.CertificationSuiteSpec{Topology: &certv1.TopologyConfig{LabelKey: topoKey}},
				Participants: []certv1.Participant{
					{Index: 0, NodeName: "rack-a1", NodeUID: "uid-a1", Role: certv1.ParticipantRoleAnchor},
					{Index: 1, NodeName: "rack-c4", NodeUID: "uid-c4", Role: certv1.ParticipantRoleCandidate},
				},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseFailed},
		}
		if err := projectTerminal(ctx, kube, kube, run, topoKey, now); err != nil {
			t.Fatal(err)
		}

		var gotA, gotC corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "rack-a1"}, &gotA)
		_ = kube.Get(ctx, types.NamespacedName{Name: "rack-c4"}, &gotC)

		if gotA.Labels[CertifiedLabel] != "true" || gotA.Labels[FabricCertifiedLabel] != "true" || gotA.Labels[StateLabel] != "passed" {
			t.Fatalf("Anchor must remain certified and restore state=passed, got %v", gotA.Labels)
		}

		if gotC.Labels[NodeCertifiedLabel] != "true" || gotC.Labels[FabricCertifiedLabel] != "false" || gotC.Labels[CertifiedLabel] != "false" || gotC.Labels[StateLabel] != "failed" || gotC.Labels[CertificationTypeLabel] != "multi-node" {
			t.Fatalf("Candidate must preserve node-certified=true and set fabric/certified=false, got %v", gotC.Labels)
		}
	})

	t.Run("rack reassignment clears stale fabric-certified while preserving node-certified", func(t *testing.T) {
		n := readyNode("moved-1", "uid-m1", map[string]string{
			topoKey: "rack-02", NodeCertifiedLabel: "true", FabricCertifiedLabel: "true", CertifiedLabel: "true",
		})
		n.Annotations = map[string]string{FabricGroupAnnotation: "rack-01"}
		applyCertificationTruthTable(n, topoKey, "")

		if n.Labels[NodeCertifiedLabel] != "true" || n.Labels[FabricCertifiedLabel] != "" || n.Labels[CertifiedLabel] != "" || n.Labels[StateLabel] != StateWaitingForPeers {
			t.Fatalf("expected rack move to invalidate only Tier 2, got labels=%v", n.Labels)
		}
	})

	t.Run("repaired live node restores certified=true on Tier-1 pass when fabric-certified matches group", func(t *testing.T) {
		n := readyNode("repaired-1", "uid-r1", map[string]string{
			topoKey: "rack-01", NodeCertifiedLabel: "true", FabricCertifiedLabel: "true", CertifiedLabel: "false",
		})
		n.Annotations = map[string]string{FabricGroupAnnotation: "rack-01"}
		applyCertificationTruthTable(n, topoKey, "")

		if n.Labels[CertifiedLabel] != "true" || n.Labels[StateLabel] != "passed" {
			t.Fatalf("expected repaired node to restore certified=true, got labels=%v", n.Labels)
		}
	})
}

func TestModeBurnDisablesRecurringAndContinuousStaggers(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC)

	recurring := sampleSuite("recurring-v1")
	n := readyNode("node-due", "uid-due", map[string]string{"nvidia.com/gpu.present": "true", CertifiedLabel: "true", NodeCertifiedLabel: "true"})
	n.Annotations = map[string]string{LastRunAtAnnotation: now.Add(-26 * time.Hour).Format(time.RFC3339)}

	kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(recurring, n).Build()

	burnRec := &AdmissionReconciler{
		Client: kube, Namespace: "certification", Mode: ModeBurn,
		RecurringCertifySuite: "recurring-v1", RecurringCertifyInterval: 24 * time.Hour,
		Now: func() time.Time { return now },
	}
	if _, err := burnRec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-due"}}); err != nil {
		t.Fatal(err)
	}

	var runs certv1.CertificationRunList

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 0 {
		t.Fatalf("expected burn mode to disable recurring runs, got %d", len(runs.Items))
	}

	// Deterministic jitter stays strictly within [0, min(interval/10, 1h)).
	j1 := recurringJitter("uid-node-a", 24*time.Hour)
	j2 := recurringJitter("uid-node-a", 24*time.Hour)

	j3 := recurringJitter("uid-node-b", 24*time.Hour)
	if j1 != j2 || j1 < 0 || j1 >= time.Hour || j3 < 0 || j3 >= time.Hour || j1 == j3 {
		t.Fatalf("unexpected recurring jitter values: j1=%v j2=%v j3=%v", j1, j2, j3)
	}

	// Switching to continuous mode admits the due recurring run with certificationType=recurring.
	contRec := &AdmissionReconciler{
		Client: kube, Namespace: "certification", Mode: ModeContinuous,
		RecurringCertifySuite: "recurring-v1", RecurringCertifyInterval: 24 * time.Hour,
		Now: func() time.Time { return now },
	}
	if _, err := contRec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-due"}}); err != nil {
		t.Fatal(err)
	}

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 1 || runs.Items[0].Spec.CertificationType != certv1.CertificationTypeRecurring {
		t.Fatalf("expected 1 recurring run in continuous mode, got %+v", runs.Items)
	}
}

func TestMultiNodeRendezvousServiceEnvAndPerParticipantStatus(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 15, 11, 0, 0, 0, time.UTC)

	suite := sampleSuite("fabric-v1")
	suite.Spec.Participants = 2
	// Stage 0: podNetwork (subdomain DNS), Stage 1: hostNetwork (NodeInternalIP fallback).
	suite.Spec.Stages[0].Participants = 2
	suite.Spec.Stages[0].Security.HostNetwork = false
	suite.Spec.Stages[1].Participants = 2
	suite.Spec.Stages[1].Security.HostNetwork = true

	n0 := readyNode("w0", "uid-w0", map[string]string{certv1.ReservationNodeUIDLabel: "uid-w0"})
	n0.Spec.Unschedulable = true
	n0.Annotations = map[string]string{ReservationLabel: "run-rdzv"}
	n1 := readyNode("w1", "uid-w1", map[string]string{certv1.ReservationNodeUIDLabel: "uid-w1"})
	n1.Spec.Unschedulable = true
	n1.Annotations = map[string]string{ReservationLabel: "run-rdzv"}

	run := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "run-rdzv", Namespace: "certification", UID: "uid-run-rdzv", Finalizers: []string{RunFinalizer}},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "fabric-v1", Suite: suite.Spec,
			CertificationType: certv1.CertificationTypeMultiNode, TopologyGroup: "rack-01",
			Participants: []certv1.Participant{
				{Index: 0, NodeName: "w0", NodeUID: "uid-w0", NodeIP: "192.0.2.10", Role: certv1.ParticipantRoleAnchor},
				{Index: 1, NodeName: "w1", NodeUID: "uid-w1", NodeIP: "192.0.2.11", Role: certv1.ParticipantRoleCandidate},
			},
		},
	}

	kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(n0, n1, run).Build()

	rec := &RunReconciler{Client: kube, APIReader: kube, WorkflowServiceAccount: "certification-workflow", Now: func() time.Time { return now }}
	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "run-rdzv"}}); err != nil {
		t.Fatalf("startWorkflow: %v", err)
	}

	// Verify run-owned headless rendezvous Service created.
	var svc corev1.Service
	if err := kube.Get(ctx, types.NamespacedName{Namespace: "certification", Name: rendezvousServiceName(run.Name)}, &svc); err != nil {
		t.Fatalf("expected headless rendezvous service: %v", err)
	}

	if svc.Spec.ClusterIP != corev1.ClusterIPNone || !svc.Spec.PublishNotReadyAddresses {
		t.Fatalf("unexpected headless service spec: %+v", svc.Spec)
	}

	// Verify podNetwork stage uses subdomain DNS while hostNetwork stage uses Rank 0 NodeInternalIP.
	wf, err := buildWorkflow(run, "certification-workflow")
	if err != nil {
		t.Fatal(err)
	}

	templates, _, _ := unstructured.NestedSlice(wf.Object, "spec", "templates")
	envMap := func(tmpl map[string]any) map[string]string {
		out := map[string]string{}

		for _, raw := range tmpl["container"].(map[string]any)["env"].([]any) {
			m := raw.(map[string]any)
			out[m["name"].(string)] = m["value"].(string)
		}

		return out
	}
	st0Tmpl := templates[1].(map[string]any)

	st0Env := envMap(st0Tmpl)
	if !strings.HasPrefix(st0Env["MASTER_ADDR"], "p0."+rendezvousServiceName(run.Name)+".certification.svc") || st0Env["CERTIFICATION_PARTICIPANT_COUNT"] != "2" || st0Env["CERTIFICATION_TOPOLOGY_GROUP"] != "rack-01" {
		t.Fatalf("unexpected podNetwork rendezvous env: %v", st0Env)
	}

	if patch, _ := st0Tmpl["podSpecPatch"].(string); !strings.Contains(patch, `"subdomain":"`+rendezvousServiceName(run.Name)+`"`) {
		t.Fatalf("expected podNetwork hostname/subdomain patch, got %q", patch)
	}

	st1Tmpl := templates[3].(map[string]any)

	st1Env := envMap(st1Tmpl)
	if st1Env["MASTER_ADDR"] != "192.0.2.10" {
		t.Fatalf("expected hostNetwork MASTER_ADDR=192.0.2.10, got %q", st1Env["MASTER_ADDR"])
	}

	// Verify per-participant measurements are preserved without overwriting across nodes.
	nodesMap := map[string]any{
		"n0": map[string]any{
			"type": "Pod", "displayName": "s00-gpu-inventory-p0", "phase": "Succeeded",
			"outputs": map[string]any{"exitCode": "0", "parameters": []any{
				map[string]any{"name": "verdict", "value": "Pass"},
				map[string]any{"name": "measurements", "value": `{"scriptResult":"Pass","eccUncorrectableCount":0}`},
			}},
		},
		"n1": map[string]any{
			"type": "Pod", "displayName": "s00-gpu-inventory-p1", "phase": "Failed",
			"outputs": map[string]any{"exitCode": "1", "parameters": []any{
				map[string]any{"name": "verdict", "value": "Fail"},
				map[string]any{"name": "reason", "value": "LinkDown"},
				map[string]any{"name": "measurements", "value": `{"scriptResult":"Fail","eccUncorrectableCount":2}`},
			}},
		},
	}

	st := evaluateStageFromNodes(suite.Spec.Stages[0], run.Spec.Participants, []string{"s00-gpu-inventory-p0", "s00-gpu-inventory-p1"}, nodesMap, nil, true)
	if len(st.Participants) != 2 {
		t.Fatalf("expected 2 per-participant statuses, got %d", len(st.Participants))
	}

	if st.Participants[0].NodeName != "w0" || st.Participants[0].Verdict != certv1.StageVerdictPass || *st.Participants[0].Measurements["eccUncorrectableCount"].IntegerValue != 0 {
		t.Fatalf("unexpected participant 0 status: %+v", st.Participants[0])
	}

	if st.Participants[1].NodeName != "w1" || st.Participants[1].Verdict != certv1.StageVerdictFail || *st.Participants[1].Measurements["eccUncorrectableCount"].IntegerValue != 2 {
		t.Fatalf("unexpected participant 1 status: %+v", st.Participants[1])
	}
}
