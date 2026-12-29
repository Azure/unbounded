// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package registryauth

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	"k8s.io/apimachinery/pkg/labels"
)

func TestPolicyID(t *testing.T) {
	t.Parallel()

	require.Equal(t, ExternalPolicyID, Config{Mode: ExternalMode}.PolicyID())

	managed := testManagedConfig(t)
	id := managed.PolicyID()
	require.Len(t, id, 16)
	require.Equal(t, id, managed.PolicyID())

	other := managed
	other.Registry = "other.azurecr.io"
	require.NotEqual(t, id, other.PolicyID())
}

func TestParsePublication(t *testing.T) {
	t.Parallel()

	managed := testManagedConfig(t)
	data, err := json.Marshal(Publication{Policy: managed, PublishedAt: time.Unix(100, 0).UTC(), RestartWindowSeconds: 30})
	require.NoError(t, err)

	got, err := ParsePublication(string(data))
	require.NoError(t, err)
	require.Equal(t, managed.PolicyID(), got.Policy.PolicyID())
	require.Equal(t, int64(30), got.RestartWindowSeconds)

	_, err = ParsePublication(`{"policy":{"mode":"aks-identity-binding","registry":"example.azurecr.io"}}`)
	require.ErrorContains(t, err, "invalid policy.json")

	_, err = ParsePublication("{")
	require.ErrorContains(t, err, "parse policy.json")
}

// A node reports the policy ID the operator published, rejects a document it
// does not fully understand, and never takes a restart window outside
// [0, MaxRestartWindow] from a hand-edited ConfigMap.
func TestParsePublicationContract(t *testing.T) {
	t.Parallel()

	managed := testManagedConfig(t)
	encode := func(v any) string {
		data, err := json.Marshal(v)
		require.NoError(t, err)

		return string(data)
	}

	published := NewPublication(managed, time.Unix(100, 0).UTC(), 10)
	published.PolicyID = "fedcba9876543210"

	got, err := ParsePublication(encode(published))
	require.NoError(t, err)
	require.Equal(t, "fedcba9876543210", got.PolicyID, "the published ID is reported as is")

	got, err = ParsePublication(encode(Publication{Policy: managed}))
	require.NoError(t, err)
	require.Equal(t, managed.PolicyID(), got.PolicyID, "a document without an ID gets the computed one")

	newer := map[string]any{"policy": map[string]any{"mode": ExternalMode, "futureField": true}, "policyID": "0123456789abcdef"}
	_, err = ParsePublication(encode(newer))
	require.ErrorContains(t, err, "futureField")
	require.Equal(t, "0123456789abcdef", PublishedPolicyID(encode(newer)))

	for window, want := range map[int64]int64{-5: 0, 1 << 62: int64(MaxRestartWindow / time.Second), 30: 30} {
		got, err := ParsePublication(encode(Publication{Policy: managed, RestartWindowSeconds: window}))
		require.NoError(t, err)
		require.Equal(t, want, got.RestartWindowSeconds)
	}
}

func TestRestartSpread(t *testing.T) {
	t.Parallel()

	require.Equal(t, 180*time.Millisecond, RestartWindow(3))
	require.Equal(t, MaxRestartWindow, RestartWindow(10_000))
	require.Equal(t, MaxRestartWindow, RestartWindow(50_000))

	published := time.Unix(1000, 0).UTC()
	p := Publication{Policy: testManagedConfig(t), PublishedAt: published, RestartWindowSeconds: 600}

	for _, node := range []string{"flex-a", "flex-b", "flex-c"} {
		at := p.RestartAt(node)
		require.Equal(t, at, p.RestartAt(node), "the offset must be stable for a node")
		require.False(t, at.Before(published))
		require.True(t, at.Before(published.Add(10*time.Minute)))
	}

	require.NotEqual(t, p.RestartAt("flex-a"), p.RestartAt("flex-b"))
	require.Equal(t, published, Publication{PublishedAt: published}.RestartAt("flex-a"))
}

// The CLI asks the API server with ConvergingSelectors and FailedSelector, and
// the operator classifies its cached nodes with NodeOutcome. Both must agree on
// every combination of labels a node can carry.
func TestSelectorsAgreeWithNodeOutcome(t *testing.T) {
	t.Parallel()

	base := map[string]string{"pool": "flex"}
	managedID := testManagedConfig(t).PolicyID()

	var nodes []map[string]string

	for _, policy := range []string{"", ExternalPolicyID, managedID, "0000000000000000"} {
		for _, state := range []string{"", string(StateConfigured), string(StatePending), string(StateFailed)} {
			node := map[string]string{"pool": "flex"}
			if policy != "" {
				node[PolicyLabel] = policy
			}

			if state != "" {
				node[StateLabel] = state
			}

			nodes = append(nodes, node)
		}
	}

	for _, policyID := range []string{ExternalPolicyID, managedID} {
		for _, node := range nodes {
			set := labels.Set(node)

			converging := false
			for _, s := range ConvergingSelectors(base, policyID) {
				converging = converging || s.Matches(set)
			}

			failed := FailedSelector(base, policyID).Matches(set)

			switch NodeOutcome(node, policyID) {
			case Converged:
				require.False(t, converging || failed, "policy %s, node %v", policyID, node)
			case Converging:
				require.True(t, converging && !failed, "policy %s, node %v", policyID, node)
			case Failed:
				require.True(t, failed && !converging, "policy %s, node %v", policyID, node)
			}
		}
	}

	// Nodes outside base are never selected.
	other := labels.Set{"pool": "system"}
	for _, s := range ConvergingSelectors(base, managedID) {
		require.False(t, s.Matches(other))
	}
}
