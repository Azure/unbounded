// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"cmp"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"hash/fnv"
	"reflect"
	"slices"
	"strings"
	"sync"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/labels"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/client-go/util/retry"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/log"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const (
	RequestLabel     = "certification.unbounded-cloud.io/certification-request"
	ReservationLabel = "certification.unbounded-cloud.io/reservation"
	RunNameLabel     = "certification.unbounded-cloud.io/run"
	RunUIDLabel      = "certification.unbounded-cloud.io/run-uid"
	StageNameLabel   = "certification.unbounded-cloud.io/stage"
	RunFinalizer     = "certification.unbounded-cloud.io/run-cleanup"

	workflowPollInterval  = 15 * time.Second
	workflowDeleteRequeue = 2 * time.Second
)

type AdmissionReconciler struct {
	client.Client
	APIReader                                                                    client.Reader
	Namespace, Mode, AutoCertifySuite, FabricCertifySuite, RecurringCertifySuite string
	RecurringCertifyInterval                                                     time.Duration
	Now                                                                          func() time.Time
	ReserveMu                                                                    *sync.Mutex
	mu                                                                           sync.Mutex
}

func (r *AdmissionReconciler) lockReserve() func() {
	m := r.ReserveMu
	if m == nil {
		m = &r.mu
	}

	m.Lock()

	return m.Unlock
}

func (r *AdmissionReconciler) effectiveMode() string {
	if r.Mode == ModeBurn {
		return ModeBurn
	}

	return ModeContinuous
}

type RunReconciler struct {
	client.Client
	APIReader              client.Reader
	WorkflowServiceAccount string
	FabricCertifySuite     string
	MaxConcurrentRuns      int
	HoldOnFailure          bool
	Now                    func() time.Time
	ReserveMu              *sync.Mutex
}

func (r *RunReconciler) lockReserve() func() {
	if r.ReserveMu == nil {
		return func() {}
	}

	r.ReserveMu.Lock()

	return r.ReserveMu.Unlock
}

func (r *AdmissionReconciler) SetupWithManager(mgr ctrl.Manager) error {
	return ctrl.NewControllerManagedBy(mgr).Named("node-admission").For(&corev1.Node{}).
		Watches(&certv1.CertificationSuite{}, handler.EnqueueRequestsFromMapFunc(r.requestsForSuite)).
		WithOptions(controller.Options{MaxConcurrentReconciles: 1}).Complete(r)
}

func (r *AdmissionReconciler) requestsForSuite(ctx context.Context, obj client.Object) []ctrl.Request {
	suite, ok := obj.(*certv1.CertificationSuite)

	var nodes corev1.NodeList
	if !ok || r.List(ctx, &nodes) != nil {
		return nil
	}

	sel, err := metav1.LabelSelectorAsSelector(&suite.Spec.Selector)
	scheduled := err == nil && (suite.Name == r.AutoCertifySuite || suite.Name == r.FabricCertifySuite || suite.Name == r.RecurringCertifySuite)

	var reqs []ctrl.Request

	for i := range nodes.Items {
		if n := &nodes.Items[i]; n.Labels[RequestLabel] == suite.Name || (scheduled && sel.Matches(labels.Set(n.Labels))) {
			reqs = append(reqs, ctrl.Request{NamespacedName: client.ObjectKey{Name: n.Name}})
		}
	}

	return reqs
}

