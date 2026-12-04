// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package adapter

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"strconv"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/util/retry"
)

const (
	publicationOwnerPodNameAnnotation       = "signal.unbounded-cloud.io/publication-owner-pod"
	publicationOwnerPodUIDAnnotation        = "signal.unbounded-cloud.io/publication-owner-pod-uid"
	publicationRunUIDAnnotation             = "signal.unbounded-cloud.io/publication-run-uid"
	publicationRunGenerationAnnotation      = "signal.unbounded-cloud.io/publication-run-generation"
	publicationRunResourceVersionAnnotation = "signal.unbounded-cloud.io/publication-run-resource-version"
	publicationWorkflowUIDAnnotation        = "signal.unbounded-cloud.io/publication-workflow-uid"
)

type PublicationClaim struct {
	Namespace          string
	Name               string
	PodName            string
	PodUID             types.UID
	RunUID             types.UID
	RunGeneration      int64
	RunResourceVersion string
	WorkflowUID        types.UID
	ResourceVersion    string
}

func (r *Runner) AcquirePublicationClaim(
	ctx context.Context,
	namespace string,
	resultName string,
	workflowName string,
	runName string,
	podName string,
	podUID types.UID,
) error {
	if r.Dynamic == nil || r.Kubernetes == nil {
		return errors.New("kubernetes clients are required")
	}

	if podName == "" || podUID == "" {
		return errors.New("publication owner Pod name and UID are required")
	}

	run, err := r.Dynamic.Resource(certificationRunGVR).Namespace(namespace).
		Get(ctx, runName, metav1.GetOptions{})
	if err != nil {
		return fmt.Errorf("get CertificationRun for publication claim: %w", err)
	}

	workflow, err := r.Dynamic.Resource(workflowGVR).Namespace(namespace).
		Get(ctx, workflowName, metav1.GetOptions{})
	if err != nil {
		return fmt.Errorf("get Workflow for publication claim: %w", err)
	}

	claim := PublicationClaim{
		Namespace:          namespace,
		Name:               publicationClaimName(resultName),
		PodName:            podName,
		PodUID:             podUID,
		RunUID:             run.GetUID(),
		RunGeneration:      run.GetGeneration(),
		RunResourceVersion: run.GetResourceVersion(),
		WorkflowUID:        workflow.GetUID(),
	}

	err = retry.RetryOnConflict(retry.DefaultRetry, func() error {
		current, getErr := r.Kubernetes.CoreV1().ConfigMaps(namespace).
			Get(ctx, claim.Name, metav1.GetOptions{})
		if apierrors.IsNotFound(getErr) {
			controller := true

			created, createErr := r.Kubernetes.CoreV1().ConfigMaps(namespace).Create(
				ctx,
				&corev1.ConfigMap{
					ObjectMeta: metav1.ObjectMeta{
						Name:        claim.Name,
						Namespace:   namespace,
						Annotations: publicationClaimAnnotations(claim),
						OwnerReferences: []metav1.OwnerReference{{
							APIVersion: workflow.GetAPIVersion(),
							Kind:       workflow.GetKind(),
							Name:       workflow.GetName(),
							UID:        workflow.GetUID(),
							Controller: &controller,
						}},
					},
				},
				metav1.CreateOptions{},
			)
			if createErr != nil {
				return createErr
			}

			claim.ResourceVersion = created.ResourceVersion

			return nil
		}

		if getErr != nil {
			return getErr
		}

		if err := validatePublicationClaimIdentity(current, claim); err != nil {
			return err
		}

		claim.RunResourceVersion = current.Annotations[publicationRunResourceVersionAnnotation]
		if current.Annotations[publicationOwnerPodUIDAnnotation] == string(podUID) {
			claim.ResourceVersion = current.ResourceVersion

			return nil
		}

		ownerName := current.Annotations[publicationOwnerPodNameAnnotation]

		ownerUID := types.UID(current.Annotations[publicationOwnerPodUIDAnnotation])

		ownerActive, ownerErr := publicationOwnerActive(ctx, r, namespace, ownerName, ownerUID)
		if ownerErr != nil {
			return ownerErr
		}

		if ownerActive {
			return fmt.Errorf(
				"publication is owned by active Pod %s (%s)",
				ownerName,
				ownerUID,
			)
		}

		current.Annotations = publicationClaimAnnotations(claim)

		updated, updateErr := r.Kubernetes.CoreV1().ConfigMaps(namespace).
			Update(ctx, current, metav1.UpdateOptions{})
		if updateErr != nil {
			return updateErr
		}

		claim.ResourceVersion = updated.ResourceVersion

		return nil
	})
	if err != nil {
		return fmt.Errorf("acquire publication claim: %w", err)
	}

	r.Publication = &claim

	return nil
}

