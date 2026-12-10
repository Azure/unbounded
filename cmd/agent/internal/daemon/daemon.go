// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"log/slog"
	"path/filepath"
	"strings"
	"sync/atomic"
	"time"

	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/rest"
	"k8s.io/client-go/util/retry"
	"sigs.k8s.io/controller-runtime/pkg/client"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	netv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/agent/internal/installstate"
	"github.com/Azure/unbounded/internal/bootstraptoken"
	"github.com/Azure/unbounded/internal/provision"
	"github.com/Azure/unbounded/pkg/agent/config"
	daemon "github.com/Azure/unbounded/pkg/agent/daemon"
	"github.com/Azure/unbounded/pkg/agent/daemoncred"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
)

const (
	daemonControllerCertificateName = "unbounded-agent-daemon-controller"
	daemonControllerGroup           = "unbounded-agent-daemons"
	daemonControllerCertWaitTimeout = 2 * time.Minute

	// installationLockWaitTimeout bounds how long daemon startup waits for the
	// launching bootstrap or activation to release installation ownership.
	installationLockWaitTimeout = 30 * time.Second

	// DeferredExitCode is returned when the daemon has no work because an
	// installation owns the host. It is not a failure, and the daemon unit
	// names it in both SuccessExitStatus and RestartPreventExitStatus so
	// systemd leaves the unit inactive instead of restarting it, exhausting the
	// start limit, and running OnFailure recovery. Those two directives and this
	// constant have to agree; TestDaemonUnitDeclaresDeferredExitCode pins that.
	//
	// 69 is EX_UNAVAILABLE: the service is correct but cannot run yet.
	DeferredExitCode = 69
)

// ErrDeferred reports that the daemon cannot run because an installation owns
// the host, and that this is expected rather than a fault. The command layer
// turns it into DeferredExitCode without printing an error.
//
// Run wraps it with context, so callers must test with errors.Is.
var ErrDeferred = errors.New("daemon deferred until installation completes")

// ErrRestartRequested reports that the daemon stopped so it can be started
// again: it staged an AgentUpgrade, or moved its files to the host root, and the
// unit now runs a different binary or a different path. The command layer
// re-executes the binary the unit runs in the same process. If it cannot, it
// exits 0, and the unit's Restart=always starts the daemon again after
// RestartSec.
//
// The daemon does not ask systemd to restart it. A systemctl it runs is in the
// daemon's cgroup, and stopping the daemon kills everything in that cgroup.
// When the kill lands before systemctl exits, the daemon sees a failed command
// for a restart already under way. Re-executing or exiting leaves nothing to
// kill.
var ErrRestartRequested = errors.New("daemon stopping to be restarted")

// kubeClientFunc constructs a controller-runtime client from a rest.Config.
// The production implementation is client.NewWithWatch; tests can supply a fake.
type kubeClientFunc func(cfg *rest.Config, opts client.Options) (client.WithWatch, error)

// runOptions configures daemon runtime behavior.
type runOptions struct {
	installation *installstate.Store
	NodeFacts    daemon.NodeFactsOptions

	// DaemonCredentialDir stores the daemon-controller client certificate and key.
	// When empty, the default path under the agent config directory is used.
	DaemonCredentialDir string

	// NewClient constructs controller-runtime clients. Defaults to client.NewWithWatch.
	NewClient kubeClientFunc

	// NodeOperator performs host-local node operations. Run sets it to the
	// dispatcher over the mode operators it is given; it is required.
	NodeOperator nodeOperator

	// Migration is where isolation mode changes live on the host. Nil is the
	// real host.
	Migration *migrationEnv

	// Backends is the backend of every isolation mode this agent can operate.
	// The registry-auth reconciler uses it to reach the active node stack
	// (Exec/Status/Logs) for verification and bounded restart.
	Backends ModeBackends
}

