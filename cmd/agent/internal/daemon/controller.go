// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"sync/atomic"
	"time"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/fields"
	"k8s.io/client-go/rest"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	ctrlcache "sigs.k8s.io/controller-runtime/pkg/cache"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/manager"
	metricsserver "sigs.k8s.io/controller-runtime/pkg/metrics/server"
	"sigs.k8s.io/controller-runtime/pkg/predicate"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/agent/internal/installstate"
	"github.com/Azure/unbounded/internal/provision"
	daemon "github.com/Azure/unbounded/pkg/agent/daemon"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/isolation"
	"github.com/Azure/unbounded/pkg/agent/registryauth"
)

type repaveReconciler struct {
	installation *installstate.Store
	client.Client
	// apiReader reads the API server live for the allocation launch guard.
	apiReader        client.Reader
	allocationLaunch allocationLaunchOptions
	log              *slog.Logger
	machineName      string
	nodeName         string
	nodeOperator     nodeOperator

	// env is where mode changes live on the host. Nil is the real host.
	env *migrationEnv
	// isolationMigrator carries out a mode change. Nil is env.
	isolationMigrator isolationMigrator
	// handoff is shared with the MachineOperation handlers: set once a
	// reprovision runs without this daemon, which is then about to be
	// removed. Nil is a private flag.
	handoff *handoffState
	// skipChangeTo is the target of a change a settle just resolved as a
	// failure. The repave that follows goes ahead in the current mode instead
	// of trying the change again at once; the next repave tries it.
	skipChangeTo isolation.Mode
	// stackChanges is notified after every repave reconcile that held
	// installation ownership, since it may have rebuilt or restarted the node
	// stack. Nil notifies no one.
	stackChanges registryauth.Changes
	// onRepaved is called after RepaveNode succeeds with the newly active
	// machine. Nil is a no-op.
	onRepaved func(*ActiveMachine)
}

// handoffState records that a reprovision took the host over from this daemon.
type handoffState struct{ handedOff atomic.Bool }

func (h *handoffState) set() {
	if h != nil {
		h.handedOff.Store(true)
	}
}

func (h *handoffState) active() bool { return h != nil && h.handedOff.Load() }

func (r *repaveReconciler) migration() *migrationEnv {
	if r.env == nil {
		r.env = &migrationEnv{}
	}

	return r.env
}

func (r *repaveReconciler) migrator() isolationMigrator {
	if r.isolationMigrator != nil {
		return r.isolationMigrator
	}

	return r.migration()
}

func (r *repaveReconciler) markHandedOff() {
	if r.handoff == nil {
		r.handoff = &handoffState{}
	}

	r.handoff.set()
}

// daemonCacheOptions returns the manager's cache options. The daemon keeps its
// cache intentionally small: it only needs the local Node for node-label
// selector matching and delete-triggered repave, plus the local Machine as
// fallback selector state before the Node has joined. When the API server
// supports selecting MachineOperations by spec.machineRef, the MachineOperation
// cache is filtered too, so its informer's list and watch carry only this
// machine's operations. The field selector is what keeps the traffic to one
// agent independent of the size of the fleet. One cache serves both the watch
// and every cached read, because the agent never needs an operation that does
// not name its machine.
func daemonCacheOptions(machineName, nodeName string, machineRefSelectable bool) ctrlcache.Options {
	byObject := map[client.Object]ctrlcache.ByObject{
		&corev1.Node{}: {
			Field: fields.OneTermEqualSelector("metadata.name", nodeName),
		},
		&v1alpha3.Machine{}: {
			Field: fields.OneTermEqualSelector("metadata.name", machineName),
		},
		&v1alpha3.MachineConfigurationVersion{}: {},
	}

	if machineRefSelectable {
		byObject[&v1alpha3.MachineOperation{}] = ctrlcache.ByObject{
			Field: daemon.MachineRefFieldSelector(machineName),
		}
	}

	return ctrlcache.Options{ByObject: byObject}
}

