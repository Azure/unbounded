// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// +kubebuilder:object:generate=true
// +groupName=certification.unbounded-cloud.io
package v1alpha1

//go:generate go tool controller-gen object:headerFile=../../../hack/boilerplate.go.txt paths=.
//go:generate go tool controller-gen crd:headerFile=../../../hack/boilerplate.yaml.txt paths=. output:crd:dir=../../../deploy/certification/crd

//go:generate go tool controller-gen object paths=.
//go:generate go tool controller-gen crd paths=. output:crd:artifacts:config=../../../deploy/certification/crd

import (
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
)

const (
	GroupName               = "certification.unbounded-cloud.io"
	GroupVersionString      = "v1alpha1"
	ReservationNodeUIDLabel = "certification.unbounded-cloud.io/reservation-node-uid"
)

var (
	GroupVersion  = schema.GroupVersion{Group: GroupName, Version: GroupVersionString}
	SchemeBuilder = runtime.NewSchemeBuilder(addKnownTypes)
	AddToScheme   = SchemeBuilder.AddToScheme
)

func addKnownTypes(scheme *runtime.Scheme) error {
	scheme.AddKnownTypes(GroupVersion, &CertificationSuite{}, &CertificationSuiteList{}, &CertificationRun{}, &CertificationRunList{})
	metav1.AddToGroupVersion(scheme, GroupVersion)

	return nil
}
