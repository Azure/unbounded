// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
)

const GroupName = "signal.unbounded-cloud.io"

var (
	GroupVersion  = schema.GroupVersion{Group: GroupName, Version: "v1alpha1"}
	SchemeBuilder = runtime.NewSchemeBuilder(func(s *runtime.Scheme) error {
		s.AddKnownTypes(
			GroupVersion,
			&CertificationTest{},
			&CertificationTestList{},
			&CertificationCampaign{},
			&CertificationCampaignList{},
			&CertificationCampaignPolicy{},
			&CertificationCampaignPolicyList{},
			&CertificationProfile{},
			&CertificationProfileList{},
			&CertificationPolicy{},
			&CertificationPolicyList{},
			&CertificationRelease{},
			&CertificationReleaseList{},
			&CertificationRun{},
			&CertificationRunList{},
			&CertificationSuite{},
			&CertificationSuiteList{},
			&NodeCertification{},
			&NodeCertificationList{},
			&CertificationTestApproval{},
			&CertificationTestApprovalList{},
		)
		metav1.AddToGroupVersion(s, GroupVersion)

		return nil
	})
	AddToScheme = SchemeBuilder.AddToScheme
)
