// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"fmt"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	dto "github.com/prometheus/client_model/go"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestCertificationMetricsCollectorPublishesActiveCompletedStageMinimum(t *testing.T) {
	t.Parallel()

	first := "812.5"
	second := "799.25"
	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "active-run",
			Namespace: "project-signal",
			UID:       types.UID("run-uid"),
		},
		Spec: signalv1.CertificationRunSpec{
			Participants: []signalv1.Participant{{
				NodeName: "participant-0",
				NodeUID:  types.UID("node-uid"),
			}},
		},
		Status: signalv1.CertificationRunStatus{
			Phase: signalv1.RunPhaseRunning,
			Evidence: signalv1.EvidenceStatus{
				Identity: &signalv1.QualificationEvidenceIdentity{
					Stages: []signalv1.StageEvidenceSummary{{
						Name: "r07-gpu-gemm-bf16",
						Measurements: []signalv1.MetricMeasurement{
							{
								Name: "gpu0MinTflops",
								Value: signalv1.TypedValue{
									Type:         signalv1.TypedValueTypeDecimal,
									DecimalValue: &first,
								},
								Unit: "TFLOP/s",
							},
							{
								Name: "gpu1MinTflops",
								Value: signalv1.TypedValue{
									Type:         signalv1.TypedValueTypeDecimal,
									DecimalValue: &second,
								},
								Unit: "TFLOP/s",
							},
						},
					}},
				},
			},
		},
	}

	families := gatherCertificationMetrics(t, run)

	completed := families["project_signal_fleet_certification_measurement"]
	if completed == nil || len(completed.Metric) != 2 {
		t.Fatalf("completed measurements = %#v, want 2", completed)
	}

	assertMetricLabels(t, completed.Metric[0], map[string]string{
		"namespace": "project-signal",
		"run":       "active-run",
		"run_uid":   "run-uid",
		"stage":     "r07-gpu-gemm-bf16",
		"metric_id": "gpu0MinTflops",
		"unit":      "TFLOP/s",
	})

	minimum := families["project_signal_fleet_certification_r07_assertion_decimal"]
	if minimum == nil || len(minimum.Metric) != 1 ||
		minimum.Metric[0].Gauge == nil ||
		minimum.Metric[0].Gauge.GetValue() != 799.25 {
		t.Fatalf("minimum metric = %#v, want 799.25", minimum)
	}

	assertMetricLabels(t, minimum.Metric[0], map[string]string{
		"namespace": "project-signal",
		"run":       "active-run",
		"run_uid":   "run-uid",
		"assertion": "bf16-throughput",
	})
}

func TestCertificationMetricsCollectorOmitsMissingMeasurements(t *testing.T) {
	t.Parallel()

	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "active-run", Namespace: "project-signal"},
		Spec: signalv1.CertificationRunSpec{
			Participants: []signalv1.Participant{{NodeName: "participant-0", NodeUID: "node-uid"}},
		},
		Status: signalv1.CertificationRunStatus{
			Phase: signalv1.RunPhaseRunning,
			Evidence: signalv1.EvidenceStatus{
				Identity: &signalv1.QualificationEvidenceIdentity{
					Stages: []signalv1.StageEvidenceSummary{{Name: "r07-gpu-gemm-bf16"}},
				},
			},
		},
	}

	families := gatherCertificationMetrics(t, run)
	if families["project_signal_fleet_certification_measurement"] != nil {
		t.Fatalf("unexpected completed metrics without measurements: %#v", families)
	}

	if families["project_signal_fleet_certification_r07_assertion_decimal"] != nil {
		t.Fatalf("unexpected metrics without measurements: %#v", families)
	}
}

