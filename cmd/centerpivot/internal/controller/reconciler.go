// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"strings"
	"time"

	"github.com/Masterminds/semver/v3"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/client-go/tools/events"
	"k8s.io/client-go/util/workqueue"
	"k8s.io/utils/clock"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller"
	"sigs.k8s.io/controller-runtime/pkg/controller/controllerutil"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/log"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	netv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/identity"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// MachineNodeIndex indexes Machines by the name of their Node.
const MachineNodeIndex = "centerpivot.nodeName"

// IndexMachineNode is the MachineNodeIndex function.
func IndexMachineNode(obj client.Object) []string {
	machine, ok := obj.(*unboundedv1alpha3.Machine)
	if !ok {
		return nil
	}

	return []string{machine.NodeName()}
}

// Drainer drains nodes; *drain.Drainer is the real one.
type Drainer interface {
	Check(ctx context.Context, node string, opts drain.Options) error
	Pods(ctx context.Context, node string, opts drain.Options) (*drain.Pods, error)
	Evict(ctx context.Context, pods *drain.Pods) (int, error)
	Recovered(ctx context.Context, workloads []drain.Workload) (bool, error)
}

const (
	// pollInterval is how often a node waiting on its agent or its
	// workloads is looked at again. Changes to its Node are seen at once.
	pollInterval = 30 * time.Second
	// drainInterval is how often a drain asks again to evict the pods left.
	drainInterval = 10 * time.Second
	// retryBase and retryMax bound how soon a failed pass is tried again. The
	// default backoff reaches about 16 minutes, longer than grantMargin.
	retryBase = time.Second
	retryMax  = time.Minute
	// staleRetry is how soon a pass that read a Machine from before this
	// process's write of it is tried again, in case no event brings it.
	staleRetry = time.Second
	// conflictRetry is how soon a pass whose Node write found the Node changed
	// is tried again, in case the change's event doesn't bring it first.
	conflictRetry = time.Second
)

// Reconciler takes each node with an update slot through its update, one
// step per pass, without blocking.
type Reconciler struct {
	Client client.Client
	// Reader reads CA ConfigMaps straight from the API server, so the
	// namespace's ConfigMaps aren't cached.
	Reader    client.Reader
	Namespace string
	Nebraska  Nebraska
	Drainer   Drainer
	Clock     clock.PassiveClock
	Recorder  events.EventRecorder
	// Wake runs the scheduler when a slot frees.
	Wake Wakeup
	// Writes is shared with the scheduler.
	Writes *Writes
	// Workers is how many nodes are reconciled at once; one if zero.
	Workers int

	unsent unsentChecks
}

// SetupWithManager runs the reconciler for every Node, and for the Node of
// every Machine whose state changes. Each node has one pass at a time, and
// Workers nodes have theirs at once, so a call to a Nebraska that's slow to
// answer doesn't hold up other nodes' deadlines. A pass that fails is tried
// again within retryMax, so its deadlines still hold inside the grant's
// margin.
func (r *Reconciler) SetupWithManager(mgr ctrl.Manager) error {
	return ctrl.NewControllerManagedBy(mgr).
		Named("centerpivot").
		For(&corev1.Node{}).
		Watches(&unboundedv1alpha3.Machine{}, handler.EnqueueRequestsFromMapFunc(
			func(_ context.Context, obj client.Object) []reconcile.Request {
				machine, ok := obj.(*unboundedv1alpha3.Machine)
				if !ok {
					return nil
				}

				return []reconcile.Request{{NamespacedName: client.ObjectKey{Name: machine.NodeName()}}}
			},
		)).
		WithOptions(controller.Options{
			MaxConcurrentReconciles: max(1, r.Workers),
			RateLimiter:             workqueue.NewTypedItemExponentialFailureRateLimiter[reconcile.Request](retryBase, retryMax),
		}).
		Complete(r)
}

// pass is one reconcile of one node.
type pass struct {
	// node is nil while the Node doesn't exist.
	node     *corev1.Node
	machine  *unboundedv1alpha3.Machine
	state    State
	settings Settings
	now      time.Time
}