func (r *Runner) verifyPublicationClaim(ctx context.Context) error {
	if r.Publication == nil {
		return nil
	}

	current, err := r.Kubernetes.CoreV1().ConfigMaps(r.Publication.Namespace).
		Get(ctx, r.Publication.Name, metav1.GetOptions{})
	if err != nil {
		return fmt.Errorf("read publication claim: %w", err)
	}

	if err := validatePublicationClaimIdentity(current, *r.Publication); err != nil {
		return err
	}

	if current.Annotations[publicationOwnerPodUIDAnnotation] != string(r.Publication.PodUID) ||
		current.ResourceVersion != r.Publication.ResourceVersion {
		return errors.New("stale publication owner Pod cannot publish a result")
	}

	return nil
}

func (r *Runner) publicationAnnotations() map[string]string {
	if r.Publication == nil {
		return nil
	}

	return publicationClaimAnnotations(*r.Publication)
}

func publicationClaimAnnotations(claim PublicationClaim) map[string]string {
	return map[string]string{
		publicationOwnerPodNameAnnotation:       claim.PodName,
		publicationOwnerPodUIDAnnotation:        string(claim.PodUID),
		publicationRunUIDAnnotation:             string(claim.RunUID),
		publicationRunGenerationAnnotation:      strconv.FormatInt(claim.RunGeneration, 10),
		publicationRunResourceVersionAnnotation: claim.RunResourceVersion,
		publicationWorkflowUIDAnnotation:        string(claim.WorkflowUID),
	}
}

func validatePublicationClaimIdentity(
	current *corev1.ConfigMap,
	claim PublicationClaim,
) error {
	if current.Annotations[publicationRunUIDAnnotation] != string(claim.RunUID) ||
		current.Annotations[publicationRunGenerationAnnotation] !=
			strconv.FormatInt(claim.RunGeneration, 10) ||
		current.Annotations[publicationWorkflowUIDAnnotation] != string(claim.WorkflowUID) {
		return errors.New("publication provenance changed within the Run generation")
	}

	return nil
}

func publicationOwnerActive(
	ctx context.Context,
	runner *Runner,
	namespace string,
	name string,
	uid types.UID,
) (bool, error) {
	if name == "" || uid == "" {
		return false, nil
	}

	pod, err := runner.Kubernetes.CoreV1().Pods(namespace).
		Get(ctx, name, metav1.GetOptions{})
	if apierrors.IsNotFound(err) {
		return false, nil
	}

	if err != nil {
		return false, fmt.Errorf("read publication owner Pod: %w", err)
	}

	if pod.UID != uid {
		return false, nil
	}

	return pod.Status.Phase != corev1.PodSucceeded && pod.Status.Phase != corev1.PodFailed, nil
}

func publicationClaimName(resultName string) string {
	const suffix = "-owner"
	if len(resultName)+len(suffix) <= 63 {
		return resultName + suffix
	}

	sum := sha256.Sum256([]byte(resultName))

	return resultName[:46] + "-" + hex.EncodeToString(sum[:5])
}
