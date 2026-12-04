// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"errors"
	"fmt"
	"time"

	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/handler"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

type RunRetentionReconciler struct {
	client.Client
	APIReader client.Reader
	Namespace string
	Now       func() time.Time
}

type CampaignRetentionReconciler struct {
	client.Client
	Now func() time.Time
}

const (
	runRetentionCandidateAnnotation = "signal.unbounded-cloud.io/retention-candidate-at"
	runRetentionObservationDelay    = 5 * time.Minute
)

// +kubebuilder:rbac:groups=signal.unbounded-cloud.io,resources=certificationruns,verbs=get;list;watch;delete
// +kubebuilder:rbac:groups=signal.unbounded-cloud.io,resources=nodecertifications,verbs=get;list;watch

func (r *RunRetentionReconciler) SetupWithManager(mgr ctrl.Manager) error {
	if r.Client == nil || r.APIReader == nil || r.Namespace == "" {
		return errors.New("run retention reconciler requires client, API reader, and namespace")
	}

	return ctrl.NewControllerManagedBy(mgr).
		Named("run-retention").
		For(&signalv1.CertificationRun{}).
		Watches(
			&signalv1.NodeCertification{},
			handler.EnqueueRequestsFromMapFunc(r.requestsForRetainedRuns),
		).
		WithOptions(controller.Options{MaxConcurrentReconciles: 1}).
		Complete(r)
}

func (r *RunRetentionReconciler) requestsForRetainedRuns(
	ctx context.Context,
	_ client.Object,
) []ctrl.Request {
	var runs signalv1.CertificationRunList
	if err := r.List(ctx, &runs, client.InNamespace(r.Namespace)); err != nil {
		return nil
	}

	requests := make([]ctrl.Request, 0)
	for index := range runs.Items {
		if runs.Items[index].Spec.Retention == nil ||
			runs.Items[index].Spec.Retention.UnreferencedRunTTL == nil {
			continue
		}

		requests = append(requests, ctrl.Request{
			NamespacedName: client.ObjectKeyFromObject(&runs.Items[index]),
		})
	}

	return requests
}

func (r *RunRetentionReconciler) Reconcile(
	ctx context.Context,
	req ctrl.Request,
) (ctrl.Result, error) {
	var run signalv1.CertificationRun
	if err := r.Get(ctx, req.NamespacedName, &run); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	if run.Spec.Retention == nil ||
		run.Spec.Retention.UnreferencedRunTTL == nil ||
		!run.Status.Phase.Terminal() ||
		!apimeta.IsStatusConditionTrue(run.Status.Conditions, signalv1.RunConditionReleased) {
		return ctrl.Result{}, nil
	}

	finishedAt := runRetentionFinishedAt(&run)
	if finishedAt == nil {
		return ctrl.Result{}, nil
	}

	referenced, err := r.runReferencedByQualification(ctx, run.UID)
	if err != nil {
		return ctrl.Result{}, err
	}

	if referenced {
		if run.Annotations[runRetentionCandidateAnnotation] != "" {
			before := run.DeepCopy()
			delete(run.Annotations, runRetentionCandidateAnnotation)
			if err := r.Patch(ctx, &run, client.MergeFrom(before)); err != nil {
				return ctrl.Result{}, err
			}
		}

		return ctrl.Result{RequeueAfter: time.Hour}, nil
	}

	deleteAt := finishedAt.Add(
		run.Spec.Retention.UnreferencedRunTTL.Duration,
	)
	now := r.now()
	if now.Before(deleteAt) {
		return ctrl.Result{RequeueAfter: deleteAt.Sub(now)}, nil
	}

	candidateAt, err := time.Parse(time.RFC3339Nano, run.Annotations[runRetentionCandidateAnnotation])
	if err != nil {
		before := run.DeepCopy()
		if run.Annotations == nil {
			run.Annotations = make(map[string]string)
		}
		run.Annotations[runRetentionCandidateAnnotation] = now.UTC().Format(time.RFC3339Nano)
		if patchErr := r.Patch(ctx, &run, client.MergeFrom(before)); patchErr != nil {
			return ctrl.Result{}, patchErr
		}

		return ctrl.Result{RequeueAfter: runRetentionObservationDelay}, nil
	}

	deleteAfter := candidateAt.Add(runRetentionObservationDelay)
	if now.Before(deleteAfter) {
		return ctrl.Result{RequeueAfter: deleteAfter.Sub(now)}, nil
	}

	referenced, err = r.runReferencedByQualification(ctx, run.UID)
	if err != nil {
		return ctrl.Result{}, err
	}
	if referenced {
		before := run.DeepCopy()
		delete(run.Annotations, runRetentionCandidateAnnotation)
		if patchErr := r.Patch(ctx, &run, client.MergeFrom(before)); patchErr != nil {
			return ctrl.Result{}, patchErr
		}

		return ctrl.Result{RequeueAfter: time.Hour}, nil
	}

	uid := run.UID

	return ctrl.Result{}, client.IgnoreNotFound(
		r.Delete(ctx, &run, client.Preconditions{UID: &uid}),
	)
}

