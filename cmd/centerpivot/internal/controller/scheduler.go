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
	Client   client.Client
	Clock    clock.PassiveClock
	Interval time.Duration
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

// site is one Site's slots.
type site struct {
	settings Settings
	// invalid says why the Site's settings give no slots.
	invalid     error
	managed     int
	unavailable int
	updating    int
	due         []candidate
	// heldBack is set when a due node waits for a hold on its app.
	heldBack bool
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

	// The reconciler acts only on a Node with one Machine. Another Machine
	// naming the same Node is a mistake, or a forgery, and gets no slot.
	machinesOf := map[string]int{}
	for i := range machines.Items {
		machinesOf[machines.Items[i].NodeName()]++
	}

	held := 0
	// heldApps is keyed by app ID in lower case: Nebraska compares app IDs
	// regardless of case, so a hold does too.
	heldApps := map[string]string{}
	// ending holds the Nebraska servers on which a node has a grant left to
	// end.
	ending := map[string]bool{}

	for i := range machines.Items {
		machine := &machines.Items[i]

		// Only a Site that enables the service has its grants ended and its
		// holds cleared: one turned off doesn't stop the others.
		state := StateOf(machine)
		if sites[siteOf(nodes[machine.NodeName()], machine, state)] == nil {
			continue
		}

		if state.EndGrant != nil {
			ending[state.EndGrant.Server] = true
		}

		if state.Phase != PhaseHeld {
			continue
		}

		held++

		if state.HeldApp != "" {
			heldApps[strings.ToLower(state.HeldApp)] = machine.Name
		}
	}

	heldGauge.Set(float64(held))
	nodesGauge.Reset()
	updatingGauge.Reset()
	blockedGauge.Reset()

	for i := range machines.Items {
		machine := &machines.Items[i]
		// node is nil while the Machine's Node doesn't exist.
		node := nodes[machine.NodeName()]
		state := StateOf(machine)

		siteName, err := s.machineSite(ctx, node, machine, state)
		if err != nil {
			return err
		}

		// An update already under way still counts.
		if machinesOf[machine.NodeName()] > 1 && !state.Phase.Updating() {
			log.FromContext(ctx).V(1).Info("Not updating a Node that more than one Machine names",
				"node", machine.NodeName(), "machine", machine.Name)

			continue
		}

		slots := sites[siteName]
		if slots == nil {
			continue
		}

		managed, err := s.managed(ctx, node, machine, state)
		if err != nil {
			return err
		}

		if !managed {
			continue
		}

		slots.managed++

		if state.Phase.Updating() {
			slots.updating++

			updatingGauge.WithLabelValues(siteName, string(state.Phase)).Inc()
		}

		// Each node unavailable for any reason uses one slot, including a
		// Machine whose Node doesn't exist, or that's being deleted, and one
		// whose state the cache shows from before this process wrote it,
		// since it may be updating. A held node does while it keeps its
		// taint, and otherwise once the workloads it moved have recovered.
		unavailable := node == nil || !machine.DeletionTimestamp.IsZero() || s.Writes.Stale(machine) ||
			state.UsesSlot() || !ready(node) || node.Spec.Unschedulable || busy[machine.Name]
		if unavailable {
			slots.unavailable++
		}

		if node == nil {
			continue
		}

		app, appErr := slots.settings.AppFor(node.Labels)

		if info, err := agentInfoOf(node); err == nil {
			nodesGauge.WithLabelValues(siteName, app.Name, info.CurrentVersion).Inc()
		}

		// A grant left to end must end before the node's next check.
		if unavailable || state.Phase != PhaseIdle || state.EndGrant != nil || node.Labels[names.PausedLabel] == "true" || !due(node, state, slots.settings, now) {
			continue
		}

		// A node without an app gets its slot, and Checking says why it
		// can't be checked.
		if appErr == nil && heldApps[strings.ToLower(app.AppID)] != "" {
			slots.heldBack = true

			continue
		}

		slots.due = append(slots.due, candidate{machine: machine, state: state, canary: node.Labels[names.CanaryLabel] == "true", name: node.Name})
	}

	for app, machine := range heldApps {
		log.FromContext(ctx).Info("No update of an app starts while a node is held", "appID", app, "machine", machine)
	}

	for siteName, slots := range sites {
		if slots.heldBack {
			blockedGauge.WithLabelValues(siteName, "held").Set(1)
		}

		if slots.invalid != nil {
			blockedGauge.WithLabelValues(siteName, "invalid_settings").Set(1)
			log.FromContext(ctx).Error(slots.invalid, "No update starts in a Site whose settings aren't valid", "site", siteName)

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

		free := slots.settings.Slots(slots.managed) - slots.unavailable
		if free <= 0 || len(slots.due) == 0 {
			// Nodes that aren't updating use every slot, so nothing frees one.
			if len(slots.due) > 0 && slots.updating == 0 {
				blockedGauge.WithLabelValues(siteName, "unavailable").Set(1)
			}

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

		for _, c := range slots.due[:min(free, len(slots.due))] {
			state := c.state
			state.Phase = PhaseChecking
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

// machineSite returns the Site a Machine counts against. One whose Node is
// gone, without a site label and without an update that took a slot, counts
// against the Site the labels kubelet will register its Node with name, or,
// without one, the Site its last update took a slot in, so a node out of
// service while it's rebuilt still uses a slot there. A Node whose labels, and
// its Machine's, name no Site is in none.
func (s *Scheduler) machineSite(ctx context.Context, node *corev1.Node, machine *unboundedv1alpha3.Machine, state State) (string, error) {
	if site := siteOf(node, machine, state); site != "" || node != nil {
		return site, nil
	}

	labels, err := s.nodeLabels(ctx, machine)
	if err != nil {
		return "", err
	}

	return cmp.Or(labels[unboundedv1alpha3.MachineSiteLabelKey], state.Site), nil
}

// managed reports whether centerpivot updates the node: as its Node's label
// says, or, while the Node doesn't exist, as the label kubelet will register
// it with. A node that uses a slot counts until it gives the slot back.
func (s *Scheduler) managed(ctx context.Context, node *corev1.Node, machine *unboundedv1alpha3.Machine, state State) (bool, error) {
	if state.UsesSlot() {
		return true, nil
	}

	if node != nil {
		return node.Labels[names.ManagedLabel] == "true", nil
	}

	labels, err := s.nodeLabels(ctx, machine)
	if err != nil {
		return false, err
	}

	return labels[names.ManagedLabel] == "true", nil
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
			sites[list.Items[i].Name] = &site{settings: settings, invalid: settings.Validate()}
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
	if !state.LastCheck.IsZero() && now.Sub(state.LastCheck) < settings.CheckInterval {
		return false
	}

	_, err := agentInfoOf(node)

	return err == nil
}
