// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	_ "embed"
	"encoding/json"
	"fmt"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

const (
	OperatorExperienceContractVersion = "v1"
	TerminalEvidenceVersion           = "v1"

	MetricAcceptanceLifecycle              = "project_signal_acceptance_lifecycle"
	MetricAcceptanceCurrentStage           = "project_signal_acceptance_current_stage"
	MetricAcceptanceStageTotal             = "project_signal_acceptance_stage_total"
	MetricAcceptanceStartedTimestamp       = "project_signal_acceptance_started_timestamp_seconds"
	MetricAcceptanceFinishedTimestamp      = "project_signal_acceptance_finished_timestamp_seconds"
	MetricAcceptanceEvidenceInfo           = "project_signal_acceptance_evidence_info"
	MetricAcceptanceCampaignGeneration     = "project_signal_acceptance_campaign_generation"
	MetricAcceptanceCampaignStartTimestamp = "project_signal_acceptance_campaign_started_timestamp_seconds"

	MaxTerminalEvidenceInvocations = 8
	MaxTerminalEvidenceCommand     = 32
	MaxTerminalEvidenceRows        = 16
	MaxTerminalEvidenceDevices     = 64
	MaxTerminalEvidenceArtifacts   = 16
	MaxLifecycleSecondaryReasons   = 8
	MaxTerminalEvidenceTextBytes   = 512
)

//go:embed operator_experience_contract.json
var operatorExperienceContractJSON []byte

type OperatorExperienceMetricContract struct {
	Name                    string   `json:"name"`
	Type                    string   `json:"type"`
	Labels                  []string `json:"labels"`
	MaxSeriesPerIdentity    int      `json:"maxSeriesPerIdentity"`
	ReplacesPreviousForInfo bool     `json:"replacesPreviousForInfo,omitempty"`
}

type OperatorExperienceSmokeContract struct {
	Intent         RunIntent `json:"intent"`
	RequiredFields []string  `json:"requiredFields"`
}

type OperatorExperienceContract struct {
	Version              string                             `json:"version"`
	Verdicts             []AcceptanceVerdict                `json:"verdicts"`
	Stages               []AcceptanceLifecycleStage         `json:"stages"`
	Blockers             []AcceptanceBlockerCode            `json:"blockers"`
	ClosedReasons        []AcceptanceClosedReasonCode       `json:"closedReasons"`
	SecondaryReasons     []AcceptanceSecondaryReasonCode    `json:"secondaryReasons"`
	ReasonPrecedence     []AcceptanceClosedReasonCode       `json:"reasonPrecedence"`
	Metrics              []OperatorExperienceMetricContract `json:"metrics"`
	SeriesBudgetPerNode  int                                `json:"seriesBudgetPerNode"`
	SeriesBudgetCampaign int                                `json:"seriesBudgetPerCampaign"`
	RedactedIdentities   []string                           `json:"redactedIdentities"`
	SmokeRun             OperatorExperienceSmokeContract    `json:"smokeRun"`
}

func OperatorExperienceContractFixture() (OperatorExperienceContract, error) {
	var contract OperatorExperienceContract
	if err := json.Unmarshal(operatorExperienceContractJSON, &contract); err != nil {
		return OperatorExperienceContract{}, fmt.Errorf("decode operator experience contract: %w", err)
	}

	if contract.Version != OperatorExperienceContractVersion {
		return OperatorExperienceContract{}, fmt.Errorf(
			"operator experience contract version %q is unsupported",
			contract.Version,
		)
	}

	return contract, nil
}

// +kubebuilder:validation:Enum=Certification;Smoke
type RunPurpose string

const (
	RunPurposeCertification RunPurpose = "Certification"
	RunPurposeSmoke         RunPurpose = "Smoke"
)

// +kubebuilder:validation:Enum=Exact
type RunExecutionPath string

const (
	RunExecutionPathExact RunExecutionPath = "Exact"
)

