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

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

func TestRunRetentionReconcilerDeletesExpiredRun(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	finished := metav1.NewTime(time.Date(2026, 12, 10, 0, 0, 0, 0, time.UTC))

	run := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "old-run", Namespace: "certification", UID: "uid-old"},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "gpu-v1",
			Suite: certv1.CertificationSuiteSpec{
				Retention: &certv1.CertificationRetentionPolicy{
					CompletedRunTTL: &metav1.Duration{Duration: 24 * time.Hour},
				},
				Stages: []certv1.CertificationStage{{Name: "s", Image: "img", Command: []string{"true"}}},
			},
			Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "u0"}},
		},
		Status: certv1.CertificationRunStatus{
			Phase:      certv1.RunPhaseSucceeded,
			FinishedAt: &finished,
			Conditions: []metav1.Condition{{Type: certv1.RunConditionReleased, Status: metav1.ConditionTrue}},
		},
	}

	kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(run).Build()

	rec := &RunRetentionReconciler{
		Client:    kube,
		Namespace: "certification",
		Now:       func() time.Time { return finished.Add(25 * time.Hour) },
	}
	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "old-run"}}); err != nil {
		t.Fatal(err)
	}

	var check certv1.CertificationRun
	if err := kube.Get(ctx, types.NamespacedName{Namespace: "certification", Name: "old-run"}, &check); !apierrors.IsNotFound(err) {
		t.Fatalf("expected expired run to be deleted, got err=%v", err)
	}
}

func TestRunRetentionReconcilerGuards(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	finished := metav1.NewTime(time.Date(2026, 12, 10, 0, 0, 0, 0, time.UTC))

	baseRun := func(name, ns string, ttl time.Duration, deleting bool) *certv1.CertificationRun {
		r := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: ns, UID: types.UID("uid-" + name)},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "gpu-v1",
				Suite: certv1.CertificationSuiteSpec{
					Retention: &certv1.CertificationRetentionPolicy{
						CompletedRunTTL: &metav1.Duration{Duration: ttl},
					},
					Stages: []certv1.CertificationStage{{Name: "s", Image: "img", Command: []string{"true"}}},
				},
				Participants: []certv1.Participant{{Index: 0, NodeName: "worker-0", NodeUID: "u0"}},
			},
			Status: certv1.CertificationRunStatus{
				Phase:      certv1.RunPhaseSucceeded,
				FinishedAt: &finished,
				Conditions: []metav1.Condition{{Type: certv1.RunConditionReleased, Status: metav1.ConditionTrue}},
			},
		}
		if deleting {
			r.Finalizers = []string{RunFinalizer}
			r.DeletionTimestamp = &finished
		}

		return r
	}

	zeroTTL := baseRun("zero-ttl", "certification", 0, false)
	otherNS := baseRun("other-ns", "other-namespace", time.Hour, false)
	deleting := baseRun("deleting", "certification", time.Hour, true)

	kube := fake.NewClientBuilder().WithScheme(scheme).WithObjects(zeroTTL, otherNS, deleting).Build()
	rec := &RunRetentionReconciler{
		Client:    kube,
		Namespace: "certification",
		Now:       func() time.Time { return finished.Add(48 * time.Hour) },
	}

	for _, r := range []*certv1.CertificationRun{zeroTTL, otherNS, deleting} {
		key := types.NamespacedName{Namespace: r.Namespace, Name: r.Name}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: key}); err != nil {
			t.Fatalf("reconcile %s: %v", r.Name, err)
		}

		var check certv1.CertificationRun
		if err := kube.Get(ctx, key, &check); err != nil {
			t.Fatalf("run %s should not have been deleted, got err=%v", r.Name, err)
		}
	}

	// Non-nil zero FinishedAt must fall back to Released condition LastTransitionTime.
	zeroFinished := baseRun("zero-finished", "certification", time.Hour, false)
	zeroFinished.Status.FinishedAt = &metav1.Time{}

	zeroFinished.Status.Conditions[0].LastTransitionTime = finished
	if err := kube.Create(ctx, zeroFinished); err != nil {
		t.Fatal(err)
	}

	zfKey := types.NamespacedName{Namespace: "certification", Name: "zero-finished"}
	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: zfKey}); err != nil {
		t.Fatal(err)
	}

	var checkZF certv1.CertificationRun
	if err := kube.Get(ctx, zfKey, &checkZF); !apierrors.IsNotFound(err) {
		t.Fatalf("expected run with non-nil zero FinishedAt to fall back to LastTransitionTime and be deleted, got err=%v", err)
	}
}