// Reconcile takes one step of the node's update.
func (r *Reconciler) Reconcile(ctx context.Context, req reconcile.Request) (reconcile.Result, error) {
	machine, err := r.machineFor(ctx, req.Name)
	if err != nil || machine == nil {
		return reconcile.Result{}, err
	}

	// The cache hasn't seen this process's last write of the Machine: the
	// state it shows is the one that write replaced.
	if r.Writes.Stale(machine) {
		return reconcile.Result{RequeueAfter: staleRetry}, nil
	}

	node := &corev1.Node{}
	if err := r.Client.Get(ctx, client.ObjectKey{Name: req.Name}, node); err != nil {
		if !apierrors.IsNotFound(err) {
			return reconcile.Result{}, fmt.Errorf("get Node %s: %w", req.Name, err)
		}

		node = nil
	}

	before := StateOf(machine)
	site := siteOf(node, machine, before)

	settings, ok, err := r.settingsFor(ctx, site)
	if err != nil {
		return reconcile.Result{}, err
	}

	if !ok {
		// Nothing ends the grant of a Machine whose Site doesn't enable
		// centerpivot, so it isn't kept from being deleted for it.
		return reconcile.Result{}, r.releaseDeleted(ctx, machine)
	}

	p := &pass{node: node, machine: machine, state: before, settings: settings, now: r.now()}

	// The Node catches up with the state first, in case the last pass ended
	// before it did. A failure doesn't stop the pass, so the deadlines still
	// apply: a request the Node refuses is then held like one the agent never
	// answered. The end of the pass tries again. A request isn't written yet,
	// in case its deadline has passed since the pass that recorded it.
	if err := r.syncNode(ctx, p.node, p.state, false); err != nil {
		logNodeWriteFailure(ctx, err, "Bringing the Node up to date failed; trying again after this pass")
	}

	// A grant left to end is ended first, and again at each pass until
	// Nebraska acknowledges it. The node's next step doesn't wait for it.
	endErr := r.endGrant(ctx, p)

	var (
		next       State
		after      time.Duration
		advanceErr error
	)

	if machine.DeletionTimestamp.IsZero() {
		next, after, advanceErr = r.advance(ctx, p)
	} else {
		next = r.deleting(p)
	}

	next.endingSince(before, p.now)

	if next.Phase != before.Phase {
		log.FromContext(ctx).Info("Node moved to a new phase", "from", before.Phase, "to", next.Phase,
			"targetVersion", next.TargetVersion, "reason", next.Reason)
	}

	changed, err := differs(before, next)
	if err != nil {
		return reconcile.Result{}, err
	}

	// A Machine never given a slot keeps having no state. writeState also
	// keeps the Machine's finalizer in step, when the state is unchanged.
	if changed || before.holdsGrant() != controllerutil.ContainsFinalizer(machine, names.GrantFinalizer) {
		if err := writeState(ctx, r.Client, r.Writes, machine, next); err != nil {
			return reconcile.Result{}, err
		}

		if next.Phase == PhaseChecking && next.Grant != nil && before.Grant == nil {
			r.unsent.recorded(machine.Name, next.Grant.At)
		}
	}

	// After the write, so a pass that's tried again doesn't count twice.
	if spent, left := phaseTime(before, next, p.now); changed && left {
		phaseSeconds.WithLabelValues(site, appName(p), string(before.Phase), string(next.Phase)).Observe(spent.Seconds())
	}

	if before.UsesSlot() && !next.UsesSlot() {
		r.Wake.Signal()
	}

	// Save grant changes before retrying a failed workload read. Repeating
	// a successful confirmation could take another grant.
	if advanceErr != nil {
		return reconcile.Result{}, errors.Join(advanceErr, endErr)
	}

	if err := r.syncNode(ctx, p.node, next, true); err != nil {
		if !apierrors.IsConflict(err) {
			return reconcile.Result{}, err
		}

		// The Node changed since this pass read it, as it does often: the next
		// pass writes it.
		logNodeWriteFailure(ctx, err, "The Node changed during the pass; writing it again")

		if endErr != nil {
			return reconcile.Result{}, endErr
		}

		return reconcile.Result{RequeueAfter: conflictRetry}, nil
	}

	if endErr != nil {
		return reconcile.Result{}, endErr
	}

	return reconcile.Result{RequeueAfter: after}, nil
}

func (r *Reconciler) now() time.Time {
	// Whole seconds, without a monotonic reading, as the state stores them.
	return r.Clock.Now().UTC().Truncate(time.Second)
}

func (r *Reconciler) machineFor(ctx context.Context, nodeName string) (*unboundedv1alpha3.Machine, error) {
	var machines unboundedv1alpha3.MachineList
	if err := r.Client.List(ctx, &machines, client.MatchingFields{MachineNodeIndex: nodeName}); err != nil {
		return nil, fmt.Errorf("list the Machines of Node %s: %w", nodeName, err)
	}

	if len(machines.Items) != 1 {
		return nil, nil
	}

	return &machines.Items[0], nil
}

func (r *Reconciler) settingsFor(ctx context.Context, siteName string) (Settings, bool, error) {
	if siteName == "" {
		return Settings{}, false, nil
	}

	var site unboundedv1alpha3.Site
	if err := r.Client.Get(ctx, client.ObjectKey{Name: siteName}, &site); err != nil {
		return Settings{}, false, client.IgnoreNotFound(err)
	}

	settings, ok := SettingsFor(&site)

	return settings, ok, nil
}

// advance takes the step of the node's phase, and returns its next state, and
// when to look again if nothing changes before. Even on error the returned
// state is written, so the next pass can pick up where this one stopped.
func (r *Reconciler) advance(ctx context.Context, p *pass) (State, time.Duration, error) {
	switch p.state.Phase {
	case PhaseChecking:
		return r.checking(ctx, p)
	case PhaseStaging:
		return r.staging(ctx, p)
	case PhaseDraining:
		return r.draining(ctx, p)
	case PhaseFinalizing:
		return r.finalizing(ctx, p)
	case PhaseRestarting:
		return r.restarting(p)
	case PhaseRecovering:
		return r.recovering(ctx, p)
	default:
		return r.afterStop(ctx, p)
	}
}

// checking checks that the node could be drained, then checks Nebraska for an
// update as the node, in two passes. Nebraska may grant an update as soon as
// it reads the check, so the first pass records the check, as the grant to
// end if the update stops, before the second sends it. A pass that sends it
// again, because its result wasn't written, repeats the same check, which
// Nebraska answers with the same grant, and keeps the recorded time, which is
// no later than Nebraska's. Every outcome but a grant gives the slot back.
func (r *Reconciler) checking(ctx context.Context, p *pass) (State, time.Duration, error) {
	s := p.state

	if s.Grant != nil {
		return r.sendCheck(ctx, p, s)
	}

	s.LastCheck = p.now

	if p.node == nil {
		return s.idle(p.now, "the Node doesn't exist"), 0, nil
	}

	check, err := r.checkFor(p)
	if err != nil {
		return s.idle(p.now, err.Error()), 0, nil
	}

	if err := r.Drainer.Check(ctx, p.node.Name, p.settings.Drain); err != nil {
		reason := "the node can't be drained now: " + err.Error()
		r.event(p, corev1.EventTypeWarning, "DrainBlocked", reason)

		return s.idle(p.now, reason), 0, nil
	}

	// No check can be sent without the certificates to reach Nebraska, so
	// none is recorded: a recorded check leaves a grant to end, which would
	// need them too. Once one is recorded, it may have been sent, and is
	// ended whatever fails after.
	if _, err := r.ca(ctx, p.settings); err != nil {
		reason := "Nebraska can't be reached: " + err.Error()
		r.event(p, corev1.EventTypeWarning, "NebraskaCAUnusable", reason)

		return s.idle(p.now, reason), 0, nil
	}

	s.NodeUID = p.node.UID
	s.Grant = grantOf(check, p.now)

	return s, 0, nil
}

