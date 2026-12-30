// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cmd

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"time"

	"github.com/spf13/cobra"
	"gopkg.in/yaml.v3"
	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/runtime"
	utilruntime "k8s.io/apimachinery/pkg/util/runtime"
	"k8s.io/apimachinery/pkg/util/validation"
	"k8s.io/client-go/kubernetes"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	"k8s.io/utils/clock"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/cache"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/healthz"
	"sigs.k8s.io/controller-runtime/pkg/log/zap"
	metricsserver "sigs.k8s.io/controller-runtime/pkg/metrics/server"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/controller"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/internal/systemns"
)

// schedulerInterval is how often the scheduler hands out update slots, besides
// when a slot frees.
const schedulerInterval = 30 * time.Second

// Config is the controller's configuration file.
type Config struct {
	MetricsAddr          string `yaml:"metricsAddr"`
	ProbeAddr            string `yaml:"probeAddr"`
	EnableLeaderElection bool   `yaml:"enableLeaderElection"`
	// Workers is how many nodes are reconciled at once.
	Workers int `yaml:"workers"`
	// TridentAnnotationPrefix must match trident-acl-agent on every managed host.
	TridentAnnotationPrefix string            `yaml:"tridentAnnotationPrefix"`
	MachineOperations       bool              `yaml:"machineOperations"`
	NodeInfoSelector        map[string]string `yaml:"nodeInfoSelector"`
}

// defaultWorkers is how many nodes are reconciled at once by default.
const defaultWorkers = 4

// LoadConfig reads the configuration file at path, over the defaults.
func LoadConfig(path string) (Config, error) {
	cfg := Config{MetricsAddr: ":8080", ProbeAddr: ":8081", Workers: defaultWorkers, TridentAnnotationPrefix: names.Prefix}

	data, err := os.ReadFile(path)
	if err != nil {
		return cfg, fmt.Errorf("read config file: %w", err)
	}

	decoder := yaml.NewDecoder(bytes.NewReader(data))
	decoder.KnownFields(true)

	if err := decoder.Decode(&cfg); err != nil && err != io.EOF {
		return cfg, fmt.Errorf("parse config file: %w", err)
	}

	if err := decoder.Decode(&struct{}{}); err != io.EOF {
		return cfg, errors.New("expected one controller configuration document")
	}

	if cfg.NodeInfoSelector != nil && len(cfg.NodeInfoSelector) != 1 {
		return cfg, errors.New("nodeInfoSelector must have one label")
	}

	for key, value := range cfg.NodeInfoSelector {
		if len(validation.IsQualifiedName(key)) > 0 || len(validation.IsValidLabelValue(value)) > 0 {
			return cfg, errors.New("invalid nodeInfoSelector label")
		}
	}

	if problems := validation.IsDNS1123Subdomain(cfg.TridentAnnotationPrefix); len(problems) > 0 {
		return cfg, fmt.Errorf("invalid tridentAnnotationPrefix: %s", strings.Join(problems, "; "))
	}

	return cfg, nil
}

func controllerCommand() *cobra.Command {
	var configPath string

	cmd := &cobra.Command{
		Use:   "controller",
		Short: "Run the controller that updates the nodes",
		RunE: func(*cobra.Command, []string) error {
			cfg, err := LoadConfig(configPath)
			if err != nil {
				return err
			}

			return runController(ctrl.SetupSignalHandler(), cfg)
		},
	}

	cmd.Flags().StringVar(&configPath, "config", "", "Path to the configuration file (required)")

	if err := cmd.MarkFlagRequired("config"); err != nil {
		panic(fmt.Sprintf("mark flag required: %v", err))
	}

	return cmd
}

