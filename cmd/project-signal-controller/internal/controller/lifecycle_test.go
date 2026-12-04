// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func TestLifecyclePreservesFirstRuntimeCause(t *testing.T) {
	t.Parallel()

	run := &signalv1.CertificationRun{
		Status: signalv1.CertificationRunStatus{
			Phase:  signalv1.RunPhaseFailed,
			Reason: "WorkflowFailed: cleanup observer reported a later error",
			Lifecycle: signalv1.RunLifecycleStatus{
				ClosedReason: signalv1.AcceptanceClosedReasonRequiredStageFailed,
			},
		},
	}

	syncRunLifecycle(run, time.Now())

	if run.Status.Lifecycle.ClosedReason != signalv1.AcceptanceClosedReasonRequiredStageFailed {
		t.Fatalf("closed reason = %q", run.Status.Lifecycle.ClosedReason)
	}

	if got := lifecycleClosedReason(
		signalv1.RunPhaseInconclusive,
		"QualificationEvidenceMalformed: missing participant",
	); got != signalv1.AcceptanceClosedReasonEvidenceInvalid {
		t.Fatalf("evidence reason = %q", got)
	}

	if got := lifecycleClosedReason(
		signalv1.RunPhaseFailed,
		"RequiredStageFailed: throughput",
	); got != signalv1.AcceptanceClosedReasonRequiredStageFailed {
		t.Fatalf("stage failure reason = %q", got)
	}
}

func TestPendingLifecycleClearsAdmissionBlockerWhenReady(t *testing.T) {
	t.Parallel()

	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Annotations: map[string]string{RunAdmissionAnnotation: runAdmissionReady},
		},
		Status: signalv1.CertificationRunStatus{
			Phase: signalv1.RunPhasePending,
			Lifecycle: signalv1.RunLifecycleStatus{
				Blocker: signalv1.AcceptanceBlockerAdmission,
			},
		},
	}

	syncRunLifecycle(run, time.Now())

	if run.Status.Lifecycle.Blocker != signalv1.AcceptanceBlockerNone {
		t.Fatalf("ready pending blocker = %q", run.Status.Lifecycle.Blocker)
	}
}

func TestTerminalLifecycleReconstructsAfterFinalizerRemoval(t *testing.T) {
	t.Parallel()

	run := &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:       "completed-run",
			Namespace:  "project-signal",
			Generation: 7,
		},
		Status: signalv1.CertificationRunStatus{
			Phase: signalv1.RunPhaseSucceeded,
			Conditions: []metav1.Condition{{
				Type:   signalv1.RunConditionReleased,
				Status: metav1.ConditionTrue,
				Reason: "Released",
			}},
		},
	}
	scheme := resolvedCleanupScheme(t)
	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&signalv1.CertificationRun{}).
		WithObjects(run).
		Build()
	reconciler := &RunReconciler{
		Client: kube,
		Now: func() time.Time {
			return time.Date(2026, time.December, 2, 3, 4, 5, 0, time.UTC)
		},
	}

	if _, err := reconciler.Reconcile(
		t.Context(),
		ctrl.Request{NamespacedName: client.ObjectKeyFromObject(run)},
	); err != nil {
		t.Fatalf("Reconcile() error = %v", err)
	}

	var current signalv1.CertificationRun
	if err := kube.Get(t.Context(), client.ObjectKeyFromObject(run), &current); err != nil {
		t.Fatal(err)
	}

	if current.Status.ObservedGeneration != run.Generation ||
		current.Status.Lifecycle.Verdict != signalv1.AcceptanceVerdictPassed ||
		current.Status.Lifecycle.Stage != signalv1.AcceptanceLifecycleStageReleased ||
		current.Status.Lifecycle.ClosedReason != signalv1.AcceptanceClosedReasonPassed {
		t.Fatalf("reconstructed lifecycle = %#v", current.Status)
	}
}