// checkedHost verifies both identities before using the recorded check. A
// Node can be rebuilt, and the host can change without a new Node UID.
func (p *pass) checkedHost() (identity.AgentInfo, error) {
	if p.node == nil {
		return identity.AgentInfo{}, errors.New("the Node doesn't exist")
	}

	if p.state.NodeUID == "" || p.state.NodeUID != p.node.UID {
		return identity.AgentInfo{}, errors.New("the recorded check doesn't match this Node's UID")
	}

	info, err := agentInfoOf(p.node)
	if err != nil {
		return identity.AgentInfo{}, err
	}

	if p.state.Grant == nil || info.MachineID != p.state.Grant.MachineID {
		return identity.AgentInfo{}, errors.New("the recorded check doesn't match this host's machineId")
	}

	return info, nil
}

// sendCheck sends the check the first pass of checking recorded. The check's
// first send can trust its answer: one that took no grant leaves none to end.
// When the check may have been sent before, as by a pass whose result wasn't
// written, or by an earlier leader, the grant is left to end unless Nebraska's
// answer shows it has none open for the node. An answer that may hold a grant
// without offering it leaves the grant to end either way.
func (r *Reconciler) sendCheck(ctx context.Context, p *pass, s State) (State, time.Duration, error) {
	first := r.unsent.sending(p.machine.Name, s.Grant.At)
	notSent := func(reason string) (State, time.Duration, error) {
		if first {
			s.Grant = nil
		}

		return s.idle(p.now, reason), 0, nil
	}

	info, err := p.checkedHost()
	if err != nil {
		return notSent(err.Error())
	}

	ca, err := r.ca(ctx, p.settings)
	if err != nil {
		return notSent("Nebraska can't be reached: " + err.Error())
	}

	result, err := r.Nebraska.UpdateCheck(ctx, ca, s.Grant.check())
	if err != nil {
		if omaha.NoGrant(err) {
			// The check never reached Nebraska's Omaha endpoint, as when
			// the Site names a wrong URL, so it took no grant now.
			reason := "the update check didn't reach Nebraska: " + err.Error()
			r.event(p, corev1.EventTypeWarning, "NebraskaUnreachable", reason)

			return notSent(reason)
		}

		// The check may have reached Nebraska and taken a grant, though its
		// answer was lost. Ending a grant that wasn't taken does nothing.
		return s.idle(p.now, "the update check failed: "+err.Error()), 0, nil
	}

	switch result.Kind {
	case omaha.Granted:
		if !isUpgrade(s.Grant.Version, info.CurrentVersion, result.Version) {
			return s.idle(p.now, "Nebraska didn't offer a newer semver version"), 0, nil
		}

		return r.grant(p, s, result.Version), 0, nil
	case omaha.InProgress:
		// An update that was interrupted, or that started before a hold
		// was cleared.
		return s.idle(p.now, "Nebraska had an update in progress for the node, which is ended"), 0, nil
	case omaha.Unusable:
		return s.idle(p.now, "Nebraska's answer to the update check offered no update the node can use, "+
			"though it may have granted one, which is ended: "+result.Status), 0, nil
	}

	if first || result.NoGrantOpen() {
		s.Grant = nil
	}

	if result.Kind == omaha.Refused {
		return s.idle(p.now, "Nebraska refused the update check: "+result.Status), 0, nil
	}

	return s.idle(p.now, ""), 0, nil
}

// isUpgrade checks both the version sent to Nebraska and the one the node
// reports now: agent-info may have changed since the check was recorded.
func isUpgrade(checked, running, offered string) bool {
	target, err := semver.StrictNewVersion(offered)
	if err != nil {
		return false
	}

	for _, version := range []string{checked, running} {
		current, err := semver.StrictNewVersion(version)
		if err != nil || !target.GreaterThan(current) {
			return false
		}
	}

	return true
}

// grant asks the agent to stage an upgrade. A repeat check can change the
// target, but never the grant's identity or start time.
func (r *Reconciler) grant(p *pass, s State, version string) State {
	if version != s.TargetVersion {
		s.Attempts = 0
	}

	s.TargetVersion = version
	s.Workloads = nil
	s.RecoveredAt = time.Time{}
	s.KeepTaint = false
	s.Reason = ""

	r.event(p, corev1.EventTypeNormal, "UpdateGranted", fmt.Sprintf("Nebraska granted %s; staging it", version))

	return s.request(PhaseStaging, p.now,
		contract.NewRequest(contract.OperationStage, "", version, sourceOf(s.Grant.check())))
}

// checkStageWrite revalidates a stage that may not have reached the Node,
// as after a patch conflict. A matching request is already in the agent's hands.
func (p *pass) checkStageWrite() error {
	s := p.state
	if s.Request == nil {
		return errors.New("the stage request is missing")
	}

	value, err := s.Request.Marshal()
	if err != nil || p.node.Annotations[Keys.Request] == value {
		return err
	}

	info, err := p.checkedHost()
	if err != nil {
		return err
	}

	if !isUpgrade(s.Grant.Version, info.CurrentVersion, s.Request.TargetVersion) {
		return errors.New("the recorded stage request isn't an upgrade")
	}

	return nil
}

// staging waits for the agent to stage the version, then starts the drain.
func (r *Reconciler) staging(ctx context.Context, p *pass) (State, time.Duration, error) {
	s := p.state

	if p.node == nil || p.node.UID != s.NodeUID {
		return rebuilt(p)
	}

	status := answer(p.node, Keys.Status, s.Request)
	if status == nil {
		if err := p.checkStageWrite(); err != nil {
			return s.idle(p.now, err.Error()), 0, nil
		}
	}

	if status == nil || !status.Code.Final() {
		return waitForStatus(p, status, p.settings.StageDeadline(), false), pollInterval, nil
	}

	switch status.Code {
	case contract.CodeSuccess:
		pods, err := r.Drainer.Pods(ctx, p.node.Name, p.settings.Drain)
		if err != nil {
			// The grant is held meanwhile, so this can't wait past the stage.
			if p.now.Sub(s.RequestedAt) >= p.settings.StageDeadline() {
				return s.failed(p.now, "the workloads on the node couldn't be listed: "+err.Error()), 0, nil
			}

			return s, 0, err
		}

		s.Phase = PhaseDraining
		s.Since = p.now
		s.Workloads = pods.Workloads

		return s, 0, nil
	case contract.CodeAlreadyAtTarget:
		s.Attempts = 0

		return s.idle(p.now, "the node already runs "+s.TargetVersion), 0, nil
	case contract.CodeInvalidRequest:
		// Nebraska's channel may have moved on since the grant. Only the
		// grant's own check repeats it: a check built from today's settings
		// or labels could take a second grant.
		if info, err := p.checkedHost(); err == nil {
			result, err := r.updateCheck(ctx, p, s.Grant.check())
			if err == nil && result.Kind == omaha.Granted && result.Version != s.TargetVersion &&
				isUpgrade(s.Grant.Version, info.CurrentVersion, result.Version) {
				return r.grant(p, s, result.Version), 0, nil
			}
		}

		return s.held(p.now, "the agent refused the stage request: "+status.Message, false), 0, nil
	default:
		return s.failed(p.now, fmt.Sprintf("staging %s failed: %s: %s", s.TargetVersion, status.Code, status.Message)), 0, nil
	}
}