func runController(
	ctx context.Context,
	log *slog.Logger,
	restCfg *rest.Config,
	machineName string,
	nodeName string,
	nodeOperator nodeOperator,
	installation *installstate.Store,
	handoff *handoffState,
	machineRefSelectable bool,
	backends ModeBackends,
) error {
	mgr, err := ctrl.NewManager(restCfg, manager.Options{
		Scheme: newScheme(),
		Metrics: metricsserver.Options{
			BindAddress: "0",
		},
		Cache: daemonCacheOptions(machineName, nodeName, machineRefSelectable),
	})
	if err != nil {
		return fmt.Errorf("create daemon manager: %w", err)
	}

	// An AgentUpgrade stops the manager with ErrRestartRequested as the cause
	// once it has staged the new binary; see managerExit.
	mgrCtx, stopManager := context.WithCancelCause(ctx)
	defer stopManager(nil)

	c := mgr.GetClient()
	// Lifecycle work below reports the node-stack changes it makes, so the
	// registry-auth controller reapplies the managed provider at once.
	stackChanges := registryauth.NewChanges()
	machineOperations := &machineOperationTarget{
		installation:         installation,
		Client:               c,
		apiReader:            mgr.GetAPIReader(),
		allocationLaunch:     defaultAllocationLaunchOptions(),
		log:                  log,
		machineName:          machineName,
		nodeOperator:         nodeOperator,
		agentUpgradeLockPath: goalstates.DaemonAgentUpgradeLockPath,
		requestRestart:       func() { stopManager(ErrRestartRequested) },
		handoff:              handoff,
		machineRefSelectable: machineRefSelectable,
		stackChanges:         stackChanges,
	}

	machineOperationReconciler, err := daemon.NewMachinaMachineOperationReconcilerWithReader(
		c,
		mgr.GetAPIReader(),
		machineName,
		nodeName,
		machineOperations.handlers(),
	)
	if err != nil {
		return fmt.Errorf("create MachineOperation reconciler: %w", err)
	}

	repaveReconciler := &repaveReconciler{
		installation:     installation,
		Client:           c,
		apiReader:        mgr.GetAPIReader(),
		allocationLaunch: defaultAllocationLaunchOptions(),
		log:              log,
		machineName:      machineName,
		nodeName:         nodeName,
		nodeOperator:     nodeOperator,
		handoff:          handoff,
		stackChanges:     stackChanges,
		onRepaved: func(a *ActiveMachine) {
			go watchGantryStartupNoFallback(mgrCtx, log, a)
		},
	}

	if err := daemon.SetupController(
		"unbounded-agent-daemon",
		mgr,
		machineOperationReconciler,
		repaveReconciler,
	); err != nil {
		return fmt.Errorf("setup daemon controller: %w", err)
	}

	// The registry-auth controller runs beside the daemon controller, in its own
	// manager: it watches only the published policy ConfigMap and this Node, and
	// configures and verifies the kubelet's credential provider in place without
	// repaving. It holds installation ownership for each pass, so it never
	// overlaps a repave, reboot, reset or upgrade. A failure in it never stops
	// the daemon.
	go func() {
		if err := registryauth.Run(mgrCtx, restCfg, registryauth.Options{
			Name:     "unbounded-agent-registry-auth",
			Log:      log,
			NodeName: nodeName,
			Active: func(l *slog.Logger) (*registryauth.Active, error) {
				active, err := nodeOperator.FindActiveMachine(l)
				if err != nil {
					return nil, err
				}

				return &registryauth.Active{Name: active.Name, Config: active.Config, Mode: active.Mode}, nil
			},
			Executors: registryAuthExecutors(backends),
			StateDir:  goalstates.AgentConfigDir,
			Lock:      registryAuthLock(log, installation, registryAuthLockWait),
			Changes:   stackChanges,
		}); err != nil {
			log.Error("registry-auth controller not started", "error", err)
		}
	}()

	err = mgr.Start(mgrCtx)

	log.Info("daemon shutting down")

	return managerExit(mgrCtx, err)
}

// managerExit returns why the daemon's manager stopped, given the context it
// ran on and what Start returned: ErrRestartRequested when the daemon stopped
// it to be restarted, and otherwise err. A manager that failed returns its
// error even then, which systemd also restarts.
func managerExit(mgrCtx context.Context, err error) error {
	if err == nil && errors.Is(context.Cause(mgrCtx), ErrRestartRequested) {
		return ErrRestartRequested
	}

	return err
}

func (r *repaveReconciler) SetupController(b *builder.TypedBuilder[daemon.Request]) *builder.TypedBuilder[daemon.Request] {
	mapNode := func(_ context.Context, obj client.Object) []daemon.Request {
		if obj.GetName() != r.nodeName {
			return nil
		}

		return []daemon.Request{daemon.NewRepaveRequest("node-delete")}
	}

	return b.Watches(
		&corev1.Node{},
		handler.TypedEnqueueRequestsFromMapFunc(mapNode),
		builder.WithPredicates(predicate.Funcs{
			CreateFunc:  func(event.CreateEvent) bool { return false },
			UpdateFunc:  func(event.UpdateEvent) bool { return false },
			DeleteFunc:  func(e event.DeleteEvent) bool { return e.Object.GetName() == r.nodeName },
			GenericFunc: func(event.GenericEvent) bool { return false },
		}),
	)
}

var _ daemon.RepaveReconciler = (*repaveReconciler)(nil)

// registryAuthLockWait is how long a registry-auth pass waits for lifecycle
// work that holds installation ownership before it retries later.
const registryAuthLockWait = 30 * time.Second

// registryAuthLock returns the registry-auth controller's Options.Lock. A pass
// holds installation ownership, as the daemon's lifecycle work, bootstrap and
// reset do while they change the node stack, so a pass never acts on a slot
// they are replacing. It waits up to wait for the lock, and does not run while
// an installation is unfinished.
func registryAuthLock(log *slog.Logger, installation *installstate.Store, wait time.Duration) func(context.Context) (func(), error) {
	return func(ctx context.Context) (func(), error) {
		lock, err := installstate.AcquireWithin(ctx, wait, installation.AcquireMutationLock)
		if err != nil {
			return nil, err
		}

		return func() { releaseInstallationLock(log, lock) }, nil
	}
}

// registryAuthExecutors runs the registry-auth reconciler's node commands
// through the same mode backends the daemon operates.
func registryAuthExecutors(backends ModeBackends) registryauth.Executors {
	executors := make(registryauth.Executors, len(backends))

	for mode, newBackend := range backends {
		if newBackend == nil {
			continue
		}

		executors[mode] = func(log *slog.Logger, cfg *provision.AgentConfig) registryauth.Executor {
			return newBackend(log, cfg)
		}
	}

	return executors
}
