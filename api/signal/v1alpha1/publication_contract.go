// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"crypto/sha256"
	"encoding/hex"
)

const (
	PublicationOwnerPodNameAnnotation         = "signal.unbounded-cloud.io/publication-owner-pod"
	PublicationOwnerPodUIDAnnotation          = "signal.unbounded-cloud.io/publication-owner-pod-uid"
	PublicationRunUIDAnnotation               = "signal.unbounded-cloud.io/publication-run-uid"
	PublicationRunGenerationAnnotation        = "signal.unbounded-cloud.io/publication-run-generation"
	PublicationRunResourceVersionAnnotation   = "signal.unbounded-cloud.io/publication-run-resource-version"
	PublicationWorkflowUIDAnnotation          = "signal.unbounded-cloud.io/publication-workflow-uid"
	PublicationClaimResourceVersionAnnotation = "signal.unbounded-cloud.io/publication-claim-resource-version"
)

func PublicationClaimName(resultName string) string {
	const suffix = "-owner"
	if len(resultName)+len(suffix) <= 63 {
		return resultName + suffix
	}

	sum := sha256.Sum256([]byte(resultName))

	return resultName[:46] + "-" + hex.EncodeToString(sum[:5])
}
