// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"cmp"
	"context"
	"strconv"
	"strings"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const metricsCollectionTimeout = 5 * time.Second

var (
	nodeStatusDesc             = prometheus.NewDesc("unbounded_certification_node_status", "Current certification state and stage from the newest Run for each participant.", []string{"namespace", "node", "node_uid", "suite", "status", "phase", "stage", "stage_index", "stage_total"}, nil)
	runFinishedTimestampDesc   = prometheus.NewDesc("unbounded_certification_run_finished_timestamp_seconds", "Unix timestamp when a retained CertificationRun finished.", []string{"namespace", "run", "run_uid", "suite", "phase"}, nil)
	stageVerdictDesc           = prometheus.NewDesc("unbounded_certification_stage_verdict", "Stage verdict for a CertificationRun.", []string{"namespace", "run", "run_uid", "suite", "stage", "verdict"}, nil)
	measurementDesc            = prometheus.NewDesc("unbounded_certification_measurement", "Numeric measurement reported by a certification stage.", []string{"namespace", "run", "run_uid", "suite", "stage", "metric_id", "unit"}, nil)
	participantMeasurementDesc = prometheus.NewDesc("unbounded_certification_participant_measurement", "Per-node numeric measurement reported by a multi-node certification stage.", []string{"namespace", "run", "run_uid", "suite", "topology_group", "stage", "node", "role", "metric_id", "unit"}, nil)
	topologyWaitingNodesDesc   = prometheus.NewDesc("unbounded_certification_topology_waiting_nodes", "Number of Ready nodes currently waiting for peers in a topology group.", []string{"suite", "topology_group"}, nil)
	dashboardStatus            = map[certv1.RunPhase]string{
		certv1.RunPhaseSucceeded: "passed", certv1.RunPhaseFailed: "failed",
		certv1.RunPhaseCanceled: "canceled", certv1.RunPhaseError: "error", certv1.RunPhaseRunning: "testing",
	}
	stageSummaryPriority = map[certv1.StagePhase]int{
		certv1.StagePhaseFailed: 3, certv1.StagePhaseError: 3, certv1.StagePhaseSkipped: 1,
	}
)

type CertificationMetricsCollector struct{ reader client.Reader }

func NewCertificationMetricsCollector(reader client.Reader) *CertificationMetricsCollector {
	return &CertificationMetricsCollector{reader: reader}
}

func (c *CertificationMetricsCollector) Describe(ch chan<- *prometheus.Desc) {
	for _, d := range []*prometheus.Desc{
		nodeStatusDesc, runFinishedTimestampDesc, stageVerdictDesc, measurementDesc,
		participantMeasurementDesc, topologyWaitingNodesDesc,
	} {
		ch <- d
	}
}