func (r *AdmissionReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	var node corev1.Node
	if err := r.Get(ctx, client.ObjectKey{Name: req.Name}, &node); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	if runName, hasUID := node.Annotations[ReservationLabel], node.Labels[certv1.ReservationNodeUIDLabel] != ""; runName != "" || hasUID {
		defer r.lockReserve()()

		reader := apiReader(r.APIReader, r.Client)

		if runName != "" {
			var run certv1.CertificationRun
			if err := reader.Get(ctx, client.ObjectKey{Namespace: r.Namespace, Name: runName}, &run); !apierrors.IsNotFound(err) {
				return ctrl.Result{}, err
			}

			return ctrl.Result{}, releaseParticipants(ctx, reader, r.Client, []certv1.Participant{{NodeName: node.Name, NodeUID: node.UID}}, runName, "")
		}

		return ctrl.Result{}, patchNode(ctx, reader, r.Client, node.Name, func(_, n *corev1.Node) bool {
			if n.Annotations[ReservationLabel] != "" || n.Labels[certv1.ReservationNodeUIDLabel] == "" {
				return false
			}

			delete(n.Labels, certv1.ReservationNodeUIDLabel)

			return true
		})
	}

	if !nodeEligible(&node) {
		return ctrl.Result{}, nil
	}

	suiteName, scheduled, recurring := node.Labels[RequestLabel], false, false
	switch {
	case suiteName != "":
	case r.AutoCertifySuite != "" && !nodeCertificationAttempted(&node):
		suiteName, scheduled = r.AutoCertifySuite, true
	case r.FabricCertifySuite != "" && nodeTier1Certified(&node) && r.nodeNeedsFabricCheck(ctx, &node):
		suiteName, scheduled = r.FabricCertifySuite, true
	case r.effectiveMode() == ModeContinuous && r.RecurringCertifySuite != "" && r.RecurringCertifyInterval > 0 && nodeCertified(&node):
		suiteName, scheduled, recurring = r.RecurringCertifySuite, true, true
	default:
		return ctrl.Result{}, nil
	}

	return r.admitNode(ctx, &node, suiteName, scheduled, recurring)
}

func (r *AdmissionReconciler) nodeNeedsFabricCheck(ctx context.Context, node *corev1.Node) bool {
	var suite certv1.CertificationSuite
	if err := r.Get(ctx, client.ObjectKey{Name: r.FabricCertifySuite}, &suite); err != nil || suite.Spec.Topology == nil {
		return false
	}

	group := node.Labels[suite.Spec.Topology.LabelKey]
	if group == "" {
		return false
	}

	if prev := node.Annotations[FabricGroupAnnotation]; prev != "" && prev != group {
		return true
	}

	return node.Labels[FabricCertifiedLabel] == ""
}

func recurringJitter(uid string, interval time.Duration) time.Duration {
	maxJitter := min(interval/10, time.Hour)
	if uid == "" || maxJitter <= time.Second {
		return 0
	}

	h := fnv.New32a()
	_, _ = h.Write([]byte(uid))

	return time.Duration(int64(h.Sum32()) % int64(maxJitter))
}

func nodeInternalIP(n *corev1.Node) string {
	for _, a := range n.Status.Addresses {
		if a.Type == corev1.NodeInternalIP && a.Address != "" {
			return a.Address
		}
	}

	return ""
}

func (r *AdmissionReconciler) admitNode(ctx context.Context, node *corev1.Node, suiteName string, scheduled, recurring bool) (res ctrl.Result, retErr error) {
	defer r.lockReserve()()

	var suite certv1.CertificationSuite
	if err := r.Get(ctx, client.ObjectKey{Name: suiteName}, &suite); err != nil {
		if scheduled {
			return ctrl.Result{}, client.IgnoreNotFound(err)
		}

		return ctrl.Result{}, fmt.Errorf("get CertificationSuite %s: %w", suiteName, err)
	}

	sel, err := metav1.LabelSelectorAsSelector(&suite.Spec.Selector)
	if err != nil {
		return ctrl.Result{}, fmt.Errorf("compile suite selector: %w", err)
	}

	if !sel.Matches(labels.Set(node.Labels)) {
		if scheduled {
			return ctrl.Result{}, nil
		}

		return ctrl.Result{}, fmt.Errorf("node %s does not match suite %s selector", node.Name, suite.Name)
	}

	if recurring {
		if lastAt := parseRFC3339(cmp.Or(node.Annotations[LastNodeRunAtAnnotation], node.Annotations[LastRunAtAnnotation], node.Annotations[LastSuccessfulAtAnnotation])); !lastAt.IsZero() {
			targetInterval := r.RecurringCertifyInterval + recurringJitter(string(node.UID), r.RecurringCertifyInterval)
			if rem := targetInterval - max(clockNow(r.Now).Sub(lastAt), 0); rem > 0 {
				return ctrl.Result{RequeueAfter: rem}, nil
			}
		}
	}

	if err := certv1.ValidateSuiteSpec(&suite.Spec); err != nil {
		return ctrl.Result{}, fmt.Errorf("invalid CertificationSuite %s: %w", suiteName, err)
	}

	if suite.Spec.Topology != nil {
		return r.admitTopologySuite(ctx, node, &suite, sel, scheduled)
	}

	needed := int(suite.Spec.EffectiveParticipants())
	participants := []certv1.Participant{{Index: 0, NodeName: node.Name, NodeUID: node.UID, NodeIP: nodeInternalIP(node), Role: certv1.ParticipantRoleCandidate}}

	if needed > 1 {
		var nodes corev1.NodeList
		if err := r.List(ctx, &nodes, client.MatchingLabelsSelector{Selector: sel}); err != nil {
			return ctrl.Result{}, err
		}

		slices.SortFunc(nodes.Items, func(a, b corev1.Node) int { return cmp.Compare(a.Name, b.Name) })

		for i := range nodes.Items {
			if n := &nodes.Items[i]; n.Name != node.Name && nodeEligible(n) && len(participants) < needed {
				participants = append(participants, certv1.Participant{Index: int32(len(participants)), NodeName: n.Name, NodeUID: n.UID, NodeIP: nodeInternalIP(n), Role: certv1.ParticipantRoleCandidate})
			}
		}

		if len(participants) < needed {
			return ctrl.Result{}, fmt.Errorf("suite %s requires %d eligible participants, found %d", suite.Name, needed, len(participants))
		}
	}

	certType := certv1.CertificationTypeSingleNode

	switch {
	case recurring:
		certType = certv1.CertificationTypeRecurring
	case len(participants) > 1:
		certType = certv1.CertificationTypeMultiNode
	}

	return r.reserveAndCreateRun(ctx, &suite, participants, certType, "")
}

