// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operatorapi

import (
	"encoding/json"
	"slices"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

type Control = rollout.Control

const ControlKey = rollout.ControlKey

func ReadControl(raw string) (Control, error) { return rollout.ReadControl(raw) }

// RetainSources preserves previously authorized pairs needed by outstanding
// updates. A Machine record can never introduce a new source.
func RetainSources(current, previous []Source, machines []metav1.PartialObjectMetadata) []Source {
	active := map[Source]bool{}

	for _, m := range machines {
		value, ok := m.Annotations[StateAnnotation]
		if !ok {
			continue
		}

		type grant struct {
			Server string `json:"server"`
			AppID  string `json:"appId"`
		}

		var state struct{ Grant, Confirm, EndGrant, LateReport *grant }
		if json.Unmarshal([]byte(value), &state) != nil {
			for _, src := range previous {
				active[src] = true
			}

			break
		}

		for _, g := range []*grant{state.Grant, state.Confirm, state.EndGrant, state.LateReport} {
			if g != nil {
				active[Source{NebraskaURL: g.Server, AppID: g.AppID}] = true
			}
		}
	}

	for _, src := range previous {
		if active[src] && !slices.Contains(current, src) {
			current = append(current, src)
		}
	}

	return current
}
