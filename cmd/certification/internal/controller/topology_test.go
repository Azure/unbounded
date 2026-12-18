// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const testTopoKey = "unbounded-cloud.io/topology-group"

func fabricSuite(name string, minP, maxP int32, policy certv1.ContinuousFabricPolicy) *certv1.CertificationSuite {
	s := sampleSuite(name)
	s.Spec.Topology = &certv1.TopologyConfig{
		LabelKey:               testTopoKey,
		MinParticipants:        minP,
		MaxParticipants:        maxP,
		SettleWindow:           &metav1.Duration{Duration: 90 * time.Second},
		MaxWaitWindow:          &metav1.Duration{Duration: 10 * time.Minute},
		ContinuousFabricPolicy: policy,
	}

	return s
}

func tier1PassedNode(name, group string, finishedAt time.Time) *corev1.Node {
	n := readyNode(name, types.UID("uid-"+name), map[string]string{
		"nvidia.com/gpu.present": "true",
		testTopoKey:              group,
		NodeCertifiedLabel:       "true",
		StateLabel:               StateWaitingForPeers,
	})
	n.Annotations = map[string]string{
		LastNodeRunAtAnnotation: finishedAt.UTC().Format(time.RFC3339),
	}
	n.Status.Addresses = []corev1.NodeAddress{{Type: corev1.NodeInternalIP, Address: "192.0.2.10"}}

	return n
}

func fullyCertifiedNode(name, group string, lastFabricAt time.Time) *corev1.Node {
	n := readyNode(name, types.UID("uid-"+name), map[string]string{
		"nvidia.com/gpu.present": "true",
		testTopoKey:              group,
		NodeCertifiedLabel:       "true",
		FabricCertifiedLabel:     "true",
		CertifiedLabel:           "true",
		StateLabel:               "passed",
	})
	n.Annotations = map[string]string{
		FabricGroupAnnotation:     group,
		LastNodeRunAtAnnotation:   lastFabricAt.Add(-time.Hour).UTC().Format(time.RFC3339),
		LastFabricRunAtAnnotation: lastFabricAt.UTC().Format(time.RFC3339),
	}

	return n
}

func TestTopologyBurnPartialRackAndLateJoiner(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	t0 := time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC)

	suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
	n1 := tier1PassedNode("node-01", "rack-01", t0)
	n2 := tier1PassedNode("node-02", "rack-01", t0.Add(10*time.Second))
	n3 := tier1PassedNode("node-03", "rack-01", t0.Add(20*time.Second))
	// Different rack must NEVER mix into rack-01!
	other := tier1PassedNode("node-other", "rack-02", t0)

	kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(suite, n1, n2, n3, other).Build()
	now := t0.Add(50 * time.Second) // only 30s after n3 (settleWindow=90s)
	rec := &AdmissionReconciler{
		Client: kube, APIReader: kube, Namespace: "certification",
		Mode: ModeBurn, FabricCertifySuite: "fabric-v1",
		Now: func() time.Time { return now },
	}

	// Within settleWindow -> requeues instead of fragmenting.
	res, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-01"}})
	if err != nil {
		t.Fatal(err)
	}

	if res.RequeueAfter != 60*time.Second {
		t.Fatalf("expected 60s remaining settleWindow, got %v", res.RequeueAfter)
	}

	var runs certv1.CertificationRunList

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 0 {
		t.Fatalf("expected 0 runs during settleWindow, got %d", len(runs.Items))
	}

	// Advance past settleWindow -> admits 3-node run on rack-01 only (all Candidates).
	now = t0.Add(120 * time.Second)

	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-01"}}); err != nil {
		t.Fatal(err)
	}

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 1 {
		t.Fatalf("expected 1 run for 3-node rack-01 cohort, got %d", len(runs.Items))
	}

	run1 := &runs.Items[0]
	if run1.Spec.TopologyGroup != "rack-01" || len(run1.Spec.Participants) != 3 {
		t.Fatalf("unexpected run1: group=%q participants=%+v", run1.Spec.TopologyGroup, run1.Spec.Participants)
	}

	for _, p := range run1.Spec.Participants {
		if p.Role != certv1.ParticipantRoleCandidate {
			t.Fatalf("expected Candidate role on initial bring-up, got %+v", p)
		}
	}

	// Simulate run1 finishing Succeeded, releasing n1..n3, and removing RunFinalizer (as finalizeRun does).
	run1.Status.Phase = certv1.RunPhaseSucceeded
	run1.Status.FinishedAt = new(metav1.NewTime(now.Add(5 * time.Minute)))

	_ = kube.Status().Update(ctx, run1)
	if err := projectTerminal(ctx, kube, kube, run1, testTopoKey, now.Add(5*time.Minute)); err != nil {
		t.Fatal(err)
	}

	if err := releaseParticipants(ctx, kube, kube, run1.Spec.Participants, run1.Name, run1.Spec.SuiteName); err != nil {
		t.Fatal(err)
	}

	run1.Finalizers = nil
	_ = kube.Update(ctx, run1)

	// Scenario: +1 late joiner (node-04) finishes Tier 1 in rack-01 -> burn mode expands to 4-node run!
	tLate := now.Add(10 * time.Minute)
	n4 := tier1PassedNode("node-04", "rack-01", tLate)
	_ = kube.Create(ctx, n4)
	now = tLate.Add(100 * time.Second)

	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-04"}}); err != nil {
		t.Fatal(err)
	}

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 2 {
		t.Fatalf("expected 2nd run for expanded 4-node cohort, got %d", len(runs.Items))
	}

	var run2 *certv1.CertificationRun

	for i := range runs.Items {
		if runs.Items[i].Name != run1.Name {
			run2 = &runs.Items[i]
		}
	}

	if len(run2.Spec.Participants) != 4 {
		t.Fatalf("expected 4 participants on late joiner expansion, got %d", len(run2.Spec.Participants))
	}

	if run2.Spec.Participants[0].NodeName != "node-04" || run2.Spec.Participants[0].Role != certv1.ParticipantRoleCandidate {
		t.Fatalf("expected node-04 as Candidate first, got %+v", run2.Spec.Participants[0])
	}

	for _, p := range run2.Spec.Participants[1:] {
		if p.Role != certv1.ParticipantRoleAnchor {
			t.Fatalf("expected existing certified peer %s as Anchor, got %+v", p.NodeName, p)
		}
	}
}