func TestCertificationMetricsCollectorPublishesRetainedRunCompletion(t *testing.T) {
	t.Parallel()

	finishedAt := metav1.NewTime(time.Date(2026, time.November, 17, 18, 25, 37, 0, time.UTC))
	run := certificationStatusRun(
		"retained-run",
		"2026-11-17T18:00:00Z",
		signalv1.RunPhaseSucceeded,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseSucceeded},
	)
	run.Status.Evidence.Identity = &signalv1.QualificationEvidenceIdentity{
		Stages: []signalv1.StageEvidenceSummary{{FinishedAt: finishedAt}},
	}

	families := gatherCertificationMetrics(t, run)

	completions := families["project_signal_fleet_certification_run_finished_timestamp_seconds"]
	if completions == nil || len(completions.Metric) != 1 {
		t.Fatalf("run completion metrics = %#v, want one", completions)
	}

	metric := completions.Metric[0]
	if metric.Gauge == nil || metric.Gauge.GetValue() != float64(finishedAt.Unix()) {
		t.Fatalf("finished timestamp = %#v, want %d", metric.Gauge, finishedAt.Unix())
	}

	assertMetricLabels(t, metric, map[string]string{
		"namespace": "project-signal",
		"run":       "retained-run",
		"run_uid":   "retained-run-uid",
		"profile":   "profile-v1",
		"suite":     "suite-v1",
		"phase":     "Succeeded",
	})
}

func TestCertificationMetricsCollectorPublishesRunParticipants(t *testing.T) {
	t.Parallel()

	run := certificationStatusRun(
		"retained-run",
		"2026-11-17T18:00:00Z",
		signalv1.RunPhaseSucceeded,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseSucceeded},
	)
	run.Spec.Campaign = &signalv1.CampaignRunIdentity{
		Name:     "initial-validation",
		UID:      "campaign-uid",
		Sequence: 2,
	}
	run.Spec.Participants = append(run.Spec.Participants, signalv1.Participant{
		NodeName: "participant-1",
		NodeUID:  "node-uid-1",
	})

	families := gatherCertificationMetrics(t, run)

	participants := families["project_signal_fleet_certification_run_participant_info"]
	if participants == nil || len(participants.Metric) != 2 {
		t.Fatalf("run participant metrics = %#v, want two", participants)
	}

	assertMetricLabels(t, participants.Metric[0], map[string]string{
		"namespace": "project-signal",
		"run":       "retained-run",
		"run_uid":   "retained-run-uid",
		"node":      "participant-0",
		"node_uid":  "node-uid",
		"profile":   "profile-v1",
		"suite":     "suite-v1",
		"campaign":  "initial-validation",
	})
	assertMetricLabels(t, participants.Metric[1], map[string]string{
		"namespace": "project-signal",
		"run":       "retained-run",
		"run_uid":   "retained-run-uid",
		"node":      "participant-1",
		"node_uid":  "node-uid-1",
		"profile":   "profile-v1",
		"suite":     "suite-v1",
		"campaign":  "initial-validation",
	})
}

