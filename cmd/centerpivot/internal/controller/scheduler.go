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
	"github.com/Azure/unbounded/internal/machineconfigs"
)

// Scheduler hands out update slots. It is the only writer of the Checking
// phase; the Reconciler takes the node from there. It runs only on the leader.
type Scheduler struct {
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
	machine *unboundedv1alpha3.Machine
	state   State
	canary  bool
	name    string
}

// nodeUsage combines all Machines naming one Node, even across Sites.
type nodeUsage struct {
	machines    int
	unavailable bool
}

// A configuration informer may never finish its initial sync. Bound the
// wait for all missing Nodes together, well within the scheduler interval.
const configurationTimeout = 5 * time.Second

// site is one Site's slots.
type site struct {
	settings Settings
	// invalid says why the Site's settings give no slots.
	invalid error
	// uncertain means a missing Node's registration labels couldn't be read.
	uncertain bool
	// managed maps a Node to its update phase in this Site, or "" if idle or held.
	managed map[string]Phase
	free    int
	due     []candidate
	// heldBack is set when a due node waits for a hold on its app.
	heldBack   bool
	backingOff int
}

// Schedule gives each Site's free slots to its nodes due for a check. A hold
// after a node restarted into a new version stops that app in every Site.
func (s *Scheduler) Schedule(ctx context.Context) error {
	now := s.Clock.Now().UTC().Truncate(time.Second)

	sites, err := s.sites(ctx)
	if err != nil {
		return err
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

	// A Machine in another Site, even one that's turned off, can still put
	// the Node out of service. Count that against every Site managing it.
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
		if state.foreignRequest(nodes[name], s.RequestKey) ||
			(state.RequestKey != "" && s.RequestKey != "" && state.RequestKey != s.RequestKey && state.ownsRequest(nodes[name], state.RequestKey)) {
			u.unavailable = true

			log.FromContext(ctx).V(1).Info("Skipping a Node with an unrecognized update request", "node", name, "key", s.RequestKey)
		}

		u.unavailable = u.unavailable || state.UsesSlot() ||
			!machine.DeletionTimestamp.IsZero() || s.Writes.Stale(machine) || busy[machine.Name]
		usage[name] = u

		// Unlike availability, grants and holds belong to their original
		// Site. One turned off doesn't block the others.
		slots := sites[siteOf(nodes[name], machine, state)]
		if slots == nil {
			continue
		}

		// With duplicate Machines the reconciler can't even try to end the
		// grant. Stop waiting at its usual cutoff, leaving the grant and
		// finalizer for the reconciler once the duplicate is corrected.
		budget := slots.settings.UpdateTimeout
		if state.Timing != nil {
			budget = min(budget, state.Timing.Update)
		}

		if grant := state.EndGrant; grant != nil && (u.machines == 1 || now.Sub(grant.At) <= budget) {
			ending[grant.Server] = true
		}

		if state.Phase != PhaseHeld {
			continue
		}

		held[name] = true

		if state.HeldApp != "" {
			heldApps[strings.ToLower(state.HeldApp)] = machine.Name
		}
	}

	lookupCtx, cancel := context.WithTimeout(ctx, configurationTimeout)
	defer cancel()

	for i := range machines.Items {
		machine := &machines.Items[i]
		name := machine.NodeName()
		node := nodes[name]
		state := StateOf(machine)

		slots, err := s.managedSite(lookupCtx, sites, node, machine, state)
		if err != nil {
			return err
		}

		if slots == nil {
			continue
		}

		// Conflicting update phases have no authoritative winner. Pick the
		// first alphabetically for a stable metric independent of list order.
		phase := slots.managed[name]
		if state.Phase.Updating() && (phase == "" || state.Phase < phase) {
			phase = state.Phase
		}

		slots.managed[name] = phase

		if usage[name].machines > 1 {
			log.FromContext(ctx).V(1).Info("Not updating a Node that more than one Machine names", "node", name, "machine", machine.Name)

			continue
		}

		// Only the reconciler may release the finalizer. Even after a grant
		// ends it can still protect a request left under a previous prefix.
		if now.Before(state.RetryAt) {
			slots.backingOff++
		}

		if node == nil || usage[name].unavailable || state.Phase != PhaseIdle || state.EndGrant != nil ||
			slices.Contains(machine.Finalizers, names.GrantFinalizer) ||
			node.Labels[names.PausedLabel] == "true" || !due(node, state, slots.settings, now) {
			continue
		}

		// A node without an app gets its slot, and Checking says why it
		// can't be checked.
		if app, err := slots.settings.AppFor(node.Labels); err == nil && heldApps[strings.ToLower(app.AppID)] != "" {
			slots.heldBack = true

			continue
		}

		slots.due = append(slots.due, candidate{machine: machine, state: state, canary: node.Labels[names.CanaryLabel] == "true", name: node.Name})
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

	for siteName, slots := range sites {
		compatibilityGauge.WithLabelValues(siteName).Set(float64(slots.backingOff))
		unavailable, updating := slots.countNodes(siteName, nodes, usage)

		if slots.heldBack {
			blockedGauge.WithLabelValues(siteName, "held").Set(1)
		}

		if slots.invalid != nil {
			blockedGauge.WithLabelValues(siteName, "invalid_settings").Set(1)
			log.FromContext(ctx).Error(slots.invalid, "No update starts in a Site whose settings aren't valid", "site", siteName)

			continue
		}

		if slots.uncertain {
			blockedGauge.WithLabelValues(siteName, "configuration_error").Set(1)

			continue
		}

		// A grant left to end on the Site's Nebraska may mean it isn't
		// answering, as after a check whose answer was lost: no node starts
		// there until the grant is ended, or let go, so an outage doesn't
		// leave a grant to end on every node in turn.
		if ending[slots.settings.Server] {
			if len(slots.due) > 0 {
				blockedGauge.WithLabelValues(siteName, "ending_grants").Set(1)
			}

			continue
		}

		slots.free = slots.settings.Slots(len(slots.managed)) - unavailable
		// Nodes that aren't updating use every slot, so nothing frees one.
		if slots.free <= 0 && len(slots.due) > 0 && updating == 0 {
			blockedGauge.WithLabelValues(siteName, "unavailable").Set(1)
		}
	}

	for siteName, slots := range sites {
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

		for _, c := range slots.due[:min(slots.free, len(slots.due))] {
			state := c.state
			state.Phase = PhaseChecking
			state.Timing = nil
			state.RetryAt = time.Time{}
			state.Site = siteName
			state.Since = now

			err := writeState(ctx, s.Client, s.Writes, c.machine, state)
			if apierrors.IsConflict(err) {
				continue
			}

			if err != nil {
				return err
			}

			log.FromContext(ctx).Info("Gave an update slot", "node", c.name)
		}
	}

	return nil
}

// managedSite returns the Site that counts the node, or nil for an unmanaged
// node. A node keeps counting until it releases its slot and loses its taint.
func (s *Scheduler) managedSite(ctx context.Context, sites map[string]*site, node *corev1.Node, machine *unboundedv1alpha3.Machine, state State) (*site, error) {
	name := siteOf(node, machine, state)
	if name != "" && (sites[name] == nil || state.UsesSlot()) {
		return sites[name], nil
	}

	if node != nil {
		if node.Labels[names.ManagedLabel] == "true" || hasTaint(node) {
			return sites[name], nil
		}

		return nil, nil
	}

	// While the Node is gone, use one read of its registration labels for
	// both membership and management. They can override its last update's
	// Site, so without a known Site a failed read puts every Site in doubt.
	labels, err := s.nodeLabels(ctx, machine)
	if err != nil {
		if name == "" {
			return nil, fmt.Errorf("can't determine which Site is missing a Node: %w", err)
		}

		if !sites[name].uncertain {
			sites[name].uncertain = true
			log.FromContext(ctx).Error(err, "Can't count managed nodes in the Site", "site", name)
		}

		return nil, nil
	}

	if state.UsesSlot() || labels[names.ManagedLabel] == "true" {
		return sites[cmp.Or(name, siteLabel(labels), state.Site)], nil
	}

	return nil, nil
}

// countNodes publishes the Site's node counts and returns how many are
// unavailable and how many are updating.
func (slots *site) countNodes(siteName string, nodes map[string]*corev1.Node, usage map[string]nodeUsage) (int, int) {
	unavailable, updating := 0, 0
	for name, phase := range slots.managed {
		if usage[name].unavailable {
			unavailable++
		}

		if phase != "" {
			updating++

			updatingGauge.WithLabelValues(siteName, string(phase)).Inc()
		}

		node := nodes[name]
		if node == nil {
			continue
		}

		if info, err := agentInfoOf(node); err == nil {
			label := ""
			if app, err := slots.settings.AppFor(node.Labels); err == nil {
				label = app.Name
			}

			nodesGauge.WithLabelValues(siteName, label, info.CurrentVersion).Inc()
		}
	}

	return unavailable, updating
}

// nodeLabels returns the labels kubelet registers the Machine's Node with, as
// the host agent works them out: its MachineConfigurationVersion's, when it
// names a configuration whose template sets them, and otherwise the
// Machine's own.
func (s *Scheduler) nodeLabels(ctx context.Context, machine *unboundedv1alpha3.Machine) (map[string]string, error) {
	var labels map[string]string
	if machine.Spec.Kubernetes != nil {
		labels = machine.Spec.Kubernetes.NodeLabels
	}

	if machine.Spec.ConfigurationRef == nil {
		return labels, nil
	}

	version, err := machineconfigs.ResolveVersionFromRef(ctx, s.Client, machine.Spec.ConfigurationRef)
	if apierrors.IsNotFound(err) {
		return labels, nil
	}

	if err != nil {
		return nil, fmt.Errorf("the configuration of Machine %s: %w", machine.Name, err)
	}

	if template := version.Spec.Template.Kubernetes; template != nil && template.NodeLabels != nil {
		return template.NodeLabels, nil
	}

	return labels, nil
}

// sites returns the slots of every Site that enables centerpivot.
func (s *Scheduler) sites(ctx context.Context) (map[string]*site, error) {
	var list unboundedv1alpha3.SiteList
	if err := s.Client.List(ctx, &list); err != nil {
		return nil, fmt.Errorf("list Sites: %w", err)
	}

	sites := map[string]*site{}

	for i := range list.Items {
		if settings, ok := SettingsFor(&list.Items[i]); ok {
			sites[list.Items[i].Name] = &site{settings: settings, invalid: settings.Validate(), managed: map[string]Phase{}}
		}
	}

	return sites, nil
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
	if now.Before(state.RetryAt) || (!state.LastCheck.IsZero() && now.Sub(state.LastCheck) < settings.CheckInterval) {
		return false
	}

	_, err := agentInfoOf(node)

	return err == nil
}