// draining taints the node and evicts its pods, then asks the agent to
// finalize, if the grant still has time for the finalize and the restart.
func (r *Reconciler) draining(ctx context.Context, p *pass) (State, time.Duration, error) {
	s := p.state

	if p.node == nil || p.node.UID != s.NodeUID {
		return rebuilt(p)
	}

	if p.now.Sub(s.Since) > p.settings.DrainDeadline {
		reason := "the drain missed its deadline: " + s.Reason
		r.event(p, corev1.EventTypeWarning, "DrainDeadline", reason)

		return s.failed(p.now, reason), 0, nil
	}

	if !p.settings.TimeLeftToFinalize(s.grantedAt(), p.now) {
		return s.failed(p.now, "too little of the grant's time was left to finalize and restart"), 0, nil
	}

	// Pods evicted from a node without the taint could be scheduled right
	// back onto it. The deadlines above still apply while the taint can't be
	// written.
	if !hasTaint(p.node) {
		s.Reason = "waiting for the node's taint"

		return s, drainInterval, nil
	}

	pods, err := r.Drainer.Pods(ctx, p.node.Name, p.settings.Drain)
	if err != nil {
		s.Reason = err.Error()

		return s, drainInterval, nil
	}

	// A workload whose pods weren't on the node when the update started is
	// recorded before any of them move, so its recovery is judged against its
	// availability before the drain. The pass that records it evicts
	// nothing: a pass's evictions mustn't outrun what's written.
	if s.recordWorkloads(pods.Workloads) {
		s.Reason = "recorded the workloads of pods that came after the stage"

		return s, 0, nil
	}

	left, err := r.Drainer.Evict(ctx, pods)
	if err != nil {
		s.Reason = err.Error()

		return s, drainInterval, nil
	}

	if left > 0 {
		s.Reason = fmt.Sprintf("%d pods left to move", left)

		return s, drainInterval, nil
	}

	s.Reason = ""

	return s.request(PhaseFinalizing, p.now, contract.NewRequest(contract.OperationFinalize,
		s.Request.NodeUpdateID, s.TargetVersion, requestSource(s.Request))), 0, nil
}

// finalizing waits for the agent to set the node to start from the new
// version, and to restart it.
func (r *Reconciler) finalizing(_ context.Context, p *pass) (State, time.Duration, error) {
	s := p.state

	if p.node == nil {
		return rebuilt(p)
	}

	// The host may already be restarting. A rebuilt Node can report the
	// commit, but InProgress alone mustn't restart the deadline.
	commit := answer(p.node, Keys.CommitStatus, s.Request)
	if p.node.UID != s.NodeUID && (commit == nil || !commit.Code.Final()) {
		if p.now.Sub(s.RequestedAt) < p.settings.FinalizeDeadline()+p.settings.RestartDeadline {
			return s, pollInterval, nil
		}

		reason := "the Node was rebuilt during finalize and didn't report a final commit in time"
		if commit != nil {
			// The agent reports commit InProgress only after reboot.
			return s.restartTimeout(p.now, reason, commit), 0, nil
		}

		return s.held(p.now, reason, true), 0, nil
	}

	// The node may restart before its finalize status is seen.
	if commit != nil {
		s.Phase = PhaseRestarting
		s.Since = p.now

		return s, 0, nil
	}

	status := answer(p.node, Keys.Status, s.Request)
	if status == nil || !status.Code.Final() {
		return waitForStatus(p, status, p.settings.FinalizeDeadline(), true), pollInterval, nil
	}

	switch status.Code {
	case contract.CodeSuccess:
		s.Phase = PhaseRestarting
		s.Since = p.now

		return s, 0, nil
	case contract.CodeAlreadyAtTarget:
		// The node already runs the version, so no restart or commit
		// follows, and nothing reports the update to Nebraska.
		r.event(p, corev1.EventTypeNormal, "Updated", "the node already runs "+s.TargetVersion)

		s.Phase = PhaseRecovering
		s.Since = p.now
		s.EndGrant, s.Grant = s.Grant, nil

		return s, 0, nil
	case contract.CodeNotStaged:
		// The agent lost what it staged. Staging again within the grant
		// would let pods back onto the drained node and drain it twice, and
		// the grant's time covers one stage and one drain; the next check
		// starts over instead.
		return s.failed(p.now, fmt.Sprintf("finalizing %s found nothing staged: %s", s.TargetVersion, status.Message)), 0, nil
	case contract.CodeOperationFailed:
		return s.failed(p.now, fmt.Sprintf("finalizing %s failed: %s", s.TargetVersion, status.Message)), 0, nil
	default:
		// After AgentInternalError, the node may start from the new version
		// at its next restart, so it stays tainted.
		return s.held(p.now, fmt.Sprintf("finalizing %s failed: %s: %s", s.TargetVersion, status.Code, status.Message), true), 0, nil
	}
}