func TestCertificationMetricsCollectorPublishesCampaignHistory(t *testing.T) {
	t.Parallel()

	deadline := metav1.NewTime(time.Date(2026, time.November, 18, 22, 0, 0, 0, time.UTC))
	campaign := &signalv1.CertificationCampaign{
		ObjectMeta: metav1.ObjectMeta{
			Name:       "initial-validation",
			Namespace:  "project-signal",
			Generation: 7,
		},
		Spec: signalv1.CertificationCampaignSpec{
			Profile:   signalv1.PinnedProfile{Name: "complete-profile"},
			Suite:     signalv1.PinnedSuite{Name: "complete-suite"},
			NodeName:  "participant-0",
			NodeUID:   types.UID("node-uid"),
			StartedAt: metav1.NewTime(time.Date(2026, time.November, 18, 20, 0, 0, 0, time.UTC)),
			Deadline:  deadline,
		},
		Status: signalv1.CertificationCampaignStatus{
			ObservedGeneration: 7,
			Phase:              signalv1.CampaignPhaseRunning,
			StartedRuns:        4,
			SucceededRuns:      2,
			FailedRuns:         1,
			InconclusiveRuns:   1,
		},
	}

	families := gatherCertificationMetricsObjects(t, campaign)

	info := families["project_signal_certification_campaign_info"]
	if info == nil || len(info.Metric) != 1 || info.Metric[0].Gauge.GetValue() != 1 {
		t.Fatalf("campaign info = %#v", info)
	}

	assertMetricLabels(t, info.Metric[0], map[string]string{
		"namespace": "project-signal",
		"campaign":  "initial-validation",
		"node":      "participant-0",
		"node_uid":  "node-uid",
		"profile":   "complete-profile",
		"suite":     "complete-suite",
		"phase":     "Running",
	})

	runs := families["project_signal_certification_campaign_runs"]
	if runs == nil || len(runs.Metric) != 5 {
		t.Fatalf("campaign run metrics = %#v, want 5", runs)
	}

	deadlineMetric := families["project_signal_certification_campaign_deadline_timestamp_seconds"]
	if deadlineMetric == nil ||
		len(deadlineMetric.Metric) != 1 ||
		deadlineMetric.Metric[0].Gauge.GetValue() != float64(deadline.Unix()) {
		t.Fatalf("campaign deadline = %#v", deadlineMetric)
	}

	generationMetric := families[signalv1.MetricAcceptanceCampaignGeneration]
	if generationMetric == nil ||
		len(generationMetric.Metric) != 1 ||
		generationMetric.Metric[0].Gauge.GetValue() != 7 {
		t.Fatalf("campaign generation = %#v", generationMetric)
	}

	startedMetric := families[signalv1.MetricAcceptanceCampaignStartTimestamp]
	if startedMetric == nil ||
		len(startedMetric.Metric) != 1 ||
		startedMetric.Metric[0].Gauge.GetValue() != float64(campaign.Spec.StartedAt.Unix()) {
		t.Fatalf("campaign started timestamp = %#v", startedMetric)
	}
}

func TestCertificationMetricsCollectorPublishesLatestNodeStatusAndStage(t *testing.T) {
	t.Parallel()

	oldRun := certificationStatusRun(
		"old-run",
		"2026-01-01T00:00:00Z",
		signalv1.RunPhaseFailed,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseFailed},
	)
	oldRun.Spec.Participants[0].NodeUID = "old-node-uid"
	newRun := certificationStatusRun(
		"new-run",
		"2026-01-02T00:00:00Z",
		signalv1.RunPhaseRunning,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseRunning},
	)

	families := gatherCertificationMetrics(t, oldRun, newRun)

	status := families["project_signal_fleet_node_certification_status"]
	if status == nil || len(status.Metric) != 1 {
		t.Fatalf("node status metrics = %#v, want one latest metric", status)
	}

	assertMetricLabels(t, status.Metric[0], map[string]string{
		"namespace":   "project-signal",
		"node":        "participant-0",
		"node_uid":    "node-uid",
		"profile":     "profile-v1",
		"suite":       "suite-v1",
		"status":      "certifying",
		"phase":       "Running",
		"stage":       "r02-second",
		"stage_index": "2",
		"stage_total": "2",
	})
}

