// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"errors"
	"fmt"
	"os"
	osSignal "os/signal"
	"sync"
	"syscall"
	"time"

	"github.com/spf13/cobra"
	"k8s.io/apimachinery/pkg/runtime"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/cache"
	"sigs.k8s.io/controller-runtime/pkg/healthz"
	"sigs.k8s.io/controller-runtime/pkg/log/zap"
	"sigs.k8s.io/controller-runtime/pkg/metrics"
	metricsserver "sigs.k8s.io/controller-runtime/pkg/metrics/server"

	"github.com/Azure/unbounded/internal/version"
)

const (
	controllerName = "certification-controller"

	ModeBurn       = "burn"
	ModeContinuous = "continuous"
)

func Execute() error {
	var (
		admission              AdmissionReconciler
		runs                   RunReconciler
		metricsAddr, probeAddr string
		leaderElect            bool
	)

	cmd := &cobra.Command{
		Use:     controllerName,
		Short:   "Unbounded Certification node certification controller",
		Version: version.Version + " (commit: " + version.GitCommit + ")",
		RunE: func(cmd *cobra.Command, _ []string) error {
			ctx, cancel := osSignal.NotifyContext(cmd.Context(), os.Interrupt, syscall.SIGTERM)
			defer cancel()

			ctrl.SetLogger(zap.New())

			if admission.Namespace == "" {
				return errors.New("namespace is required")
			}

			if admission.Mode != ModeBurn && admission.Mode != ModeContinuous {
				return fmt.Errorf("mode %q must be %q or %q", admission.Mode, ModeBurn, ModeContinuous)
			}

			if admission.RecurringCertifySuite != "" && admission.RecurringCertifyInterval <= 0 {
				return errors.New("recurring-certify-interval must be positive when recurring-certify-suite is set")
			}

			scheme := runtime.NewScheme()
			if err := errors.Join(clientgoscheme.AddToScheme(scheme), AddToScheme(scheme)); err != nil {
				return err
			}

			mgr, err := ctrl.NewManager(ctrl.GetConfigOrDie(), ctrl.Options{
				Scheme: scheme, HealthProbeBindAddress: probeAddr,
				Cache:          cache.Options{DefaultNamespaces: map[string]cache.Config{admission.Namespace: {}}},
				Metrics:        metricsserver.Options{BindAddress: metricsAddr},
				LeaderElection: leaderElect, LeaderElectionID: controllerName,
				LeaderElectionNamespace: admission.Namespace, LeaderElectionReleaseOnCancel: true,
			})
			if err != nil {
				return fmt.Errorf("create manager: %w", err)
			}

			if _, err := mgr.GetRESTMapper().RESTMapping(workflowGVK.GroupKind(), workflowGVK.Version); err != nil {
				return fmt.Errorf("argo Workflows is required but Workflow.argoproj.io/v1alpha1 is unavailable: %w", err)
			}

			cl, reader := mgr.GetClient(), mgr.GetAPIReader()
			metrics.Registry.MustRegister(NewCertificationMetricsCollector(cl))

			var reserveMu sync.Mutex

			admission.Client, admission.APIReader, admission.ReserveMu = cl, reader, &reserveMu

			runs.Client, runs.APIReader, runs.FabricCertifySuite, runs.ReserveMu = cl, reader, admission.FabricCertifySuite, &reserveMu
			if err := errors.Join(
				admission.SetupWithManager(mgr), runs.SetupWithManager(mgr),
				(&RunRetentionReconciler{Client: cl, Namespace: admission.Namespace}).SetupWithManager(mgr),
				mgr.AddHealthzCheck("healthz", healthz.Ping), mgr.AddReadyzCheck("readyz", healthz.Ping),
			); err != nil {
				return err
			}

			ctrl.Log.Info("starting Unbounded Certification controller", "version", version.String(), "namespace", admission.Namespace, "mode", admission.Mode)

			return mgr.Start(ctx)
		},
	}
	f := cmd.Flags()
	f.StringVar(&admission.Namespace, "namespace", "certification", "Namespace for CertificationRuns and Argo Workflows")
	f.StringVar(&runs.WorkflowServiceAccount, "workflow-service-account", "certification-workflow", "ServiceAccount used by Argo Workflow pods")
	f.StringVar(&admission.Mode, "mode", ModeContinuous, "Controller operating mode: burn (multi-node qualification on group expansion) or continuous (recurring single-node checks)")
	f.StringVar(&admission.AutoCertifySuite, "auto-certify-suite", "", "Tier 1 single-node CertificationSuite automatically scheduled on matching Ready Nodes lacking node certification")
	f.StringVar(&admission.FabricCertifySuite, "fabric-certify-suite", "", "Tier 2 multi-node topology CertificationSuite scheduled in burn mode (or on-demand / IdleAnchor in continuous mode)")
	f.StringVar(&admission.RecurringCertifySuite, "recurring-certify-suite", "", "CertificationSuite scheduled periodically on matching certified Nodes in continuous mode")
	f.DurationVar(&admission.RecurringCertifyInterval, "recurring-certify-interval", 24*time.Hour, "Minimum interval between recurring certification Runs on a certified Node")
	f.BoolVar(&runs.HoldOnFailure, "hold-on-failure", false, "Keep participants cordoned after a non-passing Run until spec.release is true")
	f.StringVar(&metricsAddr, "metrics-bind-address", ":8080", "Address for metrics")
	f.StringVar(&probeAddr, "health-probe-bind-address", ":8081", "Address for health probes")
	f.BoolVar(&leaderElect, "leader-elect", true, "Enable leader election")
	f.IntVar(&runs.MaxConcurrentRuns, "max-concurrent-runs", 4, "Maximum concurrent CertificationRun reconciles")

	cmd.CompletionOptions.DisableDefaultCmd = true

	return cmd.Execute()
}