// RunIntent distinguishes a qualification Run from a non-certifying smoke
// while requiring both to traverse the same controller and adapter path.
// +kubebuilder:validation:XValidation:rule="self.executionPath == 'Exact'",message="Runs must use the exact controller and adapter execution path"
// +kubebuilder:validation:XValidation:rule="self.purpose != 'Smoke' || !self.qualificationEligible",message="smoke Runs must not grant qualification credit"
// +kubebuilder:validation:XValidation:rule="self.purpose != 'Certification' || self.qualificationEligible",message="certification Runs must be qualification eligible"
type RunIntent struct {
	Purpose               RunPurpose       `json:"purpose"`
	ExecutionPath         RunExecutionPath `json:"executionPath"`
	QualificationEligible bool             `json:"qualificationEligible"`
}

// +kubebuilder:validation:Enum=Pending;Running;Passed;Failed;Inconclusive;Canceled
type AcceptanceVerdict string

const (
	AcceptanceVerdictPending      AcceptanceVerdict = "Pending"
	AcceptanceVerdictRunning      AcceptanceVerdict = "Running"
	AcceptanceVerdictPassed       AcceptanceVerdict = "Passed"
	AcceptanceVerdictFailed       AcceptanceVerdict = "Failed"
	AcceptanceVerdictInconclusive AcceptanceVerdict = "Inconclusive"
	AcceptanceVerdictCanceled     AcceptanceVerdict = "Canceled"
)

// +kubebuilder:validation:Enum=Pending;Executing;PublishingEvidence;Cleaning;Held;Released;Blocked
type AcceptanceLifecycleStage string

const (
	AcceptanceLifecycleStagePending            AcceptanceLifecycleStage = "Pending"
	AcceptanceLifecycleStageExecuting          AcceptanceLifecycleStage = "Executing"
	AcceptanceLifecycleStagePublishingEvidence AcceptanceLifecycleStage = "PublishingEvidence"
	AcceptanceLifecycleStageCleaning           AcceptanceLifecycleStage = "Cleaning"
	AcceptanceLifecycleStageHeld               AcceptanceLifecycleStage = "Held"
	AcceptanceLifecycleStageReleased           AcceptanceLifecycleStage = "Released"
	AcceptanceLifecycleStageBlocked            AcceptanceLifecycleStage = "Blocked"
)

// +kubebuilder:validation:Enum=None;Admission;Ownership;Execution;Evidence;Cleanup;Release
type AcceptanceBlockerCode string

const (
	AcceptanceBlockerNone      AcceptanceBlockerCode = "None"
	AcceptanceBlockerAdmission AcceptanceBlockerCode = "Admission"
	AcceptanceBlockerOwnership AcceptanceBlockerCode = "Ownership"
	AcceptanceBlockerExecution AcceptanceBlockerCode = "Execution"
	AcceptanceBlockerEvidence  AcceptanceBlockerCode = "Evidence"
	AcceptanceBlockerCleanup   AcceptanceBlockerCode = "Cleanup"
	AcceptanceBlockerRelease   AcceptanceBlockerCode = "Release"
)

// +kubebuilder:validation:Enum=None;Passed;RequiredStageFailed;WorkflowFailed;Canceled;ParticipantOwnershipLost;InvalidExecutionPlan;EvidenceInvalid;InfrastructureFailure
type AcceptanceClosedReasonCode string

const (
	AcceptanceClosedReasonNone                     AcceptanceClosedReasonCode = "None"
	AcceptanceClosedReasonPassed                   AcceptanceClosedReasonCode = "Passed"
	AcceptanceClosedReasonRequiredStageFailed      AcceptanceClosedReasonCode = "RequiredStageFailed"
	AcceptanceClosedReasonWorkflowFailed           AcceptanceClosedReasonCode = "WorkflowFailed"
	AcceptanceClosedReasonCanceled                 AcceptanceClosedReasonCode = "Canceled"
	AcceptanceClosedReasonParticipantOwnershipLost AcceptanceClosedReasonCode = "ParticipantOwnershipLost"
	AcceptanceClosedReasonInvalidExecutionPlan     AcceptanceClosedReasonCode = "InvalidExecutionPlan"
	AcceptanceClosedReasonEvidenceInvalid          AcceptanceClosedReasonCode = "EvidenceInvalid"
	AcceptanceClosedReasonInfrastructureFailure    AcceptanceClosedReasonCode = "InfrastructureFailure"
)

// +kubebuilder:validation:Enum=EvidenceExportFailed;EvidenceMalformed;CleanupFailed
type AcceptanceSecondaryReasonCode string

