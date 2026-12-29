// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package registryauth

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/types"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/predicate"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	authpolicy "github.com/Azure/unbounded/internal/registryauth"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/isolation"
)

// registryAuthRequeue is how often the registry-auth reconciler re-runs when
// nothing needs to change. It re-verifies the kubelet's active flags and keeps
// the reported condition fresh; a bounded restart only happens when the desired
// policy actually changed.
const registryAuthRequeue = 5 * time.Minute

// registryAuth restart budget: the agent retries a failed kubelet restart a
// bounded number of times with exponential backoff before giving up and
// reporting the failure. The budget is charged before the disruptive restart,
// so a restart that cannot verify its result still counts.
const (
	registryAuthMaxAttempts   = 3
	registryAuthBaseBackoff   = 2 * time.Minute
	registryAuthMaxBackoff    = 30 * time.Minute
	registryAuthBackoffFactor = 2
)

// registryAuthBudgetPath is where the agent persists the per-slot restart
// budget under dir. It survives agent restarts, so a host that reboots does not
// get a fresh budget for a still-failing policy.
func registryAuthBudgetPath(dir, slot string) string {
	return filepath.Join(dir, "registry-auth-restart-"+slot+".json")
}

// registryAuthBudget is the persisted bounded-restart state for one slot.
type registryAuthBudget struct {
	// PolicyHash identifies the policy the budget is charged against. A change
	// to the desired policy resets the budget so the new policy gets a full
	// set of attempts.
	PolicyHash string `json:"policyHash"`
	// Attempts is how many disruptive restarts have been charged.
	Attempts int `json:"attempts"`
	// LastAttempt is when the last restart was charged. It drives the backoff.
	LastAttempt time.Time `json:"lastAttempt"`
	// FirstSeen is when this node first saw the policy, by its own clock. It
	// bounds the wait for the node's restart turn.
	FirstSeen time.Time `json:"firstSeen,omitzero"`
	// ChargedPID is the kubelet's MainPID when the last restart was charged, so
	// a later pass can tell whether the kubelet has restarted since.
	ChargedPID int `json:"chargedPID,omitempty"`
}

// registryAuthReconciler configures the kubelet's image credential provider per
// the policy the operator publishes in the policy ConfigMap, verifies the
// kubelet actually picked up the flags, restarts the kubelet (bounded, at this
// node's turn in the fleet's restart window) when the policy changes, and
// reports the outcome in labels on the local Node.
type registryAuthReconciler struct {
	log       *slog.Logger
	nodeName  string
	policyKey types.NamespacedName

	// active returns the currently active node slot and its applied
	// configuration.
	active func(*slog.Logger) (*Active, error)
	// executors runs commands in the node stack of every isolation mode the
	// host agent can operate.
	executors Executors
	// client reads the policy ConfigMap and the local Node, and patches the
	// Node's registry-auth labels.
	client client.Client
	// stateDir holds the per-slot restart budget and pending-work ledgers.
	stateDir string
	// ready gates host mutation; nil means always ready.
	ready func() bool
	// nodeStart resolves the node-stack goal state of the active slot. Nil
	// uses registryAuthNodeStart.
	nodeStart func(*slog.Logger, *Active) (*goalstates.MachineGoalState, error)
	// ensureProvider places the verified provider binary in the node stack.
	// Nil uses ensureACRProviderBinary.
	ensureProvider func(context.Context, *slog.Logger, *Active, *goalstates.MachineGoalState) error
	// kubeletSettle is how long a restarted kubelet must keep running, with the
	// same process and no restarts, to count as healthy.
	kubeletSettle time.Duration
	// kubeletStart bounds how long a restarted kubelet may take to run. Zero
	// uses kubeletStartTimeout.
	kubeletStart time.Duration
}

// registryAuthActivePolicy is the published policy as this node applies it.
// active is true when a managed provider should be configured; policy and
// policyHash are set only then.
type registryAuthActivePolicy struct {
	active     bool
	policy     authpolicy.Config
	policyHash string
	// policyID names the policy in the Node's registry-auth labels.
	policyID string
	// restartAt is when this node may first restart its kubelet for the
	// policy.
	restartAt time.Time
	// turnOffset is restartAt's offset into the restart window.
	turnOffset time.Duration
}

// unreadablePolicyError reports a publication this agent cannot apply, such as
// one with fields it does not know.
type unreadablePolicyError struct {
	policyID string
	err      error
}

func (e *unreadablePolicyError) Error() string { return e.err.Error() }
func (e *unreadablePolicyError) Unwrap() error { return e.err }