func TestTopologyBurnFull18NodeBurstAndTier1Barrier(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	t0 := time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC)

	suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)

	objs := []client.Object{suite}
	for i := 1; i <= 16; i++ {
		objs = append(objs, tier1PassedNode(fmt.Sprintf("node-%02d", i), "rack-01", t0))
	}
	// node-17 still running Tier 1 (not yet certified, Ready).
	n17 := readyNode("node-17", "uid-node-17", map[string]string{"nvidia.com/gpu.present": "true", testTopoKey: "rack-01"})
	// node-18 failed Tier 1 -> must be excluded and must NOT stall barrier.
	n18 := readyNode("node-18", "uid-node-18", map[string]string{
		"nvidia.com/gpu.present": "true", testTopoKey: "rack-01", NodeCertifiedLabel: "false", CertifiedLabel: "false",
	})
	objs = append(objs, n17, n18)

	kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(objs...).Build()
	now := t0.Add(2 * time.Minute) // past 90s settleWindow, but n17 still in Tier 1 and < 10m maxWaitWindow!
	rec := &AdmissionReconciler{
		Client: kube, APIReader: kube, Namespace: "certification",
		Mode: ModeBurn, FabricCertifySuite: "fabric-v1",
		Now: func() time.Time { return now },
	}

	res, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-01"}})
	if err != nil {
		t.Fatal(err)
	}

	if res.RequeueAfter <= 0 {
		t.Fatalf("expected Tier-1 barrier to hold while node-17 finishes Tier 1, got %v", res.RequeueAfter)
	}

	// Now node-17 finishes Tier 1 -> settleWindow elapses -> ONE single 17-node run (excluding failed node-18)!
	n17.Labels[NodeCertifiedLabel] = "true"
	n17.Annotations = map[string]string{LastNodeRunAtAnnotation: now.Format(time.RFC3339)}
	_ = kube.Update(ctx, n17)
	now = now.Add(100 * time.Second)

	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-01"}}); err != nil {
		t.Fatal(err)
	}

	var runs certv1.CertificationRunList

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 1 || len(runs.Items[0].Spec.Participants) != 17 {
		t.Fatalf("expected ONE 17-node fabric run, got %d runs (%d participants)", len(runs.Items), len(runs.Items[0].Spec.Participants))
	}
}