func (r *AdmissionReconciler) reserveAndCreateRun(ctx context.Context, suite *certv1.CertificationSuite, participants []certv1.Participant, certType certv1.CertificationType, topoGroup string) (res ctrl.Result, retErr error) {
	if len(participants) == 0 {
		return ctrl.Result{}, fmt.Errorf("suite %s has no participants to reserve", suite.Name)
	}

	name, reader := makeRunName(participants[0].NodeName, suite.Name, clockNow(r.Now)), apiReader(r.APIReader, r.Client)

	var reserved []certv1.Participant
	defer func() {
		if retErr != nil && len(reserved) > 0 {
			if err := releaseParticipants(context.WithoutCancel(ctx), reader, r.Client, reserved, name, ""); err != nil {
				log.FromContext(ctx).Error(err, "failed to roll back reservations", "run", name)
				retErr = errors.Join(retErr, err)
			}
		}
	}()

	for _, p := range participants {
		var n corev1.Node
		if err := reader.Get(ctx, client.ObjectKey{Name: p.NodeName}, &n); err != nil {
			return ctrl.Result{}, err
		}

		if n.UID != p.NodeUID || !nodeEligible(&n) {
			return ctrl.Result{}, fmt.Errorf("node %s became ineligible before reservation", p.NodeName)
		}

		before := n.DeepCopy()
		ensureMap(&n.Annotations)[ReservationLabel] = name
		ensureMap(&n.Labels)[certv1.ReservationNodeUIDLabel] = string(p.NodeUID)

		n.Spec.Unschedulable = true
		if err := r.Patch(ctx, &n, client.MergeFromWithOptions(before, client.MergeFromWithOptimisticLock{})); err != nil {
			return ctrl.Result{}, err
		}

		reserved = append(reserved, p)
	}

	run := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: r.Namespace, Finalizers: []string{RunFinalizer}, Labels: map[string]string{SuiteLabel: labelSafeValue(suite.Name)}},
		Spec: certv1.CertificationRunSpec{
			SuiteName: suite.Name, SuiteGeneration: suite.Generation, Suite: *suite.Spec.DeepCopy(),
			Participants: participants, CertificationType: certType, TopologyGroup: topoGroup,
		},
	}
	if err := r.Create(ctx, run); err != nil {
		return ctrl.Result{}, fmt.Errorf("create CertificationRun %s: %w", name, err)
	}

	if err := projectState(ctx, reader, r.Client, run, "pending"); err != nil {
		log.FromContext(ctx).Error(err, "failed to project pending state", "run", name)
	}

	return ctrl.Result{}, nil
}

