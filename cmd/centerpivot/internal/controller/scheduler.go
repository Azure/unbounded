// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"cmp"
	"context"
	"fmt"
	"slices"
	"strings"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/utils/clock"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/log"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
)

// Scheduler hands out update slots. It is the only writer of the Checking
// phase; the Reconciler takes the node from there. It runs only on the leader.
type Scheduler struct {
	Policies   *Policies
	Client     client.Client
	RequestKey string
	Clock      clock.PassiveClock
	Interval   time.Duration
	// Wake runs a pass before the next Interval, when a slot frees.
	Wake Wakeup
	// Writes is shared with the reconciler.
	Writes *Writes
}

// Wakeup asks the scheduler for a pass. Asks made while one is pending are
// merged.
type Wakeup chan struct{}

// NewWakeup returns a Wakeup for one scheduler.
func NewWakeup() Wakeup { return make(Wakeup, 1) }

// Signal asks for a pass, without waiting. A nil Wakeup does nothing.
func (w Wakeup) Signal() {
	select {
	case w <- struct{}{}:
	default:
	}
}

// Start runs a pass every Interval, and when woken, until ctx ends.
func (s *Scheduler) Start(ctx context.Context) error {
	ticker := time.NewTicker(s.Interval)
	defer ticker.Stop()

	for {
		if err := s.Schedule(ctx); err != nil {
			log.FromContext(ctx).Error(err, "Scheduling updates failed")
		}

		select {
		case <-ctx.Done():
			return nil
		case <-ticker.C:
		case <-s.Wake:
		}
	}
}

// candidate is a node due for a check.
type candidate struct {
	app     string
	machine *unboundedv1alpha3.Machine
	state   State
	canary  bool
	name    string
}

// nodeUsage combines all Machines naming one Node, even across policies.
type nodeUsage struct {
	machines    int
	unavailable bool
}

// group tracks one policy budget during a scheduling pass.
type group struct {
	fleet           fleet
	settings        Settings
	revision        string
	missingIdentity bool
	stateError      bool
	// invalid says why the policy's settings give no slots.
	invalid error
	// managed maps a Node to its update phase in this policy, or "" if idle or held.
	managed map[string]Phase
	free    int
	due     []candidate
	// heldBack is set when a due node waits for a hold on its app.
	heldBack   bool
	backingOff int
}

