// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"strings"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestValidateCertificationReleaseRequiresCoherentApproval(t *testing.T) {
	t.Parallel()

	test, approval, suite, release, config, authority, state := coherentReleaseObjects(t)
	kube := fake.NewClientBuilder().
		WithScheme(qualificationScheme(t)).
		WithObjects(test, approval, suite, authority, state).
		Build()

	if err := validateCertificationRelease(
		context.Background(),
		kube,
		release,
		config,
	); err != nil {
		t.Fatalf("coherent release failed validation: %v", err)
	}

	approval.Spec.State = signalv1.CertificationTestTrustRevoked
	kube = fake.NewClientBuilder().
		WithScheme(qualificationScheme(t)).
		WithObjects(test, approval, suite, authority, state).
		Build()

	if err := validateCertificationRelease(
		context.Background(),
		kube,
		release,
		config,
	); err == nil {
		t.Fatal("release accepted a revoked immutable approval")
	}
}

func TestRecordMatchesCurrentRelease(t *testing.T) {
	t.Parallel()

	current := &signalv1.CertificationRelease{
		ObjectMeta: metav1.ObjectMeta{
			Name:       "release",
			UID:        types.UID("release-uid"),
			Generation: 2,
		},
		Status: signalv1.CertificationReleaseStatus{
			ObservedGeneration: 2,
			Conditions: []metav1.Condition{{
				Type:   signalv1.CertificationReleaseConditionReady,
				Status: metav1.ConditionTrue,
				Reason: "Verified",
			}},
		},
	}
	pinned := &signalv1.PinnedCertificationRelease{
		Name:       current.Name,
		UID:        current.UID,
		Generation: current.Generation,
	}

	if !recordMatchesCurrentRelease(pinned, current) {
		t.Fatal("matching Ready release was rejected")
	}

	current.Status.Conditions[0].Status = metav1.ConditionFalse
	if recordMatchesCurrentRelease(pinned, current) {
		t.Fatal("non-Ready current release was accepted")
	}

	if recordMatchesCurrentRelease(nil, current) {
		t.Fatal("missing evidence release was accepted for a release-bound Profile")
	}

	if !recordMatchesCurrentRelease(nil, nil) {
		t.Fatal("legacy evidence was rejected for a legacy Profile")
	}
}

func TestPolicyGateReadyStatus(t *testing.T) {
	t.Parallel()

	policy := qualificationPolicy("policy", "policy-uid", signalv1.NonPassBehaviorIgnore)
	policy.Spec.GateProjection.Mode = signalv1.GateProjectionProtectedLabel

	kube := fake.NewClientBuilder().
		WithScheme(qualificationScheme(t)).
		WithStatusSubresource(&signalv1.CertificationPolicy{}).
		WithObjects(policy).
		Build()
	reconciler := &QualificationReconciler{Client: kube, GateProtected: false}

	var current signalv1.CertificationPolicy
	if err := kube.Get(context.Background(), clientKey("", policy.Name), &current); err != nil {
		t.Fatal(err)
	}
	if err := reconciler.reconcilePolicyStatus(context.Background(), &current); err != nil {
		t.Fatal(err)
	}
	if err := kube.Get(context.Background(), clientKey("", policy.Name), &current); err != nil {
		t.Fatal(err)
	}

	condition := apimeta.FindStatusCondition(
		current.Status.Conditions,
		signalv1.CertificationPolicyConditionGateReady,
	)
	if condition == nil ||
		condition.Status != metav1.ConditionFalse ||
		condition.Reason != signalv1.NodeCertificationReasonProtectionUnverified {
		t.Fatalf("unverified gate readiness = %#v", condition)
	}

	reconciler.GateProtected = true
	if err := reconciler.reconcilePolicyStatus(context.Background(), &current); err != nil {
		t.Fatal(err)
	}
	if err := kube.Get(context.Background(), clientKey("", policy.Name), &current); err != nil {
		t.Fatal(err)
	}
	condition = apimeta.FindStatusCondition(
		current.Status.Conditions,
		signalv1.CertificationPolicyConditionGateReady,
	)
	if condition == nil ||
		condition.Status != metav1.ConditionTrue ||
		condition.Reason != "ProtectionVerified" {
		t.Fatalf("verified gate readiness = %#v", condition)
	}
}