// desiredRegistryAuth reads the published policy. A missing policy ConfigMap is
// the external policy.
func (r *registryAuthReconciler) desiredRegistryAuth(ctx context.Context) (registryAuthActivePolicy, error) {
	var cm corev1.ConfigMap

	err := r.client.Get(ctx, r.policyKey, &cm)
	if apierrors.IsNotFound(err) {
		return desiredFromPublication(authpolicy.Publication{Policy: authpolicy.Config{Mode: authpolicy.ExternalMode}}, r.nodeName), nil
	}

	if err != nil {
		return registryAuthActivePolicy{}, fmt.Errorf("get policy ConfigMap %s: %w", r.policyKey, err)
	}

	pub, err := authpolicy.ParsePublication(cm.Data[authpolicy.PolicyKey])
	if err != nil {
		return registryAuthActivePolicy{}, &unreadablePolicyError{policyID: authpolicy.PublishedPolicyID(cm.Data[authpolicy.PolicyKey]), err: err}
	}

	return desiredFromPublication(pub, r.nodeName), nil
}

func desiredFromPublication(pub authpolicy.Publication, nodeName string) registryAuthActivePolicy {
	id := pub.PolicyID
	if id == "" {
		id = pub.Policy.PolicyID()
	}

	restartAt := pub.RestartAt(nodeName)
	p := registryAuthActivePolicy{policyID: id, restartAt: restartAt, turnOffset: restartAt.Sub(pub.PublishedAt)}

	if pub.Policy.Mode != authpolicy.IdentityBindingMode {
		return p
	}

	p.active = true
	p.policy = pub.Policy
	p.policyHash = registryAuthPolicyHash(pub.Policy)

	return p
}

