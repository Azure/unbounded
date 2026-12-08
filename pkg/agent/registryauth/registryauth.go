// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package registryauth configures a node's kubelet to use the managed ACR
// credential provider the operator publishes in one ConfigMap that every node
// watches. It applies the policy through the node's isolation mode, restarts
// only the kubelet within a persisted budget and at a per-node time spread over
// the fleet, verifies the running kubelet's arguments, and reports the result in
// labels on its own Node.
//
// Host agents start it with Run: the unbounded agent and the AKS Flex Node
// agent both do.
package registryauth

import (
	"context"
	"errors"
	"fmt"
	"hash/fnv"
	"log/slog"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/fields"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/rest"
	"k8s.io/client-go/util/workqueue"
	"k8s.io/utils/ptr"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	ctrlcache "sigs.k8s.io/controller-runtime/pkg/cache"
	"sigs.k8s.io/controller-runtime/pkg/client"
	ctrlconfig "sigs.k8s.io/controller-runtime/pkg/config"
	"sigs.k8s.io/controller-runtime/pkg/manager"
	metricsserver "sigs.k8s.io/controller-runtime/pkg/metrics/server"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
	"sigs.k8s.io/controller-runtime/pkg/source"

	authpolicy "github.com/Azure/unbounded/internal/registryauth"
	"github.com/Azure/unbounded/pkg/agent/config"
	"github.com/Azure/unbounded/pkg/agent/isolation"
	"github.com/Azure/unbounded/pkg/agent/isolation/container"
	"github.com/Azure/unbounded/pkg/agent/isolation/none"
	"github.com/Azure/unbounded/pkg/agent/isolation/nspawn"
)

const (
	// registryAuthNotReadyRequeue is how soon a pass is retried while the host
	// agent does not yet allow node mutation.
	registryAuthNotReadyRequeue = 15 * time.Second
	// accessRecheck is how often a node that may not read the policy, such as
	// one in a cluster without Unbounded, checks again: about 6 requests per
	// second across 10,000 nodes.
	accessRecheck = 30 * time.Minute
	// errorRecheck is how soon a node retries after a failed access check or
	// after its registry-auth manager stopped.
	errorRecheck = time.Minute
	// registryAuthBusyRequeue is how soon a pass is retried when the host
	// agent's lifecycle work holds Options.Lock.
	registryAuthBusyRequeue = 15 * time.Second
	// registryAuthPassTimeout bounds a pass, so a stalled command or request
	// cannot hold Options.Lock, and with it the host agent's lifecycle work,
	// indefinitely. It allows the provider download its own 10-minute timeout.
	registryAuthPassTimeout = 15 * time.Minute
	// kubeletSettle is how long a restarted kubelet must keep running to count
	// as healthy. A kubelet that rejects its configuration exits within it.
	kubeletSettle = 10 * time.Second
)

var policyKey = types.NamespacedName{Namespace: authpolicy.PolicyNamespace, Name: authpolicy.PolicyConfigMapName}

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

// executorFactory builds a mode's executor bound to one agent configuration.
type executorFactory func(log *slog.Logger, cfg *config.AgentConfig) Executor

// Executors holds, for every isolation mode the host agent operates, a function
// that builds the mode's executor for one agent configuration.
type Executors map[isolation.Mode]executorFactory

