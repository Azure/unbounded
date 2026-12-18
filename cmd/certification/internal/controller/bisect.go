// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/log"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const bisectSiblingPollInterval = 5 * time.Second

type bisectPlan struct {
	waitForSibling bool
	culprits       []certv1.Participant   // self-identified faulty candidates to stamp failed immediately
	childRuns      [][]certv1.Participant // disjoint child cohorts to launch in parallel
	childNames     []string
}

// planBisection determines whether a failed multi-node fabric run should spawn disjoint child runs
// rather than stamping all candidates fabric-certified=false.
func (r *RunReconciler) planBisection(ctx context.Context, run *certv1.CertificationRun) (*bisectPlan, error) {
	topo := run.Spec.Suite.Topology
	if run.Status.Phase != certv1.RunPhaseFailed || topo == nil || topo.EffectiveFailureIsolation() != certv1.FailureIsolationPolicyBisect {
		return nil, nil
	}

	if run.Spec.BisectDepth >= topo.EffectiveMaxBisectDepth() {
		return nil, nil
	}

	var candidates, anchors []certv1.Participant

	for _, p := range run.Spec.Participants {
		if p.EffectiveRole() == certv1.ParticipantRoleAnchor {
			anchors = append(anchors, p)
		} else {
			candidates = append(candidates, p)
		}
	}

	if len(candidates) == 0 {
		return nil, nil
	}

	// Collect additional certified anchors in the same topology group (excluding run participants) if needed for disambiguation.
	extraAnchors, err := r.findCertifiedGroupAnchors(ctx, run, topo.LabelKey)
	if err != nil {
		return nil, err
	}

	minP := int(topo.EffectiveMinParticipants())

	// Single-candidate anchor disambiguation: if a 1-candidate + anchor(s) run fails at depth 0,
	// retry once against an alternate certified anchor in the same topology group to rule out a degraded anchor.
	if len(candidates) == 1 {
		if run.Spec.BisectDepth == 0 && len(anchors) > 0 && len(extraAnchors) >= minP-1 {
			cohort := append([]certv1.Participant{candidates[0]}, extraAnchors[:minP-1]...)

			return &bisectPlan{
				childRuns:  [][]certv1.Participant{reindexParticipants(cohort)},
				childNames: []string{boundedDNSName(run.Name + "-alt")},
			}, nil
		}

		return nil, nil
	}

	allAnchors := append(slices.Clone(anchors), extraAnchors...)

	// Case A: Did a strict subset of Candidates self-identify as failed in per-participant stage results?
	if culprits, healthy := identifyExplicitCulprits(run, candidates); len(culprits) > 0 && len(healthy) > 0 {
		plan := &bisectPlan{culprits: culprits}

		if len(healthy)+len(allAnchors) >= minP {
			cohort := slices.Clone(healthy)
			for i := 0; len(cohort) < minP && i < len(allAnchors); i++ {
				cohort = append(cohort, allAnchors[i])
			}

			if len(cohort) >= minP {
				plan.childRuns = [][]certv1.Participant{reindexParticipants(cohort)}
				plan.childNames = []string{boundedDNSName(run.Name + "-ok")}
			}
		}

		return plan, nil
	}

	// Case B: Collective failure with >2 candidates -> split into two disjoint halves.
	if len(candidates) > 2 {
		mid := len(candidates) / 2
		left, right := slices.Clone(candidates[:mid]), slices.Clone(candidates[mid:])

		anchorIdx := 0
		for len(left) < minP && anchorIdx < len(allAnchors) {
			left = append(left, allAnchors[anchorIdx])
			anchorIdx++
		}

		for len(right) < minP && anchorIdx < len(allAnchors) {
			right = append(right, allAnchors[anchorIdx])
			anchorIdx++
		}

		if len(left) < minP || len(right) < minP {
			return nil, nil
		}

		return &bisectPlan{
			childRuns:  [][]certv1.Participant{reindexParticipants(left), reindexParticipants(right)},
			childNames: []string{boundedDNSName(run.Name + "-b0"), boundedDNSName(run.Name + "-b1")},
		}, nil
	}

	// Case C: Exactly 2 candidates -> disambiguate each against distinct certified anchors.
	// If a parallel sibling bisect run in the same topology group is still running (and about to certify anchors), wait for it!
	needAnchors := 2 * (minP - 1)
	if len(allAnchors) < needAnchors {
		hasSibling, err := r.hasActiveSiblingFabricRun(ctx, run)
		if err != nil {
			return nil, err
		}

		if hasSibling {
			return &bisectPlan{waitForSibling: true}, nil
		}

		return nil, nil
	}

	c0 := append([]certv1.Participant{candidates[0]}, allAnchors[:minP-1]...)
	c1 := append([]certv1.Participant{candidates[1]}, allAnchors[minP-1:needAnchors]...)

	return &bisectPlan{
		childRuns:  [][]certv1.Participant{reindexParticipants(c0), reindexParticipants(c1)},
		childNames: []string{boundedDNSName(run.Name + "-b0"), boundedDNSName(run.Name + "-b1")},
	}, nil
}

