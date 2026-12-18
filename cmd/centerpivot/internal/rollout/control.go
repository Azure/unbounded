// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package rollout

import (
	"encoding/json"
	"fmt"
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
}

func ReadControl(raw string) (Control, error) {
	var control Control
	if err := json.Unmarshal([]byte(raw), &control); err != nil {
		return Control{}, fmt.Errorf("read installation controls: %w", err)
	}

	if len(control.Allowed) > 0 {
		if err := ValidateSources(control.Allowed); err != nil {
			return Control{}, err
		}
	}

	return control, nil
}