// defaultExecutors returns an executor for every isolation mode, built from
// the public isolation backends.
func defaultExecutors() Executors {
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
	// NodeName is the local Node.
	NodeName string
	// Active returns the node stack to configure.
	Active func(*slog.Logger) (*Active, error)
	// Executors runs commands in the node stack. Nil uses the public isolation
	// backends.
	Executors Executors
	// StateDir holds the per-slot restart budget and pending-work ledgers. It
	// must survive agent restarts so a restarted agent keeps its budget.
	StateDir string
	// Ready reports whether the host agent allows node mutation. Nil means
	// always.
	Ready func() bool
	// Lock, when set, is held for each whole pass, from resolving the active
	// slot to verifying the kubelet, so a pass never overlaps the host agent's
	// lifecycle work, such as a repave, reboot, or reset, which takes the same
	// lock. It may wait for that work to finish; an error, such as the work
	// still holding the lock, retries the pass shortly.
	Lock func(context.Context) (unlock func(), err error)
	// Changes, when set, starts a pass whenever the host agent reports that it
	// rebuilt or restarted the node stack, so a kubelet drop-in rebuilt without
	// the managed provider gets it back at once rather than at the next
	// periodic pass.
	Changes Changes
}

// Changes reports changes to the node stack to the registry-auth controller.
// The host agent calls Notify after work that rebuilt or restarted the stack,
// such as a repave or a reboot. Notify never blocks, and notifications that
// arrive before the controller takes the last one coalesce.
type Changes chan struct{}

// NewChanges returns a Changes for Options.Changes.
func NewChanges() Changes {
	return make(Changes, 1)
}

// Notify reports that the node stack changed. It does nothing on a nil
// Changes.
func (c Changes) Notify() {
	select {
	case c <- struct{}{}:
	default:
	}
}

func (o Options) validate() error {
	switch {
	case o.Name == "":
		return errors.New("registry-auth controller requires a name")
	case o.NodeName == "":
		return errors.New("registry-auth controller requires the local Node name")
	case o.Active == nil:
		return errors.New("registry-auth controller requires an active node stack source")
	case o.StateDir == "":
		return errors.New("registry-auth controller requires a state directory")
	}

	return nil
}

// Run runs the registry-auth controller with restCfg until ctx ends, and returns
// an error only for invalid options. The controller runs in its own manager,
// which caches only the policy ConfigMap and the local Node, so a failure in it
// never stops the host agent. While the node may not read the policy, as in a
// cluster without Unbounded, Run checks again every accessRecheck, staggered
// across the fleet; if its manager stops, Run starts it again after
// errorRecheck.
func Run(ctx context.Context, restCfg *rest.Config, opts Options) error {
	if err := opts.validate(); err != nil {
		return err
	}

	if opts.Log == nil {
		opts.Log = slog.Default()
	}

	scheme := runtime.NewScheme()
	if err := corev1.AddToScheme(scheme); err != nil {
		return fmt.Errorf("build registry-auth scheme: %w", err)
	}

	probe, err := client.New(restCfg, client.Options{Scheme: scheme})
	if err != nil {
		return fmt.Errorf("create registry-auth client: %w", err)
	}

	for {
		if !waitForPolicyAccess(ctx, opts.Log, probe, staggered(accessRecheck, opts.NodeName), errorRecheck) {
			return nil
		}

		err := runManager(ctx, restCfg, scheme, opts)
		if ctx.Err() != nil {
			return nil
		}

		opts.Log.Error("registry-auth controller stopped; starting it again", "error", err, "after", errorRecheck)

		if !sleep(ctx, errorRecheck) {
			return nil
		}
	}
}

// waitForPolicyAccess blocks until the node may read the policy ConfigMap,
// reporting false when ctx ends first. A missing ConfigMap is readable: the
// operator publishes it later and the controller's watch sees it. A node denied
// access waits forbiddenWait between checks; other errors wait errorWait.
func waitForPolicyAccess(ctx context.Context, log *slog.Logger, c client.Reader, forbiddenWait, errorWait time.Duration) bool {
	logged := false

	for {
		err := c.Get(ctx, policyKey, &corev1.ConfigMap{})
		if err == nil || apierrors.IsNotFound(err) {
			return true
		}

		wait := errorWait
		if apierrors.IsForbidden(err) {
			wait = forbiddenWait
		}

		if !logged {
			log.Info("registry auth waits for read access to the published policy", "policy", policyKey, "error", err, "recheck", wait)

			logged = true
		}

		if !sleep(ctx, wait) {
			return false
		}
	}
}

