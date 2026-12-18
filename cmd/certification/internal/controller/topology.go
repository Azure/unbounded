// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"cmp"
	"context"
	"fmt"
	"slices"
	"time"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/labels"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/log"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const (
	topologyBarrierPollInterval    = 15 * time.Second
	topologyIdleAnchorPollInterval = 30 * time.Second
)

// admitTopologySuite handles both explicit on-demand and automatic Tier-2 topology-group admission.
func (r *AdmissionReconciler) admitTopologySuite(ctx context.Context, node *corev1.Node, suite *certv1.CertificationSuite, sel labels.Selector, scheduled bool) (ctrl.Result, error) {
	topo := suite.Spec.Topology

	group := node.Labels[topo.LabelKey]
	if group == "" {
		if scheduled {
			return ctrl.Result{}, nil
		}

		return ctrl.Result{}, fmt.Errorf("node %s lacks topology label %q required by suite %s", node.Name, topo.LabelKey, suite.Name)
	}

	reader := apiReader(r.APIReader, r.Client)
	// Handle topology group reassignment: invalidate stale Tier-2 certification while preserving Tier-1.
	if prev := node.Annotations[FabricGroupAnnotation]; prev != "" && prev != group && node.Labels[FabricCertifiedLabel] != "" {
		if err := patchNode(ctx, reader, r.Client, node.Name, func(_, n *corev1.Node) bool {
			if n.Annotations[ReservationLabel] != "" {
				return false
			}

			applyCertificationTruthTable(n, topo.LabelKey, "")

			return true
		}); err != nil {
			return ctrl.Result{}, err
		}
		// Refresh node view after invalidation.
		if err := reader.Get(ctx, client.ObjectKey{Name: node.Name}, node); err != nil {
			return ctrl.Result{}, err
		}
	}

	// Enforce at most one active topology fabric run per topology group at a time (including runs still finalizing/bisecting).
	var existingRuns certv1.CertificationRunList
	if err := reader.List(ctx, &existingRuns, client.InNamespace(r.Namespace)); err != nil {
		return ctrl.Result{}, err
	}

	for i := range existingRuns.Items {
		er := &existingRuns.Items[i]
		if er.Spec.Suite.Topology != nil && er.Spec.TopologyGroup == group && (!er.Status.Phase.Terminal() || slices.Contains(er.Finalizers, RunFinalizer)) {
			if scheduled {
				markWaitingForPeers(ctx, reader, r.Client, []corev1.Node{*node}, topo.LabelKey)
				return ctrl.Result{RequeueAfter: topologyBarrierPollInterval}, nil
			}

			return ctrl.Result{RequeueAfter: topologyBarrierPollInterval}, nil
		}
	}

	var allNodes corev1.NodeList
	if err := r.List(ctx, &allNodes, client.MatchingLabelsSelector{Selector: sel}); err != nil {
		return ctrl.Result{}, err
	}

	var groupNodes []corev1.Node

	for i := range allNodes.Items {
		if n := &allNodes.Items[i]; n.Labels[topo.LabelKey] == group {
			groupNodes = append(groupNodes, *n)
		}
	}

	slices.SortFunc(groupNodes, func(a, b corev1.Node) int { return cmp.Compare(a.Name, b.Name) })

	minP := int(topo.EffectiveMinParticipants())
	maxP := int(topo.MaxParticipants)

	if !scheduled {
		return r.admitExplicitTopologyRequest(ctx, reader, node, suite, group, groupNodes, minP, maxP)
	}

	// Automatic Tier-2 admission: skip if node isn't an uncertified Tier-2 Candidate.
	if topo.RequiresNodeCertification() && !nodeTier1Certified(node) {
		return ctrl.Result{}, nil
	}

	if node.Labels[FabricCertifiedLabel] != "" {
		// Either already valid ("true" for this group) or terminal failure ("false" -> no auto-retry loop).
		return ctrl.Result{}, nil
	}

	if r.effectiveMode() == ModeContinuous && topo.EffectiveContinuousFabricPolicy() == certv1.ContinuousFabricPolicyManual {
		markWaitingForPeers(ctx, reader, r.Client, []corev1.Node{*node}, topo.LabelKey)
		return ctrl.Result{}, nil
	}

	var candidates, anchors []corev1.Node

	inTier1 := 0

	for i := range groupNodes {
		n := &groupNodes[i]
		if n.DeletionTimestamp != nil && !n.DeletionTimestamp.IsZero() {
			continue
		}

		if topo.RequiresNodeCertification() && !nodeTier1Certified(n) {
			if n.Labels[NodeCertifiedLabel] != "false" && isNodeReady(n) {
				inTier1++
			}

			continue
		}

		if !nodeEligible(n) {
			continue
		}

		if nodeFabricValidForGroup(n, topo.LabelKey) {
			anchors = append(anchors, *n)
		} else if n.Labels[FabricCertifiedLabel] == "" || (n.Annotations[FabricGroupAnnotation] != "" && n.Annotations[FabricGroupAnnotation] != group) {
			candidates = append(candidates, *n)
		}
	}

	if len(candidates) == 0 {
		return ctrl.Result{}, nil
	}

	sortAnchorsLRU(anchors)

	now := clockNow(r.Now)
	firstArrival, lastArrival := cohortArrivalBounds(candidates, now)
	settle, maxWait := topo.EffectiveSettleWindow(), topo.EffectiveMaxWaitWindow()

	if r.effectiveMode() == ModeBurn {
		totalPool := len(candidates) + len(anchors)
		if totalPool < minP {
			markWaitingForPeers(ctx, reader, r.Client, candidates, topo.LabelKey)
			return ctrl.Result{}, nil
		}
		// Full rack/domain ready -> admit immediately without waiting for settleWindow!
		if maxP > 0 && totalPool >= maxP {
			return r.reserveAndCreateRun(ctx, suite, buildTopologyParticipants(candidates, anchors, maxP), certv1.CertificationTypeMultiNode, group)
		}
		// Tier-1 barrier: wait while other nodes in the same topology group are still finishing Tier 1 (bounded by maxWaitWindow).
		if inTier1 > 0 && now.Sub(firstArrival) < maxWait {
			markWaitingForPeers(ctx, reader, r.Client, candidates, topo.LabelKey)
			return ctrl.Result{RequeueAfter: min(topologyBarrierPollInterval, maxWait-now.Sub(firstArrival))}, nil
		}
		// Quiet settleWindow to batch near-simultaneous arrivals (bounded by maxWaitWindow).
		if rem := remainingSettle(now, firstArrival, lastArrival, settle, maxWait); rem > 0 {
			markWaitingForPeers(ctx, reader, r.Client, candidates, topo.LabelKey)
			return ctrl.Result{RequeueAfter: rem}, nil
		}

		return r.reserveAndCreateRun(ctx, suite, buildTopologyParticipants(candidates, anchors, maxP), certv1.CertificationTypeMultiNode, group)
	}

	// ModeContinuous with ContinuousFabricPolicyIdleAnchor: borrow only idle certified peers, never disturb busy production nodes.
	idleAnchors, err := r.filterGPUIdleNodes(ctx, anchors)
	if err != nil {
		return ctrl.Result{}, err
	}

	needAnchors := 0
	if len(candidates) < minP {
		needAnchors = max(int(topo.EffectiveMinAnchors()), minP-len(candidates))
	}

	if len(candidates)+len(idleAnchors) < minP {
		markWaitingForPeers(ctx, reader, r.Client, candidates, topo.LabelKey)
		return ctrl.Result{RequeueAfter: topologyIdleAnchorPollInterval}, nil
	}

	if rem := remainingSettle(now, firstArrival, lastArrival, settle, maxWait); rem > 0 {
		markWaitingForPeers(ctx, reader, r.Client, candidates, topo.LabelKey)
		return ctrl.Result{RequeueAfter: rem}, nil
	}

	chosenAnchors := idleAnchors[:min(needAnchors, len(idleAnchors))]

	return r.reserveAndCreateRun(ctx, suite, buildTopologyParticipants(candidates, chosenAnchors, maxP), certv1.CertificationTypeMultiNode, group)
}