func (o *runOptions) validate() error {
	if o == nil {
		return fmt.Errorf("run options are required")
	}

	if o.NewClient == nil {
		o.NewClient = client.NewWithWatch
	}

	if o.NodeOperator == nil {
		return errors.New("run options need a node operator")
	}

	if o.installation == nil {
		o.installation = installstate.DefaultStore()
	}

	if o.Migration == nil {
		o.Migration = &migrationEnv{}
	}

	if o.DaemonCredentialDir == "" {
		o.DaemonCredentialDir = filepath.Join(goalstates.AgentConfigDir, "daemon-controller")
	}

	return nil
}

// RunOptions configures the daemon's isolation modes and Node facts reporting.
type RunOptions struct {
	// Modes dispatches lifecycle operations for the active worker's isolation mode.
	Modes ModeOperators
	// Backends supplies the isolation runtimes used for host-local operations.
	Backends ModeBackends
	// NodeFacts supplies the running binary's identity and reporting cadence.
	NodeFacts daemon.NodeFactsOptions
}

// Run discovers the active node, builds a Kubernetes client, registers the
// Machine CR if needed, and blocks until the context is canceled.
func Run(ctx context.Context, log *slog.Logger, opts RunOptions) error {
	// After an AgentUpgrade from a release that predates the host root, this is
	// the first time the new agent runs on the host.
	if err := MigrateHostRoot(log); err != nil {
		return err
	}

	return run(ctx, log, runOptions{
		NodeOperator: newDispatchOperator(newHostOperator(opts.Backends), opts.Modes),
		NodeFacts:    opts.NodeFacts,
		Backends:     opts.Backends,
	})
}

// run is the inner loop. Tests can override external dependencies through opts.
func run(ctx context.Context, log *slog.Logger, opts runOptions) error {
	runOpts := &opts
	if err := runOpts.validate(); err != nil {
		return err
	}

	// Discovery and migration share ownership. Read once after the launcher
	// releases its lock rather than mutating a previously discovered snapshot.
	active, settled, err := discoverAndMigrate(ctx, log, runOpts.installation, runOpts.NodeOperator, runOpts.Migration)
	if err != nil {
		return fmt.Errorf("find active machine: %w", err)
	}

	log.Info(
		"daemon starting",
		"machine_cr", active.Config.MachineName,
		"nspawn_machine", active.Name,
		"applied_version", active.Config.Cluster.Version,
	)

	controllerCfg, stopControllerCreds, err := daemonControllerCredentials(ctx, log, active.Config, runOpts)
	if err != nil {
		return fmt.Errorf("build daemon controller credentials: %w", err)
	}
	defer stopControllerCreds()

	kubeClient, err := runOpts.NewClient(controllerCfg, client.Options{Scheme: newScheme()})
	if err != nil {
		return fmt.Errorf("build kube client: %w", err)
	}

	log.Info(
		"daemon controller kube client ready",
		"api_server", active.Config.Kubelet.ApiServer,
	)

	// Ensure a Machine CR exists before blocking. In dynamic environments
	// (manual-bootstrap, cloud-init) a Machine CR may not have been
	// pre-created by machina.
	if err := registerMachine(ctx, log, kubeClient, active.Config); err != nil {
		return fmt.Errorf("register machine: %w", err)
	}

	// The mode changes discovery resolved are reported now that there is a
	// client, and their journals cleared once reported.
	handoff := &handoffState{}
	if reportStartupIsolationChanges(ctx, log, kubeClient, runOpts, active.Config.MachineName, settled).handedOff {
		handoff.set()
	}

	if err := publishAndClearAgentUpgradeSignals(ctx, log, kubeClient); err != nil {
		log.Warn("failed to publish and clear AgentUpgrade daemon signals", "error", err)
	}

	// Ask once, with the uncached client, before the manager builds its cache:
	// when the API server accepts spec.machineRef selection, the cache and
	// every live list are narrowed to this machine's operations, so the
	// traffic to one agent stays independent of the size of the fleet.
	machineRefSelectable, err := daemon.MachineRefSelectable(ctx, kubeClient, active.Config.MachineName)
	if err != nil {
		return fmt.Errorf("check MachineOperation spec.machineRef selection: %w", err)
	}

	if !machineRefSelectable {
		log.Warn("the API server does not support selecting MachineOperations by spec.machineRef; the agent is watching all of them, which does not scale")
	}

	rebootHandler, err := daemon.NewHostSoftRebootHandler(
		kubeClient,
		kubeClient,
		log,
		hostSoftRebootTarget{machineName: active.Config.MachineName},
		runOpts.NodeOperator,
		&atomic.Bool{},
		machineRefSelectable,
	)
	if err == nil {
		err = rebootHandler.PublishStartup(ctx)
	}

	if err != nil {
		log.Warn("failed to report HostSoftReboot operations", "error", err)
	}

	// After the upgrade is reported, so a move never runs before this binary
	// has shown it can start, and so the signal it waits for is gone.
	if reconcileHostRootUnderLock(ctx, log, runOpts.installation, runOpts.NodeOperator, active) {
		// The units now name the moved files. The daemon that starts in this
		// one's place runs from them, and runs the controller.
		return ErrRestartRequested
	}

	return runController(
		ctx, log, controllerCfg,
		active.Config.MachineName, active.Config.NodeName,
		runOpts.NodeOperator, runOpts.installation, handoff,
		machineRefSelectable, runOpts.NodeFacts, runOpts.Backends,
	)
}