// restarting waits for the node to come back committed, running the new
// version, and Ready. A node that doesn't stops its app: the version may be
// bad.
func (r *Reconciler) restarting(p *pass) (State, time.Duration, error) {
	s := p.state

	var (
		missing []string
		commit  *contract.Status
	)

	if p.node == nil {
		missing = append(missing, "the Node")
	} else {
		commit = answer(p.node, Keys.CommitStatus, s.Request)

		// The agent reports the finalize a success before it restarts the
		// node, and replaces that with a failure if the restart fails. The
		// node may then start from the new version at its next restart, so
		// it's held, keeping its taint; nothing says the version is bad.
		if status := answer(p.node, Keys.Status, s.Request); commit == nil && status != nil &&
			status.Code.Final() && status.Code != contract.CodeSuccess {
			return s.held(p.now, fmt.Sprintf("the node didn't restart into %s after its finalize: %s: %s",
				s.TargetVersion, status.Code, status.Message), true), 0, nil
		}

		switch {
		case commit == nil || !commit.Code.Final():
			missing = append(missing, "the commit status")
		case commit.Code == contract.CodeTargetBootFailed:
			return committed(s.heldApp(p.now, fmt.Sprintf("the node didn't boot %s, and went back to its old version: %s",
				s.TargetVersion, commit.Message))), 0, nil
		case commit.Code != contract.CodeSuccess:
			return committed(s.heldApp(p.now, fmt.Sprintf("committing %s failed: %s: %s",
				s.TargetVersion, commit.Code, commit.Message))), 0, nil
		}

		if info, err := agentInfoOf(p.node); err != nil || info.CurrentVersion != s.TargetVersion {
			missing = append(missing, "agent-info showing "+s.TargetVersion)
		}

		if !ready(p.node) {
			missing = append(missing, "Ready")
		}
	}

	if len(missing) == 0 {
		r.event(p, corev1.EventTypeNormal, "Updated", "the node runs "+s.TargetVersion)

		// The agent reported the update finished, which ends the grant if
		// the report reached Nebraska. Recovering confirms it.
		s.Phase = PhaseRecovering
		s.Since = p.now
		s.Confirm = s.confirmation()
		s.Reason = ""

		return s, 0, nil
	}

	if p.now.Sub(s.Since) > p.settings.RestartDeadline {
		return s.restartTimeout(p.now, "the node didn't come back in time, without "+strings.Join(missing, ", "), commit), 0, nil
	}

	return s, pollInterval, nil
}

// restartTimeout stops the app and keeps the taint while the agent may
// still finish the restart.
func (s State) restartTimeout(now time.Time, reason string, commit *contract.Status) State {
	held := s.heldApp(now, reason)
	if commit != nil && commit.Code.Final() {
		return committed(held)
	}

	held.KeepTaint = true

	return held
}

// committed returns a node held once its commit status is final, or once it
// runs the new version, without its LateReport: no later commit status
// follows, and the agent reports the update's end before its commit status,
// so the report that ends the update's grant, or the check that confirms its
// end, also deals with any grant the agent's report took.
func committed(held State) State {
	held.LateReport = nil

	return held
}

// recovering confirms how Nebraska recorded the update's end, and waits for
// the workloads the drain moved to recover, and then the settle time, before
// giving the slot back. A confirmation Nebraska doesn't answer is tried again
// at each pass meanwhile; one still not sent when the node leaves Recovering
// is left to end, in case it holds a grant.
func (r *Reconciler) recovering(ctx context.Context, p *pass) (State, time.Duration, error) {
	s := p.state

	if s.Confirm != nil {
		if err := r.confirm(ctx, p, &s); err != nil {
			log.FromContext(ctx).Error(err, "Confirming the update's end with Nebraska failed; trying again at the next pass")
		}
	}

	outcome, wait, err := r.settle(ctx, p, &s)
	if err != nil {
		return s, 0, err
	}

	if reason := outcome.failureReason(); reason != "" {
		s.Workloads = nil

		// The node runs the version, so no late report follows.
		return committed(s.heldApp(p.now, reason)), 0, nil
	}

	if outcome == settling {
		if s.Confirm != nil {
			wait = min(wait, pollInterval)
		}

		return s, wait, nil
	}

	s.Attempts = 0
	s.Workloads = nil
	s.RecoveredAt = time.Time{}

	return s.idle(p.now, "updated to "+s.TargetVersion), 0, nil
}

// confirm sends the check the restart recorded, and acts on Nebraska's
// answer. One that shows no grant open for the node means Nebraska recorded
// the update's end. A grant means the agent's own report of the end took the
// node's next update, which is ended: the node is checked again when it's due,
// with a slot; so is an answer that may hold a grant without offering it. An
// update still in progress means the agent's report didn't reach Nebraska, so
// it's reported finished. Any other refusal shows nothing about the node, so
// the confirmation is tried again.
func (r *Reconciler) confirm(ctx context.Context, p *pass, s *State) error {
	confirm := s.Confirm.check()

	result, err := r.updateCheck(ctx, p, confirm)
	if err != nil {
		return fmt.Errorf("confirm the update's end: %w", err)
	}

	switch result.Kind {
	case omaha.Granted:
		r.event(p, corev1.EventTypeNormal, "NextGrantEnded", fmt.Sprintf(
			"the agent's report that the node runs %s took a grant of %s, which is ended; the node is checked again when it's due",
			s.TargetVersion, result.Version))

		s.EndGrant = s.Confirm
	case omaha.Unusable:
		r.event(p, corev1.EventTypeNormal, "NextGrantEnded", fmt.Sprintf(
			"Nebraska may have granted the node an update after it updated to %s, without offering it (%s), so it's ended; "+
				"the node is checked again when it's due", s.TargetVersion, result.Status))

		s.EndGrant = s.Confirm
	case omaha.InProgress:
		from := confirm.Version
		if s.Grant != nil {
			from = s.Grant.Version
		}

		ca, err := r.ca(ctx, p.settings)
		if err != nil {
			return err
		}

		if err := r.Nebraska.ReportSuccess(ctx, ca, confirm, from); err != nil {
			return fmt.Errorf("report the update finished: %w", err)
		}

		r.event(p, corev1.EventTypeNormal, "UpdateReported",
			"Nebraska still had the update in progress, as the agent's report didn't reach it, so it was reported finished")
	default:
		if !result.NoGrantOpen() {
			return fmt.Errorf("confirm the update's end: Nebraska refused the check before looking at the node: %s", result.Status)
		}
	}

	s.Grant, s.Confirm = nil, nil

	return nil
}

