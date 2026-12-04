// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
)

const CertificationReleaseConditionReady = "Ready"

type CertificationReleaseReference struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=253
	Name string `json:"name"`
}

// +kubebuilder:validation:XValidation:rule="size(self.uid) > 0",message="uid is required"
type PinnedCertificationRelease struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=253
	Name string    `json:"name"`
	UID  types.UID `json:"uid"`
	// +kubebuilder:validation:Minimum=1
	Generation int64 `json:"generation"`
}

// +kubebuilder:validation:XValidation:rule="size(self.uid) > 0",message="uid is required"
type PinnedCertificationTestApproval struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=253
	Name string    `json:"name"`
	UID  types.UID `json:"uid"`
	// +kubebuilder:validation:Minimum=1
	Generation int64 `json:"generation"`
}

type CertificationAuthorityReference struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=63
	Namespace string `json:"namespace"`
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=253
	Name string `json:"name"`
}

// +kubebuilder:validation:XValidation:rule="!has(self.unreferencedRunTTL) || duration(self.unreferencedRunTTL) > duration('0s')",message="unreferencedRunTTL must be positive"
// +kubebuilder:validation:XValidation:rule="!has(self.completedCampaignTTL) || duration(self.completedCampaignTTL) > duration('0s')",message="completedCampaignTTL must be positive"
type CertificationRetentionPolicy struct {
	// UnreferencedRunTTL deletes terminal, released Runs only after no
	// NodeCertification references them.
	UnreferencedRunTTL *metav1.Duration `json:"unreferencedRunTTL,omitempty"`
	// CompletedCampaignTTL deletes completed Campaigns without cascading Runs.
	CompletedCampaignTTL *metav1.Duration `json:"completedCampaignTTL,omitempty"`
}

type CertificationReleaseProvenance struct {
	// +kubebuilder:validation:Pattern=`^[^@\s]+@sha256:[0-9a-f]{64}$`
	ControllerImage string `json:"controllerImage"`
	// +kubebuilder:validation:Pattern=`^[^@\s]+@sha256:[0-9a-f]{64}$`
	AdapterImage string `json:"adapterImage"`
	// +kubebuilder:validation:Pattern=`^sha256:[0-9a-f]{64}$`
	WorkflowTemplateDigest string `json:"workflowTemplateDigest"`
	// +kubebuilder:validation:MinItems=1
	// +kubebuilder:validation:MaxItems=16
	// +listType=set
	// +kubebuilder:validation:items:Pattern=`^[^@\s]+@sha256:[0-9a-f]{64}$`
	RunnerImages []string `json:"runnerImages"`
	// +kubebuilder:validation:MaxItems=16
	// +listType=set
	// +kubebuilder:validation:items:Pattern=`^[^@\s]+@sha256:[0-9a-f]{64}$`
	ResolverImages []string `json:"resolverImages,omitempty"`
}

// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="CertificationRelease spec is immutable"
type CertificationReleaseSpec struct {
	// +kubebuilder:validation:Pattern=`^[0-9a-f]{40}$`
	SourceCommit string `json:"sourceCommit"`
	// +kubebuilder:validation:Pattern=`^sha256:[0-9a-f]{64}$`
	StaticPackageDigest string                          `json:"staticPackageDigest"`
	Authority           CertificationAuthorityReference `json:"authority"`
	Provenance          CertificationReleaseProvenance  `json:"provenance"`
	// +kubebuilder:validation:MinItems=1
	// +kubebuilder:validation:MaxItems=32
	// +listType=map
	// +listMapKey=name
	Suites []PinnedSuite `json:"suites"`
	// +kubebuilder:validation:MinItems=1
	// +kubebuilder:validation:MaxItems=64
	// +listType=map
	// +listMapKey=name
	Approvals []PinnedCertificationTestApproval `json:"approvals"`
	Retention *CertificationRetentionPolicy     `json:"retention,omitempty"`
}

type CertificationReleaseStatus struct {
	ObservedGeneration int64 `json:"observedGeneration,omitempty"`
	// +listType=map
	// +listMapKey=type
	// +kubebuilder:validation:MaxItems=8
	Conditions []metav1.Condition `json:"conditions,omitempty"`
}

// +kubebuilder:object:root=true
// +kubebuilder:resource:scope=Cluster,shortName=certrelease
// +kubebuilder:subresource:status
// +kubebuilder:printcolumn:name="Ready",type=string,JSONPath=`.status.conditions[?(@.type=="Ready")].status`
// +kubebuilder:printcolumn:name="Source",type=string,JSONPath=`.spec.sourceCommit`
// +kubebuilder:printcolumn:name="Age",type=date,JSONPath=`.metadata.creationTimestamp`
type CertificationRelease struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`

	Spec   CertificationReleaseSpec   `json:"spec"`
	Status CertificationReleaseStatus `json:"status,omitempty"`
}

// +kubebuilder:object:root=true
type CertificationReleaseList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []CertificationRelease `json:"items"`
}