// Schedule gives each policy's free slots to its nodes due for a check. A hold
// after a node restarted into a new version stops that app in every policy.
func (s *Scheduler) Schedule(ctx context.Context) error {
	now := s.Clock.Now().UTC().Truncate(time.Second)

	groups, err := s.Policies.load(ctx)
	if err != nil {
		return err
	}

	if groups == nil {
		return nil
	}

	nodes, err := s.nodesByName(ctx)
	if err != nil {
		return err
	}

	var machines unboundedv1alpha3.MachineList
	if err := s.Client.List(ctx, &machines); err != nil {
		return fmt.Errorf("list Machines: %w", err)
	}

	busy, err := s.busyMachines(ctx)
	if err != nil {
		return err
	}

	// A Machine in another policy, even one that's turned off, can still put
	// the Node out of service. Count that against every policy managing it.
	usage := map[string]nodeUsage{}

	for i := range machines.Items {
		machine := &machines.Items[i]
		name := machine.NodeName()
		node := nodes[name]

		u := usage[name]
		if u.machines == 0 {
			// The Machine can already be Idle while the Node still carries the taint.
			u.unavailable = node == nil || hasTaint(node) || !ready(node) || node.Spec.Unschedulable
		}

		u.machines++
		usage[name] = u
	}

	held := map[string]bool{}
	// heldApps is keyed by app ID in lower case: Nebraska compares app IDs
	// regardless of case, so a hold does too.
	heldApps := map[string]string{}
	// ending holds the Nebraska servers on which a node has a grant left to
	// end.
	ending := map[string]bool{}

	for i := range machines.Items {
		machine := &machines.Items[i]
		name := machine.NodeName()

		state := StateOf(machine)
		u := usage[name]

		stateErr := state.validate(machine)
		if stateErr != nil {
			log.FromContext(ctx).Error(stateErr, "Isolating a Machine with incompatible update state", "machine", machine.Name)

			u.unavailable = true

			for _, group := range []string{state.Policy, machine.Labels[names.PolicyLabel]} {
				if affected := groups[group]; affected != nil {
					affected.countMachine(name, state.Phase)
					affected.stateError = true
				}
			}
		}

		if state.foreignRequest(nodes[name], s.RequestKey) ||
			(state.RequestKey != "" && s.RequestKey != "" && state.RequestKey != s.RequestKey && state.ownsRequest(nodes[name], state.RequestKey)) {
			u.unavailable = true

			log.FromContext(ctx).V(1).Info("Skipping a Node with an unrecognized update request", "node", name, "key", s.RequestKey)
		}

		stale := s.Writes.Stale(machine)
		u.unavailable = u.unavailable || state.UsesSlot() ||
			!machine.DeletionTimestamp.IsZero() || stale || busy[machine.Name]
		usage[name] = u

		// Disabled groups still protect others using the same app or server.
		slots := groups[machine.Labels[names.PolicyLabel]]

		group := groups[state.Policy]
		if state.Policy == "" || stale {
			group = slots
		}

		if group != nil {
			if stale && state.Phase == PhaseIdle && nodes[name] != nil {
				if app, err := group.settings.AppFor(nodes[name].Labels); err == nil {
					if state.ReservedApp != strings.ToLower(app.AppID) || state.Policy != machine.Labels[names.PolicyLabel] {
						// The old app's outcomes don't belong to this reservation.
						state.ProbeFailedAt = time.Time{}
						state.ProbeSucceededAt = time.Time{}
					}

					state.ReservedApp = strings.ToLower(app.AppID)
				}
			}

			group.fleet.observe(state, stale, now)
		}

		// When cleanup cannot run, stop blocking the server at the grant's
		// original cutoff. Preserve the record and finalizer for repair.
		budget := DefaultUpdateTimeout
		if state.Timing != nil && state.Timing.Update > 0 {
			budget = state.Timing.Update
		}

		canEnd := u.machines == 1 && stateErr == nil
		if grant := state.EndGrant; grant != nil && (canEnd || now.Sub(grant.At) <= budget) {
			ending[grant.Server] = true
		}

		if state.Phase != PhaseHeld {
			continue
		}

		held[name] = true

		if app := state.heldAppID(); app != "" {
			heldApps[app] = machine.Name
		}
	}

	for i := range machines.Items {
		machine := &machines.Items[i]
		name := machine.NodeName()
		node := nodes[name]

		state := StateOf(machine)
		// Charge both budgets until a reassigned worker is safe again.
		label := machine.Labels[names.PolicyLabel]
		if old := groups[state.Policy]; old != nil && state.Policy != label && (state.outstanding() || node != nil && hasTaint(node)) {
			old.countMachine(name, state.Phase)
		}

		slots := groups[label]
		if slots == nil {
			continue
		}

		slots.countMachine(name, state.Phase)

		if node != nil {
			if _, err := agentInfoOf(node); err != nil || !s.Policies.publishesIdentity(node) {
				u := usage[name]
				u.unavailable = true
				usage[name] = u
				slots.missingIdentity = true

				continue
			}
		}

		if usage[name].machines > 1 {
			log.FromContext(ctx).V(1).Info("Not updating a Node that more than one Machine names", "node", name, "machine", machine.Name)

			continue
		}

		if now.Before(state.RetryAt) {
			slots.backingOff++
		}

		// Only the reconciler may release the finalizer. Even after a grant
		// ends it can still protect a request left under a previous prefix.
		if node == nil || usage[name].unavailable || state.Phase != PhaseIdle || state.EndGrant != nil ||
			slices.Contains(machine.Finalizers, names.GrantFinalizer) ||
			node.Labels[names.PausedLabel] == "true" || !due(node, state, slots.settings, now) {
			continue
		}

		// A node without an app gets its slot, and Checking says why it
		// can't be checked.
		var id string
		if app, err := slots.settings.AppFor(node.Labels); err == nil {
			id = strings.ToLower(app.AppID)
			// A cleared hold may delay a new reservation for one cache
			// grace period. Existing updates verify recent holds directly.
			if heldApps[id] != "" || len(s.Writes.recentHolds(id)) > 0 {
				slots.heldBack = true
				continue
			}
		}

		slots.due = append(slots.due, candidate{app: id, machine: machine, state: state, canary: node.Labels[names.CanaryLabel] == "true", name: node.Name})
	}

	for app, machine := range heldApps {
		log.FromContext(ctx).Info("No update of an app starts while a node is held", "appID", app, "machine", machine)
	}

	// Publish a complete inventory after all lookups and before any writes.
	heldGauge.Set(float64(len(held)))
	nodesGauge.Reset()
	updatingGauge.Reset()
	blockedGauge.Reset()
	compatibilityGauge.Reset()

	for policyName, slots := range groups {
		compatibilityGauge.WithLabelValues(policyName).Set(float64(slots.backingOff))
		unavailable, updating := slots.countNodes(policyName, nodes, usage, s.Policies)

		if slots.heldBack {
			blockedGauge.WithLabelValues(policyName, "held").Set(1)
		}

		if slots.missingIdentity {
			blockedGauge.WithLabelValues(policyName, "missing_identity").Set(1)
		}

		if slots.stateError {
			blockedGauge.WithLabelValues(policyName, "invalid_state").Set(1)
		}

		if slots.invalid != nil {
			blockedGauge.WithLabelValues(policyName, "invalid_settings").Set(1)
			log.FromContext(ctx).Error(slots.invalid, "No update starts under a policy whose settings aren't valid", "policy", policyName)

			continue
		}

		// A grant left to end on the policy's Nebraska may mean it isn't
		// answering, as after a check whose answer was lost: no node starts
		// there until the grant is ended, or let go, so an outage doesn't
		// leave a grant to end on every node in turn.
		if ending[slots.settings.Server] {
			if len(slots.due) > 0 {
				blockedGauge.WithLabelValues(policyName, "ending_grants").Set(1)
			}

			continue
		}

		slots.free = slots.settings.Slots(len(slots.managed)) - unavailable
		// Nodes that aren't updating use every slot, so nothing frees one.
		if slots.free <= 0 && len(slots.due) > 0 && updating == 0 {
			blockedGauge.WithLabelValues(policyName, "unavailable").Set(1)
		}
	}

	for policyName, slots := range groups {
		if slots.free <= 0 || len(slots.due) == 0 {
			continue
		}

		slices.SortFunc(slots.due, func(a, b candidate) int {
			if a.canary != b.canary {
				if a.canary {
					return -1
				}

				return 1
			}

			return cmp.Or(a.state.LastCheck.Compare(b.state.LastCheck), cmp.Compare(a.name, b.name))
		})

		remaining := slots.settings.MaxStartsPerMinute - slots.fleet.starts
		if remaining <= 0 {
			blockedGauge.WithLabelValues(policyName, "rate_limit").Set(1)
			continue
		}

		limits := slots.fleet.probeLimits()
		// Bound a stale sweep without one ConfigMap read per Machine. Each
		// reservation is rechecked before a grant or a new stage can start.
		checkedAt := now
		reservations := 0

		for _, c := range slots.due {
			if slots.free <= 0 {
				break
			}

			if remaining <= 0 {
				blockedGauge.WithLabelValues(policyName, "rate_limit").Set(1)
				break
			}

			if n, limited := limits[c.app]; limited && n <= 0 {
				blockedGauge.WithLabelValues(policyName, "probing").Set(1)
				continue
			}

			if reservations%16 == 0 || s.Clock.Now().Sub(checkedAt) >= time.Second {
				fresh, err := s.Policies.load(ctx)
				if err != nil {
					return err
				}

				g := fresh[policyName]
				if g == nil || g.invalid != nil || g.revision != slots.revision || g.settings.MaxStartsPerMinute != slots.settings.MaxStartsPerMinute {
					break
				}

				checkedAt = s.Clock.Now()
			}

			reservations++

			state := c.state
			if state.Policy != policyName || state.ReservedApp != c.app {
				state.ProbeFailedAt = time.Time{}
				state.ProbeSucceededAt = time.Time{}
			}

			state.ReservedApp = c.app
			state.Phase = PhaseChecking
			state.ReservedAt = s.Clock.Now().UTC().Truncate(time.Second)
			state.Timing = timingFor(slots.settings)

			state.Admission = slots.admission(nodes[c.name])
			state.RetryAt = time.Time{}
			state.Policy = policyName
			state.Since = state.ReservedAt

			err := writeState(ctx, s.Client, s.Writes, c.machine, state)
			if apierrors.IsConflict(err) {
				continue
			}

			if err != nil {
				return err
			}

			slots.free--
			remaining--

			if _, limited := limits[c.app]; limited {
				limits[c.app]--
			}

			log.FromContext(ctx).Info("Gave an update slot", "node", c.name)
		}
	}

	return nil
}

