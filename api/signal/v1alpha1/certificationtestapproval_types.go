// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
)

type ApprovedCertificationTestReference struct {
	// +kubebuilder:validation:MinLength=1
	// +kubebuilder:validation:MaxLength=253
	Name string    `json:"name"`
	UID  types.UID `json:"uid"`
	// +kubebuilder:validation:Minimum=1
	Generation int64 `json:"generation"`
	// +kubebuilder:validation:Pattern=`^sha256:[0-9a-f]{64}$`
	ContentDigest string `json:"contentDigest"`
}

// +kubebuilder:validation:XValidation:rule="self == oldSelf",message="CertificationTestApproval spec is immutable"
type CertificationTestApprovalSpec struct {
	Test  ApprovedCertificationTestReference `json:"test"`
	State CertificationTestTrustState        `json:"state"`
	// +kubebuilder:validation:MaxLength=256
	Reason string `json:"reason,omitempty"`
}

// +kubebuilder:object:root=true
// +kubebuilder:resource:scope=Cluster,shortName=certtestapproval
// +kubebuilder:printcolumn:name="Test",type=string,JSONPath=`.spec.test.name`
// +kubebuilder:printcolumn:name="Generation",type=integer,JSONPath=`.spec.test.generation`
// +kubebuilder:printcolumn:name="State",type=string,JSONPath=`.spec.state`
type CertificationTestApproval struct {
	metav1.TypeMeta   `json:",inline"`
	metav1.ObjectMeta `json:"metadata,omitempty"`

	Spec CertificationTestApprovalSpec `json:"spec"`
}

// +kubebuilder:object:root=true
type CertificationTestApprovalList struct {
	metav1.TypeMeta `json:",inline"`
	metav1.ListMeta `json:"metadata,omitempty"`
	Items           []CertificationTestApproval `json:"items"`
}