func TestCertificationMetricsCollectorPublishesTerminalNodeStatus(t *testing.T) {
	t.Parallel()

	succeeded := certificationStatusRun(
		"succeeded-run",
		"2026-01-01T00:00:00Z",
		signalv1.RunPhaseSucceeded,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseSucceeded},
	)
	succeeded.Spec.Participants[0].NodeName = "passed-node"
	succeeded.Spec.Participants[0].NodeUID = "passed-node-uid"

	failed := certificationStatusRun(
		"failed-run",
		"2026-01-01T00:00:00Z",
		signalv1.RunPhaseInconclusive,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseInconclusive},
	)
	failed.Spec.Participants[0].NodeName = "failed-node"
	failed.Spec.Participants[0].NodeUID = "failed-node-uid"

	families := gatherCertificationMetrics(t, succeeded, failed)

	status := families["project_signal_fleet_node_certification_status"]
	if status == nil || len(status.Metric) != 2 {
		t.Fatalf("node status metrics = %#v, want two metrics", status)
	}

	labelsByNode := make(map[string]map[string]string, len(status.Metric))
	for _, metric := range status.Metric {
		labels := metricLabels(metric)
		labelsByNode[labels["node"]] = labels
	}

	if labelsByNode["passed-node"]["status"] != "passed" ||
		labelsByNode["passed-node"]["stage"] != "complete" {
		t.Fatalf("passed labels = %#v", labelsByNode["passed-node"])
	}

	if labelsByNode["failed-node"]["status"] != "failed" ||
		labelsByNode["failed-node"]["stage"] != "r02-second" {
		t.Fatalf("failed labels = %#v", labelsByNode["failed-node"])
	}
}

func TestCertificationMetricsCollectorPublishesCanceledResolvedStage(t *testing.T) {
	t.Parallel()

	run := certificationStatusRun(
		"canceled-run",
		"2026-01-01T00:00:00Z",
		signalv1.RunPhaseCancelled,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseInconclusive},
	)

	families := gatherCertificationMetrics(t, run)

	status := families["project_signal_fleet_node_certification_status"]
	if status == nil || len(status.Metric) != 1 {
		t.Fatalf("node status metrics = %#v, want one metric", status)
	}

	assertMetricLabels(t, status.Metric[0], map[string]string{
		"status":      "failed",
		"phase":       "Canceled",
		"stage":       "r02-second",
		"stage_index": "2",
		"stage_total": "2",
	})
}

func TestCurrentParticipantStageReportsCanceledBeforeStart(t *testing.T) {
	t.Parallel()

	run := certificationStatusRun(
		"canceled-before-start",
		"2026-01-01T00:00:00Z",
		signalv1.RunPhaseCancelled,
		nil,
	)

	stage, index, total := currentParticipantStage(run, 0)
	if stage != "canceled" || index != 0 || total != 2 {
		t.Fatalf("stage = %q %d/%d, want canceled 0/2", stage, index, total)
	}
}

func TestCertificationMetricsCollectorUsesParticipantSpecificStage(t *testing.T) {
	t.Parallel()

	run := certificationStatusRun(
		"role-run",
		"2026-01-01T00:00:00Z",
		signalv1.RunPhaseRunning,
		[]signalv1.CheckPhase{signalv1.CheckPhaseRunning, signalv1.CheckPhasePending},
	)
	run.Spec.Participants = append(run.Spec.Participants, signalv1.Participant{
		NodeName: "participant-1",
		NodeUID:  "node-uid-1",
	})
	run.Spec.ResolvedPlan.Phases[0].Stages[0].ParticipantRoles = []signalv1.ResolvedStageParticipantRoleBinding{{
		Role:               "primary",
		ParticipantIndexes: []int32{0},
	}}
	run.Spec.ResolvedPlan.Phases[0].Stages[1].ParticipantRoles = []signalv1.ResolvedStageParticipantRoleBinding{{
		Role:               "secondary",
		ParticipantIndexes: []int32{1},
	}}

	families := gatherCertificationMetrics(t, run)

	status := families["project_signal_fleet_node_certification_status"]
	if status == nil || len(status.Metric) != 2 {
		t.Fatalf("node status metrics = %#v, want two metrics", status)
	}

	labelsByNode := make(map[string]map[string]string, len(status.Metric))
	for _, metric := range status.Metric {
		labels := metricLabels(metric)
		labelsByNode[labels["node"]] = labels
	}

	if labelsByNode["participant-0"]["stage"] != "r01-first" ||
		labelsByNode["participant-1"]["stage"] != "r02-second" {
		t.Fatalf("participant stages = %#v", labelsByNode)
	}
}

