// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

func TestCertificationMetricsCollector(t *testing.T) {
	t.Parallel()
	scheme := newTestScheme(t)
	now := metav1.NewTime(time.Date(2026, 12, 11, 10, 0, 0, 0, time.UTC))
	bw := "412.5"
	run := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "run-1", Namespace: "certification", UID: "uid-1"},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "gpu-suite-v1",
			Suite: certv1.CertificationSuiteSpec{
				Stages: []certv1.CertificationStage{
					{
						Name:    "nccl",
						Image:   "img:1",
						Command: []string{"/bin/true"},
						Metrics: []certv1.MetricDefinition{{Name: "peakBW", Type: certv1.MetricValueTypeBandwidth, Unit: "GB/s"}},
					},
				},
			},
			Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "n-0"}},
		},
		Status: certv1.CertificationRunStatus{
			Phase:      certv1.RunPhaseSucceeded,
			FinishedAt: &now,
			Stages: []certv1.StageStatus{{
				Name:         "nccl",
				Phase:        certv1.StagePhaseSucceeded,
				Verdict:      certv1.StageVerdictPass,
				Measurements: map[string]certv1.TypedValue{"peakBW": {Type: certv1.TypedValueTypeDecimal, DecimalValue: &bw}},
			}},
		},
	}

	kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(run).Build()
	reg := prometheus.NewRegistry()
	reg.MustRegister(NewCertificationMetricsCollector(kube))

	families, err := reg.Gather()
	if err != nil {
		t.Fatalf("gather metrics: %v", err)
	}

	found := map[string]bool{}
	for _, fam := range families {
		found[fam.GetName()] = true
	}

	for _, want := range []string{
		"unbounded_certification_node_status",
		"unbounded_certification_run_finished_timestamp_seconds",
		"unbounded_certification_stage_verdict",
		"unbounded_certification_measurement",
	} {
		if !found[want] {
			t.Fatalf("missing metric %s (got %v)", want, found)
		}
	}
}

func TestCertificationMetricsCollectorCanceledPendingAndStagePrecedence(t *testing.T) {
	t.Parallel()
	scheme := newTestScheme(t)

	canceledRun := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "run-canceled", Namespace: "certification", UID: "u-c"},
		Spec: certv1.CertificationRunSpec{
			SuiteName:    "suite-a",
			Participants: []certv1.Participant{{Index: 0, NodeName: "worker-canceled", NodeUID: "n-c"}},
			Suite: certv1.CertificationSuiteSpec{
				Stages: []certv1.CertificationStage{
					{Name: "st-fail", Image: "img", Command: []string{"true"}},
					{Name: "st-skip", Image: "img", Command: []string{"true"}},
				},
			},
		},
		Status: certv1.CertificationRunStatus{
			Phase: certv1.RunPhaseCanceled,
			Stages: []certv1.StageStatus{
				{Name: "st-fail", Phase: certv1.StagePhaseFailed, Verdict: certv1.StageVerdictFail},
				{Name: "st-skip", Phase: certv1.StagePhaseSkipped, Verdict: certv1.StageVerdictSkipped},
			},
		},
	}

	emptyPhaseRun := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "run-empty", Namespace: "certification", UID: "u-e"},
		Spec: certv1.CertificationRunSpec{
			SuiteName:    "suite-a",
			Participants: []certv1.Participant{{Index: 0, NodeName: "worker-empty", NodeUID: "n-e"}},
			Suite: certv1.CertificationSuiteSpec{
				Stages: []certv1.CertificationStage{{Name: "s0", Image: "img", Command: []string{"true"}}},
			},
		},
	}

	kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(canceledRun, emptyPhaseRun).Build()
	reg := prometheus.NewRegistry()
	reg.MustRegister(NewCertificationMetricsCollector(kube))

	families, err := reg.Gather()
	if err != nil {
		t.Fatal(err)
	}

	for _, fam := range families {
		if fam.GetName() != "unbounded_certification_node_status" {
			continue
		}

		for _, m := range fam.GetMetric() {
			lbls := map[string]string{}
			for _, lp := range m.GetLabel() {
				lbls[lp.GetName()] = lp.GetValue()
			}

			switch lbls["node"] {
			case "worker-canceled":
				if lbls["status"] != "canceled" {
					t.Fatalf("canceled status = %q, want canceled", lbls["status"])
				}

				if lbls["stage"] != "st-fail" {
					t.Fatalf("expected failed stage preferred over skipped, got %q", lbls["stage"])
				}
			case "worker-empty":
				if lbls["phase"] != "Pending" || lbls["status"] != "pending" {
					t.Fatalf("empty phase = %q / %q, want Pending / pending", lbls["phase"], lbls["status"])
				}
			}
		}
	}

	// Stage with empty Phase must not outrank real stage phases.
	name, idx, total := currentStageSummary(&certv1.CertificationRun{
		Spec: certv1.CertificationRunSpec{
			Suite: certv1.CertificationSuiteSpec{
				Stages: []certv1.CertificationStage{
					{Name: "s0", Image: "img", Command: []string{"true"}},
					{Name: "s1", Image: "img", Command: []string{"true"}},
				},
			},
		},
		Status: certv1.CertificationRunStatus{
			Stages: []certv1.StageStatus{
				{Name: "s0", Phase: certv1.StagePhaseSkipped},
				{Name: "s1", Phase: ""},
			},
		},
	})
	if name != "s0" || idx != 1 || total != 2 {
		t.Fatalf("currentStageSummary = (%q, %d, %d), want (s0, 1, 2)", name, idx, total)
	}
}

