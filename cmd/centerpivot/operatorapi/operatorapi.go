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
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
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
	// App is the Nebraska app ID the hold stops in every policy, because the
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
	// policy's update slot; clearing the hold before then gives it back early.
	Recovering bool
	// Tainted is set while the node keeps its taint, because it may start from
	// the new version at its next restart. It keeps its policy's update slot
	// until the hold is cleared.
	Tainted bool
	// Policy is the policy whose update slot the node took, which the state
	// records, or "" if it doesn't.
	Policy string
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
	// Policy is the policy whose update slot the node took, or "" if the state
	// doesn't say.
	Policy string
}

// Keep the grant details raw so a malformed grant can't hide an app hold.
type grantFields struct {
	Policy      string           `json:"policy"`
	EndGrant    *json.RawMessage `json:"endGrant"`
	EndingSince json.RawMessage  `json:"endingSince"`
}

// StatusOf reads the hold and grant to end from a Machine's annotations.
// Either can be absent. An unreadable state counts as a hold.
func StatusOf(annotations map[string]string) (*Hold, *GrantToEnd) {
	value, ok := annotations[StateAnnotation]
	if !ok {
		return nil, nil
	}

	var state struct {
		grantFields
		Phase     string `json:"phase"`
		Reason    string `json:"reason"`
		HeldApp   string `json:"heldApp"`
		KeepTaint bool   `json:"keepTaint"`
		Workloads []any  `json:"workloads"`
	}

	data := []byte(value)
	if err := json.Unmarshal(data, &state); err != nil {
		// A bad hold field can leave the grant readable. Decode it afresh
		// rather than relying on a partially decoded state.
		hold := &Hold{Reason: "its state can't be read"}

		var fields grantFields
		if err := json.Unmarshal(data, &fields); err != nil {
			return hold, nil
		}

		return hold, fields.grantToEnd()
	}

	grant := state.grantToEnd()
	if state.Phase == "" {
		return &Hold{Reason: "its state can't be read"}, grant
	}

	if state.Phase != "Held" {
		return nil, grant
	}

	return &Hold{
		Reason:      state.Reason,
		App:         state.HeldApp,
		EndingGrant: state.EndGrant != nil,
		Recovering:  len(state.Workloads) > 0,
		Tainted:     state.KeepTaint,
		Policy:      state.Policy,
	}, grant
}

func (g grantFields) grantToEnd() *GrantToEnd {
	if g.EndGrant == nil {
		return nil
	}

	var grant struct {
		Server string `json:"server"`
	}
	if err := json.Unmarshal(*g.EndGrant, &grant); err != nil {
		return nil
	}

	var since time.Time
	if g.EndingSince != nil && since.UnmarshalJSON(g.EndingSince) != nil {
		return nil
	}

	return &GrantToEnd{Server: grant.Server, Since: since, Policy: g.Policy}
}

// Source is the exact server and application pair allowed on a Node.
type Source = rollout.Source

const (
	PolicyConfigMap = rollout.PolicyConfigMap
	PolicyKey       = rollout.PolicyKey
)

// PolicySources returns sources for valid entries and any errors. A structural
// error returns nil rather than a partial list of permissions.
func PolicySources(data []byte) ([]Source, error) {
	doc, err := rollout.Decode(data)
	if err != nil {
		return nil, err
	}

	return doc.Sources()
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

	expression, err := AllowedSourcesExpression(sources)
	if err != nil {
		return err
	}

	variables := []any{map[string]any{"name": "allowedSources", "expression": expression}}
	if err := unstructured.SetNestedSlice(policy.Object, variables, "spec", "variables"); err != nil {
		return fmt.Errorf("set the allowed Nebraska sources: %w", err)
	}

	return nil
}

// AllowedSourcesExpression constructs the same CEL source restriction for
// operator-managed and independently rendered installations.
func AllowedSourcesExpression(sources []Source) (string, error) {
	sorted := slices.Clone(sources)
	slices.SortFunc(sorted, func(a, b Source) int {
		return cmp.Or(strings.Compare(a.NebraskaURL, b.NebraskaURL), strings.Compare(a.AppID, b.AppID))
	})

	pairs := make([]string, 0, len(sorted))

	for _, source := range slices.Compact(sorted) {
		server, err := json.Marshal(source.NebraskaURL)
		if err != nil {
			return "", fmt.Errorf("encode Nebraska URL: %w", err)
		}

		appID, err := json.Marshal(source.AppID)
		if err != nil {
			return "", fmt.Errorf("encode app ID: %w", err)
		}

		pairs = append(pairs, "["+strconv.Quote(`"server":`+string(server))+", "+strconv.Quote(`"appId":`+string(appID))+"]")
	}

	return "[" + strings.Join(pairs, ", ") + "]", nil
}