func (r *AdmissionReconciler) admitExplicitTopologyRequest(ctx context.Context, _ client.Reader, trigger *corev1.Node, suite *certv1.CertificationSuite, group string, groupNodes []corev1.Node, minP, maxP int) (ctrl.Result, error) {
	topo := suite.Spec.Topology

	var requested, otherCandidates, anchors []corev1.Node

	for i := range groupNodes {
		n := &groupNodes[i]
		if !nodeEligible(n) {
			continue
		}

		if n.Labels[RequestLabel] == suite.Name {
			requested = append(requested, *n)
			continue
		}

		if topo.RequiresNodeCertification() && !nodeTier1Certified(n) {
			continue
		}

		if nodeFabricValidForGroup(n, topo.LabelKey) {
			anchors = append(anchors, *n)
		} else if n.Labels[FabricCertifiedLabel] != "false" {
			otherCandidates = append(otherCandidates, *n)
		}
	}

	sortAnchorsLRU(anchors)

	// If operator explicitly labeled K >= minParticipants nodes in this group, run on exactly those K nodes.
	if len(requested) >= minP {
		return r.reserveAndCreateRun(ctx, suite, buildTopologyParticipants(requested, nil, maxP), certv1.CertificationTypeMultiNode, group)
	}

	if r.effectiveMode() == ModeBurn {
		cands := append(requested, otherCandidates...)
		if len(cands)+len(anchors) < minP {
			return ctrl.Result{}, fmt.Errorf("suite %s topology group %s requires %d eligible participants, found %d", suite.Name, group, minP, len(cands)+len(anchors))
		}

		return r.reserveAndCreateRun(ctx, suite, buildTopologyParticipants(cands, anchors, maxP), certv1.CertificationTypeMultiNode, group)
	}
	// In continuous mode, never pull all busy production peers - pair only with minP - len(requested) idle certified anchors.
	idleAnchors, err := r.filterGPUIdleNodes(ctx, anchors)
	if err != nil {
		return ctrl.Result{}, err
	}

	need := minP - len(requested)
	if len(idleAnchors) < need {
		return ctrl.Result{RequeueAfter: topologyIdleAnchorPollInterval}, fmt.Errorf("suite %s on node %s requires %d idle anchor(s) in topology group %s, found %d", suite.Name, trigger.Name, need, group, len(idleAnchors))
	}

	return r.reserveAndCreateRun(ctx, suite, buildTopologyParticipants(requested, idleAnchors[:need], maxP), certv1.CertificationTypeMultiNode, group)
}