func TestTerminalLifecyclePersistsBeforeCleanup(t *testing.T) {
	t.Parallel()

	run := terminalLifecycleTestRun()
	run.Generation = 4
	run.Spec.Release = false

	scheme := resolvedCleanupScheme(t)
	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&signalv1.CertificationRun{}).
		WithObjects(run).
		Build()
	reconciler := &RunReconciler{Client: kube}

	if _, err := reconciler.Reconcile(
		t.Context(),
		ctrl.Request{NamespacedName: client.ObjectKeyFromObject(run)},
	); err != nil {
		t.Fatalf("Reconcile() error = %v", err)
	}

	var current signalv1.CertificationRun
	if err := kube.Get(t.Context(), client.ObjectKeyFromObject(run), &current); err != nil {
		t.Fatal(err)
	}

	if current.Status.ObservedGeneration != run.Generation ||
		current.Status.Lifecycle.Stage != signalv1.AcceptanceLifecycleStageHeld ||
		current.Status.Lifecycle.Blocker != signalv1.AcceptanceBlockerRelease {
		t.Fatalf("persisted terminal lifecycle = %#v", current.Status.Lifecycle)
	}
}

func TestResolvedEvidenceRecoveryRestoresCompactStatusAndLifecycle(t *testing.T) {
	t.Parallel()

	run := resolvedWorkflowTestRun()
	run.Generation = 3
	run.Spec.Release = true

	startedAt := metav1.NewTime(time.Date(2026, time.December, 2, 3, 0, 0, 0, time.UTC))
	finishedAt := metav1.NewTime(startedAt.Add(time.Minute))
	stages := []signalv1.StageEvidenceSummary{
		{
			Name:       "prepare",
			PhaseOrder: 0,
			StageOrder: 0,
			Verdict:    signalv1.StageVerdictPassed,
			StartedAt:  startedAt,
			FinishedAt: finishedAt,
			InvocationEvidence: []signalv1.InvocationEvidenceReference{{
				InvocationID: "prepare-1",
				Digest:       "sha256:" + strings.Repeat("a", 64),
				TerminalEvidence: &signalv1.TerminalInvocationEvidence{
					InvocationID: "prepare-1",
					RawDigest:    "sha256:" + strings.Repeat("b", 64),
				},
			}},
		},
		{
			Name:       "optional-observer",
			PhaseOrder: 0,
			StageOrder: 1,
			Verdict:    signalv1.StageVerdictSkipped,
			StartedAt:  startedAt,
			FinishedAt: finishedAt,
		},
		{
			Name:       "validate",
			PhaseOrder: 1,
			StageOrder: 0,
			Verdict:    signalv1.StageVerdictFailed,
			StartedAt:  startedAt,
			FinishedAt: finishedAt,
		},
	}
	identity := &signalv1.QualificationEvidenceIdentity{Stages: stages}

	document, err := json.Marshal(map[string]any{
		"runID":                 string(run.UID),
		"runName":               run.Name,
		"phase":                 signalv1.RunPhaseFailed,
		"verdict":               "Fail",
		"reason":                "RequiredStageFailed: validate",
		"startedAt":             startedAt.Format(time.RFC3339Nano),
		"finishedAt":            finishedAt.Format(time.RFC3339Nano),
		"qualificationIdentity": identity,
		"stageSummaries":        stages,
	})
	if err != nil {
		t.Fatal(err)
	}

	scheme := resolvedCleanupScheme(t)
	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&signalv1.CertificationRun{}).
		WithObjects(run).
		Build()
	reconciler := &RunReconciler{
		Client:    kube,
		APIReader: kube,
		Evidence: qualificationEvidenceStore{
			run.Name + ".json": {
				data:   document,
				uri:    "kubernetes://signal-system/configmaps/resolved-run/result.json.gz",
				digest: "sha256:" + strings.Repeat("c", 64),
			},
		},
	}

	if _, recovered, err := reconciler.resumeGroupedEvidence(t.Context(), run); err != nil || !recovered {
		t.Fatalf("resumeGroupedEvidence() recovered = %t, error = %v", recovered, err)
	}

	var current signalv1.CertificationRun
	if err := kube.Get(t.Context(), client.ObjectKeyFromObject(run), &current); err != nil {
		t.Fatal(err)
	}

	if len(current.Status.Checks) != 3 ||
		current.Status.Checks[0].Phase != signalv1.CheckPhaseSucceeded ||
		current.Status.Checks[1].Phase != signalv1.CheckPhaseSkipped ||
		current.Status.Checks[2].Phase != signalv1.CheckPhaseFailed {
		t.Fatalf("recovered resolved statuses = %#v", current.Status.Checks)
	}

	if current.Status.Evidence.Identity == nil ||
		len(current.Status.Evidence.Identity.Stages) != 3 ||
		len(current.Status.Evidence.Identity.Stages[0].InvocationEvidence) != 0 {
		t.Fatalf("recovered compact evidence identity = %#v", current.Status.Evidence.Identity)
	}

	if current.Status.Lifecycle.Stage != signalv1.AcceptanceLifecycleStageCleaning ||
		current.Status.Lifecycle.TerminalEvidence == nil ||
		len(current.Status.Lifecycle.TerminalEvidence.Invocations) != 1 {
		t.Fatalf("recovered lifecycle = %#v", current.Status.Lifecycle)
	}
}