func releaseParticipants(ctx context.Context, reader client.Reader, kube client.Client, participants []certv1.Participant, runName, suiteName string) error {
	var errs []error

	for _, p := range participants {
		if err := patchNode(ctx, reader, kube, p.NodeName, func(_, n *corev1.Node) bool {
			by := n.Annotations[ReservationLabel]

			uidMatch := p.NodeUID != "" && n.Labels[certv1.ReservationNodeUIDLabel] == string(p.NodeUID)
			if (p.NodeUID != "" && n.UID != p.NodeUID) || (by != "" && by != runName) || (by != runName && !uidMatch) {
				return false
			}

			n.Spec.Unschedulable = false
			delete(n.Annotations, ReservationLabel)
			delete(n.Labels, certv1.ReservationNodeUIDLabel)

			if suiteName != "" && n.Labels[RequestLabel] == suiteName {
				delete(n.Labels, RequestLabel)
			}

			return true
		}); err != nil {
			errs = append(errs, err)
		}
	}

	return errors.Join(errs...)
}

func nodeEligible(n *corev1.Node) bool {
	ready := slices.ContainsFunc(n.Status.Conditions, func(c corev1.NodeCondition) bool {
		return c.Type == corev1.NodeReady && c.Status == corev1.ConditionTrue
	})

	return ready && !n.Spec.Unschedulable && n.DeletionTimestamp.IsZero() &&
		n.Annotations[ReservationLabel] == "" && n.Labels[certv1.ReservationNodeUIDLabel] == ""
}

// --- RunReconciler ---

func (r *RunReconciler) SetupWithManager(mgr ctrl.Manager) error {
	return ctrl.NewControllerManagedBy(mgr).Named("certification-run").For(&certv1.CertificationRun{}).
		Owns(newWorkflowObject()).WithOptions(controller.Options{MaxConcurrentReconciles: max(r.MaxConcurrentRuns, 1)}).Complete(r)
}

func (r *RunReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	var run certv1.CertificationRun
	if err := r.Get(ctx, req.NamespacedName, &run); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	if !run.DeletionTimestamp.IsZero() || run.Status.Phase.Terminal() {
		return r.finalizeRun(ctx, &run, !run.DeletionTimestamp.IsZero())
	}

	if run.Spec.Cancel {
		return r.abortRun(ctx, &run, certv1.RunPhaseCanceled, "run canceled", certv1.StagePhaseSkipped, certv1.StageVerdictSkipped, "Canceled", "")
	}

	reader := apiReader(r.APIReader, r.Client)

	for _, p := range run.Spec.Participants {
		var node corev1.Node
		if err := reader.Get(ctx, client.ObjectKey{Name: p.NodeName}, &node); err != nil && !apierrors.IsNotFound(err) {
			return ctrl.Result{}, err
		}

		if node.UID == "" || node.UID != p.NodeUID || node.Annotations[ReservationLabel] != run.Name || !node.Spec.Unschedulable {
			return r.abortRun(ctx, &run, certv1.RunPhaseError, "participant node reservation lost", certv1.StagePhaseError, certv1.StageVerdictError, "OwnershipLost", "participant node reservation lost")
		}
	}

	if run.Status.Workflow.Name == "" {
		return r.startWorkflow(ctx, &run)
	}

	return r.reconcileWorkflow(ctx, &run)
}

func (r *RunReconciler) ensureOwned(ctx context.Context, run *certv1.CertificationRun, kind string, obj client.Object) error {
	err := r.Create(ctx, obj)
	if err != nil && !apierrors.IsAlreadyExists(err) {
		return fmt.Errorf("create %s: %w", kind, err)
	}

	if err == nil && obj.GetUID() != "" {
		return nil
	}

	obj.SetOwnerReferences(nil)

	if getErr := apiReader(r.APIReader, r.Client).Get(ctx, client.ObjectKeyFromObject(obj), obj); getErr != nil {
		return getErr
	}

	if err != nil && !isOwnedByRun(obj, run) {
		return fmt.Errorf("%s %s already exists and is not controlled by CertificationRun %s", kind, obj.GetName(), run.Name)
	}

	return nil
}