func buildTopologyParticipants(candidates, anchors []corev1.Node, maxP int) []certv1.Participant {
	capN := len(candidates) + len(anchors)
	if maxP > 0 && maxP < capN {
		capN = maxP
	}

	out := make([]certv1.Participant, 0, capN)
	for i := range candidates {
		if len(out) >= capN {
			break
		}

		n := &candidates[i]
		out = append(out, certv1.Participant{Index: int32(len(out)), NodeName: n.Name, NodeUID: n.UID, NodeIP: nodeInternalIP(n), Role: certv1.ParticipantRoleCandidate})
	}

	for i := range anchors {
		if len(out) >= capN {
			break
		}

		n := &anchors[i]
		out = append(out, certv1.Participant{Index: int32(len(out)), NodeName: n.Name, NodeUID: n.UID, NodeIP: nodeInternalIP(n), Role: certv1.ParticipantRoleAnchor})
	}

	return out
}

func sortAnchorsLRU(anchors []corev1.Node) {
	slices.SortFunc(anchors, func(a, b corev1.Node) int {
		ta, tb := parseRFC3339(a.Annotations[LastFabricRunAtAnnotation]), parseRFC3339(b.Annotations[LastFabricRunAtAnnotation])
		if c := ta.Compare(tb); c != 0 {
			return c
		}

		return cmp.Compare(a.Name, b.Name)
	})
}

