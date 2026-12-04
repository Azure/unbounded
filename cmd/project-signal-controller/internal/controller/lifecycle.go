// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"reflect"
	"strings"
	"time"

	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

	signalv1 "github.com/Azure/unbounded/api/signal/v1alpha1"
)

func syncRunLifecycle(run *signalv1.CertificationRun, now time.Time) bool {
	before := run.DeepCopy().Status
	run.Status.ObservedGeneration = run.Generation

	lifecycle := &run.Status.Lifecycle
	if lifecycle.Blocker == "" {
		lifecycle.Blocker = signalv1.AcceptanceBlockerNone
	}

	if lifecycle.ClosedReason == "" {
		lifecycle.ClosedReason = signalv1.AcceptanceClosedReasonNone
	}

	lifecycle.Verdict = acceptanceVerdict(run.Status.Phase)

	switch run.Status.Phase {
	case signalv1.RunPhaseRunning:
		lifecycle.Stage = signalv1.AcceptanceLifecycleStageExecuting
		lifecycle.Blocker = signalv1.AcceptanceBlockerNone

		if lifecycle.StartedAt == nil {
			startedAt := run.CreationTimestamp
			if startedAt.IsZero() {
				startedAt = metav1.NewTime(now)
			}

			lifecycle.StartedAt = &startedAt
		}
	case signalv1.RunPhasePending, "":
		lifecycle.Stage = signalv1.AcceptanceLifecycleStagePending

		lifecycle.Blocker = signalv1.AcceptanceBlockerNone
		if run.Annotations[RunAdmissionAnnotation] != runAdmissionReady {
			lifecycle.Blocker = signalv1.AcceptanceBlockerAdmission
		}
	}

	stage, stageIndex, stageTotal := currentParticipantStage(run, 0)
	lifecycle.CurrentStage = stage
	lifecycle.CurrentStageIndex = int32(stageIndex)
	lifecycle.CurrentStageTotal = int32(stageTotal)

	if apimeta.IsStatusConditionFalse(run.Status.Conditions, signalv1.RunConditionCordoned) {
		lifecycle.Stage = signalv1.AcceptanceLifecycleStageBlocked
		lifecycle.Blocker = signalv1.AcceptanceBlockerOwnership
	}

	if run.Status.Phase.Terminal() {
		if lifecycle.ClosedReason == signalv1.AcceptanceClosedReasonNone {
			lifecycle.ClosedReason = lifecycleClosedReason(run.Status.Phase, run.Status.Reason)
		}

		if lifecycle.FinishedAt == nil {
			if finishedAt := lifecycleIdentityFinishedAt(run.Status.Evidence.Identity); !finishedAt.IsZero() {
				value := metav1.NewTime(finishedAt)
				lifecycle.FinishedAt = &value
			}
		}

		switch {
		case apimeta.IsStatusConditionTrue(run.Status.Conditions, signalv1.RunConditionReleased):
			lifecycle.Stage = signalv1.AcceptanceLifecycleStageReleased
			lifecycle.Blocker = signalv1.AcceptanceBlockerNone
		case run.Status.Phase != signalv1.RunPhaseSucceeded && !run.Spec.Release:
			lifecycle.Stage = signalv1.AcceptanceLifecycleStageHeld
			lifecycle.Blocker = signalv1.AcceptanceBlockerRelease
		case run.Status.Evidence.URI == "" &&
			!hasLifecycleSecondaryReason(
				lifecycle,
				signalv1.AcceptanceSecondaryReasonEvidenceExportFailed,
			) &&
			!hasLifecycleSecondaryReason(
				lifecycle,
				signalv1.AcceptanceSecondaryReasonEvidenceMalformed,
			):
			lifecycle.Stage = signalv1.AcceptanceLifecycleStagePublishingEvidence
			lifecycle.Blocker = signalv1.AcceptanceBlockerEvidence
		default:
			lifecycle.Stage = signalv1.AcceptanceLifecycleStageCleaning
			lifecycle.Blocker = signalv1.AcceptanceBlockerCleanup
		}
	}

	return !reflect.DeepEqual(before, run.Status)
}

