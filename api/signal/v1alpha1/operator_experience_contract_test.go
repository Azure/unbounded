// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"slices"
	"testing"
)

func TestOperatorExperienceContractFixture(t *testing.T) {
	t.Parallel()

	contract, err := OperatorExperienceContractFixture()
	if err != nil {
		t.Fatalf("OperatorExperienceContractFixture() error = %v", err)
	}

	if contract.Version != OperatorExperienceContractVersion {
		t.Fatalf("version = %q, want %q", contract.Version, OperatorExperienceContractVersion)
	}

	if !slices.Equal(contract.Verdicts, []AcceptanceVerdict{
		AcceptanceVerdictPending,
		AcceptanceVerdictRunning,
		AcceptanceVerdictPassed,
		AcceptanceVerdictFailed,
		AcceptanceVerdictInconclusive,
		AcceptanceVerdictCanceled,
	}) {
		t.Fatalf("verdicts = %#v", contract.Verdicts)
	}

	if !slices.Equal(contract.ReasonPrecedence, []AcceptanceClosedReasonCode{
		AcceptanceClosedReasonParticipantOwnershipLost,
		AcceptanceClosedReasonInvalidExecutionPlan,
		AcceptanceClosedReasonRequiredStageFailed,
		AcceptanceClosedReasonEvidenceInvalid,
		AcceptanceClosedReasonWorkflowFailed,
		AcceptanceClosedReasonInfrastructureFailure,
		AcceptanceClosedReasonCanceled,
		AcceptanceClosedReasonPassed,
		AcceptanceClosedReasonNone,
	}) {
		t.Fatalf("reason precedence = %#v", contract.ReasonPrecedence)
	}

	if contract.SmokeRun.Intent != (RunIntent{
		Purpose:               RunPurposeSmoke,
		ExecutionPath:         RunExecutionPathExact,
		QualificationEligible: false,
	}) {
		t.Fatalf("smoke intent = %#v", contract.SmokeRun.Intent)
	}

	if !slices.Contains(contract.SmokeRun.RequiredFields, "spec.intent") ||
		!slices.Contains(contract.SmokeRun.RequiredFields, "spec.resolvedPlan") ||
		!slices.Contains(contract.SmokeRun.RequiredFields, "spec.planProvenance") {
		t.Fatalf("smoke required fields = %#v", contract.SmokeRun.RequiredFields)
	}
}

func TestOperatorExperienceMetricSeriesBudget(t *testing.T) {
	t.Parallel()

	contract, err := OperatorExperienceContractFixture()
	if err != nil {
		t.Fatal(err)
	}

	nodeSeries := 0
	campaignSeries := 0

	for _, metric := range contract.Metrics {
		if slices.Contains(metric.Labels, "run") ||
			slices.Contains(metric.Labels, "run_uid") ||
			slices.Contains(metric.Labels, "reason") ||
			slices.Contains(metric.Labels, "current_stage") {
			t.Fatalf("metric %q contains an unbounded or free-text label: %#v", metric.Name, metric.Labels)
		}

		if slices.Contains(metric.Labels, "node") {
			nodeSeries += metric.MaxSeriesPerIdentity
		}

		if slices.Contains(metric.Labels, "campaign") {
			campaignSeries += metric.MaxSeriesPerIdentity
		}

		if metric.Name == "project_signal_acceptance_evidence_info" &&
			!metric.ReplacesPreviousForInfo {
			t.Fatal("evidence digest info metric does not declare replacement semantics")
		}
	}

	if nodeSeries != contract.SeriesBudgetPerNode {
		t.Fatalf("node series = %d, budget = %d", nodeSeries, contract.SeriesBudgetPerNode)
	}

	if campaignSeries != contract.SeriesBudgetCampaign {
		t.Fatalf(
			"campaign series = %d, budget = %d",
			campaignSeries,
			contract.SeriesBudgetCampaign,
		)
	}
}