func (r *RunReconciler) hasActiveSiblingFabricRun(ctx context.Context, run *certv1.CertificationRun) (bool, error) {
	if run.Spec.TopologyGroup == "" {
		return false, nil
	}

	var runs certv1.CertificationRunList
	if err := apiReader(r.APIReader, r.Client).List(ctx, &runs, client.InNamespace(run.Namespace)); err != nil {
		return false, err
	}

	for i := range runs.Items {
		other := &runs.Items[i]
		if other.Name == run.Name || other.Spec.TopologyGroup != run.Spec.TopologyGroup || other.Spec.Suite.Topology == nil {
			continue
		}
		// Consider a sibling active until its finalizer is removed (so its anchor nodes are released & certified).
		if !other.Status.Phase.Terminal() || slices.Contains(other.Finalizers, RunFinalizer) {
			return true, nil
		}
	}

	return false, nil
}

func identifyExplicitCulprits(run *certv1.CertificationRun, candidates []certv1.Participant) (culprits, healthy []certv1.Participant) {
	candByName := map[string]certv1.Participant{}
	for _, c := range candidates {
		candByName[c.NodeName] = c
	}

	failedNames := map[string]bool{}
	passedNames := map[string]bool{}

	for _, st := range run.Status.Stages {
		if len(st.Participants) == 0 {
			continue
		}

		stageFail, stagePass := map[string]bool{}, map[string]bool{}

		for _, ps := range st.Participants {
			if _, isCand := candByName[ps.NodeName]; !isCand {
				continue
			}

			switch ps.Verdict {
			case certv1.StageVerdictFail, certv1.StageVerdictError:
				stageFail[ps.NodeName] = true
			case certv1.StageVerdictPass:
				stagePass[ps.NodeName] = true
			}
		}

		if len(stageFail) > 0 && len(stagePass) > 0 {
			for n := range stageFail {
				failedNames[n] = true
			}

			for n := range stagePass {
				passedNames[n] = true
			}
		}
	}

	if len(failedNames) == 0 || len(passedNames) == 0 {
		return nil, nil
	}

	for _, c := range candidates {
		if failedNames[c.NodeName] {
			culprits = append(culprits, c)
		} else {
			healthy = append(healthy, c)
		}
	}

	if len(culprits) == 0 || len(healthy) == 0 {
		return nil, nil
	}

	return culprits, healthy
}