// ReconcileRegistryAuth brings the kubelet's credential provider to the
// published policy and reports the result in labels on the local Node.
func (r *registryAuthReconciler) ReconcileRegistryAuth(ctx context.Context) (reconcile.Result, error) {
	if r.ready != nil && !r.ready() {
		return reconcile.Result{RequeueAfter: registryAuthNotReadyRequeue}, nil
	}

	// The operator validates the policy before publishing it, so an error here
	// is a read failure, a damaged publication, or one from a newer operator
	// that this agent does not understand. The node is left as it is.
	desired, err := r.desiredRegistryAuth(ctx)

	var unreadable *unreadablePolicyError
	if errors.As(err, &unreadable) && unreadable.policyID != "" {
		return r.reportRetry(ctx, registryAuthActivePolicy{policyID: unreadable.policyID}, authpolicy.StateFailed, "PolicyUnreadable",
			"this node agent cannot apply the published policy, so it may need an upgrade: "+err.Error(), registryAuthRequeue)
	}

	if err != nil {
		return reconcile.Result{}, err
	}

	var node corev1.Node
	if err := r.client.Get(ctx, client.ObjectKey{Name: r.nodeName}, &node); err != nil {
		return reconcile.Result{}, fmt.Errorf("get Node %s: %w", r.nodeName, err)
	}

	// The operator grants the token audience to, and counts, only the nodes
	// that match the policy's node selector. Any other node runs the external
	// policy, which also undoes a managed provider it no longer qualifies for.
	if desired.active && !authpolicy.EligibleNode(node.Labels) {
		desired = registryAuthActivePolicy{policyID: authpolicy.ExternalPolicyID, restartAt: desired.restartAt, turnOffset: desired.turnOffset}
	}

	active, err := r.active(r.log)
	if err != nil {
		return reconcile.Result{}, fmt.Errorf("find active machine: %w", err)
	}

	// Resolve the mode-aware node-stack goal state for the active slot. This
	// re-probes the host for the machine's layout, which is cheap and
	// idempotent, and points at the same root the running node uses in every
	// isolation mode. The offline bundle is not resolved here; the provider
	// download resolves it lazily only when a download is actually needed.
	resolve := r.nodeStart
	if resolve == nil {
		resolve = registryAuthNodeStart
	}

	gs, err := resolve(r.log, active)
	if err != nil {
		return reconcile.Result{}, err
	}

	// A slot that is not active is reprovisioned before it runs again, so its
	// restart records describe a node stack that no longer exists.
	if err := forgetInactiveSlots(r.stateDir, active.Name); err != nil {
		r.log.Warn("remove registry-auth records of inactive slots failed", "error", err)
	}

	budget, err := r.loadBudget(active.Name, desired)
	if err != nil {
		return reconcile.Result{}, err
	}

	// A restart for this policy already failed. A kubelet started since that
	// restart was charged that runs the policy, for example because the restart
	// only verified late, has converged. A kubelet that is not running, such as
	// one rejecting the provider while an earlier rollback was interrupted, has
	// the provider rolled back first. Otherwise the node waits out the backoff,
	// or stops once the budget is spent, without touching the files the kubelet
	// reads.
	if budget.Attempts > 0 {
		if r.runsPolicySince(ctx, active, desired, budget) {
			return r.converged(ctx, active, gs, desired)
		}

		if desired.active && !r.kubeletRunning(ctx, active) {
			if err := r.rollbackProvider(ctx, active, gs); err != nil {
				r.log.Warn("roll back the managed credential provider failed", "error", err)
			}
		}

		if err := checkRestartBudget(budget); err != nil {
			if isBudgetExhausted(err) && desired.active {
				if err := r.rollbackProvider(ctx, active, gs); err != nil {
					r.log.Warn("roll back the managed credential provider failed", "error", err)
				}
			}

			state, reason, message, after := registryAuthFailureOutcome(err)

			return r.reportRetry(ctx, desired, state, reason, message, after)
		}
	}

	if desired.active {
		if err := r.checkKubeletSupport(ctx, active, gs.NodeStart.Root(), &node); err != nil {
			return r.reportUnsupported(ctx, active, gs, desired, err)
		}
	}

	// The durable work to do for this policy: whether the kubelet still has to
	// restart to run it. It is tracked apart from the bytes on disk, so a pass
	// that wrote the files and then crashed, or whose restart failed, still
	// restarts on the next pass. It is cleared only when the kubelet is
	// verified running the policy.
	pending, err := r.pendingWork(ctx, active, gs, desired)
	if err != nil {
		// A placement or reload failure is reported and retried on the normal
		// requeue.
		return r.reportRetry(ctx, desired, authpolicy.StatePending, "ApplyFailed", err.Error(), registryAuthRequeue)
	}

	if pending.restart {
		if wait := restartTurnWait(desired, budget); wait > 0 {
			// Waiting for this node's turn in the fleet's restart window is not
			// worth a Node write on every node. Under the external policy a node
			// without labels would read as converged, so it reports the wait.
			if !desired.active {
				return r.reportRetry(ctx, desired, authpolicy.StatePending, "WaitingForTurn",
					"the kubelet restarts to remove the credential provider at this node's turn in the restart window", wait)
			}

			return reconcile.Result{RequeueAfter: wait}, nil
		}

		r.withdrawConfigured(ctx, desired)

		if err := r.boundedRestartKubelet(ctx, active, gs, desired); err != nil {
			// The restart, or the kubelet after it, failed. The budget already
			// recorded the charge; report the reason and retry after the
			// backoff. Exhaustion alone never reports the node healthy.
			state, reason, message, after := registryAuthFailureOutcome(err)

			return r.reportRetry(ctx, desired, state, reason, message, after)
		}
	}

	// The policy is applied, or there is nothing to apply. Verify the kubelet
	// runs the expected flags before reporting the node healthy.
	verified, err := r.verifyKubelet(ctx, active, desired)
	if err != nil {
		return r.reportRetry(ctx, desired, authpolicy.StatePending, "VerifyFailed", err.Error(), registryAuthRequeue)
	}

	if !verified {
		// The files are current but the kubelet does not run them, for example
		// because something restarted it from older files or its own ledger was
		// lost. A restart is owed, so the next pass makes one, within budget.
		if !pending.restart {
			if err := r.savePending(active.Name, true); err != nil {
				return reconcile.Result{}, fmt.Errorf("record registry-auth restart owed for %s: %w", active.Name, err)
			}
		}

		return r.reportRetry(ctx, desired, authpolicy.StatePending, "VerificationFailed",
			"kubelet is not running the expected image credential provider flags", registryAuthBusyRequeue)
	}

	return r.converged(ctx, active, gs, desired)
}

// converged records that the kubelet runs the policy and reports it. A failed
// ledger write is reported rather than producing a healthy success, since a
// stale record could owe the node a restart later.
func (r *registryAuthReconciler) converged(ctx context.Context, active *Active, gs *goalstates.MachineGoalState, desired registryAuthActivePolicy) (reconcile.Result, error) {
	if err := r.savePending(active.Name, false); err != nil {
		result, reportErr := r.reportRetry(ctx, desired, authpolicy.StatePending, "LedgerWriteFailed",
			"verified registry-auth ledger could not be durably recorded", registryAuthRequeue)

		return result, errors.Join(fmt.Errorf("clear registry-auth pending work: %w", err), reportErr)
	}

	if err := r.resetBudget(active.Name, desired.policyHash); err != nil {
		result, reportErr := r.reportRetry(ctx, desired, authpolicy.StatePending, "BudgetResetFailed",
			"registry-auth restart budget could not be durably reset", registryAuthRequeue)

		return result, errors.Join(fmt.Errorf("reset registry-auth budget: %w", err), reportErr)
	}

	if !desired.active {
		// The running kubelet is verified not to use the managed provider, so
		// the token proxy CA it read can go. This runs after the ledgers are
		// cleared, so a failure here never owes a kubelet restart.
		if err := releaseProxyCA(gs.NodeStart.Root()); err != nil {
			return r.reportRetry(ctx, desired, authpolicy.StatePending, "ApplyFailed",
				fmt.Sprintf("remove token proxy CA: %v", err), registryAuthRequeue)
		}

		// A node without registry-auth labels has nothing to undo. Removing
		// them, rather than recording External, keeps a node that never ran a
		// managed policy free of Node writes.
		if err := r.writeNodeStatus(ctx, nil, ""); err != nil {
			return reconcile.Result{}, err
		}

		return reconcile.Result{RequeueAfter: registryAuthRequeue}, nil
	}

	if err := r.writeNodeStatus(ctx, statusLabels(desired.policyID, authpolicy.StateConfigured), ""); err != nil {
		return reconcile.Result{}, err
	}

	return reconcile.Result{RequeueAfter: registryAuthRequeue}, nil
}

