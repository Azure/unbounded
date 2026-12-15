// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package operatorapi is what the Unbounded operator needs from centerpivot to
// install it and report on it. centerpivot writes a node's state on its Machine
// and the update request on its Node, so it defines how the operator reads a
// held node from that state, and which requests the node admission policy lets
// it write.
package operatorapi

import (
	"cmp"
	"encoding/json"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"

	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
)

// StateAnnotation is the Machine annotation that holds a node's state.
const StateAnnotation = names.StateAnnotation

// NodePolicyName is the ValidatingAdmissionPolicy that limits what centerpivot
// may change on a Node, including which Nebraska sources an update request may
// name.
const NodePolicyName = "centerpivot-node-restriction"

// Hold is why a node is held, until a person clears it by removing the
// Machine's state annotation.
type Hold struct {
	// Reason says why the node is held.
	Reason string
	// App is the Nebraska app ID the hold stops in every Site, because the
	// node restarted into a version that may be bad. It is empty when the
	// hold keeps only its node from updating.
	App string
	// EndingGrant is set while centerpivot is still ending the node's
	// Nebraska grant, which the state records until Nebraska acknowledges
	// it. Clearing the hold before then forgets the grant, which Nebraska
	// then counts as timed out.
	EndingGrant bool
	// Recovering is set while the workloads the node's drain moved haven't
	// recovered, which the state records too. Until then the node keeps its
	// Site's update slot; clearing the hold before then gives it back early.
	Recovering bool
	// Tainted is set while the node keeps its taint, because it may start from
	// the new version at its next restart. It keeps its Site's update slot
	// until the hold is cleared.
	Tainted bool
	// Site is the Site whose update slot the node took, which the state
	// records, or "" if it doesn't.
	Site string
}

// HoldOf returns the hold in a Machine's annotations, and whether the node is
// held. As centerpivot does, it counts a state that can't be read as a hold.
func HoldOf(annotations map[string]string) (Hold, bool) {
	value, ok := annotations[StateAnnotation]
	if !ok {
		return Hold{}, false
	}

	var state struct {
		Phase     string          `json:"phase"`
		Site      string          `json:"site"`
		Reason    string          `json:"reason"`
		HeldApp   string          `json:"heldApp"`
		KeepTaint bool            `json:"keepTaint"`
		EndGrant  json.RawMessage `json:"endGrant"`
		Workloads []any           `json:"workloads"`
	}
	if err := json.Unmarshal([]byte(value), &state); err != nil || state.Phase == "" {
		return Hold{Reason: "its state can't be read"}, true
	}

	hold := Hold{
		Reason:      state.Reason,
		App:         state.HeldApp,
		EndingGrant: len(state.EndGrant) > 0 && string(state.EndGrant) != "null",
		Recovering:  len(state.Workloads) > 0,
		Tainted:     state.KeepTaint,
		Site:        state.Site,
	}

	return hold, state.Phase == "Held"
}

// GrantToEnd is a Nebraska grant centerpivot is still trying to end for a node.
// The node gets no update slot meanwhile, and no node starts an update from
// its Nebraska server.
type GrantToEnd struct {
	// Server is the Nebraska update URL the grant was taken from.
	Server string
	// Since is when centerpivot began trying to end it, or zero if its state
	// doesn't say.
	Since time.Time
	// Site is the Site whose update slot the node took, or "" if the state
	// doesn't say.
	Site string
}

// GrantToEndOf returns the grant a Machine's annotations say centerpivot is
// still trying to end, if any.
func GrantToEndOf(annotations map[string]string) (GrantToEnd, bool) {
	value, ok := annotations[StateAnnotation]
	if !ok {
		return GrantToEnd{}, false
	}

	var state struct {
		Site     string `json:"site"`
		EndGrant *struct {
			Server string `json:"server"`
		} `json:"endGrant"`
		EndingSince time.Time `json:"endingSince"`
	}
	if err := json.Unmarshal([]byte(value), &state); err != nil || state.EndGrant == nil {
		return GrantToEnd{}, false
	}

	return GrantToEnd{Server: state.EndGrant.Server, Since: state.EndingSince, Site: state.Site}, true
}

// Source is a Nebraska update URL and one of the app IDs served from it, which
// a Site that enables centerpivot lets its update requests name.
type Source struct {
	NebraskaURL string
	AppID       string
}

// SetAllowedSources sets the node policy's allowedSources variable, so that
// centerpivot's update requests may name only these sources. Each source is a
// pair of the JSON fragments "server":<url> and "appId":<id>, written as
// centerpivot writes requests: compact, so a fragment can only match the field
// it names. Duplicate sources are dropped and the rest sorted, so the policy
// changes only when the sources do.
func SetAllowedSources(policy *unstructured.Unstructured, sources []Source) error {
	if policy.GetKind() != "ValidatingAdmissionPolicy" || policy.GetName() != NodePolicyName {
		return fmt.Errorf("allowed sources go in ValidatingAdmissionPolicy %s, not %s %s", NodePolicyName, policy.GetKind(), policy.GetName())
	}

	sorted := slices.Clone(sources)
	slices.SortFunc(sorted, func(a, b Source) int {
		return cmp.Or(strings.Compare(a.NebraskaURL, b.NebraskaURL), strings.Compare(a.AppID, b.AppID))
	})

	pairs := make([]string, 0, len(sorted))

	for _, source := range slices.Compact(sorted) {
		server, err := json.Marshal(source.NebraskaURL)
		if err != nil {
			return fmt.Errorf("encode Nebraska URL: %w", err)
		}

		appID, err := json.Marshal(source.AppID)
		if err != nil {
			return fmt.Errorf("encode app ID: %w", err)
		}

		pairs = append(pairs, "["+strconv.Quote(`"server":`+string(server))+", "+strconv.Quote(`"appId":`+string(appID))+"]")
	}

	variables := []any{map[string]any{"name": "allowedSources", "expression": "[" + strings.Join(pairs, ", ") + "]"}}
	if err := unstructured.SetNestedSlice(policy.Object, variables, "spec", "variables"); err != nil {
		return fmt.Errorf("set the allowed Nebraska sources: %w", err)
	}

	return nil
}