// afterStop keeps the slot of an Idle or Held node whose update stopped after
// its drain began, until the workloads the drain moved have recovered and the
// settle time has passed, as after an update that finished. If they don't
// recover in time, the update didn't finish, so nothing says its version is
// to blame, and a node that doesn't keep its taint gives the slot back anyway.
func (r *Reconciler) afterStop(ctx context.Context, p *pass) (State, time.Duration, error) {
	s := p.state
	r.lateReport(p, &s)

	if len(s.Workloads) == 0 {
		return s, 0, nil
	}

	outcome, wait, err := r.settle(ctx, p, &s)
	if err != nil {
		return s, 0, err
	}

	if outcome == settling {
		return s, wait, nil
	}

	s.Workloads = nil
	s.RecoveredAt = time.Time{}

	if reason := outcome.failureReason(); reason != "" {
		note := "giving its update slot back"
		if s.UsesSlot() {
			note = "it keeps its update slot while it keeps its taint"
		}

		r.event(p, corev1.EventTypeWarning, "WorkloadsNotRecovered", reason+"; "+note)
	}

	return s, 0, nil
}

// lateReport ends any grant the agent's report of the update's end took, when
// a node held after its finalize was requested restarted into the new version
// anyway: the report carries an update check that can take the node's next
// grant, which nothing would finish. The failure report that ends it is an
// event, which can't take another. It's dated now, so it has the Site's whole
// update timeout to be acknowledged. The hold stays.
func (r *Reconciler) lateReport(p *pass, s *State) {
	if s.Phase != PhaseHeld || s.LateReport == nil {
		return
	}

	commit := answer(p.node, Keys.CommitStatus, s.Request)
	if commit == nil || commit.Code != contract.CodeSuccess {
		return
	}

	late := *s.LateReport
	late.At = p.now
	s.EndGrant, s.LateReport = &late, nil

	r.event(p, corev1.EventTypeNormal, "LateUpdateEnded", fmt.Sprintf(
		"the node restarted into %s after it was held; any grant the agent's report of the update's end took is ended",
		s.TargetVersion))
}

// settleOutcome is where waiting for moved workloads stands.
type settleOutcome int

const (
	// settling waits for the workloads to recover, or for the settle time.
	settling settleOutcome = iota
	// settled means they recovered, and the settle time has passed.
	settled
	// notRecovered means they missed the recovery deadline.
	notRecovered
	// recoveryUnverified means the deadline passed and the read failed.
	recoveryUnverified
)

// failureReason describes a missed deadline in a hold or Event. Workload
// read errors belong only in the controller logs.
func (outcome settleOutcome) failureReason() string {
	switch outcome {
	case notRecovered:
		return "the workloads moved off the node didn't recover in time"
	case recoveryUnverified:
		return "couldn't verify workload recovery by the deadline"
	default:
		return ""
	}
}

// settle waits for the workloads the drain moved to recover, by the recovery
// deadline, which counts from when the node entered its phase, and then for
// the settle time. While settling, it returns how long to wait. Once the
// workloads have recovered they aren't looked at again: a dip during the
// settle time isn't the update's doing.
func (r *Reconciler) settle(ctx context.Context, p *pass, s *State) (settleOutcome, time.Duration, error) {
	if s.RecoveredAt.IsZero() {
		recovered, err := r.Drainer.Recovered(ctx, s.Workloads)
		if (err != nil || !recovered) && p.now.Sub(s.Since) > p.settings.RecoveryDeadline {
			if err != nil {
				log.FromContext(ctx).Error(err, "Couldn't verify workload recovery by the deadline")

				return recoveryUnverified, 0, nil
			}

			return notRecovered, 0, nil
		}

		if err != nil {
			return settling, 0, err
		}

		if !recovered {
			return settling, pollInterval, nil
		}

		s.RecoveredAt = p.now
	}

	if wait := p.settings.SettleTime - p.now.Sub(s.RecoveredAt); wait > 0 {
		return settling, wait, nil
	}

	return settled, 0, nil
}

// rebuilt ends an update whose Node was replaced before finalize. While the
// Node is gone, it waits until the restart deadline, then holds the node,
// keeping the taint if the host may still restart.
func rebuilt(p *pass) (State, time.Duration, error) {
	if p.node != nil {
		return p.state.idle(p.now, "the Node was rebuilt during the update"), 0, nil
	}

	if p.now.Sub(p.state.Since) > p.settings.RestartDeadline {
		return p.state.held(p.now, "the Node is gone, and didn't come back in time", p.state.Phase == PhaseFinalizing), 0, nil
	}

	return p.state, pollInterval, nil
}

// waitForStatus waits for the agent to carry out the request. It must answer
// within the status deadline, with InProgress at least, and finish within the
// operation's deadline. An agent that misses either isn't working, so the node
// is held. InProgress alone doesn't prove the agent is working: one that
// keeps crashing writes it again each time it starts.
func waitForStatus(p *pass, status *contract.Status, deadline time.Duration, keepTaint bool) State {
	s := p.state
	waited := p.now.Sub(s.RequestedAt)

	switch {
	case status == nil && waited >= p.settings.StatusDeadline:
		return s.held(p.now, fmt.Sprintf("the agent didn't answer the %s request within %s", s.Request.Operation, p.settings.StatusDeadline), keepTaint)
	case waited >= deadline:
		return s.held(p.now, fmt.Sprintf("the agent didn't finish the %s request within %s", s.Request.Operation, deadline), keepTaint)
	default:
		return s
	}
}

// deleting ends the update of a Machine being deleted: the node is going, and
// the state that records its grant goes with the Machine, which its
// GrantFinalizer keeps until the grant is ended, or let go (endGrant).
func (r *Reconciler) deleting(p *pass) State {
	s := p.state
	if s.Phase.Updating() {
		s = s.idle(p.now, "the Machine is being deleted")
	}

	s.Workloads = nil
	s.RecoveredAt = time.Time{}

	return s
}

