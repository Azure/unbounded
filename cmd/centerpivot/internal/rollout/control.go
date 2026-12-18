// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package rollout

import (
	"encoding/json"
	"fmt"
	"slices"
	"time"
)

const (
	Installation = "centerpivot"
	ControlKey   = "control.json"
)

// Control is live installer-owned configuration. Missing permission to start
// updates must not prevent the controller from resolving a stored grant.
type Control struct {
	Enabled bool     `json:"enabled"`
	Allowed []Source `json:"allowedSources"`
	// Retained pairs permit outstanding requests, never a new check.
	Retained           []Source  `json:"retainedSources,omitempty"`
	RetainUntil        time.Time `json:"retainUntil,omitzero"`
	ShutdownSince      time.Time `json:"shutdownSince,omitzero"`
	ReleaseDiagnostics bool      `json:"releaseDiagnostics,omitempty"`
}

func (c Control) AdmissionSources() []Source { return slices.Concat(c.Allowed, c.Retained) }

func ReadControl(raw string) (Control, error) {
	var control Control
	if err := json.Unmarshal([]byte(raw), &control); err != nil {
		return Control{}, fmt.Errorf("read installation controls: %w", err)
	}

	if err := ValidateSources(control.AdmissionSources()); err != nil {
		return Control{}, err
	}

	if control.Enabled && (!control.ShutdownSince.IsZero() || control.ReleaseDiagnostics) {
		return Control{}, fmt.Errorf("running installation has shutdown controls")
	}

	return control, nil
}