func TestCertificationMetricsCollectorPublishes5000NodeFleet(t *testing.T) {
	t.Parallel()

	const fleetSize = 5000

	runs := make([]*signalv1.CertificationRun, fleetSize)
	for index := range fleetSize {
		run := certificationStatusRun(
			fmt.Sprintf("fleet-run-%04d", index),
			"2026-01-01T00:00:00Z",
			signalv1.RunPhaseRunning,
			[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseRunning},
		)
		run.Spec.Participants[0].NodeName = fmt.Sprintf("participant-%04d", index)
		run.Spec.Participants[0].NodeUID = types.UID(fmt.Sprintf("node-uid-%04d", index))
		runs[index] = run
	}

	families := gatherCertificationMetrics(t, runs...)

	status := families["project_signal_fleet_node_certification_status"]
	if status == nil || len(status.Metric) != fleetSize {
		t.Fatalf("node status metric count = %d, want %d", len(status.GetMetric()), fleetSize)
	}
}

func TestAcceptanceMetricsMatchPersistedLifecycleContract(t *testing.T) {
	t.Parallel()

	startedAt := metav1.NewTime(time.Date(2026, time.December, 1, 1, 2, 3, 0, time.UTC))
	finishedAt := metav1.NewTime(time.Date(2026, time.December, 1, 2, 3, 4, 0, time.UTC))
	run := certificationStatusRun(
		"contract-run",
		"2026-12-01T01:00:00Z",
		signalv1.RunPhaseFailed,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseFailed},
	)
	run.Spec.Intent = &signalv1.RunIntent{
		Purpose:               signalv1.RunPurposeSmoke,
		ExecutionPath:         signalv1.RunExecutionPathExact,
		QualificationEligible: false,
	}
	run.Status.Lifecycle = signalv1.RunLifecycleStatus{
		Verdict:           signalv1.AcceptanceVerdictFailed,
		Stage:             signalv1.AcceptanceLifecycleStageReleased,
		Blocker:           signalv1.AcceptanceBlockerNone,
		ClosedReason:      signalv1.AcceptanceClosedReasonRequiredStageFailed,
		CurrentStage:      "r02-second",
		CurrentStageIndex: 2,
		CurrentStageTotal: 2,
		StartedAt:         &startedAt,
		FinishedAt:        &finishedAt,
	}
	run.Status.Evidence.Digest = "sha256:" + strings.Repeat("a", 64)

	families := gatherCertificationMetrics(t, run)

	lifecycle := families[signalv1.MetricAcceptanceLifecycle]
	if lifecycle == nil || len(lifecycle.Metric) != 1 {
		t.Fatalf("acceptance lifecycle = %#v", lifecycle)
	}

	assertMetricLabels(t, lifecycle.Metric[0], map[string]string{
		"namespace":     "project-signal",
		"node":          "participant-0",
		"profile":       "profile-v1",
		"suite":         "suite-v1",
		"purpose":       "Smoke",
		"verdict":       "Failed",
		"stage":         "Released",
		"blocker":       "None",
		"closed_reason": "RequiredStageFailed",
	})

	if labels := metricLabels(lifecycle.Metric[0]); labels["run"] != "" || labels["run_uid"] != "" {
		t.Fatalf("acceptance lifecycle exposed Run identity labels: %#v", labels)
	}

	if got := families[signalv1.MetricAcceptanceCurrentStage].Metric[0].Gauge.GetValue(); got != 2 {
		t.Fatalf("current stage = %v, want 2", got)
	}

	if got := families[signalv1.MetricAcceptanceStartedTimestamp].Metric[0].Gauge.GetValue(); got != float64(startedAt.Unix()) {
		t.Fatalf("started timestamp = %v, want %d", got, startedAt.Unix())
	}

	if got := families[signalv1.MetricAcceptanceFinishedTimestamp].Metric[0].Gauge.GetValue(); got != float64(finishedAt.Unix()) {
		t.Fatalf("finished timestamp = %v, want %d", got, finishedAt.Unix())
	}

	evidence := families[signalv1.MetricAcceptanceEvidenceInfo]
	assertMetricLabels(t, evidence.Metric[0], map[string]string{
		"digest": run.Status.Evidence.Digest,
	})
}