func cohortArrivalBounds(candidates []corev1.Node, fallback time.Time) (first, last time.Time) {
	for i := range candidates {
		n := &candidates[i]

		t := parseRFC3339(cmp.Or(n.Annotations[LastNodeRunAtAnnotation], n.Annotations[LastRunAtAnnotation]))
		if t.IsZero() && !n.CreationTimestamp.IsZero() {
			t = n.CreationTimestamp.Time
		}

		if t.IsZero() {
			t = fallback
		}

		if first.IsZero() || t.Before(first) {
			first = t
		}

		if last.IsZero() || t.After(last) {
			last = t
		}
	}

	return first, last
}

func remainingSettle(now, firstArrival, lastArrival time.Time, settle, maxWait time.Duration) time.Duration {
	if settle <= 0 || maxWait <= 0 {
		return 0
	}

	sinceFirst := max(now.Sub(firstArrival), 0)
	if sinceFirst >= maxWait {
		return 0
	}

	sinceLast := max(now.Sub(lastArrival), 0)
	if sinceLast >= settle {
		return 0
	}

	return min(settle-sinceLast, maxWait-sinceFirst)
}

func isNodeReady(n *corev1.Node) bool {
	return slices.ContainsFunc(n.Status.Conditions, func(c corev1.NodeCondition) bool {
		return c.Type == corev1.NodeReady && c.Status == corev1.ConditionTrue
	})
}

func markWaitingForPeers(ctx context.Context, reader client.Reader, kube client.Client, nodes []corev1.Node, topoKey string) {
	for i := range nodes {
		if nodes[i].Labels[StateLabel] == StateWaitingForPeers {
			continue
		}

		if err := patchNode(ctx, reader, kube, nodes[i].Name, func(before, n *corev1.Node) bool {
			if n.Annotations[ReservationLabel] != "" || n.Labels[StateLabel] == StateWaitingForPeers {
				return false
			}

			applyCertificationTruthTable(n, topoKey, "")

			return before.Labels[StateLabel] != n.Labels[StateLabel] || before.Labels[CertifiedLabel] != n.Labels[CertifiedLabel] || before.Labels[FabricCertifiedLabel] != n.Labels[FabricCertifiedLabel]
		}); err != nil {
			log.FromContext(ctx).Error(err, "failed to mark node waiting-for-peers", "node", nodes[i].Name)
		}
	}
}

func (r *AdmissionReconciler) filterGPUIdleNodes(ctx context.Context, nodes []corev1.Node) ([]corev1.Node, error) {
	if len(nodes) == 0 {
		return nil, nil
	}

	var pods corev1.PodList
	if err := apiReader(r.APIReader, r.Client).List(ctx, &pods); err != nil {
		return nil, fmt.Errorf("list pods for idle anchor check: %w", err)
	}

	busy := map[string]bool{}

	for i := range pods.Items {
		pod := &pods.Items[i]
		if pod.Spec.NodeName == "" || pod.Status.Phase == corev1.PodSucceeded || pod.Status.Phase == corev1.PodFailed {
			continue
		}

		if isDaemonSetPod(pod) {
			continue
		}

		if podRequestsGPU(pod) {
			busy[pod.Spec.NodeName] = true
		}
	}

	var idle []corev1.Node

	for i := range nodes {
		if !busy[nodes[i].Name] {
			idle = append(idle, nodes[i])
		}
	}

	return idle, nil
}

func isDaemonSetPod(pod *corev1.Pod) bool {
	if ref := metav1.GetControllerOf(pod); ref != nil && ref.Kind == "DaemonSet" {
		return true
	}

	return false
}

func podRequestsGPU(pod *corev1.Pod) bool {
	const gpuRes = corev1.ResourceName("nvidia.com/gpu")
	for _, c := range append(slices.Clone(pod.Spec.InitContainers), pod.Spec.Containers...) {
		if q := c.Resources.Requests[gpuRes]; !q.IsZero() {
			return true
		}

		if q := c.Resources.Limits[gpuRes]; !q.IsZero() {
			return true
		}
	}

	return false
}
