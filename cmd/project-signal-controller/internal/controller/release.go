// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"errors"
	"fmt"
	"slices"

	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/handler"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

type releaseConfiguration struct {
	AuthorityNamespace  string
	AuthorityName       string
	SourceCommit        string
	StaticPackageDigest string
	ControllerImage     string
	AdapterImage        string
	RunnerImage         string
	ResolverImages      []string
	WorkflowDigest      string
}

type ReleaseReconciler struct {
	client.Client
	APIReader client.Reader
	Config    releaseConfiguration
}

// +kubebuilder:rbac:groups=signal.unbounded-cloud.io,resources=certificationreleases,verbs=get;list;watch
// +kubebuilder:rbac:groups=signal.unbounded-cloud.io,resources=certificationreleases/status,verbs=get;update;patch
// +kubebuilder:rbac:groups=signal.unbounded-cloud.io,resources=certificationtestapprovals;certificationsuites;certificationtests,verbs=get;list;watch

func (r *ReleaseReconciler) SetupWithManager(mgr ctrl.Manager) error {
	if r.Client == nil || r.APIReader == nil {
		return errors.New("release reconciler requires client and API reader")
	}

	return ctrl.NewControllerManagedBy(mgr).
		For(&signalv1.CertificationRelease{}).
		Watches(
			&signalv1.CertificationTestApproval{},
			handler.EnqueueRequestsFromMapFunc(r.requestsForAllReleases),
		).
		Watches(
			&signalv1.CertificationSuite{},
			handler.EnqueueRequestsFromMapFunc(r.requestsForAllReleases),
		).
		Watches(
			&signalv1.CertificationTest{},
			handler.EnqueueRequestsFromMapFunc(r.requestsForAllReleases),
		).
		WithOptions(controller.Options{MaxConcurrentReconciles: 1}).
		Complete(r)
}

func (r *ReleaseReconciler) requestsForAllReleases(
	ctx context.Context,
	_ client.Object,
) []ctrl.Request {
	var releases signalv1.CertificationReleaseList
	if err := r.List(ctx, &releases); err != nil {
		return nil
	}

	requests := make([]ctrl.Request, len(releases.Items))
	for index := range releases.Items {
		requests[index] = ctrl.Request{
			NamespacedName: types.NamespacedName{Name: releases.Items[index].Name},
		}
	}

	return requests
}

func (r *ReleaseReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	var release signalv1.CertificationRelease
	if err := r.Get(ctx, client.ObjectKey{Name: req.Name}, &release); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	if !release.DeletionTimestamp.IsZero() {
		return ctrl.Result{}, nil
	}

	validationErr := validateCertificationRelease(ctx, r.APIReader, &release, r.Config)
	condition := metav1.Condition{
		Type:               signalv1.CertificationReleaseConditionReady,
		Status:             metav1.ConditionTrue,
		ObservedGeneration: release.Generation,
		Reason:             "Verified",
		Message:            "Release identities and execution provenance are coherent",
	}
	if validationErr != nil {
		condition.Status = metav1.ConditionFalse
		condition.Reason = "CoherenceFailed"
		condition.Message = boundedStatusText(validationErr.Error())
	}

	before := release.DeepCopy()
	release.Status.ObservedGeneration = release.Generation
	apimeta.SetStatusCondition(&release.Status.Conditions, condition)
	if err := r.Status().Patch(ctx, &release, client.MergeFrom(before)); err != nil {
		return ctrl.Result{}, err
	}

	return ctrl.Result{}, nil
}