func TestAcceptanceMetricsReconstructFromStatusAfterCollectorRestart(t *testing.T) {
	t.Parallel()

	run := certificationStatusRun(
		"restart-run",
		"2026-12-01T01:00:00Z",
		signalv1.RunPhaseRunning,
		[]signalv1.CheckPhase{signalv1.CheckPhaseRunning, signalv1.CheckPhasePending},
	)
	run.Status.Lifecycle = signalv1.RunLifecycleStatus{
		Verdict:           signalv1.AcceptanceVerdictRunning,
		Stage:             signalv1.AcceptanceLifecycleStageExecuting,
		Blocker:           signalv1.AcceptanceBlockerNone,
		ClosedReason:      signalv1.AcceptanceClosedReasonNone,
		CurrentStage:      "r01-first",
		CurrentStageIndex: 1,
		CurrentStageTotal: 2,
	}

	first := gatherCertificationMetrics(t, run)
	second := gatherCertificationMetrics(t, run.DeepCopy())

	firstMetric := first[signalv1.MetricAcceptanceLifecycle].Metric[0]

	secondMetric := second[signalv1.MetricAcceptanceLifecycle].Metric[0]
	if !reflect.DeepEqual(metricLabels(firstMetric), metricLabels(secondMetric)) ||
		firstMetric.Gauge.GetValue() != secondMetric.Gauge.GetValue() {
		t.Fatalf("reconstructed metric changed: first=%#v second=%#v", firstMetric, secondMetric)
	}
}

func TestAcceptanceMetricLabelsMatchFrozenContract(t *testing.T) {
	t.Parallel()

	startedAt := metav1.NewTime(time.Date(2026, time.December, 1, 1, 2, 3, 0, time.UTC))
	finishedAt := metav1.NewTime(time.Date(2026, time.December, 1, 2, 3, 4, 0, time.UTC))
	run := certificationStatusRun(
		"fixture-run",
		"2026-12-01T01:00:00Z",
		signalv1.RunPhaseSucceeded,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded},
	)
	run.Status.Lifecycle = signalv1.RunLifecycleStatus{
		Verdict:           signalv1.AcceptanceVerdictPassed,
		Stage:             signalv1.AcceptanceLifecycleStageReleased,
		Blocker:           signalv1.AcceptanceBlockerNone,
		ClosedReason:      signalv1.AcceptanceClosedReasonPassed,
		CurrentStage:      "complete",
		CurrentStageIndex: 1,
		CurrentStageTotal: 1,
		StartedAt:         &startedAt,
		FinishedAt:        &finishedAt,
	}
	run.Status.Evidence.Digest = "sha256:" + strings.Repeat("c", 64)

	campaign := &signalv1.CertificationCampaign{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "fixture-campaign",
			Namespace: run.Namespace,
		},
		Spec: signalv1.CertificationCampaignSpec{
			Profile:   run.Spec.Profile,
			Suite:     run.Spec.Suite,
			NodeName:  run.Spec.Participants[0].NodeName,
			NodeUID:   run.Spec.Participants[0].NodeUID,
			StartedAt: startedAt,
			Deadline:  metav1.NewTime(startedAt.Add(time.Hour)),
		},
		Status: signalv1.CertificationCampaignStatus{
			ObservedGeneration: 3,
			Phase:              signalv1.CampaignPhaseRunning,
		},
	}

	families := gatherCertificationMetricsObjects(t, run, campaign)

	contract, err := signalv1.OperatorExperienceContractFixture()
	if err != nil {
		t.Fatal(err)
	}

	for _, metricContract := range contract.Metrics {
		family := families[metricContract.Name]
		if family == nil || len(family.Metric) == 0 {
			t.Fatalf("contract metric family %q is absent", metricContract.Name)
		}

		actual := make([]string, 0, len(family.Metric[0].Label))
		for _, label := range family.Metric[0].Label {
			actual = append(actual, label.GetName())
		}

		expected := append([]string(nil), metricContract.Labels...)

		slices.Sort(actual)
		slices.Sort(expected)

		if !slices.Equal(actual, expected) {
			t.Fatalf("metric %q labels = %#v, fixture = %#v", metricContract.Name, actual, expected)
		}
	}
}