// runsPolicySince reports whether a kubelet started after the budget's last
// charged restart runs the policy and stays running. Every managed policy sets
// the same flags, and the kubelet reads the provider config only at startup,
// so only a kubelet started since the new config was written runs it.
func (r *registryAuthReconciler) runsPolicySince(ctx context.Context, active *Active, desired registryAuthActivePolicy, budget *registryAuthBudget) bool {
	backend, err := r.backendFor(active)
	if err != nil {
		return false
	}

	state, err := registryAuthUnitState(ctx, backend, active, registryAuthKubeletUnitName(modeOf(active)))
	if err != nil || !state.running() || state.mainPID == budget.ChargedPID {
		return false
	}

	verified, err := r.verifyKubelet(ctx, active, desired)
	if err != nil || !verified {
		return false
	}

	return r.kubeletStaysRunning(ctx, active) == nil
}

// kubeletRunning reports whether the kubelet unit runs. A failed read counts
// as running, so it never triggers a rollback on its own.
func (r *registryAuthReconciler) kubeletRunning(ctx context.Context, active *Active) bool {
	backend, err := r.backendFor(active)
	if err != nil {
		return true
	}

	state, err := registryAuthUnitState(ctx, backend, active, registryAuthKubeletUnitName(modeOf(active)))

	return err != nil || state.running()
}

// reportUnsupported reports why this node cannot run the managed provider. A
// node whose kubelet cannot run it keeps it off the kubelet, so a later restart
// never starts a kubelet that rejects its own configuration.
func (r *registryAuthReconciler) reportUnsupported(ctx context.Context, active *Active, gs *goalstates.MachineGoalState, desired registryAuthActivePolicy, err error) (reconcile.Result, error) {
	var unsupported *kubeletUnsupportedError
	if !errors.As(err, &unsupported) {
		return r.reportRetry(ctx, desired, authpolicy.StatePending, "KubeletCheckFailed", err.Error(), registryAuthRequeue)
	}

	if rollbackErr := r.rollbackProvider(ctx, active, gs); rollbackErr != nil {
		r.log.Warn("roll back the managed credential provider failed", "error", rollbackErr)
	}

	return r.reportRetry(ctx, desired, authpolicy.StateFailed, "KubeletUnsupported", err.Error(), registryAuthRequeue)
}

// rollbackProvider removes the managed provider flags from the kubelet
// drop-in and, when that changed it, restarts the kubelet without them. The
// restart is not charged to the budget: it returns the node to the
// configuration it ran before.
func (r *registryAuthReconciler) rollbackProvider(ctx context.Context, active *Active, gs *goalstates.MachineGoalState) error {
	changed, err := applyProviderToNodeConfig(gs.NodeStart.Root(), modeOf(active), active, gs, nil)
	if err != nil || !changed {
		return err
	}

	if err := r.reloadKubeletUnit(ctx, active); err != nil {
		return err
	}

	return r.restartKubelet(ctx, active)
}

// reportRetry records a Pending or Failed state for the policy on the local
// Node and schedules the next pass. A failed write is only logged: the next
// pass writes it again.
func (r *registryAuthReconciler) reportRetry(ctx context.Context, desired registryAuthActivePolicy, state authpolicy.State, reason, message string, after time.Duration) (reconcile.Result, error) {
	if err := r.writeNodeStatus(ctx, statusLabels(desired.policyID, state), reason+": "+message); err != nil {
		r.log.Warn("write registry-auth node status failed", "error", err)
	}

	if after <= 0 {
		after = registryAuthRequeue
	}

	return reconcile.Result{RequeueAfter: after}, nil
}