func runController(ctx context.Context, cfg Config) error {
	ctrl.SetLogger(zap.New())

	scheme := runtime.NewScheme()
	utilruntime.Must(clientgoscheme.AddToScheme(scheme))
	utilruntime.Must(unboundedv1alpha3.AddToScheme(scheme))

	restCfg := ctrl.GetConfigOrDie()

	mgr, err := ctrl.NewManager(restCfg, ctrl.Options{
		Scheme: scheme,
		// The cache holds every Node and Machine in the cluster.
		Cache: cache.Options{
			DefaultTransform: cache.TransformStripManagedFields(),
			ByObject:         map[client.Object]cache.ByObject{&corev1.Node{}: {Transform: trimNode}},
		},
		Metrics:                metricsserver.Options{BindAddress: cfg.MetricsAddr},
		HealthProbeBindAddress: cfg.ProbeAddr,
		LeaderElection:         cfg.EnableLeaderElection,
		LeaderElectionID:       "centerpivot-controller",
	})
	if err != nil {
		return fmt.Errorf("create manager: %w", err)
	}

	clientset, err := kubernetes.NewForConfig(restCfg)
	if err != nil {
		return fmt.Errorf("create Kubernetes clientset: %w", err)
	}

	if err := mgr.GetFieldIndexer().IndexField(ctx, &unboundedv1alpha3.Machine{}, controller.MachineNodeIndex, controller.IndexMachineNode); err != nil {
		return fmt.Errorf("index Machines by Node: %w", err)
	}

	wake := controller.NewWakeup()

	if err := mgr.GetFieldIndexer().IndexField(ctx, &unboundedv1alpha3.Machine{}, controller.HeldAppIndex, controller.IndexHeldApp); err != nil {
		return fmt.Errorf("index application holds: %w", err)
	}

	writes := &controller.Writes{}
	keys := contract.KeysFor(cfg.TridentAnnotationPrefix)

	policies := &controller.Policies{Reader: mgr.GetAPIReader(), Namespace: systemns.Name(), MachineOperations: cfg.MachineOperations, NodeInfoSelector: cfg.NodeInfoSelector}
	if err := (&controller.Reconciler{
		Policies:  policies,
		Client:    mgr.GetClient(),
		Keys:      keys,
		Reader:    mgr.GetAPIReader(),
		Namespace: systemns.Name(),
		Nebraska:  &controller.HTTPNebraska{},
		Drainer:   &drain.Drainer{Client: clientset},
		Clock:     clock.RealClock{},
		Recorder:  mgr.GetEventRecorder("centerpivot"),
		Wake:      wake,
		Writes:    writes,
		Workers:   cfg.Workers,
	}).SetupWithManager(mgr); err != nil {
		return fmt.Errorf("set up the node reconciler: %w", err)
	}

	if err := mgr.Add(&controller.Scheduler{
		Policies:   policies,
		RequestKey: keys.Request,
		Client:     mgr.GetClient(), Clock: clock.RealClock{}, Interval: schedulerInterval, Wake: wake, Writes: writes,
	}); err != nil {
		return fmt.Errorf("add the scheduler: %w", err)
	}

	if err := mgr.AddHealthzCheck("healthz", healthz.Ping); err != nil {
		return fmt.Errorf("add healthz check: %w", err)
	}

	if err := mgr.AddReadyzCheck("readyz", healthz.Ping); err != nil {
		return fmt.Errorf("add readyz check: %w", err)
	}

	ctrl.Log.Info("Starting manager")

	if err := mgr.Start(ctx); err != nil {
		return fmt.Errorf("start manager: %w", err)
	}

	return nil
}

// trimNode drops what centerpivot doesn't read of a Node before it's cached:
// its managed fields, and the lists in its status of images and volumes,
// which can make a Node tens of kilobytes. The controller reads the Node's
// metadata, its taints and whether it's unschedulable, and its conditions.
// Patches are worked out from the cached Node, so they never touch what's
// dropped.
func trimNode(obj any) (any, error) {
	node, ok := obj.(*corev1.Node)
	if !ok {
		return obj, nil
	}

	node.ManagedFields = nil
	node.Status.Images = nil
	node.Status.VolumesInUse = nil
	node.Status.VolumesAttached = nil

	return node, nil
}