func lifecycleIdentityFinishedAt(identity *signalv1.QualificationEvidenceIdentity) time.Time {
	if identity == nil {
		return time.Time{}
	}

	return identityFinishedAt(identity)
}

func prepareTerminalLifecycle(
	run *signalv1.CertificationRun,
	reason string,
	startedAt metav1.Time,
	finishedAt metav1.Time,
	stages []signalv1.StageEvidenceSummary,
) {
	lifecycle := &run.Status.Lifecycle

	lifecycle.Verdict = acceptanceVerdict(run.Status.Phase)
	if lifecycle.StartedAt == nil {
		value := startedAt
		lifecycle.StartedAt = &value
	}

	if lifecycle.FinishedAt == nil {
		value := finishedAt
		lifecycle.FinishedAt = &value
	}

	if lifecycle.ClosedReason == "" ||
		lifecycle.ClosedReason == signalv1.AcceptanceClosedReasonNone {
		lifecycle.ClosedReason = lifecycleClosedReason(run.Status.Phase, reason)
	}

	lifecycle.Stage = signalv1.AcceptanceLifecycleStagePublishingEvidence
	lifecycle.Blocker = signalv1.AcceptanceBlockerEvidence
	lifecycle.TerminalEvidence = terminalEvidenceStatus(stages)
}

func acceptanceVerdict(phase signalv1.RunPhase) signalv1.AcceptanceVerdict {
	switch phase {
	case signalv1.RunPhaseRunning:
		return signalv1.AcceptanceVerdictRunning
	case signalv1.RunPhaseSucceeded:
		return signalv1.AcceptanceVerdictPassed
	case signalv1.RunPhaseFailed:
		return signalv1.AcceptanceVerdictFailed
	case signalv1.RunPhaseInconclusive:
		return signalv1.AcceptanceVerdictInconclusive
	case signalv1.RunPhaseCancelled:
		return signalv1.AcceptanceVerdictCanceled
	default:
		return signalv1.AcceptanceVerdictPending
	}
}

func terminalEvidenceStatus(stages []signalv1.StageEvidenceSummary) *signalv1.TerminalEvidenceStatus {
	status := &signalv1.TerminalEvidenceStatus{Version: signalv1.TerminalEvidenceVersion}

	for stageIndex := range stages {
		stage := &stages[stageIndex]
		for invocationIndex := range stage.InvocationEvidence {
			invocation := &stage.InvocationEvidence[invocationIndex]
			if invocation.TerminalEvidence == nil {
				continue
			}

			evidence := invocation.TerminalEvidence.DeepCopy()
			evidence.ProtectedArtifacts = protectedArtifactStatusReferences(
				invocation.ProtectedArtifacts,
			)

			status.Invocations = append(status.Invocations, *evidence)
			if len(status.Invocations) == signalv1.MaxTerminalEvidenceInvocations {
				return status
			}
		}
	}

	return status
}

func protectedArtifactStatusReferences(
	artifacts []signalv1.ResultArtifactReference,
) []signalv1.ResultArtifactReference {
	result := make([]signalv1.ResultArtifactReference, len(artifacts))
	for index := range artifacts {
		result[index] = signalv1.ResultArtifactReference{
			Name:   artifacts[index].Name,
			Digest: artifacts[index].Digest,
		}
	}

	return result
}

func compactQualificationEvidenceIdentity(
	identity *signalv1.QualificationEvidenceIdentity,
) *signalv1.QualificationEvidenceIdentity {
	if identity == nil {
		return nil
	}

	result := identity.DeepCopy()
	for index := range result.Stages {
		result.Stages[index].InvocationEvidence = nil
	}

	return result
}

