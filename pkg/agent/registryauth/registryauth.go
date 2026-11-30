// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package registryauth configures a node's kubelet to use the managed ACR
// credential provider that the operator delivers in the local Machine's
// spec.registryAuth. It applies the policy through the node's isolation mode,
// restarts only the kubelet within a persisted budget, verifies the running
// kubelet's arguments, and reports the RegistryAuth condition on the Machine.
//
// Host agents register it with their controller manager: the unbounded agent
// and the AKS Flex Node agent both use SetupWithManager.
package registryauth

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"time"

	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/pkg/agent/config"
	"github.com/Azure/unbounded/pkg/agent/isolation"
	"github.com/Azure/unbounded/pkg/agent/isolation/container"
	"github.com/Azure/unbounded/pkg/agent/isolation/none"
	"github.com/Azure/unbounded/pkg/agent/isolation/nspawn"
)

// registryAuthNotReadyRequeue is how soon a pass is retried while the host
// agent does not yet allow node mutation.
const registryAuthNotReadyRequeue = 15 * time.Second

// Active identifies the node stack the reconciler configures.
type Active struct {
	// Name is the active slot.
	Name string
	// Config is the slot's applied agent configuration.
	Config *config.AgentConfig
	// Mode is the isolation mode the slot runs in. Empty is the default mode.
	Mode isolation.Mode
}

// Executor runs commands in a node stack and reports whether it is running.
// isolation.Backend satisfies it.
type Executor interface {
	Status(ctx context.Context, r isolation.SlotRef) (isolation.Status, error)
	Exec(ctx context.Context, r isolation.SlotRef, cmd isolation.ExecSpec) (isolation.ExecResult, error)
}

// ExecutorFactory builds a mode's executor bound to one agent configuration.
type ExecutorFactory func(log *slog.Logger, cfg *config.AgentConfig) Executor

// Executors holds the executor factory of every isolation mode the host agent
// operates.
type Executors map[isolation.Mode]ExecutorFactory

// DefaultExecutors returns an executor for every isolation mode, built from
// the public isolation backends.
func DefaultExecutors() Executors {
	return Executors{
		isolation.ModeNSpawn: func(log *slog.Logger, _ *config.AgentConfig) Executor {
			return &nspawn.Backend{Log: log}
		},
		isolation.ModeNone: func(log *slog.Logger, _ *config.AgentConfig) Executor {
			return none.NewDefault(log)
		},
		isolation.ModeContainer: func(log *slog.Logger, _ *config.AgentConfig) Executor {
			return container.NewDefault(log)
		},
	}
}

// Options configures the registry-auth controller.
type Options struct {
	// Name names the controller.
	Name string
	// Log receives the controller's logs.
	Log *slog.Logger
	// Client reads the local Machine and writes its status.
	Client client.Client
	// MachineName is the local Machine.
	MachineName string
	// Active returns the node stack to configure.
	Active func(*slog.Logger) (*Active, error)
	// Executors runs commands in the node stack. Nil uses DefaultExecutors.
	Executors Executors
	// StateDir holds the per-slot restart budget and pending-work ledgers. It
	// must survive agent restarts so a restarted agent keeps its budget.
	StateDir string
	// Ready reports whether the host agent allows node mutation. Nil means
	// always.
	Ready func() bool
}

// SetupWithManager registers the registry-auth controller with mgr. It watches
// only the Machine named opts.MachineName and requeues itself periodically to
// keep the reported condition current.
func SetupWithManager(mgr ctrl.Manager, opts Options) error {
	switch {
	case opts.Name == "":
		return errors.New("registry-auth controller requires a name")
	case opts.Client == nil:
		return errors.New("registry-auth controller requires a client")
	case opts.MachineName == "":
		return errors.New("registry-auth controller requires the local Machine name")
	case opts.Active == nil:
		return errors.New("registry-auth controller requires an active node stack source")
	case opts.StateDir == "":
		return errors.New("registry-auth controller requires a state directory")
	}

	log := opts.Log
	if log == nil {
		log = slog.Default()
	}

	executors := opts.Executors
	if executors == nil {
		executors = DefaultExecutors()
	}

	r := &registryAuthReconciler{
		log:         log,
		machineName: opts.MachineName,
		active:      opts.Active,
		executors:   executors,
		client:      opts.Client,
		stateDir:    opts.StateDir,
		ready:       opts.Ready,
	}

	return ctrl.NewControllerManagedBy(mgr).
		Named(opts.Name).
		For(&v1alpha3.Machine{}, builder.WithPredicates(registryAuthPredicate(opts.MachineName))).
		Complete(&registryAuthControllerAdapter{r: r})
}

// modeOf is the mode the active slot runs in. An unset mode is the default
// mode.
func modeOf(active *Active) isolation.Mode {
	if active.Mode == "" {
		return isolation.DefaultMode
	}

	return active.Mode
}

func getMachine(ctx context.Context, c client.Reader, name string) (*v1alpha3.Machine, error) {
	var machine v1alpha3.Machine
	if err := c.Get(ctx, client.ObjectKey{Name: name}, &machine); err != nil {
		return nil, fmt.Errorf("get Machine %s: %w", name, err)
	}

	return &machine, nil
}
