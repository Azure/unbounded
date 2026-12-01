// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operator

import (
	"github.com/prometheus/client_golang/prometheus"
	ctrlmetrics "sigs.k8s.io/controller-runtime/pkg/metrics"

	"github.com/Azure/unbounded/internal/net/metrics"
)

const operatorNamespace = "unbounded_cni_controller"

// CRD management metrics.
var (
	CRDEnsureDuration = prometheus.NewHistogramVec(prometheus.HistogramOpts{
		Namespace: operatorNamespace,
		Name:      "crd_ensure_duration_seconds",
		Help:      "Duration of CRD ensure operations in seconds.",
		Buckets:   metrics.DefaultDurationBuckets,
	}, []string{"crd"})

	CRDEnsureErrors = prometheus.NewCounterVec(prometheus.CounterOpts{
		Namespace: operatorNamespace,
		Name:      "crd_ensure_errors_total",
		Help:      "Total CRD ensure errors by CRD name.",
	}, []string{"crd"})
)

func init() {
	ctrlmetrics.Registry.MustRegister(CRDEnsureDuration, CRDEnsureErrors)
}
