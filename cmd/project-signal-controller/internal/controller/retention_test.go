// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"testing"
	"time"

	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestRunRetentionUsesReleasedTransitionForLegacyRun(t *testing.T) {
	t.Parallel()

	now := time.Now().UTC()
	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "legacy-run",
			Namespace: "project-signal",
			UID:       types.UID("run-uid"),
		},
		Spec: signalv1.CertificationRunSpec{
			Retention: &signalv1.CertificationRetentionPolicy{
				UnreferencedRunTTL: &metav1.Duration{Duration: time.Hour},
			},
		},
		Status: signalv1.CertificationRunStatus{
			Phase: signalv1.RunPhaseSucceeded,
			Conditions: []metav1.Condition{{
				Type:               signalv1.RunConditionReleased,
				Status:             metav1.ConditionTrue,
				LastTransitionTime: metav1.NewTime(now.Add(-2 * time.Hour)),
				Reason:             "Released",
			}},
		},
	}

	kube := fake.NewClientBuilder().
		WithScheme(qualificationScheme(t)).
		WithObjects(run).
		Build()
	reconciler := &RunRetentionReconciler{
		Client:    kube,
		APIReader: kube,
		Namespace: run.Namespace,
		Now:       func() time.Time { return now },
	}

	result, err := reconciler.Reconcile(
		context.Background(),
		ctrl.Request{NamespacedName: clientKey(run.Namespace, run.Name)},
	)
	if err != nil {
		t.Fatal(err)
	}
	if result.RequeueAfter != runRetentionObservationDelay {
		t.Fatalf("first unreferenced observation requeue = %s", result.RequeueAfter)
	}

	now = now.Add(runRetentionObservationDelay)
	if _, err := reconciler.Reconcile(
		context.Background(),
		ctrl.Request{NamespacedName: clientKey(run.Namespace, run.Name)},
	); err != nil {
		t.Fatal(err)
	}

	var current signalv1.CertificationRun
	err = kube.Get(context.Background(), clientKey(run.Namespace, run.Name), &current)
	if !apierrors.IsNotFound(err) {
		t.Fatalf("legacy Run was not deleted after retention TTL: %v", err)
	}
}

func TestRunRetentionPreservesReferencedRun(t *testing.T) {
	t.Parallel()

	now := time.Now().UTC()
	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "referenced-run",
			Namespace: "project-signal",
			UID:       types.UID("run-uid"),
		},
		Spec: signalv1.CertificationRunSpec{
			Retention: &signalv1.CertificationRetentionPolicy{
				UnreferencedRunTTL: &metav1.Duration{Duration: time.Hour},
			},
		},
		Status: signalv1.CertificationRunStatus{
			Phase:      signalv1.RunPhaseSucceeded,
			FinishedAt: timePointer(now.Add(-2 * time.Hour)),
			Conditions: []metav1.Condition{{
				Type:               signalv1.RunConditionReleased,
				Status:             metav1.ConditionTrue,
				LastTransitionTime: metav1.NewTime(now.Add(-2 * time.Hour)),
				Reason:             "Released",
			}},
		},
	}
	ledger := &signalv1.NodeCertification{
		ObjectMeta: metav1.ObjectMeta{Name: "ledger", Namespace: run.Namespace},
		Status: signalv1.NodeCertificationStatus{
			ContributingRuns: []signalv1.ContributingRunReference{{UID: run.UID}},
		},
	}

	kube := fake.NewClientBuilder().
		WithScheme(qualificationScheme(t)).
		WithObjects(run, ledger).
		Build()
	reconciler := &RunRetentionReconciler{
		Client:    kube,
		APIReader: kube,
		Namespace: run.Namespace,
		Now:       func() time.Time { return now },
	}

	if _, err := reconciler.Reconcile(
		context.Background(),
		ctrl.Request{NamespacedName: clientKey(run.Namespace, run.Name)},
	); err != nil {
		t.Fatal(err)
	}

	var current signalv1.CertificationRun
	if err := kube.Get(context.Background(), clientKey(run.Namespace, run.Name), &current); err != nil {
		t.Fatalf("referenced Run was deleted: %v", err)
	}
}