// withdrawConfigured reports the policy Pending when the local Node reports it
// Configured although its kubelet must restart to run it, which happens when a
// repave or reboot rebuilt the kubelet drop-in without the managed provider.
// The report stays withdrawn until the restarted kubelet is verified. A node
// still converging on a new policy reports another policy and is left alone, so
// a rollout costs no extra write. A failed read or write is only logged.
func (r *registryAuthReconciler) withdrawConfigured(ctx context.Context, desired registryAuthActivePolicy) {
	var node corev1.Node
	if err := r.client.Get(ctx, client.ObjectKey{Name: r.nodeName}, &node); err != nil {
		r.log.Warn("read registry-auth node status failed", "error", err)

		return
	}

	if node.Labels[authpolicy.PolicyLabel] != desired.policyID || node.Labels[authpolicy.StateLabel] != string(authpolicy.StateConfigured) {
		return
	}

	if err := r.writeNodeStatus(ctx, statusLabels(desired.policyID, authpolicy.StatePending),
		"Reapplying: the kubelet no longer runs the policy, for example after a repave or reboot rebuilt the node stack; restarting it"); err != nil {
		r.log.Warn("withdraw registry-auth Configured report failed", "error", err)
	}
}

// pendingWorkResult reports the durable work state after a pass applied the
// policy to disk.
type pendingWorkResult struct {
	// restart is true when the kubelet must restart to run the current files.
	restart bool
}

// registryAuthPending is the durable record of a kubelet restart owed to a
// slot. It is set before the files the kubelet reads at startup change, and
// cleared only when the kubelet is verified running them, so a pass that wrote
// the files and then crashed, a restart that failed, or a backoff that
// deferred the restart all leave the restart owed.
type registryAuthPending struct {
	// Work is true while a kubelet restart is owed.
	Work bool `json:"work"`
}

func registryAuthPendingPath(dir, slot string) string {
	return filepath.Join(dir, "registry-auth-pending-"+slot+".json")
}

// pendingWork brings the provider binary, the credential-provider and azure
// config, the token proxy CA and the kubelet node-config drop-in to the desired
// state, removes the retired per-node installer's drop-in, reloads the mode's
// systemd manager, and reports whether the kubelet must restart.
//
// Only the credential-provider config and the drop-in are read by the kubelet
// at startup, so only a change to them, or the removal of the legacy drop-in,
// owes a restart. The provider binary, azure.json and the CA are read on each
// image pull. Everything that can fail without changing those files, such as
// the download, the rendering, or a conflicting customer provider, runs first,
// so a failure never owes a restart. The owed restart is then recorded before
// the files change, so a crash in between still restarts the kubelet.
func (r *registryAuthReconciler) pendingWork(ctx context.Context, active *Active, gs *goalstates.MachineGoalState, desired registryAuthActivePolicy) (*pendingWorkResult, error) {
	root := gs.NodeStart.Root()
	slot := active.Name

	pending, err := r.readPending(slot)
	if err != nil {
		return nil, err
	}

	var (
		policy         *authpolicy.Config
		providerConfig []byte
		providerPath   = confine(root, goalstates.RegistryAuthCredentialConfigPath, false)
		providerChange bool
	)

	if desired.active {
		policy = &desired.policy

		ensure := r.ensureProvider
		if ensure == nil {
			ensure = ensureACRProviderBinary
		}

		if err := ensure(ctx, r.log, active, gs); err != nil {
			return nil, fmt.Errorf("ensure ACR provider binary: %w", err)
		}

		providerConfig, err = desired.policy.ProviderConfig()
		if err != nil {
			return nil, fmt.Errorf("render credential provider config: %w", err)
		}

		azureConfig, err := desired.policy.AzureConfig()
		if err != nil {
			return nil, fmt.Errorf("render azure config: %w", err)
		}

		if _, err := writeNodeFile(confine(root, authpolicy.AzureConfigPath, false), azureConfig, 0o644); err != nil {
			return nil, fmt.Errorf("write azure config: %w", err)
		}

		if desired.policy.CACert != "" {
			if err := installProxyCA(root, []byte(desired.policy.CACert)); err != nil {
				return nil, fmt.Errorf("install token proxy CA: %w", err)
			}
		}

		existing, err := readNodeFile(providerPath)
		if err != nil && !os.IsNotExist(err) {
			return nil, fmt.Errorf("read credential provider config: %w", err)
		}

		providerChange = err != nil || !bytes.Equal(existing, providerConfig)
	}

	// Toggle the managed provider flags in the kubelet node-config drop-in by
	// re-rendering it from the template, refusing to replace a provider the
	// customer declared.
	dropIn, dropInChange, err := nodeConfigDropIn(root, modeOf(active), gs, policy)
	if err != nil {
		return nil, fmt.Errorf("render node-config drop-in: %w", err)
	}

	legacy, err := legacyInstallerDropIn(root)
	if err != nil {
		return nil, fmt.Errorf("inspect the retired registry-auth installer: %w", err)
	}

	owes := pending.Work || providerChange || dropInChange || legacy
	if owes && !pending.Work {
		if err := r.savePending(slot, true); err != nil {
			return nil, fmt.Errorf("persist registry-auth pending work for %s: %w", slot, err)
		}
	}

	if providerChange {
		if _, err := writeNodeFile(providerPath, providerConfig, 0o644); err != nil {
			return nil, fmt.Errorf("write credential provider config: %w", err)
		}
	}

	if dropInChange {
		if _, err := writeNodeFile(confine(root, registryAuthNodeConfigDropInPath(modeOf(active)), false), dropIn, 0o644); err != nil {
			return nil, fmt.Errorf("write node-config drop-in: %w", err)
		}
	}

	if legacy {
		if err := removeLegacyInstaller(root); err != nil {
			return nil, fmt.Errorf("remove the retired registry-auth installer's drop-in: %w", err)
		}
	}

	if !owes {
		return &pendingWorkResult{}, nil
	}

	// Reload the mode's systemd manager so the drop-in is used before the
	// restart. This runs whenever a restart is owed, not only when this pass
	// wrote bytes, so a reload that failed or was skipped by a crash is
	// retried.
	if err := r.reloadKubeletUnit(ctx, active); err != nil {
		return &pendingWorkResult{restart: true}, err
	}

	return &pendingWorkResult{restart: true}, nil
}

