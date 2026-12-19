// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"hash/fnv"
	"time"
)

// Store durations with the phase timestamps rather than taking new limits
// from the current policy after every restart.
type timing struct {
	// Authorization can shorten the time to disrupt without shortening
	// the original grant cleanup window.
	Authorization time.Duration `json:"authorization,omitempty"`
	CheckInterval time.Duration `json:"checkInterval,omitempty"`
	Update        time.Duration `json:"update"`
	Status        time.Duration `json:"status"`
	Drain         time.Duration `json:"drain"`
	Restart       time.Duration `json:"restart"`
	Recovery      time.Duration `json:"recovery"`
	Settle        time.Duration `json:"settle"`
}

func timingFor(s Settings) *timing {
	return &timing{CheckInterval: s.CheckInterval, Update: s.UpdateTimeout, Status: s.StatusDeadline, Drain: s.DrainDeadline, Restart: s.RestartDeadline, Recovery: s.RecoveryDeadline, Settle: s.SettleTime}
}

func (p *pass) pinTiming() {
	s := &p.settings
	if p.state.Timing == nil {
		return
	}

	t := p.state.Timing
	if t.CheckInterval > 0 {
		s.CheckInterval = t.CheckInterval
	}
	// A shortened server budget must be honored too.
	s.UpdateTimeout = min(s.UpdateTimeout, t.Update)
	if p.state.Admission != nil && (p.state.Phase == PhaseStaging || p.state.Phase == PhaseDraining || p.state.Phase == PhaseFinalizing) {
		if t.Authorization > 0 {
			s.UpdateTimeout = min(s.UpdateTimeout, t.Authorization)
		}

		if s.UpdateTimeout > 0 && s.UpdateTimeout < t.Update && s.UpdateTimeout != t.Authorization {
			shorter := *t
			shorter.Authorization = s.UpdateTimeout
			p.state.Timing = &shorter
		}
	}

	s.StatusDeadline = t.Status
	s.DrainDeadline = t.Drain
	s.RestartDeadline = t.Restart
	s.RecoveryDeadline = t.Recovery
	s.SettleTime = t.Settle
}

func (s State) expiredStage(now time.Time) State {
	if s.WorkloadReadFailed {
		return s.failed(now, "the workloads on the node couldn't be listed by the stage deadline")
	}

	return s.idle(now, "stage authorization expired before drain")
}

// Give a slow finalize its own window. An outage cannot move the start
// of the reboot budget past the original finalize deadline.
func (p *pass) startRestart() State {
	s := p.state
	s.Phase = PhaseRestarting

	s.Since = p.now
	if limit := s.RequestedAt.Add(p.settings.FinalizeDeadline()); limit.Before(s.Since) {
		s.Since = limit
	}

	return s
}

// A new stage on the same grant cannot borrow the time reserved for
// finalization and reboot. Missing initial progress has its own cutoff.
func (s State) operationExpired(now time.Time, settings Settings) bool {
	if !s.Acknowledged && now.Sub(s.RequestedAt) >= settings.StatusDeadline {
		return true
	}

	if s.Phase == PhaseStaging {
		return now.Sub(s.RequestedAt) >= settings.StageDeadline() || !settings.TimeLeftToFinalize(s.grantedAt(), now)
	}

	return now.Sub(s.RequestedAt) >= settings.FinalizeDeadline() || now.Sub(s.grantedAt())+settings.RestartDeadline >= settings.UpdateTimeout-grantMargin
}

// Spread an incompatible fleet across a stable retry window, including after
// failover. Never retry faster than the policy's ordinary check interval.
func (p *pass) retryCompatibility() State {
	s := p.state.idle(p.now, p.problem)
	s.ProbeFailedAt = p.now
	s.CompatibilityRetries = min(s.CompatibilityRetries+1, 6)
	base := max(p.settings.CheckInterval, min(4*time.Hour, 15*time.Minute<<uint(s.CompatibilityRetries-1)))
	h := fnv.New32a()
	_, _ = h.Write([]byte(p.machine.Name))
	_, _ = h.Write([]byte(p.machine.UID))
	_, _ = h.Write([]byte{byte(s.CompatibilityRetries)})
	spread := time.Duration(h.Sum32()%1000) * (base / 4000)
	s.RetryAt = p.now.Add(base + spread).Truncate(time.Second)

	return s
}