func TestRunRetentionRechecksReferencesAfterObservationDelay(t *testing.T) {
	t.Parallel()

	now := time.Now().UTC()
	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "newly-referenced-run",
			Namespace: "project-signal",
			UID:       types.UID("run-uid"),
		},
		Spec: signalv1.CertificationRunSpec{
			Retention: &signalv1.CertificationRetentionPolicy{
				UnreferencedRunTTL: &metav1.Duration{Duration: time.Hour},
			},
		},
		Status: signalv1.CertificationRunStatus{
			Phase:      signalv1.RunPhaseSucceeded,
			FinishedAt: timePointer(now.Add(-2 * time.Hour)),
			Conditions: []metav1.Condition{{
				Type:               signalv1.RunConditionReleased,
				Status:             metav1.ConditionTrue,
				LastTransitionTime: metav1.NewTime(now.Add(-2 * time.Hour)),
				Reason:             "Released",
			}},
		},
	}

	kube := fake.NewClientBuilder().
		WithScheme(qualificationScheme(t)).
		WithObjects(run).
		Build()
	reconciler := &RunRetentionReconciler{
		Client:    kube,
		APIReader: kube,
		Namespace: run.Namespace,
		Now:       func() time.Time { return now },
	}
	request := ctrl.Request{NamespacedName: clientKey(run.Namespace, run.Name)}

	if _, err := reconciler.Reconcile(context.Background(), request); err != nil {
		t.Fatal(err)
	}

	ledger := &signalv1.NodeCertification{
		ObjectMeta: metav1.ObjectMeta{Name: "ledger", Namespace: run.Namespace},
		Status: signalv1.NodeCertificationStatus{
			ContributingRuns: []signalv1.ContributingRunReference{{UID: run.UID}},
		},
	}
	if err := kube.Create(context.Background(), ledger); err != nil {
		t.Fatal(err)
	}

	now = now.Add(runRetentionObservationDelay)
	if _, err := reconciler.Reconcile(context.Background(), request); err != nil {
		t.Fatal(err)
	}

	var current signalv1.CertificationRun
	if err := kube.Get(context.Background(), request.NamespacedName, &current); err != nil {
		t.Fatalf("newly referenced Run was deleted: %v", err)
	}
	if current.Annotations[runRetentionCandidateAnnotation] != "" {
		t.Fatalf("retention candidate annotation was not cleared: %#v", current.Annotations)
	}
}

func TestCampaignRetentionUsesReadyTransitionForLegacyCampaign(t *testing.T) {
	t.Parallel()

	now := time.Now().UTC()
	campaign := &signalv1.CertificationCampaign{
		ObjectMeta: metav1.ObjectMeta{
			Name:      "legacy-campaign",
			Namespace: "project-signal",
			UID:       types.UID("campaign-uid"),
		},
		Spec: signalv1.CertificationCampaignSpec{
			Retention: &signalv1.CertificationRetentionPolicy{
				CompletedCampaignTTL: &metav1.Duration{Duration: time.Hour},
			},
		},
		Status: signalv1.CertificationCampaignStatus{
			Phase: signalv1.CampaignPhaseCompleted,
			Conditions: []metav1.Condition{{
				Type:               campaignConditionReady,
				Status:             metav1.ConditionTrue,
				LastTransitionTime: metav1.NewTime(now.Add(-2 * time.Hour)),
				Reason:             "Completed",
			}},
		},
	}

	kube := fake.NewClientBuilder().
		WithScheme(qualificationScheme(t)).
		WithObjects(campaign).
		Build()
	reconciler := &CampaignRetentionReconciler{
		Client: kube,
		Now:    func() time.Time { return now },
	}

	if _, err := reconciler.Reconcile(
		context.Background(),
		ctrl.Request{NamespacedName: clientKey(campaign.Namespace, campaign.Name)},
	); err != nil {
		t.Fatal(err)
	}

	var current signalv1.CertificationCampaign
	err := kube.Get(context.Background(), clientKey(campaign.Namespace, campaign.Name), &current)
	if !apierrors.IsNotFound(err) {
		t.Fatalf("legacy Campaign was not deleted after retention TTL: %v", err)
	}
}

func clientKey(namespace, name string) types.NamespacedName {
	return types.NamespacedName{Namespace: namespace, Name: name}
}

func timePointer(value time.Time) *metav1.Time {
	result := metav1.NewTime(value)
	return &result
}