func TestTopologyBurnMaxParticipantsFiresImmediatelyAndLRUAnchors(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	t0 := time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC)

	suite := fabricSuite("fabric-v1", 2, 3, certv1.ContinuousFabricPolicyManual)
	// 1 new candidate + 3 anchors with different last-fabric-run-at -> cap 3 picks candidate + 2 oldest anchors immediately!
	cand := tier1PassedNode("node-new", "rack-01", t0)
	aOld := fullyCertifiedNode("node-a-old", "rack-01", t0.Add(-5*time.Hour))
	aMid := fullyCertifiedNode("node-a-mid", "rack-01", t0.Add(-2*time.Hour))
	aFresh := fullyCertifiedNode("node-a-fresh", "rack-01", t0.Add(-10*time.Minute))

	kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(suite, cand, aOld, aMid, aFresh).Build()

	rec := &AdmissionReconciler{
		Client: kube, APIReader: kube, Namespace: "certification",
		Mode: ModeBurn, FabricCertifySuite: "fabric-v1",
		Now: func() time.Time { return t0.Add(5 * time.Second) }, // well inside 90s settleWindow!
	}
	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-new"}}); err != nil {
		t.Fatal(err)
	}

	var runs certv1.CertificationRunList

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 1 {
		t.Fatalf("expected immediate admission when pool >= maxParticipants, got %d runs", len(runs.Items))
	}

	got := runs.Items[0].Spec.Participants
	if len(got) != 3 || got[0].NodeName != "node-new" || got[1].NodeName != "node-a-old" || got[2].NodeName != "node-a-mid" {
		t.Fatalf("expected [node-new, node-a-old, node-a-mid], got %+v", got)
	}
}

func TestTopologyContinuousManualIdleAnchorAndExplicitRequest(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	t0 := time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC)

	t.Run("Manual policy holds RMA node in waiting-for-peers", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
		rma := tier1PassedNode("node-rma", "rack-01", t0.Add(-5*time.Minute))
		peer := fullyCertifiedNode("node-01", "rack-01", t0.Add(-time.Hour))
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(suite, rma, peer).Build()

		rec := &AdmissionReconciler{Client: kube, APIReader: kube, Namespace: "certification", Mode: ModeContinuous, FabricCertifySuite: "fabric-v1", Now: func() time.Time { return t0 }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-rma"}}); err != nil {
			t.Fatal(err)
		}

		var runs certv1.CertificationRunList

		_ = kube.List(ctx, &runs)
		if len(runs.Items) != 0 {
			t.Fatalf("expected 0 auto fabric runs in continuous Manual policy, got %d", len(runs.Items))
		}
	})

	t.Run("IdleAnchor skips busy GPU peer and pairs with idle peer (ignoring DaemonSet)", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyIdleAnchor)
		rma := tier1PassedNode("node-rma", "rack-01", t0.Add(-5*time.Minute))
		busyPeer := fullyCertifiedNode("node-busy", "rack-01", t0.Add(-5*time.Hour))
		idlePeer := fullyCertifiedNode("node-idle", "rack-01", t0.Add(-1*time.Hour))

		busyPod := &corev1.Pod{
			ObjectMeta: metav1.ObjectMeta{Name: "train-0", Namespace: "default"},
			Spec: corev1.PodSpec{
				NodeName:   "node-busy",
				Containers: []corev1.Container{{Name: "c", Resources: corev1.ResourceRequirements{Limits: corev1.ResourceList{"nvidia.com/gpu": resource.MustParse("8")}}}},
			},
			Status: corev1.PodStatus{Phase: corev1.PodRunning},
		}
		dsPod := &corev1.Pod{
			ObjectMeta: metav1.ObjectMeta{
				Name: "dcgm-exporter", Namespace: "gpu-operator",
				OwnerReferences: []metav1.OwnerReference{{APIVersion: "apps/v1", Kind: "DaemonSet", Name: "dcgm", UID: "ds-1", Controller: new(true)}},
			},
			Spec: corev1.PodSpec{
				NodeName:   "node-idle",
				Containers: []corev1.Container{{Name: "c", Resources: corev1.ResourceRequirements{Limits: corev1.ResourceList{"nvidia.com/gpu": resource.MustParse("1")}}}},
			},
			Status: corev1.PodStatus{Phase: corev1.PodRunning},
		}

		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(suite, rma, busyPeer, idlePeer, busyPod, dsPod).Build()

		rec := &AdmissionReconciler{Client: kube, APIReader: kube, Namespace: "certification", Mode: ModeContinuous, FabricCertifySuite: "fabric-v1", Now: func() time.Time { return t0 }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-rma"}}); err != nil {
			t.Fatal(err)
		}

		var runs certv1.CertificationRunList

		_ = kube.List(ctx, &runs)
		if len(runs.Items) != 1 || len(runs.Items[0].Spec.Participants) != 2 {
			t.Fatalf("expected 1 2-node IdleAnchor run, got %+v", runs.Items)
		}

		ps := runs.Items[0].Spec.Participants
		if ps[0].NodeName != "node-rma" || ps[1].NodeName != "node-idle" || ps[1].Role != certv1.ParticipantRoleAnchor {
			t.Fatalf("expected [node-rma(Candidate), node-idle(Anchor)], got %+v", ps)
		}
	})

	t.Run("explicit certification-request on 1 node in continuous mode only borrows minParticipants-1 idle anchors", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
		rma := tier1PassedNode("node-rma", "rack-01", t0.Add(-5*time.Minute))
		rma.Labels[RequestLabel] = "fabric-v1"
		p1 := fullyCertifiedNode("node-01", "rack-01", t0.Add(-3*time.Hour))
		p2 := fullyCertifiedNode("node-02", "rack-01", t0.Add(-2*time.Hour))
		p3 := fullyCertifiedNode("node-03", "rack-01", t0.Add(-1*time.Hour))

		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(suite, rma, p1, p2, p3).Build()

		rec := &AdmissionReconciler{Client: kube, APIReader: kube, Namespace: "certification", Mode: ModeContinuous, FabricCertifySuite: "fabric-v1", Now: func() time.Time { return t0 }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-rma"}}); err != nil {
			t.Fatal(err)
		}

		var runs certv1.CertificationRunList

		_ = kube.List(ctx, &runs)
		if len(runs.Items) != 1 || len(runs.Items[0].Spec.Participants) != 2 {
			t.Fatalf("expected scoped 2-node run (not all 4 nodes!), got %+v", runs.Items)
		}
	})
}