func (r *registryAuthReconciler) readPending(slot string) (*registryAuthPending, error) {
	path := registryAuthPendingPath(r.stateDir, slot)

	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return &registryAuthPending{}, nil
		}

		return nil, fmt.Errorf("read registry-auth pending work for %s: %w", slot, err)
	}

	var pending registryAuthPending
	if err := json.Unmarshal(data, &pending); err != nil {
		// A corrupt pending file must not grant a free restart: surface it so
		// the caller does not silently restart.
		return nil, fmt.Errorf("corrupt registry-auth pending work for %s: %w", slot, err)
	}

	return &pending, nil
}

// savePending records whether a kubelet restart is owed to slot, writing only
// when the record changes.
func (r *registryAuthReconciler) savePending(slot string, work bool) error {
	if current, err := r.readPending(slot); err == nil && current.Work == work {
		return nil
	}

	return writeJSONFile(registryAuthPendingPath(r.stateDir, slot), &registryAuthPending{Work: work})
}

// reloadKubeletUnit runs systemctl daemon-reload in the active node stack so a
// changed drop-in is picked up before the kubelet is restarted. It is the
// mode-correct reload: it runs through the node's backend (in-machine for
// nspawn/container, on the host for none) so the manager that owns the kubelet
// unit is the one reloaded.
func (r *registryAuthReconciler) reloadKubeletUnit(ctx context.Context, active *Active) error {
	backend, err := r.backendFor(active)
	if err != nil {
		return err
	}

	if _, err := backend.Exec(ctx, isolation.SlotName(active.Name), isolation.ExecSpec{
		Args: []string{"systemctl", "daemon-reload"},
	}); err != nil {
		return fmt.Errorf("systemctl daemon-reload: %w", err)
	}

	return nil
}

// boundedRestartKubelet charges the bounded-restart budget and restarts only
// the kubelet unit. A restart is attempted only within budget and only after
// the backoff since the last attempt has elapsed; otherwise the budget is
// reported as the failure so the caller backs off. The budget is charged
// before the disruptive restart, so a restart that cannot be verified still
// counts. A kubelet that does not stay running after the restart has the
// managed provider rolled back, so a configuration the kubelet rejects never
// leaves the node NotReady.
func (r *registryAuthReconciler) boundedRestartKubelet(ctx context.Context, active *Active, gs *goalstates.MachineGoalState, desired registryAuthActivePolicy) error {
	slot := active.Name

	budget, err := r.loadBudget(slot, desired)
	if err != nil {
		return err
	}

	if budget.Attempts == 0 {
		if wait := restartTurnWait(desired, budget); wait > 0 {
			return &registryAuthRestartSpread{wait: wait}
		}
	}

	if err := checkRestartBudget(budget); err != nil {
		return err
	}

	// Charge the attempt before the disruptive restart, recording the kubelet
	// process it replaces.
	budget.Attempts++
	budget.LastAttempt = time.Now()
	budget.ChargedPID = 0

	if backend, err := r.backendFor(active); err == nil {
		if state, err := registryAuthUnitState(ctx, backend, active, registryAuthKubeletUnitName(modeOf(active))); err == nil {
			budget.ChargedPID = state.mainPID
		}
	}

	if err := saveRegistryAuthBudget(r.stateDir, slot, budget); err != nil {
		return err
	}

	if err := r.restartKubelet(ctx, active); err != nil {
		return fmt.Errorf("restart kubelet: %w", err)
	}

	if err := r.kubeletStaysRunning(ctx, active); err != nil {
		if !desired.active {
			return &registryAuthKubeletUnhealthy{err: err}
		}

		if rollbackErr := r.rollbackProvider(ctx, active, gs); rollbackErr != nil {
			return &registryAuthKubeletUnhealthy{err: err, rollbackErr: rollbackErr}
		}

		return &registryAuthKubeletUnhealthy{err: err, rolledBack: true}
	}

	return nil
}

