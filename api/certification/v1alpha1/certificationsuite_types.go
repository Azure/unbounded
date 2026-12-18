// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"time"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

const (
	DefaultTopologyMinParticipants int32 = 2
	DefaultTopologySettleWindow          = 90 * time.Second
	DefaultTopologyMaxWaitWindow         = 10 * time.Minute
	DefaultTopologyMinAnchors      int32 = 1
	DefaultTopologyMaxBisectDepth  int32 = 4

	ContinuousFabricPolicyManual     ContinuousFabricPolicy = "Manual"
	ContinuousFabricPolicyIdleAnchor ContinuousFabricPolicy = "IdleAnchor"

	FailureIsolationPolicyNone   FailureIsolationPolicy = "None"
	FailureIsolationPolicyBisect FailureIsolationPolicy = "Bisect"
)

// +kubebuilder:validation:Enum=Manual;IdleAnchor
type ContinuousFabricPolicy string

// +kubebuilder:validation:Enum=None;Bisect
type FailureIsolationPolicy string

type TopologyConfig struct {
	// LabelKey is the Node label key defining the fabric / rack boundary.
	// +kubebuilder:validation:MinLength=1
	LabelKey string `json:"labelKey"`
	// MinParticipants is the minimum cohort size required to admit a multi-node run (default 2).
	// +optional
	// +kubebuilder:validation:Minimum=2
	MinParticipants int32 `json:"minParticipants,omitempty"`
	// MaxParticipants caps the cohort size per run (0 means unbounded / all eligible in the group).
	// +optional
	// +kubebuilder:validation:Minimum=0
	MaxParticipants int32 `json:"maxParticipants,omitempty"`
	// SettleWindow is the quiet window after the newest eligible node joins before admitting (default 90s).
	// +optional
	// +kubebuilder:validation:Format=duration
	// +kubebuilder:validation:XValidation:rule="duration(self) >= duration('0s')",message="settleWindow must be non-negative"
	SettleWindow *metav1.Duration `json:"settleWindow,omitempty"`
	// MaxWaitWindow bounds how long the cohort waits while peers finish Tier 1 single-node certification (default 10m).
	// +optional
	// +kubebuilder:validation:Format=duration
	// +kubebuilder:validation:XValidation:rule="duration(self) >= duration('0s')",message="maxWaitWindow must be non-negative"
	MaxWaitWindow *metav1.Duration `json:"maxWaitWindow,omitempty"`
	// RequireNodeCertification gates Tier 2 admission on certification.unbounded-cloud.io/node-certified=true (default true).
	// +optional
	RequireNodeCertification *bool `json:"requireNodeCertification,omitempty"`
	// ContinuousFabricPolicy controls handling of new/RMA nodes in continuous mode (default Manual).
	// +optional
	ContinuousFabricPolicy ContinuousFabricPolicy `json:"continuousFabricPolicy,omitempty"`
	// MinAnchors is the minimum number of idle certified peers borrowed when ContinuousFabricPolicy is IdleAnchor (default 1).
	// +optional
	// +kubebuilder:validation:Minimum=0
	MinAnchors int32 `json:"minAnchors,omitempty"`
	// FailureIsolation controls automated fault isolation when a multi-node run fails (default None).
	// +optional
	FailureIsolation FailureIsolationPolicy `json:"failureIsolation,omitempty"`
	// MaxBisectDepth bounds recursive bisection depth when FailureIsolation is Bisect (default 4).
	// +optional
	// +kubebuilder:validation:Minimum=0
	MaxBisectDepth int32 `json:"maxBisectDepth,omitempty"`
}

func (t *TopologyConfig) EffectiveMinParticipants() int32 {
	if t == nil || t.MinParticipants < DefaultTopologyMinParticipants {
		return DefaultTopologyMinParticipants
	}

	return t.MinParticipants
}

func (t *TopologyConfig) EffectiveSettleWindow() time.Duration {
	if t != nil && t.SettleWindow != nil {
		return t.SettleWindow.Duration
	}

	return DefaultTopologySettleWindow
}

func (t *TopologyConfig) EffectiveMaxWaitWindow() time.Duration {
	if t != nil && t.MaxWaitWindow != nil {
		return t.MaxWaitWindow.Duration
	}

	return DefaultTopologyMaxWaitWindow
}

func (t *TopologyConfig) RequiresNodeCertification() bool {
	if t != nil && t.RequireNodeCertification != nil {
		return *t.RequireNodeCertification
	}

	return true
}