func (r *RunReconciler) startWorkflow(ctx context.Context, run *certv1.CertificationRun) (ctrl.Result, error) {
	if len(run.Spec.Suite.Scripts) > 0 {
		if err := r.ensureOwned(ctx, run, "script ConfigMap", buildScriptConfigMap(run)); err != nil {
			return ctrl.Result{}, err
		}
	}

	if len(run.Spec.Participants) > 1 {
		if err := r.ensureOwned(ctx, run, "rendezvous Service", buildRendezvousService(run)); err != nil {
			return ctrl.Result{}, err
		}
	}

	wf, err := buildWorkflow(run, r.WorkflowServiceAccount)
	if err != nil {
		return r.finishRun(ctx, run, certv1.RunPhaseError, err.Error(), "", nil)
	}

	if err := r.ensureOwned(ctx, run, "workflow", wf); err != nil {
		return ctrl.Result{}, err
	}

	now := metav1.NewTime(clockNow(r.Now).UTC())
	if err := patchRunStatus(ctx, r.Client, run, func(s *certv1.CertificationRunStatus) {
		s.Phase, s.StartedAt, s.Stages = certv1.RunPhaseRunning, &now, pendingStages(run.Spec.Suite.Stages)
		s.Workflow = certv1.WorkflowStatus{Name: wf.GetName(), UID: string(wf.GetUID()), Phase: "Pending"}
	}); err != nil {
		return ctrl.Result{}, err
	}

	if err := projectTesting(ctx, apiReader(r.APIReader, r.Client), r.Client, run); err != nil {
		log.FromContext(ctx).Error(err, "failed to project testing state", "run", run.Name)
	}

	return ctrl.Result{RequeueAfter: workflowPollInterval}, nil
}

func (r *RunReconciler) reconcileWorkflow(ctx context.Context, run *certv1.CertificationRun) (ctrl.Result, error) {
	reader := apiReader(r.APIReader, r.Client)

	wf := newWorkflowObject()
	if err := reader.Get(ctx, client.ObjectKey{Namespace: run.Namespace, Name: run.Status.Workflow.Name}, wf); err != nil {
		if apierrors.IsNotFound(err) {
			stages := markAbortedStages(run, certv1.StagePhaseError, certv1.StageVerdictError, "WorkflowDisappeared", "workflow disappeared before completion")
			return r.finishRun(ctx, run, certv1.RunPhaseError, "workflow disappeared before completion", "", stages)
		}

		return ctrl.Result{}, err
	}

	wfPhase, _, err := unstructured.NestedString(wf.Object, "status", "phase")
	if err != nil {
		return ctrl.Result{}, err
	}

	switch wfPhase {
	case "", "Pending", "Running":
		if err := projectTesting(ctx, reader, r.Client, run); err != nil {
			log.FromContext(ctx).Error(err, "failed to project testing state", "run", run.Name)
		}

		stages, _ := parseWorkflowStages(wf, run, false)
		if run.Status.Phase != certv1.RunPhaseRunning || run.Status.Workflow.Phase != wfPhase || !reflect.DeepEqual(run.Status.Stages, stages) {
			if err := patchRunStatus(ctx, r.Client, run, func(s *certv1.CertificationRunStatus) {
				s.Phase, s.Workflow.Phase, s.Stages = certv1.RunPhaseRunning, wfPhase, stages
			}); err != nil {
				return ctrl.Result{}, err
			}
		}

		return ctrl.Result{RequeueAfter: workflowPollInterval}, nil
	case "Succeeded", "Failed", "Error":
		wfMsg, _, msgErr := unstructured.NestedString(wf.Object, "status", "message")
		if msgErr != nil {
			wfMsg = ""
		}

		stages, runPhase := parseWorkflowStages(wf, run, true)

		return r.finishRun(ctx, run, runPhase, boundedText(wfMsg, 512), wfPhase, stages)
	default:
		return ctrl.Result{}, fmt.Errorf("unsupported Workflow phase %q", wfPhase)
	}
}

func markAbortedStages(run *certv1.CertificationRun, stagePhase certv1.StagePhase, stageVerdict certv1.StageVerdict, reason, stageMsg string) []certv1.StageStatus {
	stages := run.Status.DeepCopy().Stages
	if len(stages) == 0 {
		stages = pendingStages(run.Spec.Suite.Stages)
	}

	for i := range stages {
		switch stages[i].Phase {
		case certv1.StagePhaseRunning:
			stages[i].Phase, stages[i].Verdict, stages[i].Reason = stagePhase, stageVerdict, reason
			stages[i].Message = cmp.Or(stages[i].Message, stageMsg)
		case "", certv1.StagePhasePending:
			stages[i].Phase, stages[i].Verdict, stages[i].Reason = certv1.StagePhaseSkipped, certv1.StageVerdictSkipped, reason
		}
	}

	return stages
}