func TestTopologyActiveRunBlocksOverlapAndRackMoveInvalidates(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	t0 := time.Date(2026, 12, 15, 10, 0, 0, 0, time.UTC)

	suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
	activeRun := &certv1.CertificationRun{
		ObjectMeta: metav1.ObjectMeta{Name: "active-rack-01", Namespace: "certification"},
		Spec: certv1.CertificationRunSpec{
			SuiteName: "fabric-v1", TopologyGroup: "rack-01",
			Suite: suite.Spec,
		},
		Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseRunning},
	}
	n4 := tier1PassedNode("node-04", "rack-01", t0.Add(-5*time.Minute))
	moved := fullyCertifiedNode("node-moved", "rack-02", t0.Add(-time.Hour))
	moved.Annotations[FabricGroupAnnotation] = "rack-01" // previously certified in rack-01!
	peerR2 := fullyCertifiedNode("node-r2", "rack-02", t0.Add(-2*time.Hour))

	kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(suite, activeRun, n4, moved, peerR2).Build()
	rec := &AdmissionReconciler{Client: kube, APIReader: kube, Namespace: "certification", Mode: ModeBurn, FabricCertifySuite: "fabric-v1", Now: func() time.Time { return t0 }}

	// rack-01 has active run -> n4 waits cleanly without creating overlapping run.
	res, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-04"}})
	if err != nil || res.RequeueAfter <= 0 {
		t.Fatalf("expected n4 to wait for active rack-01 run, got res=%v err=%v", res, err)
	}

	// node-moved moved from rack-01 to rack-02 -> stale fabric-certified invalidated and admitted with node-r2!
	if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "node-moved"}}); err != nil {
		t.Fatal(err)
	}

	var runs certv1.CertificationRunList

	_ = kube.List(ctx, &runs)
	if len(runs.Items) != 2 {
		t.Fatalf("expected moved node to trigger rack-02 fabric run, got %d runs", len(runs.Items))
	}
}