func (r *RunReconciler) findCertifiedGroupAnchors(ctx context.Context, run *certv1.CertificationRun, labelKey string) ([]certv1.Participant, error) {
	if labelKey == "" || run.Spec.TopologyGroup == "" {
		return nil, nil
	}

	sel, err := metav1.LabelSelectorAsSelector(&run.Spec.Suite.Selector)
	if err != nil {
		return nil, err
	}

	var nodes corev1.NodeList
	if err := apiReader(r.APIReader, r.Client).List(ctx, &nodes, client.MatchingLabelsSelector{Selector: sel}); err != nil {
		return nil, err
	}

	inRun := map[string]bool{}
	for _, p := range run.Spec.Participants {
		inRun[p.NodeName] = true
	}

	var anchors []corev1.Node

	for i := range nodes.Items {
		n := &nodes.Items[i]
		if inRun[n.Name] || n.Labels[labelKey] != run.Spec.TopologyGroup || !nodeEligible(n) {
			continue
		}

		if nodeTier1Certified(n) && nodeFabricValidForGroup(n, labelKey) {
			anchors = append(anchors, *n)
		}
	}

	sortAnchorsLRU(anchors)

	out := make([]certv1.Participant, len(anchors))
	for i := range anchors {
		n := &anchors[i]
		out[i] = certv1.Participant{NodeName: n.Name, NodeUID: n.UID, NodeIP: nodeInternalIP(n), Role: certv1.ParticipantRoleAnchor}
	}

	return out, nil
}

func reindexParticipants(in []certv1.Participant) []certv1.Participant {
	out := make([]certv1.Participant, len(in))
	for i, p := range in {
		p.Index = int32(i)
		out[i] = p
	}

	return out
}

// executeBisection atomically transfers reservations from parent -> disjoint child bisect runs while
// holding the shared reservation mutex (eliminating any uncordoned window or orphan-cleanup race with AdmissionReconciler).
func (r *RunReconciler) executeBisection(ctx context.Context, reader client.Reader, parent *certv1.CertificationRun, plan *bisectPlan, fabricLabelKey string) (ctrl.Result, error) {
	defer r.lockReserve()()

	at := clockNow(r.Now).UTC()
	if parent.Status.FinishedAt != nil && !parent.Status.FinishedAt.IsZero() {
		at = parent.Status.FinishedAt.UTC()
	}

	// 1. Project terminal failure onto explicitly identified culprits (if any) and restore Anchors to resting state=passed.
	culpritSet := map[string]bool{}
	for _, c := range plan.culprits {
		culpritSet[c.NodeName] = true
	}

	var projectOnly []certv1.Participant

	for _, p := range parent.Spec.Participants {
		if culpritSet[p.NodeName] || p.EffectiveRole() == certv1.ParticipantRoleAnchor {
			projectOnly = append(projectOnly, p)
		}
	}

	if len(projectOnly) > 0 {
		subsetRun := parent.DeepCopy()

		subsetRun.Spec.Participants = projectOnly
		if err := projectTerminal(ctx, reader, r.Client, subsetRun, fabricLabelKey, at); err != nil {
			return ctrl.Result{}, err
		}
	}

	// Track which parent participants are transferred directly to child runs vs. released.
	transferred := map[string]bool{}

	for _, cohort := range plan.childRuns {
		for _, p := range cohort {
			transferred[p.NodeName] = true
		}
	}

	// 2. Idempotently transfer reservations & create each disjoint child CertificationRun under ReserveMu.
	for i, childParticipants := range plan.childRuns {
		childName := plan.childNames[i]

		var existing certv1.CertificationRun
		if err := reader.Get(ctx, client.ObjectKey{Namespace: parent.Namespace, Name: childName}, &existing); err == nil {
			continue
		} else if !apierrors.IsNotFound(err) {
			return ctrl.Result{}, err
		}

		if err := r.transferAndCreateBisectChild(ctx, reader, parent, childName, childParticipants); err != nil {
			return ctrl.Result{}, err
		}
	}

	// 3. Release only parent participants NOT transferred to any child run (culprits / unused anchors).
	var toRelease []certv1.Participant

	for _, p := range parent.Spec.Participants {
		if !transferred[p.NodeName] {
			toRelease = append(toRelease, p)
		}
	}

	if len(toRelease) > 0 {
		if err := releaseParticipants(ctx, reader, r.Client, toRelease, parent.Name, parent.Spec.SuiteName); err != nil {
			return ctrl.Result{}, err
		}
	}

	return ctrl.Result{}, nil
}

