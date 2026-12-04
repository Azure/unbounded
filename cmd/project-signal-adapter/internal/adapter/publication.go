// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package adapter

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"maps"
	"reflect"
	"strconv"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/util/retry"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

const (
	publicationOwnerPodNameAnnotation         = signalv1.PublicationOwnerPodNameAnnotation
	publicationOwnerPodUIDAnnotation          = signalv1.PublicationOwnerPodUIDAnnotation
	publicationRunUIDAnnotation               = signalv1.PublicationRunUIDAnnotation
	publicationRunGenerationAnnotation        = signalv1.PublicationRunGenerationAnnotation
	publicationRunResourceVersionAnnotation   = signalv1.PublicationRunResourceVersionAnnotation
	publicationWorkflowUIDAnnotation          = signalv1.PublicationWorkflowUIDAnnotation
	publicationClaimResourceVersionAnnotation = signalv1.PublicationClaimResourceVersionAnnotation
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

	annotations := publicationClaimAnnotations(*r.Publication)
	annotations[publicationClaimResourceVersionAnnotation] = r.Publication.ResourceVersion

	return annotations
}

func (r *Runner) createOrVerifyResultConfigMap(
	ctx context.Context,
	result *corev1.ConfigMap,
) error {
	if _, err := r.Kubernetes.CoreV1().ConfigMaps(result.Namespace).
		Create(ctx, result, metav1.CreateOptions{}); err != nil {
		if !apierrors.IsAlreadyExists(err) {
			return fmt.Errorf("create immutable result ConfigMap %s: %w", result.Name, err)
		}

		existing, getErr := r.Kubernetes.CoreV1().ConfigMaps(result.Namespace).
			Get(ctx, result.Name, metav1.GetOptions{})
		if getErr != nil {
			return fmt.Errorf("read existing result ConfigMap %s: %w", result.Name, getErr)
		}

		if existing.Immutable == nil || !*existing.Immutable ||
			!maps.Equal(existing.Labels, result.Labels) ||
			!maps.Equal(existing.Annotations, result.Annotations) ||
			!reflect.DeepEqual(existing.OwnerReferences, result.OwnerReferences) ||
			!maps.EqualFunc(existing.BinaryData, result.BinaryData, bytes.Equal) {
			if err := r.replaceStaleResultConfigMap(ctx, existing, result); err == nil {
				return nil
			} else if !errors.Is(err, errResultNotStale) {
				return err
			}

			return fmt.Errorf("existing result ConfigMap %s does not match this execution", result.Name)
		}
	}

	return nil
}

var errResultNotStale = errors.New("result ConfigMap is not from a stale publication claim")

func (r *Runner) replaceStaleResultConfigMap(
	ctx context.Context,
	existing *corev1.ConfigMap,
	result *corev1.ConfigMap,
) error {
	if r.Publication == nil ||
		existing.Annotations[publicationRunUIDAnnotation] !=
			result.Annotations[publicationRunUIDAnnotation] ||
		existing.Annotations[publicationWorkflowUIDAnnotation] !=
			result.Annotations[publicationWorkflowUIDAnnotation] ||
		existing.Annotations[publicationClaimResourceVersionAnnotation] == "" ||
		existing.Annotations[publicationClaimResourceVersionAnnotation] ==
			result.Annotations[publicationClaimResourceVersionAnnotation] {
		return errResultNotStale
	}

	if err := r.verifyPublicationClaim(ctx); err != nil {
		return fmt.Errorf("verify claim before replacing stale result ConfigMap: %w", err)
	}

	deleteOptions := metav1.DeleteOptions{}

	if existing.UID != "" {
		uid := existing.UID
		deleteOptions.Preconditions = &metav1.Preconditions{UID: &uid}
	}

	if err := r.Kubernetes.CoreV1().ConfigMaps(existing.Namespace).
		Delete(ctx, existing.Name, deleteOptions); err != nil {
		return fmt.Errorf("delete stale result ConfigMap %s: %w", existing.Name, err)
	}

	if _, err := r.Kubernetes.CoreV1().ConfigMaps(result.Namespace).
		Create(ctx, result, metav1.CreateOptions{}); err != nil {
		return fmt.Errorf("replace stale result ConfigMap %s: %w", result.Name, err)
	}

	return nil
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
	return signalv1.PublicationClaimName(resultName)
}