func TestEvidenceExportFailureIsSecondaryAndDoesNotBlockCleanup(t *testing.T) {
	t.Parallel()

	finishedAt := metav1.NewTime(time.Date(2026, time.December, 2, 3, 4, 5, 0, time.UTC))
	startedAt := metav1.NewTime(finishedAt.Add(-time.Minute))
	run := terminalLifecycleTestRun()
	stage := terminalLifecycleStage(startedAt, finishedAt)

	reconciler := &RunReconciler{Evidence: failingLifecycleEvidenceStore{}}

	prepareTerminalLifecycle(run, run.Status.Reason, startedAt, finishedAt, []signalv1.StageEvidenceSummary{stage})
	run.Status.Evidence = reconciler.publishTerminalEvidence(
		t.Context(),
		run,
		[]signalv1.StageEvidenceSummary{stage},
		"Completed",
		"Fail",
		run.Status.Reason,
		startedAt,
		finishedAt,
	)

	if run.Status.Evidence.URI != "" ||
		!hasLifecycleSecondaryReason(
			&run.Status.Lifecycle,
			signalv1.AcceptanceSecondaryReasonEvidenceExportFailed,
		) {
		t.Fatalf("export failure status = %#v", run.Status)
	}

	if run.Status.Lifecycle.ClosedReason != signalv1.AcceptanceClosedReasonRequiredStageFailed {
		t.Fatalf("primary cause changed to %q", run.Status.Lifecycle.ClosedReason)
	}

	if run.Status.Lifecycle.Verdict != signalv1.AcceptanceVerdictFailed {
		t.Fatalf("terminal verdict = %q", run.Status.Lifecycle.Verdict)
	}

	scheme := resolvedCleanupScheme(t)
	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&signalv1.CertificationRun{}).
		WithObjects(run).
		Build()
	reconciler.Client = kube
	reconciler.APIReader = kube

	var current signalv1.CertificationRun

	key := client.ObjectKeyFromObject(run)
	if err := kube.Get(t.Context(), key, &current); err != nil {
		t.Fatal(err)
	}

	if _, err := reconciler.cleanup(t.Context(), &current); err != nil {
		t.Fatalf("cleanup() error = %v", err)
	}

	if err := kube.Get(t.Context(), key, &current); err != nil {
		t.Fatal(err)
	}

	if containsString(current.Finalizers, RunFinalizer) {
		t.Fatalf("finalizer remained after export failure: %#v", current.Finalizers)
	}

	if current.Status.Lifecycle.TerminalEvidence == nil ||
		len(current.Status.Lifecycle.TerminalEvidence.Invocations) != 1 ||
		current.Status.Lifecycle.TerminalEvidence.Invocations[0].RawDigest !=
			stage.InvocationEvidence[0].TerminalEvidence.RawDigest {
		t.Fatalf("terminal evidence was not retained after cleanup: %#v", current.Status.Lifecycle)
	}
}

