// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operatorapi

import (
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/controller"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/drain"
)

// TestHoldOfAgreesWithTheController checks holds against the state the
// controller writes and how it reads it back, so the operator reports exactly
// the nodes the scheduler treats as held.
func TestHoldOfAgreesWithTheController(t *testing.T) {
	t.Parallel()

	marshal := func(state controller.State) string {
		value, err := state.Marshal()
		require.NoError(t, err)

		return value
	}

	tests := []struct {
		name        string
		annotations map[string]string
		wantHeld    bool
		want        Hold
	}{
		{name: "no state", annotations: nil},
		{name: "idle", annotations: map[string]string{StateAnnotation: marshal(controller.State{Phase: controller.PhaseIdle})}},
		{name: "updating", annotations: map[string]string{StateAnnotation: marshal(controller.State{Phase: controller.PhaseDraining})}},
		{
			name: "held on its own",
			annotations: map[string]string{StateAnnotation: marshal(controller.State{
				Phase: controller.PhaseHeld, Reason: "3 attempts failed", KeepTaint: true,
			})},
			wantHeld: true,
			want:     Hold{Reason: "3 attempts failed", Tainted: true},
		},
		{
			name: "held, while its grant is ended",
			annotations: map[string]string{StateAnnotation: marshal(controller.State{
				Phase: controller.PhaseHeld, Reason: "the agent didn't answer", EndGrant: &controller.Grant{Server: "https://nebraska.example.com/v1/update"},
			})},
			wantHeld: true,
			want:     Hold{Reason: "the agent didn't answer", EndingGrant: true},
		},
		{
			name: "held, while the workloads it moved recover",
			annotations: map[string]string{StateAnnotation: marshal(controller.State{
				Phase: controller.PhaseHeld, Reason: "finalizing failed", Workloads: []drain.Workload{{Kind: "Deployment", Name: "web"}},
			})},
			wantHeld: true,
			want:     Hold{Reason: "finalizing failed", Recovering: true},
		},
		{
			name: "holding its app",
			annotations: map[string]string{StateAnnotation: marshal(controller.State{
				Phase: controller.PhaseHeld, Policy: "edge", Reason: "the node didn't boot 3.0.20261106", HeldApp: "acl-app",
			})},
			wantHeld: true,
			want:     Hold{Reason: "the node didn't boot 3.0.20261106", App: "acl-app", Policy: "edge"},
		},
		{name: "unreadable", annotations: map[string]string{StateAnnotation: "not json"}, wantHeld: true, want: Hold{Reason: "its state can't be read"}},
		{name: "no phase", annotations: map[string]string{StateAnnotation: "{}"}, wantHeld: true, want: Hold{Reason: "its state can't be read"}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			hold, _ := StatusOf(tt.annotations)
			held := hold != nil
			assert.Equal(t, tt.wantHeld, held)

			if held {
				assert.Equal(t, tt.want, *hold)
			}

			machine := &unboundedv1alpha3.Machine{ObjectMeta: metav1.ObjectMeta{Annotations: tt.annotations}}
			assert.Equal(t, held, controller.StateOf(machine).Phase == controller.PhaseHeld, "the controller reads the same state")
		})
	}
}

func TestGrantToEndOfAgreesWithTheController(t *testing.T) {
	t.Parallel()

	since := time.Date(2026, 11, 18, 10, 0, 0, 0, time.UTC)

	for name, tt := range map[string]struct {
		state controller.State
		want  GrantToEnd
		ok    bool
	}{
		"none": {state: controller.State{Phase: controller.PhaseIdle}},
		"one being ended": {
			state: controller.State{
				Phase: controller.PhaseIdle, EndGrant: &controller.Grant{Server: "https://nebraska.example.com/v1/update"}, EndingSince: since,
			},
			want: GrantToEnd{Server: "https://nebraska.example.com/v1/update", Since: since},
			ok:   true,
		},
		"held, while one is ended": {
			state: controller.State{Phase: controller.PhaseHeld, EndGrant: &controller.Grant{Server: "https://n.example.com/u"}},
			want:  GrantToEnd{Server: "https://n.example.com/u"},
			ok:    true,
		},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			value, err := tt.state.Marshal()
			require.NoError(t, err)

			_, got := StatusOf(map[string]string{StateAnnotation: value})
			assert.Equal(t, tt.ok, got != nil)

			if got != nil {
				assert.Equal(t, tt.want, *got)
			}
		})
	}

	_, grant := StatusOf(map[string]string{StateAnnotation: "not json"})
	assert.Nil(t, grant)
}