// discoverAndMigrate finds the active node under installation ownership and
// brings its lifecycle files up to date. A mode change a previous daemon left
// unfinished is resolved first, on the host alone: an interrupted in-place
// change is resumed or rolled back before anything reads which slot is active,
// and before the daemon needs credentials or the API server, so a node is
// never left half changed because the cluster cannot be reached. What it
// resolved is returned for reporting once the daemon has a client.
func discoverAndMigrate(
	ctx context.Context,
	log *slog.Logger,
	store *installstate.Store,
	operator nodeOperator,
	migration *migrationEnv,
) (*ActiveMachine, []settledJournal, error) {
	waitCtx, cancel := context.WithTimeout(ctx, installationLockWaitTimeout)
	defer cancel()

	for {
		lock, err := store.AcquireMutationLock()
		if err == nil {
			defer releaseInstallationLock(log, lock)

			settled := migration.resolveJournals(ctx, log)

			active, err := operator.FindActiveMachine(log)
			if err != nil {
				return nil, nil, err
			}

			if err := operator.EnsureLifecycleMigration(ctx, log, active); err != nil {
				return nil, nil, err
			}

			return active, settled, nil
		}

		// An installation owns this host and has not finished. Nothing here can
		// finish it: only a bootstrap run can, and that run starts the daemon
		// when it succeeds. Stand down rather than fail.
		if errors.Is(err, installstate.ErrInstallationInProgress) {
			log.Warn("installation has not finished; daemon is standing down until bootstrap completes", "error", err)

			return nil, nil, ErrDeferred
		}

		if !errors.Is(err, installstate.ErrLockHeld) {
			return nil, nil, err
		}

		select {
		case <-waitCtx.Done():
			// A bootstrap is holding ownership for longer than a normal handoff.
			// It starts the daemon again when it finishes, so waiting longer
			// buys nothing and exiting as a failure would look like a crash.
			log.Warn(
				"bootstrap still holds installation ownership; daemon is standing down until it completes",
				"waited", installationLockWaitTimeout,
			)

			return nil, nil, ErrDeferred
		case <-time.After(250 * time.Millisecond):
		}
	}
}

