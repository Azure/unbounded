// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"sync/atomic"

	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

// Policies reads both ConfigMaps directly. Scheduling takes one snapshot;
// the reconciler checks again before contacting Nebraska and recording work.
type Policies struct {
	Reader            client.Reader
	Namespace         string
	MachineOperations bool
	NodeInfoSelector  map[string]string
	// Shared across diagnostic holds. The scheduler refreshes the flag even
	// when the installation has stopped handing out slots.
	releaseDiagnostics atomic.Bool
}

func (p *Policies) publishesIdentity(node *corev1.Node) bool {
	if len(p.NodeInfoSelector) == 0 {
		return node.Labels[names.ManagedLabel] == "true"
	}

	for k, want := range p.NodeInfoSelector {
		if got, ok := node.Labels[k]; !ok || got != want {
			return false
		}
	}

	return true
}

func (p *Policies) read(ctx context.Context, name, key string) (string, error) {
	var cm corev1.ConfigMap
	if err := p.Reader.Get(ctx, client.ObjectKey{Namespace: p.Namespace, Name: name}, &cm); err != nil {
		return "", fmt.Errorf("read %s: %w", name, err)
	}

	return cm.Data[key], nil
}

func (p *Policies) control(ctx context.Context) (rollout.Control, error) {
	raw, err := p.read(ctx, rollout.Installation, rollout.ControlKey)
	if err != nil {
		p.releaseDiagnostics.Store(false)
		return rollout.Control{}, err
	}

	control, err := rollout.ReadControl(raw)
	p.releaseDiagnostics.Store(err == nil && control.ReleaseDiagnostics)

	return control, err
}

func (p *Policies) document(ctx context.Context) (*rollout.Document, error) {
	raw, err := p.read(ctx, rollout.PolicyConfigMap, rollout.PolicyKey)
	if err != nil {
		return nil, err
	}

	return rollout.Decode([]byte(raw))
}

func (p *Policies) load(ctx context.Context) (map[string]*group, error) {
	control, err := p.control(ctx)
	if err != nil {
		return nil, err
	}

	if !control.Enabled {
		return nil, nil
	}

	doc, err := p.document(ctx)
	if err != nil {
		return nil, err
	}

	if doc.EmergencyStop {
		return nil, nil
	}

	groups := make(map[string]*group, len(doc.Policies))
	for name, entry := range doc.Policies {
		slots := &group{settings: entry.Settings, revision: entry.Revision, invalid: entry.Invalid, managed: map[string]Phase{}}
		groups[name] = slots

		if entry.Invalid != nil {
			continue
		}

		for _, app := range entry.Settings.Apps {
			if !slices.Contains(control.Allowed, rollout.Source{NebraskaURL: entry.Settings.Server, AppID: app.AppID}) {
				slots.invalid = fmt.Errorf("source for app %s is not allowed by this installation", app.Name)
				break
			}
		}
	}

	return groups, nil
}

func (p *Policies) current(ctx context.Context, m *unboundedv1alpha3.Machine, s State) (Settings, error) {
	groups, err := p.load(ctx)
	if err != nil {
		return Settings{}, err
	}

	g := groups[s.Policy]
	if g == nil || g.invalid != nil || g.revision != s.Admission.Revision || m.Labels[names.PolicyLabel] != s.Policy || g.settings.Slots(1) == 0 {
		return Settings{}, errors.New("rollout policy changed, paused or unavailable")
	}

	return g.settings, nil
}

// permission checks only an operation already authorized on a Machine.
// Removing a policy, setting its budget to zero or disabling installation
// permits that batch to finish. A global stop instead abandons the batch
// before finalize. An unreadable document never authorizes disruption.
func (p *Policies) permission(ctx context.Context, s State) (bool, error) {
	doc, err := p.document(ctx)
	if err != nil {
		return false, err
	}

	if doc.EmergencyStop {
		return true, nil
	}

	if current := doc.Policies[s.Policy]; current != nil && current.Invalid != nil {
		return false, current.Invalid
	}

	control, err := p.control(ctx)
	if err != nil {
		return false, err
	}

	if s.Grant == nil || !slices.Contains(control.AdmissionSources(), rollout.Source{NebraskaURL: s.Grant.Server, AppID: s.Grant.AppID}) {
		return false, errors.New("waiting for permission to use the recorded update source")
	}

	return false, nil
}

// The grant and timing already record the server, app ID and deadlines.
// Save the remaining settings needed after a policy edit or removal.
type admission struct {
	Revision    string               `json:"revision"`
	App         string               `json:"app,omitempty"`
	CAConfigMap string               `json:"caConfigMap,omitempty"`
	Drain       rollout.DrainOptions `json:"drain"`
}

func (g *group) admission(n *corev1.Node) *admission {
	a := &admission{Revision: g.revision, CAConfigMap: g.settings.CAConfigMap, Drain: g.settings.Drain}
	if app, err := g.settings.AppFor(n.Labels); err == nil {
		a.App = app.Name
	}

	return a
}

func (s State) outstanding() bool { return s.Phase != PhaseIdle || s.holdsGrant() || s.UsesSlot() }

func (s State) validate(m *unboundedv1alpha3.Machine) error {
	if s.unreadable || s.outstanding() && (s.Policy == "" || s.Admission == nil || s.Admission.Revision == "" || s.Timing == nil || s.Timing.Update <= 0) {
		return fmt.Errorf("unreadable or incomplete update state on Machine %s", m.Name)
	}

	return nil
}

func (r *Reconciler) rolloutSettings(ctx context.Context, s State) Settings {
	if !s.outstanding() {
		return Settings{}
	}

	settings := Settings{CAConfigMap: s.Admission.CAConfigMap, Drain: s.Admission.Drain, UpdateTimeout: s.Timing.Update}
	if s.Phase == PhaseStaging || s.Phase == PhaseDraining {
		// A shorter grant lifetime reduces permission to disrupt.
		if doc, err := r.Policies.document(ctx); err == nil {
			if current := doc.Policies[s.Policy]; current != nil && current.Invalid == nil {
				settings.UpdateTimeout = min(settings.UpdateTimeout, current.Settings.UpdateTimeout)
			}
		}
	}

	return settings
}