func (r *RunReconciler) abortRun(ctx context.Context, run *certv1.CertificationRun, runPhase certv1.RunPhase, msg string, stagePhase certv1.StagePhase, stageVerdict certv1.StageVerdict, reason, stageMsg string) (ctrl.Result, error) {
	if done, res, err := r.deleteWorkflow(ctx, run); !done {
		return res, err
	}

	return r.finishRun(ctx, run, runPhase, msg, "", markAbortedStages(run, stagePhase, stageVerdict, reason, stageMsg))
}

func (r *RunReconciler) finishRun(ctx context.Context, run *certv1.CertificationRun, phase certv1.RunPhase, message, wfPhase string, stages []certv1.StageStatus) (ctrl.Result, error) {
	mt := metav1.NewTime(clockNow(r.Now).UTC())
	if err := patchRunStatus(ctx, r.Client, run, func(s *certv1.CertificationRunStatus) {
		s.Phase, s.Message, s.FinishedAt = phase, message, &mt

		s.Workflow.Phase = cmp.Or(wfPhase, s.Workflow.Phase)
		if stages != nil {
			s.Stages = stages
		}
	}); err != nil {
		return ctrl.Result{}, err
	}

	return r.finalizeRun(ctx, run, false)
}

func (r *RunReconciler) finalizeRun(ctx context.Context, run *certv1.CertificationRun, deleting bool) (ctrl.Result, error) {
	if !slices.Contains(run.Finalizers, RunFinalizer) {
		return ctrl.Result{}, nil
	}

	if deleting {
		if done, res, err := r.deleteWorkflow(ctx, run); !done {
			return res, err
		}
	}

	reader := apiReader(r.APIReader, r.Client)
	fabricLabelKey := r.resolveFabricLabelKey(ctx, run)
	bisected := false

	if !deleting && run.Status.Phase == certv1.RunPhaseFailed {
		plan, err := r.planBisection(ctx, run)
		if err != nil {
			return ctrl.Result{}, err
		}

		if plan != nil && plan.waitForSibling {
			return ctrl.Result{RequeueAfter: bisectSiblingPollInterval}, nil
		}

		if plan != nil && (len(plan.childRuns) > 0 || len(plan.culprits) > 0) {
			if res, err := r.executeBisection(ctx, reader, run, plan, fabricLabelKey); err != nil || res.RequeueAfter > 0 {
				return res, err
			}

			bisected = true
		}
	}

	if !bisected {
		if !deleting || !run.Status.Phase.Terminal() {
			target, at := run, clockNow(r.Now).UTC()
			if deleting {
				target = run.DeepCopy()
				target.Status.Phase = certv1.RunPhaseCanceled
			} else if run.Status.FinishedAt != nil && !run.Status.FinishedAt.IsZero() {
				at = run.Status.FinishedAt.UTC()
			}

			if err := projectTerminal(ctx, reader, r.Client, target, fabricLabelKey, at); err != nil {
				return ctrl.Result{}, err
			}
		}

		if !deleting && r.HoldOnFailure && run.Status.Phase != certv1.RunPhaseSucceeded && !run.Spec.Release {
			return ctrl.Result{}, nil
		}

		if err := releaseParticipants(ctx, reader, r.Client, run.Spec.Participants, run.Name, run.Spec.SuiteName); err != nil {
			return ctrl.Result{}, err
		}
	}

	if !deleting {
		if err := patchRunStatus(ctx, r.Client, run, func(s *certv1.CertificationRunStatus) {
			apimeta.SetStatusCondition(&s.Conditions, metav1.Condition{
				Type: certv1.RunConditionReleased, Status: metav1.ConditionTrue,
				ObservedGeneration: run.Generation, Reason: "ParticipantsReleased",
				Message: "Participant node reservations released",
			})
		}); err != nil {
			return ctrl.Result{}, err
		}
	}

	before := run.DeepCopy()
	run.Finalizers = slices.DeleteFunc(run.Finalizers, func(f string) bool { return f == RunFinalizer })

	return ctrl.Result{}, r.Patch(ctx, run, client.MergeFrom(before))
}

func (r *RunReconciler) resolveFabricLabelKey(ctx context.Context, run *certv1.CertificationRun) string {
	if run.Spec.Suite.Topology != nil && run.Spec.Suite.Topology.LabelKey != "" {
		return run.Spec.Suite.Topology.LabelKey
	}

	if r.FabricCertifySuite == "" {
		return ""
	}

	var suite certv1.CertificationSuite
	if err := r.Get(ctx, client.ObjectKey{Name: r.FabricCertifySuite}, &suite); err == nil && suite.Spec.Topology != nil {
		return suite.Spec.Topology.LabelKey
	}

	return ""
}