// checkRestartBudget reports whether the budget allows a restart now: an error
// when it is spent or its backoff has not elapsed.
func checkRestartBudget(budget *registryAuthBudget) error {
	if budget.Attempts >= registryAuthMaxAttempts {
		return &registryAuthBudgetExhausted{budget: budget}
	}

	if budget.Attempts == 0 {
		return nil
	}

	backoff := registryAuthBackoff(budget.Attempts)
	if wait := min(time.Until(budget.LastAttempt.Add(backoff)), backoff); wait > 0 {
		return &registryAuthBackoffPending{wait: wait}
	}

	return nil
}

// restartTurnWait is how long the node waits for its turn in the fleet's
// restart window before its first kubelet restart for a policy. The turn comes
// from the operator's clock, so it is also bounded by the same offset from when
// this node first saw the policy: a node whose clock runs behind the
// operator's waits no longer than the window.
func restartTurnWait(desired registryAuthActivePolicy, budget *registryAuthBudget) time.Duration {
	turn := desired.restartAt
	if !budget.FirstSeen.IsZero() {
		if local := budget.FirstSeen.Add(desired.turnOffset); local.Before(turn) {
			turn = local
		}
	}

	return time.Until(turn)
}

// restartKubelet restarts only the kubelet unit in the active node stack, using
// the mode's unit name.
func (r *registryAuthReconciler) restartKubelet(ctx context.Context, active *Active) error {
	backend, err := r.backendFor(active)
	if err != nil {
		return err
	}

	unit := registryAuthKubeletUnitName(modeOf(active))

	_, err = backend.Exec(ctx, isolation.SlotName(active.Name), isolation.ExecSpec{
		Args: []string{"systemctl", "restart", unit},
	})

	return err
}

// kubeletStartTimeout bounds how long a restarted kubelet may take to run.
const kubeletStartTimeout = 60 * time.Second

// kubeletStaysRunning waits for the kubelet unit to run, then checks that the
// same process still runs, with no unit restarts, kubeletSettle later. A
// kubelet that rejects its configuration exits at startup and systemd restarts
// it, so it never passes.
func (r *registryAuthReconciler) kubeletStaysRunning(ctx context.Context, active *Active) error {
	backend, err := r.backendFor(active)
	if err != nil {
		return err
	}

	unit := registryAuthKubeletUnitName(modeOf(active))

	timeout := r.kubeletStart
	if timeout <= 0 {
		timeout = kubeletStartTimeout
	}

	deadline := time.Now().Add(timeout)

	var first kubeletUnitState

	for {
		first, err = registryAuthUnitState(ctx, backend, active, unit)
		if err == nil && first.running() {
			break
		}

		if time.Now().After(deadline) {
			if err != nil {
				return fmt.Errorf("read kubelet state: %w", err)
			}

			return fmt.Errorf("kubelet did not start within %s (%s)", timeout, first)
		}

		if !sleep(ctx, min(2*time.Second, time.Until(deadline)+time.Millisecond)) {
			return ctx.Err()
		}
	}

	if r.kubeletSettle > 0 && !sleep(ctx, r.kubeletSettle) {
		return ctx.Err()
	}

	second, err := registryAuthUnitState(ctx, backend, active, unit)
	if err != nil {
		return fmt.Errorf("read kubelet state: %w", err)
	}

	if !second.running() || second.mainPID != first.mainPID || second.restarts != first.restarts {
		return fmt.Errorf("kubelet did not keep running after it started (%s, then %s)", first, second)
	}

	return nil
}

// verifyKubelet confirms the running kubelet's actual argument list matches the
// desired policy. It does not read a configured ExecStart (which the review
// flags as not the running state): it resolves the unit's MainPID in the node's
// namespace, reads that process's /proc/<pid>/cmdline, and checks the exact argv
// tokens. A missing MainPID or an unreadable cmdline is an unknown state and is
// reported as a failure, not as proven cleanup.
func (r *registryAuthReconciler) verifyKubelet(ctx context.Context, active *Active, desired registryAuthActivePolicy) (bool, error) {
	backend, err := r.backendFor(active)
	if err != nil {
		return false, err
	}

	// A kubelet that is not running is not proven cleanup: a healthy node runs
	// its kubelet, so it is reported as a failure rather than healthy.
	argv, err := registryAuthKubeletArgv(ctx, backend, active)
	if err != nil {
		return false, err
	}

	// External: a running kubelet must not carry any of the managed provider
	// flags. Proven external is a running kubelet with no managed tokens.
	if !desired.active {
		return !registryAuthArgvHasManagedFlags(argv), nil
	}

	// Managed: the running kubelet's EFFECTIVE provider flags must be the
	// managed ones. The generated kubelet unit expands KUBELET_EXTRA_ARGS after
	// KUBELET_NODE_CONFIG_ARGS, and kubelet resolves a repeated flag by the last
	// occurrence, so mere presence of the managed tokens is not proof that they
	// are in effect: a later --image-credential-provider-config=... from another
	// drop-in or environment source would override the managed value. The check
	// therefore takes the last occurrence of each managed flag name and requires
	// it to equal the managed value (and that the flag name is present at all).
	return registryAuthEffectiveManagedFlags(argv), nil
}

