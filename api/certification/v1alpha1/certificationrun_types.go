// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
)

const (
	RunConditionReleased = "Released"

	RunPhasePending   RunPhase = "Pending"
	RunPhaseRunning   RunPhase = "Running"
	RunPhaseSucceeded RunPhase = "Succeeded"
	RunPhaseFailed    RunPhase = "Failed"
	RunPhaseError     RunPhase = "Error"
	RunPhaseCanceled  RunPhase = "Canceled"

	StagePhasePending   StagePhase = "Pending"
	StagePhaseRunning   StagePhase = "Running"
	StagePhaseSucceeded StagePhase = "Succeeded"
	StagePhaseFailed    StagePhase = "Failed"
	StagePhaseError     StagePhase = "Error"
	StagePhaseSkipped   StagePhase = "Skipped"

	StageVerdictPass    StageVerdict = "Pass"
	StageVerdictFail    StageVerdict = "Fail"
	StageVerdictError   StageVerdict = "Error"
	StageVerdictSkipped StageVerdict = "Skipped"

	ParticipantRoleCandidate ParticipantRole = "Candidate"
	ParticipantRoleAnchor    ParticipantRole = "Anchor"

	CertificationTypeSingleNode CertificationType = "single-node"
	CertificationTypeMultiNode  CertificationType = "multi-node"
	CertificationTypeRecurring  CertificationType = "recurring"
)

// +kubebuilder:validation:Enum=Pending;Running;Succeeded;Failed;Error;Canceled
type RunPhase string

// +kubebuilder:validation:Enum=Pending;Running;Succeeded;Failed;Error;Skipped
type StagePhase string

// +kubebuilder:validation:Enum=Pass;Fail;Error;Skipped
type StageVerdict string

// +kubebuilder:validation:Enum=Candidate;Anchor
type ParticipantRole string

// +kubebuilder:validation:Enum=single-node;multi-node;recurring
type CertificationType string

func (p RunPhase) Terminal() bool {
	return p == RunPhaseSucceeded || p == RunPhaseFailed || p == RunPhaseError || p == RunPhaseCanceled
}

type Participant struct {
	// +kubebuilder:validation:Minimum=0
	Index int32 `json:"index"`
	// +kubebuilder:validation:MinLength=1
	NodeName string `json:"nodeName"`
	// +kubebuilder:validation:Type=string
	// +kubebuilder:validation:MinLength=1
	NodeUID types.UID `json:"nodeUID"`
	// NodeIP is the pinned NodeInternalIP recorded at admission for hostNetwork rendezvous.
	// +optional
	NodeIP string `json:"nodeIP,omitempty"`
	// Role distinguishes nodes undergoing certification (Candidate) from already-certified peers (Anchor).
	// +optional
	Role ParticipantRole `json:"role,omitempty"`
}

func (p Participant) EffectiveRole() ParticipantRole {
	if p.Role == ParticipantRoleAnchor {
		return ParticipantRoleAnchor
	}

	return ParticipantRoleCandidate
}

type CertificationRunSpec struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="suiteName is immutable"
	SuiteName string `json:"suiteName"`
	// +optional
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="suiteGeneration is immutable"
	SuiteGeneration int64 `json:"suiteGeneration,omitempty"`
	// Suite is an immutable snapshot of the CertificationSuite spec at admission time.
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="suite is immutable"
	Suite CertificationSuiteSpec `json:"suite"`
	// +kubebuilder:validation:MinItems=1
	// +listType=map
	// +listMapKey=index
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="participants is immutable"
	Participants []Participant `json:"participants"`
	// CertificationType records whether this run is single-node, multi-node, or recurring.
	// +optional
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="certificationType is immutable"
	CertificationType CertificationType `json:"certificationType,omitempty"`
	// TopologyGroup records the resolved topology label value for multi-node fabric runs.
	// +optional
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="topologyGroup is immutable"
	TopologyGroup string `json:"topologyGroup,omitempty"`
	// BisectDepth is 0 for initial runs and increments on bisected child runs.
	// +optional
	// +kubebuilder:validation:Minimum=0
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="bisectDepth is immutable"
	BisectDepth int32 `json:"bisectDepth,omitempty"`
	// ParentRunName links bisected child runs back to the failed parent run.
	// +optional
	// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="parentRunName is immutable"
	ParentRunName string `json:"parentRunName,omitempty"`
	// +optional
	// +kubebuilder:validation:XValidation:rule="!oldSelf || self",message="cancel cannot be unset once true"
	Cancel bool `json:"cancel,omitempty"`
	// +optional
	// +kubebuilder:validation:XValidation:rule="!oldSelf || self",message="release cannot be unset once true"
	Release bool `json:"release,omitempty"`
}