// runManager runs the controller in a manager that caches only the policy
// ConfigMap and the local Node.
func runManager(ctx context.Context, restCfg *rest.Config, scheme *runtime.Scheme, opts Options) error {
	mgr, err := ctrl.NewManager(restCfg, manager.Options{
		Scheme:  scheme,
		Metrics: metricsserver.Options{BindAddress: "0"},
		// Run starts the controller again after a failure, under the same name.
		Controller: ctrlconfig.Controller{SkipNameValidation: ptr.To(true)},
		Cache: ctrlcache.Options{
			ByObject: map[client.Object]ctrlcache.ByObject{
				&corev1.ConfigMap{}: {
					Namespaces: map[string]ctrlcache.Config{policyKey.Namespace: {}},
					Field:      fields.OneTermEqualSelector("metadata.name", policyKey.Name),
				},
				&corev1.Node{}: {
					Field: fields.OneTermEqualSelector("metadata.name", opts.NodeName),
				},
			},
		},
	})
	if err != nil {
		return fmt.Errorf("create registry-auth manager: %w", err)
	}

	if err := setupWithManager(mgr, mgr.GetClient(), opts); err != nil {
		return err
	}

	return mgr.Start(ctx)
}

// setupWithManager registers the controller with mgr. It watches only the
// policy ConfigMap, reconciles once at start so a policy removed while the
// agent was down is undone, reconciles whenever the host agent reports a change
// to the node stack, and requeues itself to keep the node verified.
func setupWithManager(mgr ctrl.Manager, c client.Client, opts Options) error {
	executors := opts.Executors
	if executors == nil {
		executors = defaultExecutors()
	}

	r := &registryAuthReconciler{
		log:       opts.Log,
		nodeName:  opts.NodeName,
		policyKey: policyKey,
		active:    opts.Active,
		executors: executors,
		client:    c,
		stateDir:  opts.StateDir,
		ready:     opts.Ready,

		kubeletSettle: kubeletSettle,
	}

	return ctrl.NewControllerManagedBy(mgr).
		Named(opts.Name).
		For(&corev1.ConfigMap{}, builder.WithPredicates(policyPredicate())).
		WatchesRawSource(passTriggers(opts.Changes)).
		Complete(&registryAuthControllerAdapter{r: r, lock: opts.Lock})
}

// passTriggers queues a pass when the controller starts and after every change
// the host agent reports, until the controller stops. A change reported while
// no controller runs, such as between manager restarts, waits in changes for
// the next one.
func passTriggers(changes Changes) source.Source {
	return source.Func(func(ctx context.Context, q workqueue.TypedRateLimitingInterface[reconcile.Request]) error {
		q.Add(reconcile.Request{NamespacedName: policyKey})

		if changes == nil {
			return nil
		}

		go func() {
			for {
				select {
				case <-ctx.Done():
					return
				case <-changes:
					q.Add(reconcile.Request{NamespacedName: policyKey})
				}
			}
		}()

		return nil
	})
}

// staggered spreads a fleet's periodic checks: interval scaled into
// [3/4, 5/4) of itself by a stable hash of the node name.
func staggered(interval time.Duration, nodeName string) time.Duration {
	h := fnv.New64a()
	_, _ = h.Write([]byte(nodeName))

	return interval*3/4 + time.Duration(h.Sum64()%uint64(interval/2))
}

func sleep(ctx context.Context, d time.Duration) bool {
	t := time.NewTimer(d)
	defer t.Stop()

	select {
	case <-ctx.Done():
		return false
	case <-t.C:
		return true
	}
}

// modeOf is the mode the active slot runs in. An unset mode is the default
// mode.
func modeOf(active *Active) isolation.Mode {
	if active.Mode == "" {
		return isolation.DefaultMode
	}

	return active.Mode
}