func (r *RunReconciler) deleteWorkflow(ctx context.Context, run *certv1.CertificationRun) (bool, ctrl.Result, error) {
	reader := apiReader(r.APIReader, r.Client)
	key := client.ObjectKey{Namespace: run.Namespace, Name: cmp.Or(run.Status.Workflow.Name, workflowName(run.Name))}
	wf := newWorkflowObject()

	err := reader.Get(ctx, key, wf)
	if err == nil && !isOwnedByRun(wf, run) {
		return true, ctrl.Result{}, nil
	}

	if err == nil && wf.GetDeletionTimestamp().IsZero() {
		if err = r.Delete(ctx, wf); err == nil {
			err = reader.Get(ctx, key, newWorkflowObject())
		}
	}

	if err != nil {
		return apierrors.IsNotFound(err), ctrl.Result{}, client.IgnoreNotFound(err)
	}

	return false, ctrl.Result{RequeueAfter: workflowDeleteRequeue}, nil
}

// --- Helpers ---

func apiReader(r client.Reader, fb client.Client) client.Reader { return cmp.Or[client.Reader](r, fb) }

func AddToScheme(scheme *runtime.Scheme) error { return certv1.AddToScheme(scheme) }

func clockNow(now func() time.Time) time.Time {
	if now != nil {
		return now()
	}

	return time.Now()
}

func ensureMap(m *map[string]string) map[string]string {
	if *m == nil {
		*m = map[string]string{}
	}

	return *m
}

func newWorkflowObject() *unstructured.Unstructured {
	wf := &unstructured.Unstructured{}
	wf.SetGroupVersionKind(workflowGVK)

	return wf
}

func patchNode(ctx context.Context, reader client.Reader, kube client.Client, name string, mutate func(before, node *corev1.Node) bool) error {
	return retry.RetryOnConflict(retry.DefaultRetry, func() error {
		var node corev1.Node
		if err := reader.Get(ctx, client.ObjectKey{Name: name}, &node); err != nil {
			return client.IgnoreNotFound(err)
		}

		before := node.DeepCopy()
		if !mutate(before, &node) {
			return nil
		}

		return kube.Patch(ctx, &node, client.MergeFromWithOptions(before, client.MergeFromWithOptimisticLock{}))
	})
}

func patchRunStatus(ctx context.Context, kube client.Client, run *certv1.CertificationRun, mutate func(*certv1.CertificationRunStatus)) error {
	before := run.DeepCopy()
	mutate(&run.Status)

	return kube.Status().Patch(ctx, run, client.MergeFrom(before))
}

func isOwnedByRun(obj metav1.Object, run *certv1.CertificationRun) bool {
	if run.UID != "" {
		return metav1.IsControlledBy(obj, run)
	}

	ref := metav1.GetControllerOf(obj)

	return ref != nil && ref.Kind == "CertificationRun" && ref.Name == run.Name
}

func pendingStages(spec []certv1.CertificationStage) []certv1.StageStatus {
	var out []certv1.StageStatus
	for _, st := range spec {
		out = append(out, certv1.StageStatus{Name: st.Name, Phase: certv1.StagePhasePending})
	}

	return out
}

func makeRunName(node, suite string, now time.Time) string {
	const alphabet = "abcdefghijklmnopqrstuvwxyz0123456789"

	buf := make([]byte, 5)

	_, _ = rand.Read(buf)
	for i, b := range buf {
		buf[i] = alphabet[int(b)%len(alphabet)]
	}

	return boundedDNSName(fmt.Sprintf("%s-%s-%s-%s", sanitizeTaskName(node), sanitizeTaskName(suite), now.UTC().Format("20060102-150405"), buf))
}

func sanitizeTaskName(value string) string {
	parts := strings.FieldsFunc(strings.ToLower(value), func(r rune) bool {
		return (r < 'a' || r > 'z') && (r < '0' || r > '9')
	})

	return cmp.Or(strings.Join(parts, "-"), "stage")
}

func boundedDNSName(candidate string) string {
	if len(candidate) <= 63 {
		return candidate
	}

	sum := sha256.Sum256([]byte(candidate))
	suffix := hex.EncodeToString(sum[:4])

	return strings.TrimRight(candidate[:63-len(suffix)-1], "-") + "-" + suffix
}