func runRetentionFinishedAt(run *signalv1.CertificationRun) *metav1.Time {
	if run.Status.FinishedAt != nil {
		return run.Status.FinishedAt
	}

	released := apimeta.FindStatusCondition(run.Status.Conditions, signalv1.RunConditionReleased)
	if released == nil || released.Status != metav1.ConditionTrue || released.LastTransitionTime.IsZero() {
		return nil
	}

	return &released.LastTransitionTime
}

func (r *RunRetentionReconciler) runReferencedByQualification(
	ctx context.Context,
	runUID types.UID,
) (bool, error) {
	var ledgers signalv1.NodeCertificationList
	if err := r.APIReader.List(ctx, &ledgers, client.InNamespace(r.Namespace)); err != nil {
		return false, fmt.Errorf("list qualification ledgers from API server: %w", err)
	}

	for ledgerIndex := range ledgers.Items {
		for referenceIndex := range ledgers.Items[ledgerIndex].Status.ContributingRuns {
			if ledgers.Items[ledgerIndex].Status.ContributingRuns[referenceIndex].UID == runUID {
				return true, nil
			}
		}
	}

	return false, nil
}

func (r *RunRetentionReconciler) now() time.Time {
	if r.Now != nil {
		return r.Now()
	}

	return time.Now()
}

// +kubebuilder:rbac:groups=signal.unbounded-cloud.io,resources=certificationcampaigns,verbs=get;list;watch;delete

func (r *CampaignRetentionReconciler) SetupWithManager(mgr ctrl.Manager) error {
	if r.Client == nil {
		return errors.New("campaign retention reconciler requires client")
	}

	return ctrl.NewControllerManagedBy(mgr).
		Named("campaign-retention").
		For(&signalv1.CertificationCampaign{}).
		WithOptions(controller.Options{MaxConcurrentReconciles: 1}).
		Complete(r)
}

func (r *CampaignRetentionReconciler) Reconcile(
	ctx context.Context,
	req ctrl.Request,
) (ctrl.Result, error) {
	var campaign signalv1.CertificationCampaign
	if err := r.Get(ctx, req.NamespacedName, &campaign); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	if campaign.Spec.Retention == nil ||
		campaign.Spec.Retention.CompletedCampaignTTL == nil ||
		campaign.Status.Phase != signalv1.CampaignPhaseCompleted {
		return ctrl.Result{}, nil
	}

	completedAt := campaignRetentionCompletedAt(&campaign)
	if completedAt == nil {
		return ctrl.Result{}, nil
	}

	deleteAt := completedAt.Add(
		campaign.Spec.Retention.CompletedCampaignTTL.Duration,
	)
	now := r.now()
	if now.Before(deleteAt) {
		return ctrl.Result{RequeueAfter: deleteAt.Sub(now)}, nil
	}

	uid := campaign.UID

	return ctrl.Result{}, client.IgnoreNotFound(
		r.Delete(ctx, &campaign, client.Preconditions{UID: &uid}),
	)
}

func campaignRetentionCompletedAt(campaign *signalv1.CertificationCampaign) *metav1.Time {
	if campaign.Status.CompletedAt != nil {
		return campaign.Status.CompletedAt
	}

	ready := apimeta.FindStatusCondition(campaign.Status.Conditions, campaignConditionReady)
	if ready == nil || ready.Status != metav1.ConditionTrue || ready.LastTransitionTime.IsZero() {
		return nil
	}

	return &ready.LastTransitionTime
}

func (r *CampaignRetentionReconciler) now() time.Time {
	if r.Now != nil {
		return r.Now()
	}

	return time.Now()
}