func TestAcceptanceMetricFamiliesStayWithinFrozenSeriesBudget(t *testing.T) {
	t.Parallel()

	startedAt := metav1.NewTime(time.Date(2026, time.December, 1, 1, 2, 3, 0, time.UTC))
	finishedAt := metav1.NewTime(time.Date(2026, time.December, 1, 2, 3, 4, 0, time.UTC))
	run := certificationStatusRun(
		"budget-run",
		"2026-12-01T01:00:00Z",
		signalv1.RunPhaseSucceeded,
		[]signalv1.CheckPhase{signalv1.CheckPhaseSucceeded, signalv1.CheckPhaseSucceeded},
	)
	run.Status.Lifecycle = signalv1.RunLifecycleStatus{
		Verdict:           signalv1.AcceptanceVerdictPassed,
		Stage:             signalv1.AcceptanceLifecycleStageReleased,
		Blocker:           signalv1.AcceptanceBlockerNone,
		ClosedReason:      signalv1.AcceptanceClosedReasonPassed,
		CurrentStage:      "complete",
		CurrentStageIndex: 2,
		CurrentStageTotal: 2,
		StartedAt:         &startedAt,
		FinishedAt:        &finishedAt,
	}
	run.Status.Evidence.Digest = "sha256:" + strings.Repeat("b", 64)

	campaign := &signalv1.CertificationCampaign{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "budget-campaign",
			Namespace: run.Namespace,
		},
		Spec: signalv1.CertificationCampaignSpec{
			Profile:   run.Spec.Profile,
			Suite:     run.Spec.Suite,
			NodeName:  run.Spec.Participants[0].NodeName,
			NodeUID:   run.Spec.Participants[0].NodeUID,
			StartedAt: startedAt,
			Deadline:  metav1.NewTime(startedAt.Add(time.Hour)),
		},
		Status: signalv1.CertificationCampaignStatus{
			ObservedGeneration: 2,
			Phase:              signalv1.CampaignPhaseRunning,
		},
	}

	families := gatherCertificationMetricsObjects(t, run, campaign)

	contract, err := signalv1.OperatorExperienceContractFixture()
	if err != nil {
		t.Fatal(err)
	}

	nodeSeries := 0
	campaignSeries := 0

	for _, metric := range contract.Metrics {
		family := families[metric.Name]
		if family == nil {
			t.Fatalf("metric family %q is absent", metric.Name)
		}

		switch {
		case slices.Contains(metric.Labels, "node"):
			nodeSeries += len(family.Metric)
		case slices.Contains(metric.Labels, "campaign"):
			campaignSeries += len(family.Metric)
		default:
			continue
		}
	}

	if nodeSeries != contract.SeriesBudgetPerNode {
		t.Fatalf("acceptance node series = %d, budget = %d", nodeSeries, contract.SeriesBudgetPerNode)
	}

	if campaignSeries != contract.SeriesBudgetCampaign {
		t.Fatalf(
			"acceptance campaign series = %d, budget = %d",
			campaignSeries,
			contract.SeriesBudgetCampaign,
		)
	}
}