func lifecycleClosedReason(
	phase signalv1.RunPhase,
	reason string,
) signalv1.AcceptanceClosedReasonCode {
	switch {
	case phase == signalv1.RunPhaseSucceeded:
		return signalv1.AcceptanceClosedReasonPassed
	case strings.Contains(reason, "ParticipantOwnership"):
		return signalv1.AcceptanceClosedReasonParticipantOwnershipLost
	case strings.Contains(reason, "InvalidExecutionPlan"):
		return signalv1.AcceptanceClosedReasonInvalidExecutionPlan
	case strings.Contains(reason, "RequiredStageFailed"),
		strings.Contains(reason, "OneOrMoreChecksFailed"):
		return signalv1.AcceptanceClosedReasonRequiredStageFailed
	case strings.Contains(reason, "Evidence"),
		strings.Contains(reason, "ResultRejected"),
		strings.Contains(reason, "Qualification"):
		return signalv1.AcceptanceClosedReasonEvidenceInvalid
	case strings.Contains(reason, "Workflow"):
		return signalv1.AcceptanceClosedReasonWorkflowFailed
	case phase == signalv1.RunPhaseCancelled:
		return signalv1.AcceptanceClosedReasonCanceled
	default:
		return signalv1.AcceptanceClosedReasonInfrastructureFailure
	}
}

func addLifecycleSecondaryReason(
	lifecycle *signalv1.RunLifecycleStatus,
	reason signalv1.AcceptanceSecondaryReasonCode,
) {
	if hasLifecycleSecondaryReason(lifecycle, reason) {
		return
	}

	if lifecycle.TerminalEvidence == nil {
		lifecycle.TerminalEvidence = &signalv1.TerminalEvidenceStatus{
			Version: signalv1.TerminalEvidenceVersion,
		}
	}

	if len(lifecycle.TerminalEvidence.SecondaryReasons) >= signalv1.MaxLifecycleSecondaryReasons {
		return
	}

	lifecycle.TerminalEvidence.SecondaryReasons = append(
		lifecycle.TerminalEvidence.SecondaryReasons,
		reason,
	)
}

func hasLifecycleSecondaryReason(
	lifecycle *signalv1.RunLifecycleStatus,
	reason signalv1.AcceptanceSecondaryReasonCode,
) bool {
	if lifecycle.TerminalEvidence == nil {
		return false
	}

	for _, current := range lifecycle.TerminalEvidence.SecondaryReasons {
		if current == reason {
			return true
		}
	}

	return false
}

func (r *RunReconciler) publishTerminalEvidence(
	ctx context.Context,
	run *signalv1.CertificationRun,
	stageSummaries []signalv1.StageEvidenceSummary,
	executionState string,
	verdict string,
	reason string,
	startedAt metav1.Time,
	finishedAt metav1.Time,
) signalv1.EvidenceStatus {
	status := signalv1.EvidenceStatus{Identity: run.Status.Evidence.Identity}

	evidence, err := r.evidenceDocument(
		ctx,
		run,
		stageSummaries,
		executionState,
		verdict,
		reason,
		startedAt,
		finishedAt,
	)
	if err != nil {
		addLifecycleSecondaryReason(
			&run.Status.Lifecycle,
			signalv1.AcceptanceSecondaryReasonEvidenceMalformed,
		)
		r.recordTerminalEvidenceFailure(run, "TerminalEvidenceMalformed", err)

		return status
	}

	uri, digest, err := r.Evidence.Put(ctx, evidencePath(run), evidence)
	if err != nil {
		addLifecycleSecondaryReason(
			&run.Status.Lifecycle,
			signalv1.AcceptanceSecondaryReasonEvidenceExportFailed,
		)
		r.recordTerminalEvidenceFailure(run, "TerminalEvidenceExportFailed", err)

		return status
	}

	status.URI = uri
	status.Digest = digest

	return status
}

func (r *RunReconciler) recordTerminalEvidenceFailure(
	run *signalv1.CertificationRun,
	reason string,
	err error,
) {
	if r.Recorder != nil {
		r.Recorder.Eventf(
			run,
			nil,
			"Warning",
			reason,
			"PublishTerminalEvidence",
			"%v",
			err,
		)
	}
}