func daemonControllerCredentials(
	ctx context.Context,
	log *slog.Logger,
	agentCfg *provision.AgentConfig,
	runOpts *runOptions,
) (*rest.Config, context.CancelFunc, error) {
	// Build bootstrap credentials from the applied config. These are used only
	// to obtain the daemon-controller certificate.
	bootstrapCfg, err := buildBootstrapRESTConfig(agentCfg)
	if err != nil {
		return nil, nil, fmt.Errorf("build bootstrap rest config: %w", err)
	}

	opts := daemoncred.ControllerCertificateOptions{
		Name:          daemonControllerCertificateName,
		SignerName:    daemoncred.DefaultControllerCertificateSignerName,
		DaemonGroup:   daemonControllerGroup,
		CredentialDir: runOpts.DaemonCredentialDir,
		WaitTimeout:   daemonControllerCertWaitTimeout,
	}

	provider, err := daemoncred.NewRESTConfigProvider(ctx, bootstrapCfg, agentCfg.NodeName, opts)
	if err != nil {
		return nil, nil, fmt.Errorf("issue daemon controller certificate: %w", err)
	}

	log.Info("daemon controller certificate ready", "credentialDir", runOpts.DaemonCredentialDir)

	providerCtx, stopProvider := context.WithCancel(ctx)
	go provider.Run(providerCtx)

	return provider.RESTConfig(), stopProvider, nil
}

// buildBootstrapRESTConfig builds a Kubernetes REST config from the applied agent
// config. It authenticates with the bootstrap token and trusts the cluster CA
// certificate embedded in the config.
//
// This avoids reading kubeconfig files from inside the nspawn machine, which
// contain nspawn-internal paths that do not resolve on the host filesystem.
func buildBootstrapRESTConfig(cfg *provision.AgentConfig) (*rest.Config, error) {
	if cfg.Kubelet.ApiServer == "" {
		return nil, fmt.Errorf("applied config has no API server URL")
	}

	if cfg.Cluster.CaCertBase64 == "" {
		return nil, fmt.Errorf("applied config has no CA certificate")
	}

	caData, err := base64.StdEncoding.DecodeString(cfg.Cluster.CaCertBase64)
	if err != nil {
		return nil, fmt.Errorf("decode CA certificate: %w", err)
	}

	if cfg.Kubelet.Auth.BootstrapToken == "" {
		return nil, fmt.Errorf("applied config has no bootstrap token")
	}

	restCfg := &rest.Config{
		Host:        cfg.Kubelet.ApiServer,
		BearerToken: cfg.Kubelet.Auth.BootstrapToken,
		TLSClientConfig: rest.TLSClientConfig{
			CAData: caData,
		},
	}

	return restCfg, nil
}

// registerMachine ensures a Machine CR exists for this node. If the CR
// already exists, it is left untouched. Otherwise, a minimal CR is created
// from the applied config. This supports dynamic environments where a
// Machine CR may not have been pre-created by machina.
func registerMachine(ctx context.Context, log *slog.Logger, c client.Client, cfg *provision.AgentConfig) error {
	machineName := cfg.MachineName

	token := cfg.Kubelet.Auth.BootstrapToken
	if token == "" {
		log.Info("bootstrap token not set, skipping Machine CR registration")
		return nil
	}

	var machine v1alpha3.Machine
	if err := c.Get(ctx, client.ObjectKey{Name: machineName}, &machine); err == nil {
		log.Info(
			"Machine CR already exists, skipping registration",
			slog.String("machine", machineName),
			slog.String("machineID", string(machine.UID)),
		)

		return reportMachineObservations(ctx, log, c, cfg)
	} else if apimeta.IsNoMatchError(err) {
		return fmt.Errorf("machine CRD is not installed (machina not deployed?): %w", err)
	} else if !apierrors.IsNotFound(err) {
		return fmt.Errorf("get Machine CR %q: %w", machineName, err)
	}

	// An allocation host's Machine is created for its allocation by the
	// cluster. A Machine the agent created would carry no allocationRef and
	// could never authorize this host, so the agent leaves it absent and every
	// node start refuses.
	if uid, backed := AllocationUID(cfg); backed {
		log.Warn(
			"Machine CR not found; an allocation host does not register its Machine",
			slog.String("machine", machineName),
			slog.String("allocation_uid", uid),
		)

		return nil
	}

	// Machine CR does not exist; create a minimal one.
	log.Info("Machine CR not found, creating", slog.String("machine", machineName))

	machine = buildMachineCR(cfg)
	if err := c.Create(ctx, &machine); apierrors.IsAlreadyExists(err) {
		log.Info("Machine CR was created by another client", slog.String("machine", machineName))
		return reportMachineObservations(ctx, log, c, cfg)
	} else if err != nil {
		return fmt.Errorf("create Machine CR %q: %w", machineName, err)
	}

	log.Info(
		"Machine CR created",
		slog.String("machine", machineName),
		slog.String("machineID", string(machine.UID)),
	)

	return reportMachineObservations(ctx, log, c, cfg)
}