// releaseDeleted lets a Machine being deleted go, if it has the GrantFinalizer:
// nothing ends the grant of a Machine whose Site doesn't enable centerpivot.
func (r *Reconciler) releaseDeleted(ctx context.Context, machine *unboundedv1alpha3.Machine) error {
	if machine.DeletionTimestamp.IsZero() || !controllerutil.ContainsFinalizer(machine, names.GrantFinalizer) {
		return nil
	}

	patched := machine.DeepCopy()
	controllerutil.RemoveFinalizer(patched, names.GrantFinalizer)

	if err := r.Client.Patch(ctx, patched, client.MergeFromWithOptions(machine, client.MergeFromWithOptimisticLock{})); err != nil {
		return fmt.Errorf("let Machine %s go: %w", machine.Name, err)
	}

	log.FromContext(ctx).Info("Let a Machine being deleted go without ending its Nebraska grant: its Site doesn't enable centerpivot",
		"machine", machine.Name)

	return nil
}

// endGrant ends the grant the state has left to end, by telling Nebraska its
// update failed, as the node. One that can't be ended is let go once it's
// older than the Site's update timeout, a local cutoff: the Site's timeout is
// no longer than the Nebraska group's, so Nebraska may still count the grant
// as in progress until its own timeout, and then counts it as timed out. If
// the node's next check reaches the same server first, it finds the update
// still in progress and ends it then. So a grant on a server that's gone, or
// was never Nebraska, doesn't keep the node, or its Machine, waiting for good.
func (r *Reconciler) endGrant(ctx context.Context, p *pass) error {
	grant := p.state.EndGrant
	if grant == nil {
		return nil
	}

	err := r.reportFailure(ctx, p, grant)
	if err == nil {
		p.state.EndGrant = nil
		r.event(p, corev1.EventTypeNormal, "UpdateEnded", "reported the node's update to Nebraska as failed, which ends its grant")

		return nil
	}

	if p.now.Sub(grant.At) > p.settings.UpdateTimeout {
		p.state.EndGrant = nil
		r.event(p, corev1.EventTypeWarning, "GrantNotEnded", fmt.Sprintf(
			"the node's Nebraska grant couldn't be ended within the Site's updateTimeout, so it's let go; "+
				"Nebraska counts it as timed out at its own update timeout: %v", err))

		return nil
	}

	return err
}

func (r *Reconciler) reportFailure(ctx context.Context, p *pass, grant *Grant) error {
	ca, err := r.ca(ctx, p.settings)
	if err != nil {
		return err
	}

	if err := r.Nebraska.ReportFailure(ctx, ca, grant.check()); err != nil {
		return fmt.Errorf("end the update grant of Machine %s: %w", p.machine.Name, err)
	}

	return nil
}

// checkFor returns the update check to send as the node, for its app.
func (r *Reconciler) checkFor(p *pass) (omaha.Check, error) {
	info, err := agentInfoOf(p.node)
	if err != nil {
		return omaha.Check{}, err
	}

	app, err := p.settings.AppFor(p.node.Labels)
	if err != nil {
		return omaha.Check{}, err
	}

	track := p.node.Labels[names.TrackLabel]
	if track == "" {
		track = app.DefaultTrack
	}

	if track == "" {
		return omaha.Check{}, fmt.Errorf("the node has no track, and app %s no default track", app.Name)
	}

	arch, err := omaha.Arch(p.node.Labels[corev1.LabelArchStable])
	if err != nil {
		return omaha.Check{}, err
	}

	return omaha.Check{
		Server:    p.settings.Server,
		AppID:     app.AppID,
		Track:     track,
		MachineID: info.MachineID,
		Version:   info.CurrentVersion,
		Arch:      arch,
	}, nil
}

func (r *Reconciler) updateCheck(ctx context.Context, p *pass, check omaha.Check) (omaha.Result, error) {
	ca, err := r.ca(ctx, p.settings)
	if err != nil {
		return omaha.Result{}, err
	}

	return r.Nebraska.UpdateCheck(ctx, ca, check)
}

// ca returns the certificates that sign Nebraska's, from the Site's CA
// ConfigMap, or none, for the system's. A ConfigMap the Site names must hold
// them: leaving it out is how a Site asks for the system's.
func (r *Reconciler) ca(ctx context.Context, settings Settings) (string, error) {
	if settings.CAConfigMap == "" {
		return "", nil
	}

	var configMap corev1.ConfigMap
	if err := r.Reader.Get(ctx, client.ObjectKey{Namespace: r.Namespace, Name: settings.CAConfigMap}, &configMap); err != nil {
		return "", fmt.Errorf("get CA ConfigMap %s/%s: %w", r.Namespace, settings.CAConfigMap, err)
	}

	ca := configMap.Data["ca.crt"]
	if _, err := certPool(ca); err != nil {
		return "", fmt.Errorf("CA ConfigMap %s/%s: %w", r.Namespace, settings.CAConfigMap, err)
	}

	return ca, nil
}

// syncNode gives the Node the taint and request its state calls for. An Idle
// or Held node carries no request, so an agent that starts late can't act on
// an old one, and take a grant nothing ends. Otherwise a request stays until
// the next: the agent's statuses refer to it. A request goes only to the Node
// its update started on: a Node rebuilt since may report the update's commit,
// but must not be asked to carry out a step its predecessor was drained for.
// A request is written only with writeRequest, once the pass has checked its
// deadlines. While the node uses a slot or is held, it also carries
// Karpenter's do-not-disrupt, unless something else set it, which the service
// then leaves alone.
func (r *Reconciler) syncNode(ctx context.Context, node *corev1.Node, state State, writeRequest bool) error {
	if node == nil {
		return nil
	}

	patched := node.DeepCopy()
	setTaint(patched, state.Tainted())

	if patched.Annotations == nil {
		patched.Annotations = map[string]string{}
	}

	switch request := state.RequestToWrite(); {
	case request != nil && state.NodeUID != "" && node.UID != state.NodeUID:
		// Not this Node's update: leave its annotations alone.
	case request != nil && !writeRequest:
		// Not yet: its deadline may have passed.
	case request != nil:
		value, err := request.Marshal()
		if err != nil {
			return err
		}

		patched.Annotations[Keys.Request] = value
	case state.Phase == PhaseIdle || state.Phase == PhaseHeld:
		delete(patched.Annotations, Keys.Request)
	}

	for _, protection := range autoscalerProtections {
		_, set := patched.Annotations[protection.annotation]
		_, ours := patched.Annotations[protection.marker]

		switch keep := state.DoNotDisrupt(); {
		case keep && !set:
			patched.Annotations[protection.annotation] = "true"
			patched.Annotations[protection.marker] = "true"
		case !keep && ours:
			delete(patched.Annotations, protection.annotation)
			delete(patched.Annotations, protection.marker)
		}
	}

	return r.patchNode(ctx, node, patched)
}