func validateCertificationRelease(
	ctx context.Context,
	reader client.Reader,
	release *signalv1.CertificationRelease,
	config releaseConfiguration,
) error {
	if release.Spec.SourceCommit != config.SourceCommit {
		return fmt.Errorf(
			"source commit %s does not match controller source %s",
			release.Spec.SourceCommit,
			config.SourceCommit,
		)
	}

	if release.Spec.StaticPackageDigest != config.StaticPackageDigest {
		return fmt.Errorf(
			"static package digest %s does not match controller package %s",
			release.Spec.StaticPackageDigest,
			config.StaticPackageDigest,
		)
	}

	if release.Spec.Authority.Namespace != config.AuthorityNamespace ||
		release.Spec.Authority.Name != config.AuthorityName {
		return errors.New("execution authority identity does not match controller configuration")
	}

	if release.Spec.Provenance.ControllerImage != config.ControllerImage ||
		release.Spec.Provenance.AdapterImage != config.AdapterImage ||
		release.Spec.Provenance.WorkflowTemplateDigest != config.WorkflowDigest {
		return errors.New("release execution provenance does not match controller configuration")
	}

	if !slices.Contains(release.Spec.Provenance.RunnerImages, config.RunnerImage) {
		return errors.New("release runner images do not contain the controller runner image")
	}

	if !sameStringSet(release.Spec.Provenance.ResolverImages, config.ResolverImages) {
		return errors.New("release resolver images do not match controller configuration")
	}

	if err := requireExecutionAuthority(
		ctx,
		reader,
		release.Spec.Authority.Namespace,
		release.Spec.Authority.Name,
		release.Spec.SourceCommit,
		release.Spec.StaticPackageDigest,
	); err != nil {
		return fmt.Errorf("verify execution authority: %w", err)
	}

	approvals := make(map[string]*signalv1.CertificationTestApproval, len(release.Spec.Approvals))
	for index := range release.Spec.Approvals {
		reference := &release.Spec.Approvals[index]

		var approval signalv1.CertificationTestApproval
		if err := reader.Get(ctx, client.ObjectKey{Name: reference.Name}, &approval); err != nil {
			return fmt.Errorf("get CertificationTestApproval %s: %w", reference.Name, err)
		}

		if approval.UID != reference.UID || approval.Generation != reference.Generation {
			return fmt.Errorf(
				"CertificationTestApproval %s identity does not match the Release",
				reference.Name,
			)
		}

		approvals[approval.Name] = &approval
	}

	for index := range release.Spec.Suites {
		reference := &release.Spec.Suites[index]

		var suite signalv1.CertificationSuite
		if err := reader.Get(ctx, client.ObjectKey{Name: reference.Name}, &suite); err != nil {
			return fmt.Errorf("get CertificationSuite %s: %w", reference.Name, err)
		}

		if suite.UID != reference.UID || suite.Generation != reference.Generation {
			return fmt.Errorf("CertificationSuite %s identity does not match the Release", reference.Name)
		}

		if err := validateReleaseSuite(
			ctx,
			reader,
			&suite,
			approvals,
			release.Spec.Provenance.RunnerImages,
		); err != nil {
			return fmt.Errorf("CertificationSuite %s: %w", suite.Name, err)
		}
	}

	return nil
}

func validateReleaseSuite(
	ctx context.Context,
	reader client.Reader,
	suite *signalv1.CertificationSuite,
	approvals map[string]*signalv1.CertificationTestApproval,
	runnerImages []string,
) error {
	if len(suite.Spec.Phases) == 0 {
		return errors.New("release Suites must use phase-based execution")
	}

	for phaseIndex := range suite.Spec.Phases {
		for stageIndex := range suite.Spec.Phases[phaseIndex].Stages {
			stage := &suite.Spec.Phases[phaseIndex].Stages[stageIndex]
			if stage.Test.Approval == "" {
				return fmt.Errorf("stage %s does not name an immutable approval", stage.Name)
			}

			approval, exists := approvals[stage.Test.Approval]
			if !exists {
				return fmt.Errorf(
					"stage %s approval %s is not pinned by the Release",
					stage.Name,
					stage.Test.Approval,
				)
			}

			if err := validateApprovalForTest(ctx, reader, approval, stage.Test); err != nil {
				return fmt.Errorf("stage %s: %w", stage.Name, err)
			}

			if err := validateReleaseRunnerImage(ctx, reader, stage.Test, runnerImages); err != nil {
				return fmt.Errorf("stage %s: %w", stage.Name, err)
			}
		}
	}

	return nil
}

