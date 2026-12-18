// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"time"

	"github.com/prometheus/client_golang/prometheus"
	ctrlmetrics "sigs.k8s.io/controller-runtime/pkg/metrics"
)

// The scheduler sets these on every pass.
var (
	nodesGauge = prometheus.NewGaugeVec(prometheus.GaugeOpts{
		Name: "centerpivot_nodes",
		Help: "Managed nodes, by policy, app, and the version their agent reports.",
	}, []string{"policy", "app", "version"})
	updatingGauge = prometheus.NewGaugeVec(prometheus.GaugeOpts{
		Name: "centerpivot_updating_nodes",
		Help: "Nodes with an update under way, by policy and phase.",
	}, []string{"policy", "phase"})
	heldGauge = prometheus.NewGauge(prometheus.GaugeOpts{
		Name: "centerpivot_held_nodes",
		Help: "Nodes held after a failed update, until a person clears them.",
	})
	compatibilityGauge = prometheus.NewGaugeVec(prometheus.GaugeOpts{
		Name: "centerpivot_compatibility_backoff_nodes",
		Help: "Nodes waiting to retry an incompatible stage response, by policy.",
	}, []string{"policy"})
	blockedGauge = prometheus.NewGaugeVec(prometheus.GaugeOpts{
		Name: "centerpivot_updates_blocked",
		Help: "1 when a policy's due nodes can't start updating, by policy and reason: held, while a hold stops their app; " +
			"unavailable, while nodes that aren't updating use every slot; ending_grants, while a node has a grant left " +
			"to end that blocks the policy's Nebraska; invalid_settings, while the policy's settings aren't valid; " +

			"missing_identity, while a policy cannot verify an enrolled host; " +
			"invalid_state, while a Machine has unreadable or incomplete state; " +
			"rate_limit, while the start budget is exhausted; probing, while verifying agent compatibility.",
	}, []string{"policy", "reason"})
)

// The reconciler sets this as each node leaves a phase.
var phaseSeconds = prometheus.NewHistogramVec(prometheus.HistogramOpts{
	Name: "centerpivot_phase_seconds",
	Help: "How long nodes spent in each phase of an update, by policy, app, the phase, and the phase they went to next.",
	// 5s to about 40m: every phase ends at a deadline within that.
	Buckets: prometheus.ExponentialBuckets(5, 2, 10),
}, []string{"policy", "app", "phase", "next"})

func init() {
	ctrlmetrics.Registry.MustRegister(nodesGauge, updatingGauge, heldGauge, compatibilityGauge, blockedGauge, phaseSeconds)
}

// phaseTime returns how long a node spent in the phase of an update it left,
// going from before to next at now, if it left one.
func phaseTime(before, next State, now time.Time) (time.Duration, bool) {
	if !before.Phase.Updating() || next.Phase == before.Phase || before.Since.IsZero() {
		return 0, false
	}

	return now.Sub(before.Since), true
}
