// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"strings"
	"testing"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestValidateResultPublicationClaimRejectsStaleOwner(t *testing.T) {
	t.Parallel()

	namespace := "signal-system"
	resultName := "resolved-run-stage-result"
	claim := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:            signalv1.PublicationClaimName(resultName),
			Namespace:       namespace,
			ResourceVersion: "42",
			Annotations: map[string]string{
				signalv1.PublicationOwnerPodNameAnnotation:       "adapter-new",
				signalv1.PublicationOwnerPodUIDAnnotation:        "new-pod-uid",
				signalv1.PublicationRunUIDAnnotation:             "run-uid",
				signalv1.PublicationRunGenerationAnnotation:      "3",
				signalv1.PublicationRunResourceVersionAnnotation: "17",
				signalv1.PublicationWorkflowUIDAnnotation:        "workflow-uid",
			},
		},
	}
	result := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:      resultName,
			Namespace: namespace,
			Annotations: map[string]string{
				signalv1.PublicationOwnerPodNameAnnotation:         "adapter-old",
				signalv1.PublicationOwnerPodUIDAnnotation:          "old-pod-uid",
				signalv1.PublicationRunUIDAnnotation:               "run-uid",
				signalv1.PublicationRunGenerationAnnotation:        "3",
				signalv1.PublicationRunResourceVersionAnnotation:   "17",
				signalv1.PublicationWorkflowUIDAnnotation:          "workflow-uid",
				signalv1.PublicationClaimResourceVersionAnnotation: "41",
			},
		},
	}
	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{UID: "run-uid"},
	}
	workflow := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{UID: "workflow-uid"},
	}
	scheme := resolvedCleanupScheme(t)
	kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(claim).Build()
	reconciler := &RunReconciler{Client: kube}

	err := reconciler.validateResultPublicationClaim(t.Context(), result, run, workflow)
	if err == nil || !strings.Contains(err.Error(), "stale") {
		t.Fatalf("stale publication claim error = %v", err)
	}
}