func TestStatusOfReportsHoldsAndGrantsIndependently(t *testing.T) {
	t.Parallel()

	for _, tt := range []struct {
		name  string
		state string
		hold  *Hold
		grant *GrantToEnd
	}{
		{
			name:  "unreadable timestamp does not hide an app hold",
			state: `{"phase":"Held","heldApp":"acl","policy":"edge","endGrant":{},"endingSince":"bad"}`,
			hold:  &Hold{App: "acl", Policy: "edge", EndingGrant: true},
		},
		{
			name: "unreadable hold does not hide a grant",
			state: `{"phase":"Held","reason":false,"policy":"edge",` +
				`"endGrant":{"server":"https://nebraska.example.com/v1/update"},"endingSince":"2026-11-18T10:00:00Z"}`,
			hold: &Hold{Reason: "its state can't be read"},
			grant: &GrantToEnd{
				Policy: "edge",
				Server: "https://nebraska.example.com/v1/update",
				Since:  time.Date(2026, 11, 18, 10, 0, 0, 0, time.UTC),
			},
		},
		{
			name:  "unreadable site affects both reports",
			state: `{"phase":"Held","heldApp":"acl","policy":false,"endGrant":{}}`,
			hold:  &Hold{Reason: "its state can't be read"},
		},
		{
			name:  "null grant",
			state: `{"phase":"Held","endGrant":null}`,
			hold:  &Hold{},
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			hold, grant := StatusOf(map[string]string{StateAnnotation: tt.state})
			assert.Equal(t, tt.hold, hold)
			assert.Equal(t, tt.grant, grant)
		})
	}
}

func TestPolicySources(t *testing.T) {
	t.Parallel()

	const valid = `policies:
- name: workers
  nebraskaURL: https://example.com
  apps: [{name: os, appID: com.example.os}]
`

	sources, err := PolicySources([]byte(valid + "- name: broken\n"))
	require.ErrorContains(t, err, "broken")
	assert.Equal(t, []Source{{NebraskaURL: "https://example.com", AppID: "com.example.os"}}, sources)
	sources, err = PolicySources([]byte(valid + "- name: workers\n"))
	require.ErrorContains(t, err, "duplicate")
	assert.Nil(t, sources)
}

func TestRetainOnlyOutstandingAuthorizedSources(t *testing.T) {
	t.Parallel()

	previous := []Source{{NebraskaURL: "https://one.example.com", AppID: "app"}, {NebraskaURL: "https://two.example.com", AppID: "other"}}
	current := []Source{{NebraskaURL: "https://new.example.com", AppID: "new"}}
	machines := []metav1.PartialObjectMetadata{
		{ObjectMeta: metav1.ObjectMeta{Annotations: map[string]string{StateAnnotation: `{"phase":"Staging","grant":{"server":"https://one.example.com","appId":"app"}}`}}},
		{ObjectMeta: metav1.ObjectMeta{Annotations: map[string]string{StateAnnotation: `{"phase":"Checking","grant":{"server":"https://unknown.example.com","appId":"foreign"}}`}}},
	}
	assert.Equal(t, []Source{current[0], previous[0]}, RetainSources(current, previous, machines))
	assert.Equal(t, current, RetainSources(current, previous, nil))

	machines[0].Annotations[StateAnnotation] = "{"
	assert.ElementsMatch(t, []Source{current[0], previous[0], previous[1]}, RetainSources(current, previous, machines))
}

func TestSetAllowedSources(t *testing.T) {
	t.Parallel()

	policy := func(kind, name string) *unstructured.Unstructured {
		u := &unstructured.Unstructured{}
		u.SetKind(kind)
		u.SetName(name)

		return u
	}

	tests := []struct {
		name    string
		policy  *unstructured.Unstructured
		sources []Source
		want    string
		wantErr string
	}{
		{name: "none", policy: policy("ValidatingAdmissionPolicy", NodePolicyName), want: "[]"},
		{
			name:   "sorted, without duplicates",
			policy: policy("ValidatingAdmissionPolicy", NodePolicyName),
			sources: []Source{
				{NebraskaURL: "https://b.example.com/v1/update", AppID: "app-1"},
				{NebraskaURL: "https://a.example.com/v1/update", AppID: "app-2"},
				{NebraskaURL: "https://b.example.com/v1/update", AppID: "app-1"},
			},
			want: `[["\"server\":\"https://a.example.com/v1/update\"", "\"appId\":\"app-2\""], ` +
				`["\"server\":\"https://b.example.com/v1/update\"", "\"appId\":\"app-1\""]]`,
		},
		{
			name:    "written as JSON, as requests are",
			policy:  policy("ValidatingAdmissionPolicy", NodePolicyName),
			sources: []Source{{NebraskaURL: "https://a.example.com/update?x=1&y=2", AppID: `a"b`}},
			want:    `[["\"server\":\"https://a.example.com/update?x=1\\u0026y=2\"", "\"appId\":\"a\\\"b\""]]`,
		},
		{name: "another policy", policy: policy("ValidatingAdmissionPolicy", "centerpivot-machine-restriction"), wantErr: "not ValidatingAdmissionPolicy"},
		{name: "another kind", policy: policy("ValidatingAdmissionPolicyBinding", NodePolicyName), wantErr: "not ValidatingAdmissionPolicyBinding"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			err := SetAllowedSources(tt.policy, tt.sources)
			if tt.wantErr != "" {
				require.ErrorContains(t, err, tt.wantErr)

				return
			}

			require.NoError(t, err)

			variables, _, err := unstructured.NestedSlice(tt.policy.Object, "spec", "variables")
			require.NoError(t, err)
			assert.Equal(t, []any{map[string]any{"name": "allowedSources", "expression": tt.want}}, variables)
		})
	}
}
