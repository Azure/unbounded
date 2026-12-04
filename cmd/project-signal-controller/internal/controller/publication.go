// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"errors"
	"fmt"

	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func (r *RunReconciler) validateResultPublicationClaim(
	ctx context.Context,
	result *corev1.ConfigMap,
	run *signalv1.CertificationRun,
	workflow client.Object,
) error {
	reader := r.APIReader
	if reader == nil {
		reader = r.Client
	}

	var claim corev1.ConfigMap
	if err := reader.Get(
		ctx,
		client.ObjectKey{
			Namespace: result.Namespace,
			Name:      signalv1.PublicationClaimName(result.Name),
		},
		&claim,
	); err != nil {
		return fmt.Errorf("read result publication claim: %w", err)
	}

	for _, annotation := range []string{
		signalv1.PublicationOwnerPodNameAnnotation,
		signalv1.PublicationOwnerPodUIDAnnotation,
		signalv1.PublicationRunUIDAnnotation,
		signalv1.PublicationRunGenerationAnnotation,
		signalv1.PublicationRunResourceVersionAnnotation,
		signalv1.PublicationWorkflowUIDAnnotation,
	} {
		if result.Annotations[annotation] == "" ||
			result.Annotations[annotation] != claim.Annotations[annotation] {
			return errors.New("result publication owner or provenance is stale")
		}
	}

	if result.Annotations[signalv1.PublicationClaimResourceVersionAnnotation] == "" ||
		result.Annotations[signalv1.PublicationClaimResourceVersionAnnotation] != claim.ResourceVersion ||
		claim.Annotations[signalv1.PublicationRunUIDAnnotation] != string(run.UID) ||
		claim.Annotations[signalv1.PublicationWorkflowUIDAnnotation] != string(workflow.GetUID()) {
		return errors.New("result publication claim identity changed before consumption")
	}

	return nil
}