func TestCertificationMetricsCollectorMultiNodeAnchorProtectionAndWaitingNodes(t *testing.T) {
	t.Parallel()
	scheme := newTestScheme(t)

	suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
	waitingNode := tier1PassedNode("node-wait-1", "rack-01", time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC))

	bwAnchor, bwCand := "410.0", "12.5"
	failedFabricRun := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "run-f1", Namespace: "certification", UID: "u-f1"},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "fabric-v1", CertificationType: certv1.CertificationTypeMultiNode, TopologyGroup: "rack-01",
			Suite: suite.Spec,
			Participants: []certv1.Participant{
				{Index: 0, NodeName: "node-cand", NodeUID: "u-cand", Role: certv1.ParticipantRoleCandidate},
				{Index: 1, NodeName: "node-anchor", NodeUID: "u-anch", Role: certv1.ParticipantRoleAnchor},
			},
		},
		Status: certv1.CertificationRunStatus{
			Phase: certv1.RunPhaseFailed,
			Stages: []certv1.StageStatus{{
				Name: "gpu-inventory", Phase: certv1.StagePhaseFailed, Verdict: certv1.StageVerdictFail,
				Participants: []certv1.ParticipantStageStatus{
					{Index: 0, NodeName: "node-cand", Role: certv1.ParticipantRoleCandidate, Verdict: certv1.StageVerdictFail, Measurements: map[string]certv1.TypedValue{"peakBW": {Type: certv1.TypedValueTypeDecimal, DecimalValue: &bwCand}}},
					{Index: 1, NodeName: "node-anchor", Role: certv1.ParticipantRoleAnchor, Verdict: certv1.StageVerdictPass, Measurements: map[string]certv1.TypedValue{"peakBW": {Type: certv1.TypedValueTypeDecimal, DecimalValue: &bwAnchor}}},
				},
			}},
		},
	}

	kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(suite, waitingNode, failedFabricRun).Build()
	reg := prometheus.NewRegistry()
	reg.MustRegister(NewCertificationMetricsCollector(kube))

	families, err := reg.Gather()
	if err != nil {
		t.Fatal(err)
	}

	var (
		gotAnchorStatus, gotCandStatus string
		gotPartMeas                    int
		gotWaiting                     float64
	)

	for _, fam := range families {
		switch fam.GetName() {
		case "unbounded_certification_node_status":
			for _, m := range fam.GetMetric() {
				lbls := map[string]string{}
				for _, lp := range m.GetLabel() {
					lbls[lp.GetName()] = lp.GetValue()
				}

				switch lbls["node"] {
				case "node-anchor":
					gotAnchorStatus = lbls["status"]
				case "node-cand":
					gotCandStatus = lbls["status"]
				}
			}
		case "unbounded_certification_participant_measurement":
			gotPartMeas = len(fam.GetMetric())
		case "unbounded_certification_topology_waiting_nodes":
			for _, m := range fam.GetMetric() {
				gotWaiting = m.GetGauge().GetValue()
			}
		}
	}

	if gotAnchorStatus != "passed" || gotCandStatus != "failed" {
		t.Fatalf("expected Anchor=passed and Candidate=failed, got Anchor=%q Candidate=%q", gotAnchorStatus, gotCandStatus)
	}

	if gotPartMeas != 2 {
		t.Fatalf("expected 2 per-participant measurement series, got %d", gotPartMeas)
	}

	if gotWaiting != 1 {
		t.Fatalf("expected topology_waiting_nodes=1 for rack-01, got %v", gotWaiting)
	}
}