type WorkflowStatus struct {
	// +optional
	Name string `json:"name,omitempty"`
	// +optional
	UID string `json:"uid,omitempty"`
	// +optional
	Phase string `json:"phase,omitempty"`
}

type ParticipantStageStatus struct {
	// +kubebuilder:validation:Minimum=0
	Index int32 `json:"index"`
	// +kubebuilder:validation:MinLength=1
	NodeName string `json:"nodeName"`
	// +optional
	Role ParticipantRole `json:"role,omitempty"`
	// +optional
	Phase StagePhase `json:"phase,omitempty"`
	// +optional
	Verdict StageVerdict `json:"verdict,omitempty"`
	// +optional
	Reason string `json:"reason,omitempty"`
	// +optional
	Message string `json:"message,omitempty"`
	// +optional
	ExitCode *int32 `json:"exitCode,omitempty"`
	// +optional
	Measurements map[string]TypedValue `json:"measurements,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=name
	Assertions []AssertionResult `json:"assertions,omitempty"`
}

type StageStatus struct {
	Name  string     `json:"name"`
	Phase StagePhase `json:"phase"`
	// +optional
	Verdict StageVerdict `json:"verdict,omitempty"`
	// +optional
	Reason string `json:"reason,omitempty"`
	// +optional
	Message string `json:"message,omitempty"`
	// +optional
	ExitCode *int32 `json:"exitCode,omitempty"`
	// +optional
	StartedAt *metav1.Time `json:"startedAt,omitempty"`
	// +optional
	FinishedAt *metav1.Time `json:"finishedAt,omitempty"`
	// +optional
	Measurements map[string]TypedValue `json:"measurements,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=name
	Assertions []AssertionResult `json:"assertions,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=index
	Participants []ParticipantStageStatus `json:"participants,omitempty"`
}

type CertificationRunStatus struct {
	// +optional
	Phase RunPhase `json:"phase,omitempty"`
	// +optional
	Message string `json:"message,omitempty"`
	// +optional
	Workflow WorkflowStatus `json:"workflow,omitempty"`
	// +optional
	StartedAt *metav1.Time `json:"startedAt,omitempty"`
	// +optional
	FinishedAt *metav1.Time `json:"finishedAt,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=name
	Stages []StageStatus `json:"stages,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=type
	Conditions []metav1.Condition `json:"conditions,omitempty"`
}

// +kubebuilder:object:root=true
// +kubebuilder:subresource:status
// +kubebuilder:resource:scope=Namespaced,shortName=crun
// +kubebuilder:printcolumn:name="Suite",type=string,JSONPath=`.spec.suiteName`
// +kubebuilder:printcolumn:name="Node",type=string,JSONPath=`.spec.participants[0].nodeName`
// +kubebuilder:printcolumn:name="Phase",type=string,JSONPath=`.status.phase`
// +kubebuilder:printcolumn:name="Age",type=date,JSONPath=`.metadata.creationTimestamp`
type CertificationRun struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`
	Spec              CertificationRunSpec   `json:"spec"`
	Status            CertificationRunStatus `json:"status,omitempty"`
}

// +kubebuilder:object:root=true
type CertificationRunList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []CertificationRun `json:"items"`
}