// Count each Node once. Pick the first active phase alphabetically so the
// metric stays stable even when multiple Machines name the same Node.
func (slots *group) countMachine(name string, phase Phase) {
	current := slots.managed[name]
	if phase.Updating() && (current == "" || phase < current) {
		current = phase
	}

	slots.managed[name] = current
}

// countNodes publishes the policy's node counts and returns how many are
// unavailable and how many are updating.
func (slots *group) countNodes(policyName string, nodes map[string]*corev1.Node, usage map[string]nodeUsage, policies *Policies) (int, int) {
	unavailable, updating := 0, 0
	for name, phase := range slots.managed {
		if usage[name].unavailable {
			unavailable++
		}

		if phase != "" {
			updating++

			updatingGauge.WithLabelValues(policyName, string(phase)).Inc()
		}

		node := nodes[name]
		if node == nil || !policies.publishesIdentity(node) {
			continue
		}

		if info, err := agentInfoOf(node); err == nil {
			label := ""
			if app, err := slots.settings.AppFor(node.Labels); err == nil {
				label = app.Name
			}

			nodesGauge.WithLabelValues(policyName, label, info.CurrentVersion).Inc()
		}
	}

	return unavailable, updating
}

func (s *Scheduler) nodesByName(ctx context.Context) (map[string]*corev1.Node, error) {
	var list corev1.NodeList
	if err := s.Client.List(ctx, &list); err != nil {
		return nil, fmt.Errorf("list Nodes: %w", err)
	}

	nodes := make(map[string]*corev1.Node, len(list.Items))
	for i := range list.Items {
		nodes[list.Items[i].Name] = &list.Items[i]
	}

	return nodes, nil
}