func (c *CertificationMetricsCollector) Collect(ch chan<- prometheus.Metric) {
	if c == nil || c.reader == nil {
		return
	}

	ctx, cancel := context.WithTimeout(context.Background(), metricsCollectionTimeout)
	defer cancel()

	var runs certv1.CertificationRunList
	if c.reader.List(ctx, &runs) != nil {
		return
	}

	type nodeLatest struct {
		run *certv1.CertificationRun
		p   certv1.Participant
	}

	latestByNode := make(map[string]nodeLatest)

	for i := range runs.Items {
		run := &runs.Items[i]
		uid := string(run.UID)
		units := map[string]string{}

		for _, st := range run.Spec.Suite.Stages {
			for _, m := range st.Metrics {
				units[st.Name+"\x00"+m.Name] = m.Unit
			}
		}

		if run.Status.FinishedAt != nil && !run.Status.FinishedAt.IsZero() {
			phase := cmp.Or(run.Status.Phase, certv1.RunPhasePending)
			emitGauge(ch, runFinishedTimestampDesc, float64(run.Status.FinishedAt.Unix()), run.Namespace, run.Name, uid, run.Spec.SuiteName, string(phase))
		}

		for _, st := range run.Status.Stages {
			if st.Verdict != "" {
				emitGauge(ch, stageVerdictDesc, 1, run.Namespace, run.Name, uid, run.Spec.SuiteName, st.Name, string(st.Verdict))
			}

			for name, val := range st.Measurements {
				if f, ok := val.NumericFloat(); ok {
					emitGauge(ch, measurementDesc, f, run.Namespace, run.Name, uid, run.Spec.SuiteName, st.Name, name, units[st.Name+"\x00"+name])
				}
			}

			for _, ps := range st.Participants {
				role := strings.ToLower(string(cmp.Or(ps.Role, certv1.ParticipantRoleCandidate)))
				for name, val := range ps.Measurements {
					if f, ok := val.NumericFloat(); ok {
						emitGauge(ch, participantMeasurementDesc, f, run.Namespace, run.Name, uid, run.Spec.SuiteName, run.Spec.TopologyGroup, st.Name, ps.NodeName, role, name, units[st.Name+"\x00"+name])
					}
				}
			}
		}

		for _, p := range run.Spec.Participants {
			if cur, ok := latestByNode[p.NodeName]; !ok || cmp.Or(run.CreationTimestamp.Compare(cur.run.CreationTimestamp.Time), cmp.Compare(run.Name, cur.run.Name)) > 0 {
				latestByNode[p.NodeName] = nodeLatest{run: run, p: p}
			}
		}
	}

	for _, entry := range latestByNode {
		phase := cmp.Or(entry.run.Status.Phase, certv1.RunPhasePending)
		statusStr := cmp.Or(dashboardStatus[phase], "pending")
		// Protect already-certified Anchor nodes from false-alerting as failed/error on a Candidate's failed fabric run.
		if entry.p.EffectiveRole() == certv1.ParticipantRoleAnchor && phase.Terminal() && phase != certv1.RunPhaseSucceeded {
			phase = certv1.RunPhaseSucceeded
			statusStr = "passed"
		}

		stageName, stageIdx, stageTotal := currentStageSummary(entry.run)
		emitGauge(ch, nodeStatusDesc, 1,
			entry.run.Namespace, entry.p.NodeName, string(entry.p.NodeUID),
			entry.run.Spec.SuiteName, statusStr, string(phase),
			stageName, strconv.Itoa(stageIdx), strconv.Itoa(stageTotal))
	}

	// Emit topology waiting-for-peers counts when Nodes & topology suites are visible.
	c.collectTopologyWaitingNodes(ctx, ch)
}

func (c *CertificationMetricsCollector) collectTopologyWaitingNodes(ctx context.Context, ch chan<- prometheus.Metric) {
	var suites certv1.CertificationSuiteList
	if c.reader.List(ctx, &suites) != nil || len(suites.Items) == 0 {
		return
	}

	var topoSuites []*certv1.CertificationSuite

	for i := range suites.Items {
		if suites.Items[i].Spec.Topology != nil && suites.Items[i].Spec.Topology.LabelKey != "" {
			topoSuites = append(topoSuites, &suites.Items[i])
		}
	}

	if len(topoSuites) == 0 {
		return
	}

	var nodes corev1.NodeList
	if c.reader.List(ctx, &nodes) != nil {
		return
	}

	type waitKey struct{ suite, group string }

	counts := map[waitKey]int{}

	for _, s := range topoSuites {
		key := s.Spec.Topology.LabelKey

		for i := range nodes.Items {
			n := &nodes.Items[i]
			if isNodeReady(n) && n.Labels[StateLabel] == StateWaitingForPeers {
				if grp := n.Labels[key]; grp != "" {
					counts[waitKey{suite: s.Name, group: grp}]++
				}
			}
		}
	}

	for k, v := range counts {
		emitGauge(ch, topologyWaitingNodesDesc, float64(v), k.suite, k.group)
	}
}

func emitGauge(ch chan<- prometheus.Metric, desc *prometheus.Desc, val float64, labels ...string) {
	if m, err := prometheus.NewConstMetric(desc, prometheus.GaugeValue, val, labels...); err == nil {
		ch <- m
	}
}

func currentStageSummary(run *certv1.CertificationRun) (string, int, int) {
	total := len(run.Spec.Suite.Stages)
	if total == 0 {
		return "", 0, 0
	}

	bestName, bestIdx, bestPrio := run.Spec.Suite.Stages[0].Name, 1, 0
	for i, st := range run.Status.Stages {
		if st.Phase == certv1.StagePhaseRunning {
			return st.Name, i + 1, total
		}

		if st.Phase != "" && st.Phase != certv1.StagePhasePending {
			if prio := cmp.Or(stageSummaryPriority[st.Phase], 2); prio >= bestPrio {
				bestName, bestIdx, bestPrio = st.Name, i+1, prio
			}
		}
	}

	return bestName, bestIdx, total
}