func (r *RunReconciler) transferAndCreateBisectChild(ctx context.Context, reader client.Reader, parent *certv1.CertificationRun, childName string, participants []certv1.Participant) (retErr error) {
	type priorOwner struct {
		p          certv1.Participant
		fromParent bool
	}

	var claimed []priorOwner
	defer func() {
		if retErr != nil && len(claimed) > 0 {
			bg := context.WithoutCancel(ctx)
			for _, c := range claimed {
				if c.fromParent {
					// Restore reservation back to parent so retry remains clean.
					if rbErr := patchNode(bg, reader, r.Client, c.p.NodeName, func(_, n *corev1.Node) bool {
						if n.UID != c.p.NodeUID || n.Annotations[ReservationLabel] != childName {
							return false
						}

						n.Annotations[ReservationLabel] = parent.Name

						return true
					}); rbErr != nil {
						log.FromContext(ctx).Error(rbErr, "failed to restore parent reservation", "run", parent.Name, "node", c.p.NodeName)
						retErr = errors.Join(retErr, rbErr)
					}
				} else if err := releaseParticipants(bg, reader, r.Client, []certv1.Participant{c.p}, childName, ""); err != nil {
					log.FromContext(ctx).Error(err, "failed to roll back bisect anchor reservation", "run", childName, "node", c.p.NodeName)
					retErr = errors.Join(retErr, err)
				}
			}
		}
	}()

	for _, p := range participants {
		var n corev1.Node
		if err := reader.Get(ctx, client.ObjectKey{Name: p.NodeName}, &n); err != nil {
			return err
		}

		if n.UID != p.NodeUID || !isNodeReady(&n) || !n.DeletionTimestamp.IsZero() {
			return fmt.Errorf("bisect child %s: node %s became unavailable before transfer", childName, p.NodeName)
		}

		curOwner := n.Annotations[ReservationLabel]

		fromParent := curOwner == parent.Name && n.Spec.Unschedulable
		if !fromParent && !nodeEligible(&n) {
			return fmt.Errorf("bisect child %s: node %s became ineligible before reservation (owner=%q)", childName, p.NodeName, curOwner)
		}

		before := n.DeepCopy()
		ensureMap(&n.Annotations)[ReservationLabel] = childName
		ensureMap(&n.Labels)[certv1.ReservationNodeUIDLabel] = string(p.NodeUID)

		n.Spec.Unschedulable = true
		if err := r.Patch(ctx, &n, client.MergeFromWithOptions(before, client.MergeFromWithOptimisticLock{})); err != nil {
			return err
		}

		claimed = append(claimed, priorOwner{p: p, fromParent: fromParent})
	}

	child := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{
			Name: childName, Namespace: parent.Namespace, Finalizers: []string{RunFinalizer},
			Labels: map[string]string{SuiteLabel: labelSafeValue(parent.Spec.SuiteName)},
		},
		Spec: certv1.CertificationRunSpec{
			SuiteName: parent.Spec.SuiteName, SuiteGeneration: parent.Spec.SuiteGeneration,
			Suite: *parent.Spec.Suite.DeepCopy(), Participants: participants,
			CertificationType: certv1.CertificationTypeMultiNode, TopologyGroup: parent.Spec.TopologyGroup,
			BisectDepth: parent.Spec.BisectDepth + 1, ParentRunName: parent.Name,
		},
	}
	if err := r.Create(ctx, child); err != nil {
		if apierrors.IsAlreadyExists(err) {
			return nil
		}

		return fmt.Errorf("create bisect child CertificationRun %s: %w", childName, err)
	}

	if err := projectState(ctx, reader, r.Client, child, "pending"); err != nil {
		log.FromContext(ctx).Error(err, "failed to project pending state", "run", childName)
	}

	return nil
}