func TestMalformedEvidenceIsSecondaryAndCleanupCanRelease(t *testing.T) {
	t.Parallel()

	finishedAt := metav1.NewTime(time.Date(2026, time.December, 2, 3, 4, 5, 0, time.UTC))
	startedAt := metav1.NewTime(finishedAt.Add(-time.Minute))
	run := terminalLifecycleTestRun()
	run.Spec.ResolvedPlan = nil

	reconciler := &RunReconciler{Evidence: failingLifecycleEvidenceStore{}}

	prepareTerminalLifecycle(run, run.Status.Reason, startedAt, finishedAt, nil)
	run.Status.Evidence = reconciler.publishTerminalEvidence(
		t.Context(),
		run,
		nil,
		"Interrupted",
		"Inconclusive",
		run.Status.Reason,
		startedAt,
		finishedAt,
	)

	if !hasLifecycleSecondaryReason(
		&run.Status.Lifecycle,
		signalv1.AcceptanceSecondaryReasonEvidenceMalformed,
	) {
		t.Fatalf("malformed evidence was not recorded: %#v", run.Status.Lifecycle)
	}

	scheme := resolvedCleanupScheme(t)
	kube := fake.NewClientBuilder().
		WithScheme(scheme).
		WithStatusSubresource(&signalv1.CertificationRun{}).
		WithObjects(run).
		Build()
	reconciler.Client = kube
	reconciler.APIReader = kube

	var current signalv1.CertificationRun
	if err := kube.Get(t.Context(), client.ObjectKeyFromObject(run), &current); err != nil {
		t.Fatal(err)
	}

	if _, err := reconciler.cleanup(t.Context(), &current); err != nil {
		t.Fatalf("cleanup malformed evidence: %v", err)
	}
}

func terminalLifecycleTestRun() *signalv1.CertificationRun {
	return &signalv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name:       "terminal-run",
			Namespace:  "project-signal",
			UID:        "terminal-run-uid",
			Finalizers: []string{RunFinalizer},
		},
		Spec: signalv1.CertificationRunSpec{
			Release: true,
			ResolvedPlan: &signalv1.ResolvedCertificationPlan{
				Phases: []signalv1.ResolvedPhasePlan{{Name: "validation"}},
			},
		},
		Status: signalv1.CertificationRunStatus{
			Phase:  signalv1.RunPhaseFailed,
			Reason: "RequiredStageFailed: throughput",
		},
	}
}

func terminalLifecycleStage(
	startedAt metav1.Time,
	finishedAt metav1.Time,
) signalv1.StageEvidenceSummary {
	return signalv1.StageEvidenceSummary{
		Name:       "throughput",
		StartedAt:  startedAt,
		FinishedAt: finishedAt,
		InvocationEvidence: []signalv1.InvocationEvidenceReference{{
			InvocationID: "invocation-1",
			Digest:       "sha256:" + strings.Repeat("a", 64),
			ProtectedArtifacts: []signalv1.ResultArtifactReference{{
				Name:   "protected-log",
				URI:    "https://evidence.invalid/log?signature=secret",
				Digest: "sha256:" + strings.Repeat("c", 64),
			}},
			TerminalEvidence: &signalv1.TerminalInvocationEvidence{
				InvocationID: "invocation-1",
				ByteCount:    12,
				LineCount:    1,
				RawDigest:    "sha256:" + strings.Repeat("b", 64),
				RedactedTail: "failed safely",
			},
		}},
	}
}

func TestTerminalEvidenceStatusOmitsProtectedArtifactURI(t *testing.T) {
	t.Parallel()

	stage := terminalLifecycleStage(metav1.Now(), metav1.Now())
	status := terminalEvidenceStatus([]signalv1.StageEvidenceSummary{stage})

	if len(status.Invocations) != 1 ||
		len(status.Invocations[0].ProtectedArtifacts) != 1 {
		t.Fatalf("terminal evidence status = %#v", status)
	}

	artifact := status.Invocations[0].ProtectedArtifacts[0]
	if artifact.URI != "" ||
		artifact.Name != "protected-log" ||
		artifact.Digest != "sha256:"+strings.Repeat("c", 64) {
		t.Fatalf("protected artifact status = %#v", artifact)
	}
}

type failingLifecycleEvidenceStore struct{}

func (failingLifecycleEvidenceStore) Put(context.Context, string, []byte) (string, string, error) {
	return "", "", errors.New("protected evidence store unavailable")
}

func (failingLifecycleEvidenceStore) Get(
	context.Context,
	string,
) ([]byte, string, string, bool, error) {
	return nil, "", "", false, nil
}