func TestCurrentLegacyCheckReportsTerminalFailureBeforePendingCheck(t *testing.T) {
	t.Parallel()

	run := &signalv1.CertificationRun{
		Spec: signalv1.CertificationRunSpec{
			Checks: make([]signalv1.CertificationCheckSnapshot, 3),
		},
		Status: signalv1.CertificationRunStatus{
			Phase: signalv1.RunPhaseFailed,
			Checks: []signalv1.CheckStatus{
				{Phase: signalv1.CheckPhaseSucceeded},
				{Phase: signalv1.CheckPhaseFailed},
				{Phase: signalv1.CheckPhasePending},
			},
		},
	}

	stage, index, total := currentLegacyCheck(run)
	if stage != "check-002" || index != 2 || total != 3 {
		t.Fatalf("legacy stage = %q %d/%d, want check-002 2/3", stage, index, total)
	}
}

func certificationStatusRun(
	name string,
	createdAt string,
	phase signalv1.RunPhase,
	checks []signalv1.CheckPhase,
) *signalv1.CertificationRun {
	created, err := time.Parse(time.RFC3339, createdAt)
	if err != nil {
		panic(err)
	}

	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:              name,
			Namespace:         "project-signal",
			UID:               types.UID(name + "-uid"),
			CreationTimestamp: metav1.NewTime(created),
		},
		Spec: signalv1.CertificationRunSpec{
			Profile: signalv1.PinnedProfile{Name: "profile-v1"},
			Suite:   signalv1.PinnedSuite{Name: "suite-v1"},
			Participants: []signalv1.Participant{{
				NodeName: "participant-0",
				NodeUID:  "node-uid",
			}},
			ResolvedPlan: &signalv1.ResolvedCertificationPlan{
				Phases: []signalv1.ResolvedPhasePlan{{
					Name: "certification",
					Stages: []signalv1.ResolvedStagePlan{
						{Name: "r01-first"},
						{Name: "r02-second"},
					},
				}},
			},
		},
		Status: signalv1.CertificationRunStatus{Phase: phase},
	}
	for _, checkPhase := range checks {
		run.Status.Checks = append(run.Status.Checks, signalv1.CheckStatus{Phase: checkPhase})
	}

	return run
}

func gatherCertificationMetrics(
	t *testing.T,
	runs ...*signalv1.CertificationRun,
) map[string]*dto.MetricFamily {
	t.Helper()

	objects := make([]runtime.Object, len(runs))
	for index := range runs {
		objects[index] = runs[index]
	}

	return gatherCertificationMetricsObjects(t, objects...)
}

func gatherCertificationMetricsObjects(
	t *testing.T,
	objects ...runtime.Object,
) map[string]*dto.MetricFamily {
	t.Helper()

	scheme := runtime.NewScheme()
	if err := signalv1.AddToScheme(scheme); err != nil {
		t.Fatal(err)
	}

	reader := fake.NewClientBuilder().WithScheme(scheme).WithRuntimeObjects(objects...).Build()
	registry := prometheus.NewPedanticRegistry()
	registry.MustRegister(NewCertificationMetricsCollector(reader))

	families, err := registry.Gather()
	if err != nil {
		t.Fatalf("Gather() error = %v", err)
	}

	result := make(map[string]*dto.MetricFamily, len(families))
	for _, family := range families {
		result[family.GetName()] = family
	}

	return result
}

func assertMetricLabels(
	t *testing.T,
	metric *dto.Metric,
	expected map[string]string,
) {
	t.Helper()

	actual := metricLabels(metric)

	for name, value := range expected {
		if actual[name] != value {
			t.Fatalf("label %s = %q, want %q; labels = %#v", name, actual[name], value, actual)
		}
	}
}

func metricLabels(metric *dto.Metric) map[string]string {
	actual := make(map[string]string, len(metric.Label))
	for _, label := range metric.Label {
		actual[label.GetName()] = label.GetValue()
	}

	return actual
}