// maxStatusMessage bounds the Node annotation explaining a Pending or Failed
// state.
const maxStatusMessage = 512

// statusWriteTimeout bounds a Node status patch, so a stalled API server cannot
// hold Options.Lock.
const statusWriteTimeout = 30 * time.Second

// statusLabels are the registry-auth Node labels for a state of a policy.
func statusLabels(policyID string, state authpolicy.State) map[string]string {
	return map[string]string{authpolicy.PolicyLabel: policyID, authpolicy.StateLabel: string(state)}
}

// writeNodeStatus sets the local Node's registry-auth labels to want and its
// message annotation to message, removing any that are empty. It reads the Node
// from the cache and patches only when something changes, so a steady node
// costs no writes.
func (r *registryAuthReconciler) writeNodeStatus(ctx context.Context, want map[string]string, message string) error {
	var node corev1.Node
	if err := r.client.Get(ctx, client.ObjectKey{Name: r.nodeName}, &node); err != nil {
		return fmt.Errorf("get Node %s: %w", r.nodeName, err)
	}

	if len(message) > maxStatusMessage {
		message = message[:maxStatusMessage]
	}

	base := node.DeepCopy()
	changed := setOrDelete(&node.Labels, authpolicy.PolicyLabel, want[authpolicy.PolicyLabel])
	changed = setOrDelete(&node.Labels, authpolicy.StateLabel, want[authpolicy.StateLabel]) || changed
	changed = setOrDelete(&node.Annotations, authpolicy.MessageAnnotation, message) || changed

	if !changed {
		return nil
	}

	patchCtx, cancel := context.WithTimeout(ctx, statusWriteTimeout)
	defer cancel()

	if err := r.client.Patch(patchCtx, &node, client.MergeFrom(base)); err != nil {
		return fmt.Errorf("patch Node %s registry-auth status: %w", r.nodeName, err)
	}

	return nil
}

// setOrDelete sets key to value in *m, or deletes it when value is empty, and
// reports whether *m changed.
func setOrDelete(m *map[string]string, key, value string) bool {
	current, ok := (*m)[key]

	switch {
	case value == "" && !ok:
		return false
	case value == "":
		delete(*m, key)

		return true
	case ok && current == value:
		return false
	}

	if *m == nil {
		*m = map[string]string{}
	}

	(*m)[key] = value

	return true
}

// backendFor returns the isolation backend for the active machine's mode.
func (r *registryAuthReconciler) backendFor(active *Active) (Executor, error) {
	factory, ok := r.executors[modeOf(active)]
	if !ok || factory == nil {
		return nil, fmt.Errorf("this agent has no backend for isolation mode %q", modeOf(active))
	}

	return factory(r.log, active.Config), nil
}

// registryAuthControllerAdapter adapts the registry-auth reconciler to the
// controller-runtime Reconciler interface, ignoring the request's identity
// (the agent follows exactly one policy ConfigMap). It holds lock, when set,
// for the whole pass.
type registryAuthControllerAdapter struct {
	r    *registryAuthReconciler
	lock func(context.Context) (func(), error)
}

func (a *registryAuthControllerAdapter) Reconcile(ctx context.Context, _ reconcile.Request) (reconcile.Result, error) {
	if a.lock != nil {
		unlock, err := a.lock(ctx)
		if err != nil {
			a.r.log.Debug("registry auth waits for the host agent's lifecycle work", "error", err, "retry", registryAuthBusyRequeue)

			return reconcile.Result{RequeueAfter: registryAuthBusyRequeue}, nil
		}

		defer unlock()
	}

	ctx, cancel := context.WithTimeout(ctx, registryAuthPassTimeout)
	defer cancel()

	return a.r.ReconcileRegistryAuth(ctx)
}

// policyPredicate admits only the policy ConfigMap. The operator rewrites it
// only when the policy changes, and deleting it reverts nodes to the external
// policy, so every event is worth a pass.
func policyPredicate() predicate.Predicate {
	return predicate.NewPredicateFuncs(func(obj client.Object) bool {
		return obj.GetNamespace() == policyKey.Namespace && obj.GetName() == policyKey.Name
	})
}
