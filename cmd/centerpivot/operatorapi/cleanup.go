// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operatorapi

import (
	"encoding/json"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
)

// GrantFinalizer keeps a Machine until centerpivot releases its Nebraska grant.
const GrantFinalizer = names.GrantFinalizer

// CleanupState reports unfinished work and holds when disabling centerpivot.
// A node can use a slot before it gets a grant or after it gives one back.
func CleanupState(annotations map[string]string) (working, held bool) {
	value, ok := annotations[StateAnnotation]
	if !ok {
		return false, false
	}

	var state struct {
		Phase     string     `json:"phase"`
		Workloads []struct{} `json:"workloads"`
		EndGrant  *struct{}  `json:"endGrant"`
	}
	if err := json.Unmarshal([]byte(value), &state); err != nil || state.Phase == "" {
		return false, true
	}

	held = state.Phase == "Held"
	working = (!held && state.Phase != "Idle") || len(state.Workloads) > 0 || state.EndGrant != nil

	return working, held
}