const (
	AcceptanceSecondaryReasonEvidenceExportFailed AcceptanceSecondaryReasonCode = "EvidenceExportFailed"
	AcceptanceSecondaryReasonEvidenceMalformed    AcceptanceSecondaryReasonCode = "EvidenceMalformed"
	AcceptanceSecondaryReasonCleanupFailed        AcceptanceSecondaryReasonCode = "CleanupFailed"
)

type TerminalEvidenceRow struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=63
	Key string `json:"key"`
	// +kubebuilder:validation:MaxLength=256
	Value string `json:"value"`
}

type TerminalDeviceCoverage struct {
	// +kubebuilder:validation:Minimum=0
	// +kubebuilder:validation:Maximum=7
	ParticipantIndex int32 `json:"participantIndex"`
	// Device identities are sanitized adapter-owned indexes, never raw GPU UUIDs.
	// +kubebuilder:validation:MaxItems=64
	// +listType=set
	// +kubebuilder:validation:items:MaxLength=128
	VisibleDevices []string `json:"visibleDevices,omitempty"`
	// +kubebuilder:validation:MaxItems=64
	// +listType=set
	// +kubebuilder:validation:items:MaxLength=128
	CoveredDevices []string `json:"coveredDevices,omitempty"`
}

type TerminalInvocationEvidence struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=128
	InvocationID string `json:"invocationID"`
	// +kubebuilder:validation:MaxItems=32
	// +listType=atomic
	// +kubebuilder:validation:items:MaxLength=256
	Command  []string `json:"command,omitempty"`
	ExitCode *int32   `json:"exitCode,omitempty"`
	// +kubebuilder:validation:Minimum=0
	ByteCount int64 `json:"byteCount"`
	// +kubebuilder:validation:Minimum=0
	LineCount int32 `json:"lineCount"`
	// +kubebuilder:validation:Pattern=`^sha256:[0-9a-f]{64}$`
	RawDigest string `json:"rawDigest"`
	Truncated bool   `json:"truncated,omitempty"`
	// +kubebuilder:validation:MaxLength=512
	RedactedHead string `json:"redactedHead,omitempty"`
	// +kubebuilder:validation:MaxLength=512
	RedactedTail string `json:"redactedTail,omitempty"`
	// +kubebuilder:validation:MaxItems=16
	// +listType=map
	// +listMapKey=key
	ParsedRows []TerminalEvidenceRow `json:"parsedRows,omitempty"`
	// +kubebuilder:validation:MaxItems=8
	// +listType=map
	// +listMapKey=participantIndex
	DeviceCoverage []TerminalDeviceCoverage `json:"deviceCoverage,omitempty"`
	// ProtectedArtifacts reference access-controlled evidence without copying its content.
	// +kubebuilder:validation:MaxItems=16
	// +listType=map
	// +listMapKey=name
	ProtectedArtifacts []ResultArtifactReference `json:"protectedArtifacts,omitempty"`
}

type TerminalEvidenceStatus struct {
	// +kubebuilder:validation:Enum=v1
	Version string `json:"version"`
	// +kubebuilder:validation:MaxItems=8
	// +listType=map
	// +listMapKey=invocationID
	Invocations []TerminalInvocationEvidence `json:"invocations,omitempty"`
	// +kubebuilder:validation:MaxItems=8
	// +listType=set
	SecondaryReasons []AcceptanceSecondaryReasonCode `json:"secondaryReasons,omitempty"`
}

type RunLifecycleStatus struct {
	Verdict      AcceptanceVerdict          `json:"verdict"`
	Stage        AcceptanceLifecycleStage   `json:"stage"`
	Blocker      AcceptanceBlockerCode      `json:"blocker"`
	ClosedReason AcceptanceClosedReasonCode `json:"closedReason"`
	CurrentStage string                     `json:"currentStage,omitempty"`
	// +kubebuilder:validation:Minimum=0
	CurrentStageIndex int32 `json:"currentStageIndex,omitempty"`
	// +kubebuilder:validation:Minimum=0
	CurrentStageTotal int32                   `json:"currentStageTotal,omitempty"`
	StartedAt         *metav1.Time            `json:"startedAt,omitempty"`
	FinishedAt        *metav1.Time            `json:"finishedAt,omitempty"`
	TerminalEvidence  *TerminalEvidenceStatus `json:"terminalEvidence,omitempty"`
}