func TestBinaryBisectionAndExplicitCulpritIsolation(t *testing.T) {
	t.Parallel()

	ctx := context.Background()
	scheme := newTestScheme(t)
	now := time.Date(2026, 12, 15, 12, 0, 0, 0, time.UTC)

	makeReservedNode := func(name, runName string) *corev1.Node {
		n := tier1PassedNode(name, "rack-01", now.Add(-10*time.Minute))
		n.Spec.Unschedulable = true
		n.Labels[certv1.ReservationNodeUIDLabel] = string(n.UID)
		n.Annotations[ReservationLabel] = runName

		return n
	}

	t.Run("collective failure on 4 candidates spawns 2 disjoint parallel child runs without premature failure label", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
		suite.Spec.Topology.FailureIsolation = certv1.FailureIsolationPolicyBisect
		suite.Spec.Topology.MaxBisectDepth = 4

		n1, n2, n3, n4 := makeReservedNode("n1", "run-4"), makeReservedNode("n2", "run-4"), makeReservedNode("n3", "run-4"), makeReservedNode("n4", "run-4")
		parent := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-4", Namespace: "certification", UID: "u-run-4", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "fabric-v1", Suite: suite.Spec, TopologyGroup: "rack-01", CertificationType: certv1.CertificationTypeMultiNode,
				Participants: []certv1.Participant{
					{Index: 0, NodeName: "n1", NodeUID: n1.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 1, NodeName: "n2", NodeUID: n2.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 2, NodeName: "n3", NodeUID: n3.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 3, NodeName: "n4", NodeUID: n4.UID, Role: certv1.ParticipantRoleCandidate},
				},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseFailed, FinishedAt: new(metav1.NewTime(now))},
		}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(n1, n2, n3, n4, parent).Build()

		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "run-4"}}); err != nil {
			t.Fatalf("bisect reconcile: %v", err)
		}

		var runs certv1.CertificationRunList

		_ = kube.List(ctx, &runs)
		if len(runs.Items) != 3 {
			t.Fatalf("expected parent + 2 child bisect runs, got %d", len(runs.Items))
		}

		var b0, b1 certv1.CertificationRun
		if err := kube.Get(ctx, types.NamespacedName{Namespace: "certification", Name: "run-4-b0"}, &b0); err != nil {
			t.Fatalf("missing run-4-b0: %v", err)
		}

		if err := kube.Get(ctx, types.NamespacedName{Namespace: "certification", Name: "run-4-b1"}, &b1); err != nil {
			t.Fatalf("missing run-4-b1: %v", err)
		}

		if b0.Spec.BisectDepth != 1 || b0.Spec.ParentRunName != "run-4" || len(b0.Spec.Participants) != 2 || len(b1.Spec.Participants) != 2 {
			t.Fatalf("unexpected child bisect specs: b0=%+v b1=%+v", b0.Spec, b1.Spec)
		}
		// None of the bisected candidates should have premature fabric-certified=false!
		for _, name := range []string{"n1", "n2", "n3", "n4"} {
			var gn corev1.Node

			_ = kube.Get(ctx, types.NamespacedName{Name: name}, &gn)
			if gn.Labels[FabricCertifiedLabel] == "false" {
				t.Fatalf("node %s must not be prematurely stamped fabric-certified=false during bisection", name)
			}
		}
	})

	t.Run("self-identified culprit in fabric-link-check isolates bad node and re-runs healthy subset", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
		suite.Spec.Topology.FailureIsolation = certv1.FailureIsolationPolicyBisect

		n1, n2, n3 := makeReservedNode("n1", "run-link"), makeReservedNode("n2", "run-link"), makeReservedNode("n3", "run-link")
		parent := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-link", Namespace: "certification", UID: "u-link", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "fabric-v1", Suite: suite.Spec, TopologyGroup: "rack-01", CertificationType: certv1.CertificationTypeMultiNode,
				Participants: []certv1.Participant{
					{Index: 0, NodeName: "n1", NodeUID: n1.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 1, NodeName: "n2", NodeUID: n2.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 2, NodeName: "n3", NodeUID: n3.UID, Role: certv1.ParticipantRoleCandidate},
				},
			},
			Status: certv1.CertificationRunStatus{
				Phase: certv1.RunPhaseFailed, FinishedAt: new(metav1.NewTime(now)),
				Stages: []certv1.StageStatus{{
					Name: "fabric-link-check", Phase: certv1.StagePhaseFailed, Verdict: certv1.StageVerdictFail,
					Participants: []certv1.ParticipantStageStatus{
						{Index: 0, NodeName: "n1", Verdict: certv1.StageVerdictPass},
						{Index: 1, NodeName: "n2", Verdict: certv1.StageVerdictPass},
						{Index: 2, NodeName: "n3", Verdict: certv1.StageVerdictFail, Reason: "FabricLinkErrorsDetected"},
					},
				}},
			},
		}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(n1, n2, n3, parent).Build()

		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "run-link"}}); err != nil {
			t.Fatalf("explicit culprit bisect: %v", err)
		}

		// n3 isolated as failed (preserving Tier 1!), while n1+n2 spawned into run-link-ok!
		var gotN3 corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "n3"}, &gotN3)
		if gotN3.Labels[NodeCertifiedLabel] != "true" || gotN3.Labels[FabricCertifiedLabel] != "false" || gotN3.Labels[CertifiedLabel] != "false" {
			t.Fatalf("expected culprit n3 isolated with Tier 1 preserved, got %v", gotN3.Labels)
		}

		var okRun certv1.CertificationRun
		if err := kube.Get(ctx, types.NamespacedName{Namespace: "certification", Name: "run-link-ok"}, &okRun); err != nil {
			t.Fatalf("expected healthy subset child run run-link-ok: %v", err)
		}

		if len(okRun.Spec.Participants) != 2 || okRun.Spec.Participants[0].NodeName != "n1" || okRun.Spec.Participants[1].NodeName != "n2" {
			t.Fatalf("unexpected healthy subset participants: %+v", okRun.Spec.Participants)
		}
	})

	t.Run("2-node leaf with 0 certified anchors stops bisection cleanly and marks both failed", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
		suite.Spec.Topology.FailureIsolation = certv1.FailureIsolationPolicyBisect

		n1, n2 := makeReservedNode("n1", "run-2"), makeReservedNode("n2", "run-2")
		parent := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-2", Namespace: "certification", UID: "u-2", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "fabric-v1", Suite: suite.Spec, TopologyGroup: "rack-01", CertificationType: certv1.CertificationTypeMultiNode,
				Participants: []certv1.Participant{
					{Index: 0, NodeName: "n1", NodeUID: n1.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 1, NodeName: "n2", NodeUID: n2.UID, Role: certv1.ParticipantRoleCandidate},
				},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseFailed, FinishedAt: new(metav1.NewTime(now))},
		}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(n1, n2, parent).Build()

		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "run-2"}}); err != nil {
			t.Fatalf("2-node leaf reconcile: %v", err)
		}

		var runs certv1.CertificationRunList

		_ = kube.List(ctx, &runs)
		if len(runs.Items) != 1 {
			t.Fatalf("expected no child runs with 0 anchors, got %d runs", len(runs.Items))
		}

		for _, name := range []string{"n1", "n2"} {
			var gn corev1.Node

			_ = kube.Get(ctx, types.NamespacedName{Name: name}, &gn)
			if gn.Labels[FabricCertifiedLabel] != "false" || gn.Labels[NodeCertifiedLabel] != "true" {
				t.Fatalf("expected leaf failure on %s with Tier-1 preserved, got %v", name, gn.Labels)
			}
		}
	})

	t.Run("2-node failing bisect waits for active parallel sibling to certify anchors", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
		suite.Spec.Topology.FailureIsolation = certv1.FailureIsolationPolicyBisect

		n3, n4 := makeReservedNode("n3", "run-4-b1"), makeReservedNode("n4", "run-4-b1")
		sibling := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-4-b0", Namespace: "certification", UID: "u-b0", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "fabric-v1", Suite: suite.Spec, TopologyGroup: "rack-01",
				CertificationType: certv1.CertificationTypeMultiNode, BisectDepth: 1, ParentRunName: "run-4",
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseRunning},
		}
		failingHalf := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-4-b1", Namespace: "certification", UID: "u-b1", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "fabric-v1", Suite: suite.Spec, TopologyGroup: "rack-01",
				CertificationType: certv1.CertificationTypeMultiNode, BisectDepth: 1, ParentRunName: "run-4",
				Participants: []certv1.Participant{
					{Index: 0, NodeName: "n3", NodeUID: n3.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 1, NodeName: "n4", NodeUID: n4.UID, Role: certv1.ParticipantRoleCandidate},
				},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseFailed, FinishedAt: new(metav1.NewTime(now))},
		}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(n3, n4, sibling, failingHalf).Build()
		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}

		res, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "run-4-b1"}})
		if err != nil {
			t.Fatal(err)
		}

		if res.RequeueAfter != bisectSiblingPollInterval {
			t.Fatalf("expected RequeueAfter=%v while waiting for sibling run-4-b0, got %v", bisectSiblingPollInterval, res.RequeueAfter)
		}
		// Neither n3 nor n4 should be marked failed yet while sibling is running!
		var gotN3 corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "n3"}, &gotN3)
		if gotN3.Labels[FabricCertifiedLabel] == "false" {
			t.Fatalf("n3 must wait for sibling anchors before failing leaf, got %v", gotN3.Labels)
		}
	})

	t.Run("single-candidate anchor failure retries once against alternate anchor and stops at depth 1", func(t *testing.T) {
		suite := fabricSuite("fabric-v1", 2, 18, certv1.ContinuousFabricPolicyManual)
		suite.Spec.Topology.FailureIsolation = certv1.FailureIsolationPolicyBisect

		cand := makeReservedNode("n-cand", "run-anchor-fail")
		a1 := fullyCertifiedNode("n-a1", "rack-01", now.Add(-2*time.Hour))
		a1.Spec.Unschedulable = true
		a1.Labels[certv1.ReservationNodeUIDLabel] = string(a1.UID)
		a1.Annotations[ReservationLabel] = "run-anchor-fail"
		a2 := fullyCertifiedNode("n-a2", "rack-01", now.Add(-time.Hour))

		parent := &certv1.CertificationRun{
			ObjectMeta: metav1.ObjectMeta{Name: "run-anchor-fail", Namespace: "certification", UID: "u-af", Finalizers: []string{RunFinalizer}},
			Spec: certv1.CertificationRunSpec{
				SuiteName: "fabric-v1", Suite: suite.Spec, TopologyGroup: "rack-01",
				CertificationType: certv1.CertificationTypeMultiNode, BisectDepth: 0,
				Participants: []certv1.Participant{
					{Index: 0, NodeName: "n-cand", NodeUID: cand.UID, Role: certv1.ParticipantRoleCandidate},
					{Index: 1, NodeName: "n-a1", NodeUID: a1.UID, Role: certv1.ParticipantRoleAnchor},
				},
			},
			Status: certv1.CertificationRunStatus{Phase: certv1.RunPhaseFailed, FinishedAt: new(metav1.NewTime(now))},
		}
		kube := fake.NewClientBuilder().WithScheme(scheme).WithStatusSubresource(&certv1.CertificationRun{}).WithObjects(cand, a1, a2, parent).Build()

		rec := &RunReconciler{Client: kube, APIReader: kube, Now: func() time.Time { return now }}
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "run-anchor-fail"}}); err != nil {
			t.Fatal(err)
		}

		// Should spawn 1 alternate-anchor disambiguation run (-alt) at depth 1 with n-a2, and release n-a1 as passed!
		var alt certv1.CertificationRun
		if err := kube.Get(ctx, types.NamespacedName{Namespace: "certification", Name: "run-anchor-fail-alt"}, &alt); err != nil {
			t.Fatalf("expected alternate-anchor disambiguation run: %v", err)
		}

		if alt.Spec.BisectDepth != 1 || len(alt.Spec.Participants) != 2 || alt.Spec.Participants[1].NodeName != "n-a2" {
			t.Fatalf("unexpected alt run spec: %+v", alt.Spec)
		}

		var gotA1 corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "n-a1"}, &gotA1)
		if gotA1.Spec.Unschedulable || gotA1.Labels[CertifiedLabel] != "true" || gotA1.Labels[StateLabel] != "passed" {
			t.Fatalf("original anchor n-a1 should be released and kept passed, got unsched=%v labels=%v", gotA1.Spec.Unschedulable, gotA1.Labels)
		}

		// If the depth-1 -alt run ALSO fails, it must NOT loop - marks n-cand failed immediately.
		alt.Status.Phase = certv1.RunPhaseFailed
		alt.Status.FinishedAt = new(metav1.NewTime(now.Add(time.Minute)))

		_ = kube.Status().Update(ctx, &alt)
		if _, err := rec.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Namespace: "certification", Name: "run-anchor-fail-alt"}}); err != nil {
			t.Fatal(err)
		}

		var gotCand corev1.Node

		_ = kube.Get(ctx, types.NamespacedName{Name: "n-cand"}, &gotCand)
		if gotCand.Labels[FabricCertifiedLabel] != "false" || gotCand.Labels[CertifiedLabel] != "false" || gotCand.Labels[NodeCertifiedLabel] != "true" {
			t.Fatalf("expected n-cand marked failed at depth 1 with Tier-1 preserved, got %v", gotCand.Labels)
		}
	})
}