// autoscalerProtection is a Node annotation that keeps an autoscaler from
// removing the node, and the marker that shows the service set it.
type autoscalerProtection struct{ annotation, marker string }

// autoscalerProtections keep Karpenter and the Cluster Autoscaler from removing
// a node that updates or is held. Each is set and removed on its own, so one
// something else set stays, whichever autoscaler it's for.
var autoscalerProtections = []autoscalerProtection{
	{annotation: names.KarpenterDoNotDisrupt, marker: names.DoNotDisruptAnnotation},
	{annotation: names.ClusterAutoscalerScaleDownDisabled, marker: names.ScaleDownDisabledAnnotation},
}

// patchNode writes the changes from node to patched, if any. The patch
// carries the Node's resourceVersion.
func (r *Reconciler) patchNode(ctx context.Context, node, patched *corev1.Node) error {
	if maps.Equal(patched.Annotations, node.Annotations) && hasTaint(patched) == hasTaint(node) {
		return nil
	}

	if err := r.Client.Patch(ctx, patched, client.MergeFromWithOptions(node, client.MergeFromWithOptimisticLock{})); err != nil {
		return fmt.Errorf("patch Node %s: %w", node.Name, err)
	}

	*node = *patched

	return nil
}

// logNodeWriteFailure logs a Node write that failed. A conflict, a Node that
// changed since the pass read it, is routine, and the next pass writes the
// Node, so it's logged only at debug level.
func logNodeWriteFailure(ctx context.Context, err error, msg string) {
	if apierrors.IsConflict(err) {
		log.FromContext(ctx).V(1).Info(msg, "err", err)

		return
	}

	log.FromContext(ctx).Error(err, msg)
}

func (r *Reconciler) event(p *pass, eventType, reason, note string) {
	if r.Recorder == nil {
		return
	}

	var regarding runtime.Object = p.machine
	if p.node != nil {
		regarding = p.node
	}

	r.Recorder.Eventf(regarding, nil, eventType, reason, "Update", "%s", note)
}

// answer returns the node's status under key if it answers the request.
func answer(node *corev1.Node, key string, request *contract.Request) *contract.Status {
	if node == nil || request == nil {
		return nil
	}

	value, ok := node.Annotations[key]
	if !ok {
		return nil
	}

	status, err := contract.ParseStatus(value)
	if err != nil || !status.Answers(*request) {
		return nil
	}

	return &status
}

// agentInfoOf returns the node's agent-info, which must have a version.
func agentInfoOf(node *corev1.Node) (identity.AgentInfo, error) {
	value, ok := node.Annotations[names.AgentInfoAnnotation]
	if !ok {
		return identity.AgentInfo{}, errors.New("the node has no agent-info")
	}

	info, err := identity.ParseAgentInfo(value)
	if err != nil {
		return identity.AgentInfo{}, err
	}

	if info.CurrentVersion == "" {
		return info, errors.New("the node's agent-info has no version")
	}

	return info, nil
}

// sourceOf returns the source a request for the check's grant names.
func sourceOf(check omaha.Check) contract.Source {
	return contract.Source{Server: check.Server, AppID: check.AppID, Track: check.Track}
}

func requestSource(request *contract.Request) contract.Source {
	return contract.Source{Server: request.Server, AppID: request.AppID, Track: request.Track}
}

// appName returns the name of the app the node runs, or "" while its Node
// doesn't exist or names no app of the Site.
func appName(p *pass) string {
	if p.node == nil {
		return ""
	}

	app, err := p.settings.AppFor(p.node.Labels)
	if err != nil {
		return ""
	}

	return app.Name
}

// siteOf returns the node's Site: the one whose slot it took, while it still
// uses the slot, holds or has a grant to end, or is held; otherwise its
// Node's label, or, while its Node doesn't exist, its Machine's.
func siteOf(node *corev1.Node, machine *unboundedv1alpha3.Machine, state State) string {
	if state.Site != "" && (state.UsesSlot() || state.holdsGrant() || state.Phase == PhaseHeld) {
		return state.Site
	}

	if node != nil {
		if site := siteLabel(node.Labels); site != "" {
			return site
		}
	}

	return siteLabel(machine.Labels)
}

// siteLabel returns the Site labels name, as the host agent reads them: the
// site label, or else its deprecated unbounded-net key, which a node may still
// be registered with.
func siteLabel(labels map[string]string) string {
	for _, key := range []string{unboundedv1alpha3.MachineSiteLabelKey, netv1alpha1.SiteLabelKey} {
		if site := strings.TrimSpace(labels[key]); site != "" {
			return site
		}
	}

	return ""
}

func ready(node *corev1.Node) bool {
	for _, condition := range node.Status.Conditions {
		if condition.Type == corev1.NodeReady {
			return condition.Status == corev1.ConditionTrue
		}
	}

	return false
}

func hasTaint(node *corev1.Node) bool {
	for _, taint := range node.Spec.Taints {
		if taint.Key == names.UpdatingTaint {
			return true
		}
	}

	return false
}

// setTaint adds or removes the updating taint, leaving every other taint.
func setTaint(node *corev1.Node, tainted bool) {
	if hasTaint(node) == tainted {
		return
	}

	if tainted {
		node.Spec.Taints = append(node.Spec.Taints, corev1.Taint{Key: names.UpdatingTaint, Effect: corev1.TaintEffectNoSchedule})

		return
	}

	taints := node.Spec.Taints[:0:0]
	for _, taint := range node.Spec.Taints {
		if taint.Key != names.UpdatingTaint {
			taints = append(taints, taint)
		}
	}

	node.Spec.Taints = taints
}
