// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"
	"strings"
	"time"

	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

const (
	probeThreshold = 3
	probeWindow    = time.Hour
)

// Reconstruct limits on every pass, including the first one after failover.
// A Machine can reserve only once a minute, so its last reservation suffices.
type fleet struct {
	starts int
	apps   map[string]*probeHistory
}

type probeHistory struct {
	starts, probing, failures int
	lastFailure               time.Time
	successes                 []time.Time
}

func (f *fleet) observe(s State, stale bool, now time.Time) {
	if f.apps == nil {
		f.apps = map[string]*probeHistory{}
	}

	app := s.ReservedApp
	if f.apps[app] == nil {
		f.apps[app] = &probeHistory{}
	}

	p := f.apps[app]
	// Don't spend capacity twice while the watch catches up with a write.
	if (stale && s.Phase == PhaseIdle) || now.Sub(s.ReservedAt) < time.Minute {
		f.starts++
		p.starts++
	}

	if (stale && s.Phase == PhaseIdle) || s.Phase == PhaseChecking || s.Phase == PhaseStaging {
		p.probing++
	}

	if now.Sub(s.ProbeFailedAt) < probeWindow {
		p.failures++
		if s.ProbeFailedAt.After(p.lastFailure) {
			p.lastFailure = s.ProbeFailedAt
		}
	}

	if !s.ProbeSucceededAt.After(now) && now.Sub(s.ProbeSucceededAt) < probeWindow {
		p.successes = append(p.successes, s.ProbeSucceededAt)
	}
}

// Throttle only affected apps with at least three distinct failures and
// at least one failure in five recent outcomes. Count at most one failure
// and one success per Machine. A new failure resets the recovery width.
func (f *fleet) probeLimits() map[string]int {
	limits := map[string]int{}

	for app, p := range f.apps {
		if p.failures < probeThreshold || 4*p.failures < len(p.successes) {
			continue
		}

		width := 1

		for _, at := range p.successes {
			if at.After(p.lastFailure) {
				width++
			}
		}

		limits[app] = width - max(p.starts, p.probing)
	}

	return limits
}

const HeldAppIndex = "centerpivot.heldApp"

func IndexHeldApp(obj client.Object) []string {
	m, ok := obj.(*unboundedv1alpha3.Machine)
	if !ok {
		return nil
	}

	if app := StateOf(m).heldAppID(); app != "" {
		return []string{app}
	}

	return nil
}

func (s State) heldAppID() string {
	if s.Phase != PhaseHeld {
		return ""
	}

	return strings.ToLower(s.HeldApp)
}

// Check the indexed inventory immediately before a new disruption, including
// holds recorded by policies that have since been disabled or removed.
func (r *Reconciler) allowDisruption(ctx context.Context, s State) (State, bool, error) {
	if stop, err := r.Policies.permission(ctx, s); stop {
		return s.idle(r.now(), emergencyReason), false, nil
	} else if err != nil {
		return s, false, err
	}

	if s.Request == nil || s.Request.AppID == "" {
		return s, false, fmt.Errorf("missing application identity for %s", s.Phase)
	}

	app := strings.ToLower(s.Request.AppID)

	var held unboundedv1alpha3.MachineList
	if err := r.Client.List(ctx, &held, client.MatchingFields{HeldAppIndex: app}, client.Limit(1)); err != nil {
		return s, false, fmt.Errorf("check application holds: %w", err)
	}

	if len(held.Items) > 0 {
		return s.idle(r.now(), "application held by Machine "+held.Items[0].Name), false, nil
	}

	for _, name := range r.Writes.recentHolds(app) {
		// The index may be behind, or a person may have cleared the hold.
		var machine unboundedv1alpha3.Machine
		if err := r.Reader.Get(ctx, client.ObjectKey{Name: name}, &machine); client.IgnoreNotFound(err) != nil {
			return s, false, err
		}

		if StateOf(&machine).heldAppID() == app {
			return s.idle(r.now(), "application held by Machine "+name), false, nil
		}
	}

	return s, true, nil
}