func (t *TopologyConfig) EffectiveContinuousFabricPolicy() ContinuousFabricPolicy {
	if t != nil && t.ContinuousFabricPolicy != "" {
		return t.ContinuousFabricPolicy
	}

	return ContinuousFabricPolicyManual
}

func (t *TopologyConfig) EffectiveMinAnchors() int32 {
	if t != nil && t.MinAnchors > 0 {
		return t.MinAnchors
	}

	return DefaultTopologyMinAnchors
}

func (t *TopologyConfig) EffectiveFailureIsolation() FailureIsolationPolicy {
	if t != nil && t.FailureIsolation != "" {
		return t.FailureIsolation
	}

	return FailureIsolationPolicyNone
}

func (t *TopologyConfig) EffectiveMaxBisectDepth() int32 {
	if t != nil && t.MaxBisectDepth > 0 {
		return t.MaxBisectDepth
	}

	return DefaultTopologyMaxBisectDepth
}

type CertificationRetentionPolicy struct {
	// +optional
	// +kubebuilder:validation:Format=duration
	// +kubebuilder:validation:XValidation:rule="duration(self) >= duration('0s')",message="completedRunTTL must be non-negative"
	CompletedRunTTL *metav1.Duration `json:"completedRunTTL,omitempty"`
}

type CertificationStage struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=63
	// +kubebuilder:validation:Pattern=`^[a-z0-9]([-a-z0-9]*[a-z0-9])?$`
	Name string `json:"name"`
	// +optional
	DisplayName string `json:"displayName,omitempty"`
	// +optional
	Phase string `json:"phase,omitempty"`
	// +kubebuilder:validation:MinLength=1
	Image string `json:"image"`
	// +optional
	Script string `json:"script,omitempty"`
	// +optional
	Command []string `json:"command,omitempty"`
	// +optional
	Args []string `json:"args,omitempty"`
	// +optional
	Env map[string]string `json:"env,omitempty"`
	// +optional
	Resources corev1.ResourceRequirements `json:"resources,omitempty"`
	// +optional
	// +kubebuilder:validation:Format=duration
	// +kubebuilder:validation:XValidation:rule="duration(self) >= duration('1s')",message="timeout must be at least 1s"
	Timeout *metav1.Duration `json:"timeout,omitempty"`
	// +optional
	// +kubebuilder:validation:Minimum=1
	Participants int32 `json:"participants,omitempty"`
	// +optional
	Optional bool `json:"optional,omitempty"`
	// +optional
	// +kubebuilder:validation:Minimum=0
	Retries int32 `json:"retries,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=stage
	DependsOn []StageDependency `json:"dependsOn,omitempty"`
	// +optional
	Security StageSecurity `json:"security,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=name
	Metrics []MetricDefinition `json:"metrics,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=name
	Assertions []StageAssertion `json:"assertions,omitempty"`
}

func (s CertificationStage) EffectiveTimeout() time.Duration {
	if s.Timeout != nil && s.Timeout.Duration > 0 {
		return s.Timeout.Duration
	}

	return DefaultStageTimeout
}

type CertificationSuiteSpec struct {
	// +optional
	DisplayName string `json:"displayName,omitempty"`
	// +optional
	Selector metav1.LabelSelector `json:"selector,omitempty"`
	// +optional
	// +kubebuilder:default=1
	// +kubebuilder:validation:Minimum=1
	Participants int32 `json:"participants,omitempty"`
	// +optional
	Topology *TopologyConfig `json:"topology,omitempty"`
	// +optional
	Kueue *KueueConfig `json:"kueue,omitempty"`
	// +optional
	Retention *CertificationRetentionPolicy `json:"retention,omitempty"`
	// +optional
	Scripts map[string]string `json:"scripts,omitempty"`
	// +kubebuilder:validation:MinItems=1
	// +listType=map
	// +listMapKey=name
	Stages []CertificationStage `json:"stages"`
}

func (s CertificationSuiteSpec) EffectiveParticipants() int32 { return max(s.Participants, 1) }

// +kubebuilder:object:root=true
// +kubebuilder:resource:scope=Cluster,shortName=csuite
// +kubebuilder:printcolumn:name="Participants",type=integer,JSONPath=`.spec.participants`
// +kubebuilder:printcolumn:name="Age",type=date,JSONPath=`.metadata.creationTimestamp`
type CertificationSuite struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`
	Spec              CertificationSuiteSpec `json:"spec"`
}

// +kubebuilder:object:root=true
type CertificationSuiteList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []CertificationSuite `json:"items"`
}