func validateReleaseRunnerImage(
	ctx context.Context,
	reader client.Reader,
	reference signalv1.CertificationTestReference,
	runnerImages []string,
) error {
	var test signalv1.CertificationTest
	if err := reader.Get(ctx, client.ObjectKey{Name: reference.Name}, &test); err != nil {
		return err
	}

	if test.Spec.Driver.Type != signalv1.TestDriverTypeContainer ||
		test.Spec.Driver.Container == nil {
		return nil
	}

	if !slices.Contains(runnerImages, test.Spec.Driver.Container.Image) {
		return fmt.Errorf(
			"container runner image %s is not pinned by the Release",
			test.Spec.Driver.Container.Image,
		)
	}

	return nil
}

func sameStringSet(left, right []string) bool {
	if len(left) != len(right) {
		return false
	}

	for _, value := range left {
		if !slices.Contains(right, value) {
			return false
		}
	}

	return true
}

func validateApprovalForTest(
	ctx context.Context,
	reader client.Reader,
	approval *signalv1.CertificationTestApproval,
	reference signalv1.CertificationTestReference,
) error {
	if approval.Spec.Test.Name != reference.Name ||
		approval.Spec.Test.UID != reference.UID ||
		approval.Spec.Test.Generation != reference.Generation ||
		approval.Spec.Test.ContentDigest != reference.ContentDigest {
		return fmt.Errorf(
			"CertificationTestApproval %s does not match the Suite test identity",
			approval.Name,
		)
	}

	if approval.Spec.State == signalv1.CertificationTestTrustRejected ||
		approval.Spec.State == signalv1.CertificationTestTrustRevoked {
		return fmt.Errorf(
			"CertificationTestApproval %s state is %s",
			approval.Name,
			approval.Spec.State,
		)
	}

	if approval.Spec.State != signalv1.CertificationTestTrustApproved &&
		approval.Spec.State != signalv1.CertificationTestTrustDiagnostic {
		return fmt.Errorf(
			"CertificationTestApproval %s has unsupported state %q",
			approval.Name,
			approval.Spec.State,
		)
	}

	var test signalv1.CertificationTest
	if err := reader.Get(ctx, client.ObjectKey{Name: reference.Name}, &test); err != nil {
		if apierrors.IsNotFound(err) {
			return fmt.Errorf("CertificationTest %s is missing", reference.Name)
		}

		return err
	}

	if test.UID != reference.UID || test.Generation != reference.Generation {
		return errors.New("CertificationTest identity does not match the approval")
	}

	digest, err := canonicalDigest(test.Spec)
	if err != nil {
		return fmt.Errorf("digest CertificationTest spec: %w", err)
	}

	if digest != reference.ContentDigest {
		return fmt.Errorf(
			"CertificationTest digest %s does not match approved digest %s",
			digest,
			reference.ContentDigest,
		)
	}

	return nil
}

func releaseIncludesSuite(
	release *signalv1.CertificationRelease,
	suite *signalv1.CertificationSuite,
) bool {
	return slices.ContainsFunc(release.Spec.Suites, func(reference signalv1.PinnedSuite) bool {
		return reference.Name == suite.Name &&
			reference.UID == suite.UID &&
			reference.Generation == suite.Generation
	})
}

func pinnedCertificationRelease(
	release *signalv1.CertificationRelease,
) *signalv1.PinnedCertificationRelease {
	if release == nil {
		return nil
	}

	return &signalv1.PinnedCertificationRelease{
		Name:       release.Name,
		UID:        release.UID,
		Generation: release.Generation,
	}
}

func releaseRetention(
	release *signalv1.CertificationRelease,
) *signalv1.CertificationRetentionPolicy {
	if release == nil {
		return nil
	}

	return release.Spec.Retention.DeepCopy()
}

func releaseReady(release *signalv1.CertificationRelease) bool {
	return release.Status.ObservedGeneration == release.Generation &&
		apimeta.IsStatusConditionTrue(
			release.Status.Conditions,
			signalv1.CertificationReleaseConditionReady,
		)
}
