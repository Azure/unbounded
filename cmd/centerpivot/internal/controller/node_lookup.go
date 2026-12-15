// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"
	"strings"

	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	netv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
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
