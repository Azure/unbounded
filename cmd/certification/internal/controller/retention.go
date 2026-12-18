// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"errors"
	"time"

	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

type RunRetentionReconciler struct {
	client.Client
	Namespace string
	Now       func() time.Time
}

func (r *RunRetentionReconciler) SetupWithManager(mgr ctrl.Manager) error {
	if r.Client == nil || r.Namespace == "" {
		return errors.New("run retention reconciler requires client and namespace")
	}

	return ctrl.NewControllerManagedBy(mgr).Named("run-retention").For(&certv1.CertificationRun{}).
		WithOptions(controller.Options{MaxConcurrentReconciles: 1}).Complete(r)
}

func (r *RunRetentionReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	if r.Namespace != "" && req.Namespace != r.Namespace {
		return ctrl.Result{}, nil
	}

	var run certv1.CertificationRun
	if err := r.Get(ctx, req.NamespacedName, &run); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	cond := apimeta.FindStatusCondition(run.Status.Conditions, certv1.RunConditionReleased)

	ret := run.Spec.Suite.Retention
	if !run.DeletionTimestamp.IsZero() || !run.Status.Phase.Terminal() ||
		ret == nil || ret.CompletedRunTTL == nil || ret.CompletedRunTTL.Duration <= 0 ||
		cond == nil || cond.Status != metav1.ConditionTrue {
		return ctrl.Result{}, nil
	}

	finishedAt := cond.LastTransitionTime.Time
	if run.Status.FinishedAt != nil && !run.Status.FinishedAt.IsZero() {
		finishedAt = run.Status.FinishedAt.Time
	}

	if finishedAt.IsZero() {
		return ctrl.Result{}, nil
	}

	if rem := finishedAt.Add(ret.CompletedRunTTL.Duration).Sub(clockNow(r.Now)); rem > 0 {
		return ctrl.Result{RequeueAfter: rem}, nil
	}

	return ctrl.Result{}, client.IgnoreNotFound(r.Delete(ctx, &run, client.Preconditions{UID: &run.UID}))
}