// Report only explicit installation observations, using existing status
// permissions and optimistic locking without changing desired replacement spec.
func reportProvisioningFormat(ctx context.Context, c client.Client, cfg *provision.AgentConfig) error {
	var format v1alpha3.ProvisioningFormat

	switch strings.TrimSpace(cfg.ProvisioningFormat) {
	case "":
		return nil
	case config.ProvisioningFormatCloudInit:
		format = v1alpha3.ProvisioningFormatCloudInit
	case config.ProvisioningFormatIgnition:
		format = v1alpha3.ProvisioningFormatIgnition
	default:
		return config.ValidateProvisioningFormat(cfg.ProvisioningFormat)
	}

	return retry.RetryOnConflict(retry.DefaultRetry, func() error {
		var machine v1alpha3.Machine
		if err := c.Get(ctx, client.ObjectKey{Name: cfg.MachineName}, &machine); err != nil {
			return err
		}

		if machine.Status.ObservedProvisioningFormat == format {
			return nil
		}

		before := machine.DeepCopy()
		machine.Status.ObservedProvisioningFormat = format

		return c.Status().Patch(ctx, &machine, client.MergeFromWithOptions(before, client.MergeFromWithOptimisticLock{}))
	})
}

// buildMachineCR constructs a minimal Machine CR from the applied config.
func buildMachineCR(cfg *provision.AgentConfig) v1alpha3.Machine {
	tokenID := cfg.Kubelet.Auth.BootstrapToken
	if i := strings.IndexByte(tokenID, '.'); i >= 0 {
		tokenID = tokenID[:i]
	}

	machine := v1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{
			Name:   cfg.MachineName,
			Labels: machineSiteLabels(cfg.Kubelet.Labels),
		},
		Spec: v1alpha3.MachineSpec{
			Kubernetes: &v1alpha3.KubernetesSpec{
				BootstrapTokenRef: &v1alpha3.LocalObjectReference{
					Name: bootstraptoken.SecretName(tokenID),
				},
				NodeLabels:         cfg.Kubelet.Labels,
				RegisterWithTaints: cfg.Kubelet.RegisterWithTaints,
			},
			// The agent registers a Machine nobody created. Its spec says the
			// mode the agent runs, or IsolationDrift would be True from the
			// first reconcile. This create is the only time the agent writes
			// spec.isolation; it never writes the spec of an existing Machine.
			Isolation: v1alpha3.IsolationMode(cfg.Isolation),
		},
	}

	return machine
}

func machineSiteLabels(labels map[string]string) map[string]string {
	for _, key := range []string{v1alpha3.MachineSiteLabelKey, netv1alpha1.SiteLabelKey} {
		if value := strings.TrimSpace(labels[key]); value != "" {
			return map[string]string{v1alpha3.MachineSiteLabelKey: value}
		}
	}

	return nil
}