// busyMachines returns the Machines with an unfinished MachineOperation: other
// maintenance may restart or replace them. A held operation doesn't count: it
// doesn't run until a rollout releases it, and doesn't make other work on its
// Machine wait.
func (s *Scheduler) busyMachines(ctx context.Context) (map[string]bool, error) {
	if !s.Policies.MachineOperations {
		return nil, nil
	}

	var list unboundedv1alpha3.MachineOperationList
	if err := s.Client.List(ctx, &list); err != nil {
		return nil, fmt.Errorf("list MachineOperations: %w", err)
	}

	busy := map[string]bool{}

	for i := range list.Items {
		operation := &list.Items[i]
		if operation.Spec.MachineRef != "" && !operation.Status.IsTerminal() && !operation.IsHeld() {
			busy[operation.Spec.MachineRef] = true
		}
	}

	return busy, nil
}

// due reports whether the node is due for a check: checked longer ago than the
// check interval, with a version to check from.
func due(node *corev1.Node, state State, settings Settings, now time.Time) bool {
	if now.Sub(state.ReservedAt) < time.Minute || now.Before(state.RetryAt) || (!state.LastCheck.IsZero() && now.Sub(state.LastCheck) < settings.CheckInterval) {
		return false
	}

	_, err := agentInfoOf(node)

	return err == nil
}
