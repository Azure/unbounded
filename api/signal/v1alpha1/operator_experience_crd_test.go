// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"testing"

	apiextensionsv1 "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/v1"
)

func TestOperatorExperienceRunCRDContract(t *testing.T) {
	t.Parallel()

	crd := readCRD(t, "signal.unbounded-cloud.io_certificationruns.yaml")
	if crd.Spec.Scope != apiextensionsv1.NamespaceScoped {
		t.Fatalf("CertificationRun scope = %s", crd.Spec.Scope)
	}

	root := crd.Spec.Versions[0].Schema.OpenAPIV3Schema
	spec := root.Properties["spec"]
	status := root.Properties["status"]

	intent, intentFound := spec.Properties["intent"]
	if !intentFound {
		t.Fatal("CertificationRun spec has no intent")
	}

	for _, field := range []string{"purpose", "executionPath", "qualificationEligible"} {
		if _, fieldFound := intent.Properties[field]; !fieldFound {
			t.Fatalf("CertificationRun intent has no %s", field)
		}
	}

	lifecycle, lifecycleFound := status.Properties["lifecycle"]
	if !lifecycleFound {
		t.Fatal("CertificationRun status has no lifecycle")
	}

	for _, field := range []string{
		"verdict",
		"stage",
		"blocker",
		"closedReason",
		"currentStage",
		"currentStageIndex",
		"currentStageTotal",
		"startedAt",
		"finishedAt",
		"terminalEvidence",
	} {
		if _, fieldFound := lifecycle.Properties[field]; !fieldFound {
			t.Fatalf("CertificationRun lifecycle has no %s", field)
		}
	}
}