func coherentReleaseObjects(
	t *testing.T,
) (
	*signalv1.CertificationTest,
	*signalv1.CertificationTestApproval,
	*signalv1.CertificationSuite,
	*signalv1.CertificationRelease,
	releaseConfiguration,
	*corev1.ConfigMap,
	*corev1.ConfigMap,
) {
	t.Helper()

	sourceCommit := strings.Repeat("a", 40)
	staticDigest := "sha256:" + strings.Repeat("b", 64)
	controllerImage := "example.invalid/controller@sha256:" + strings.Repeat("c", 64)
	adapterImage := "example.invalid/adapter@sha256:" + strings.Repeat("d", 64)
	runnerImage := "example.invalid/runner@sha256:" + strings.Repeat("e", 64)
	workflowDigest := "sha256:" + strings.Repeat("f", 64)

	test := &signalv1.CertificationTest{
		ObjectMeta: metav1.ObjectMeta{
			Name:       "test",
			UID:        types.UID("test-uid"),
			Generation: 3,
		},
		Spec: signalv1.CertificationTestSpec{
			DisplayName: "Test",
			Owner:       "project-signal",
			Version:     "1",
			Metrics: []signalv1.TestMetricDefinition{{
				Name:        "passed",
				DisplayName: "Passed",
				Type:        signalv1.MetricValueTypeBoolean,
				Required:    true,
			}},
			Topology: signalv1.TestTopology{MinParticipants: 1, MaxParticipants: 1},
			Driver: signalv1.CertificationTestDriver{
				Type: signalv1.TestDriverTypeContainer,
				Container: &signalv1.ContainerTestDriver{
					Image: runnerImage,
				},
			},
		},
	}
	contentDigest, err := canonicalDigest(test.Spec)
	if err != nil {
		t.Fatal(err)
	}

	approval := &signalv1.CertificationTestApproval{
		ObjectMeta: metav1.ObjectMeta{
			Name:       "test-approved",
			UID:        types.UID("approval-uid"),
			Generation: 1,
		},
		Spec: signalv1.CertificationTestApprovalSpec{
			Test: signalv1.ApprovedCertificationTestReference{
				Name:          test.Name,
				UID:           test.UID,
				Generation:    test.Generation,
				ContentDigest: contentDigest,
			},
			State: signalv1.CertificationTestTrustApproved,
		},
	}
	suite := &signalv1.CertificationSuite{
		ObjectMeta: metav1.ObjectMeta{
			Name:       "suite",
			UID:        types.UID("suite-uid"),
			Generation: 4,
		},
		Spec: signalv1.CertificationSuiteSpec{
			Phases: []signalv1.CertificationPhase{{
				Name: "validation",
				Role: signalv1.CheckStageRoleValidation,
				Stages: []signalv1.CertificationStage{{
					Name: "test",
					Test: signalv1.CertificationTestReference{
						Name:          test.Name,
						UID:           test.UID,
						Generation:    test.Generation,
						ContentDigest: contentDigest,
						Approval:      approval.Name,
					},
					Schedule: signalv1.StageSchedule{
						Mode:              signalv1.CheckExecutionModeRunOnce,
						InvocationTimeout: metav1.Duration{Duration: time.Minute},
					},
				}},
			}},
		},
	}

	release := &signalv1.CertificationRelease{
		ObjectMeta: metav1.ObjectMeta{Name: "release"},
		Spec: signalv1.CertificationReleaseSpec{
			SourceCommit:        sourceCommit,
			StaticPackageDigest: staticDigest,
			Authority: signalv1.CertificationAuthorityReference{
				Namespace: "project-signal-authority",
				Name:      "authority",
			},
			Provenance: signalv1.CertificationReleaseProvenance{
				ControllerImage:        controllerImage,
				AdapterImage:           adapterImage,
				WorkflowTemplateDigest: workflowDigest,
				RunnerImages:           []string{runnerImage},
			},
			Suites: []signalv1.PinnedSuite{{
				Name:       suite.Name,
				UID:        suite.UID,
				Generation: suite.Generation,
			}},
			Approvals: []signalv1.PinnedCertificationTestApproval{{
				Name:       approval.Name,
				UID:        approval.UID,
				Generation: approval.Generation,
			}},
		},
	}
	immutable := true
	authority := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:      release.Spec.Authority.Name,
			Namespace: release.Spec.Authority.Namespace,
		},
		Immutable: &immutable,
		Data: map[string]string{
			"acceptanceSuitesEnabled": "true",
			"cutoverApproved":         "true",
			"sourceCommit":            sourceCommit,
			"staticPackageDigest":     staticDigest,
		},
	}
	state := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:      ExecutionStateName,
			Namespace: release.Spec.Authority.Namespace,
		},
		Data: map[string]string{"hardAbort": "false"},
	}
	config := releaseConfiguration{
		AuthorityNamespace:  release.Spec.Authority.Namespace,
		AuthorityName:       release.Spec.Authority.Name,
		SourceCommit:        sourceCommit,
		StaticPackageDigest: staticDigest,
		ControllerImage:     controllerImage,
		AdapterImage:        adapterImage,
		RunnerImage:         runnerImage,
		WorkflowDigest:      workflowDigest,
	}

	return test, approval, suite, release, config, authority, state
}
