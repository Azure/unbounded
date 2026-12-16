// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operatorapi

import (
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/cel-go/cel"
	"github.com/google/cel-go/common/types/ref"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/contract"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/unbounded-operator/manifesttest"
	centerpivotmanifests "github.com/Azure/unbounded/deploy/centerpivot"
	"github.com/Azure/unbounded/hack/cmd/render-manifests/render"
)

// TestMain refuses to run this package's tests until the manifests they read
// are rendered. See package manifesttest.
func TestMain(m *testing.M) {
	os.Exit(manifesttest.Main(m, manifesttest.CenterPivot))
}

const (
	serviceUser  = "system:serviceaccount:unbounded-system:centerpivot"
	nodeInfoUser = "system:serviceaccount:unbounded-system:centerpivot-node-info"
	server       = "https://nebraska.example.com/v1/update"
	otherServer  = "https://other.example.com/v1/update"
	appID        = "11111111-2222-3333-4444-555555555555"
	nvidiaAppID  = "22222222-2222-3333-4444-555555555555"
	otherAppID   = "99999999-2222-3333-4444-555555555555"
)

// renderedPolicy returns the rendered ValidatingAdmissionPolicy named name,
// with the node policy's allowed sources set as the operator sets them for
// two Sites: one with two apps, and one with another Nebraska.
func renderedPolicy(t *testing.T, name string) *unstructured.Unstructured {
	t.Helper()

	return policyFrom(t, centerpivotmanifests.Manifests, name)
}

func policyFrom(t *testing.T, manifests fs.FS, name string) *unstructured.Unstructured {
	t.Helper()

	data, err := fs.ReadFile(manifests, "05-admission.yaml")
	require.NoError(t, err)

	for _, document := range strings.Split(string(data), "\n---") {
		policy := &unstructured.Unstructured{}
		require.NoError(t, yaml.Unmarshal([]byte(document), &policy.Object))

		if policy.GetKind() != "ValidatingAdmissionPolicy" || policy.GetName() != name {
			continue
		}

		if name == NodePolicyName {
			require.NoError(t, SetAllowedSources(policy, []Source{
				{NebraskaURL: server, AppID: appID},
				{NebraskaURL: server, AppID: nvidiaAppID},
				{NebraskaURL: otherServer, AppID: otherAppID},
			}))
		}

		return policy
	}

	t.Fatalf("no rendered policy %s", name)

	return nil
}

func evaluate(t *testing.T, expression string, activation map[string]any) ref.Val {
	t.Helper()

	env, err := cel.NewEnv(
		cel.Variable("object", cel.DynType),
		cel.Variable("oldObject", cel.DynType),
		cel.Variable("request", cel.DynType),
		cel.Variable("variables", cel.DynType),
		cel.OptionalTypes(),
	)
	require.NoError(t, err)

	ast, issues := env.Compile(expression)
	require.NoError(t, issues.Err(), expression)

	program, err := env.Program(ast)
	require.NoError(t, err)

	result, _, err := program.Eval(activation)
	require.NoError(t, err, expression)

	return result
}

// admits reports whether the policy lets user change oldObject to object.
func admits(t *testing.T, policy *unstructured.Unstructured, user, nodeName string, oldObject, object map[string]any) bool {
	t.Helper()

	return admitsOperation(t, policy, "UPDATE", user, nodeName, oldObject, object)
}

// admitsOperation reports whether the policy lets user make operation, from
// oldObject, which is nil for a CREATE, to object.
func admitsOperation(t *testing.T, policy *unstructured.Unstructured, operation, user, nodeName string, oldObject, object map[string]any) bool {
	t.Helper()

	activation := map[string]any{
		"object":    object,
		"oldObject": oldObject,
		"request": map[string]any{
			"operation": operation,
			"userInfo": map[string]any{
				"username": user,
				"extra": map[string][]string{
					"authentication.kubernetes.io/node-name": {nodeName},
					"authentication.kubernetes.io/node-uid":  {nodeName + "-uid"},
				},
			},
		},
	}

	variables := map[string]any{}

	declared, _, _ := unstructured.NestedSlice(policy.Object, "spec", "variables")
	for _, variable := range declared {
		fields := variable.(map[string]any)                                                         //nolint:errcheck
		variables[fields["name"].(string)] = evaluate(t, fields["expression"].(string), activation) //nolint:errcheck
	}

	activation["variables"] = variables

	for _, field := range []string{"matchConditions", "validations"} {
		rules, _, _ := unstructured.NestedSlice(policy.Object, "spec", field)
		for _, rule := range rules {
			passed, ok := evaluate(t, rule.(map[string]any)["expression"].(string), activation).Value().(bool) //nolint:errcheck
			require.True(t, ok)

			if !passed {
				return field == "matchConditions"
			}
		}
	}

	return true
}

func node(annotations map[string]any, taints ...any) map[string]any {
	return map[string]any{
		"metadata": map[string]any{
			"name": "acl-1", "uid": "acl-1-uid",
			"labels":      map[string]any{"kubernetes.io/arch": "amd64"},
			"annotations": annotations,
		},
		"spec":   map[string]any{"podCIDR": "10.0.0.0/24", "taints": taints},
		"status": map[string]any{"phase": "Running"},
	}
}

func updating(effect string) map[string]any {
	return map[string]any{"key": names.UpdatingTaint, "effect": effect}
}

// request returns a stage request as centerpivot writes it.
func request(t *testing.T, server, appID string) string {
	t.Helper()

	value, err := contract.NewRequest(contract.OperationStage, "", "202606.29.0",
		contract.Source{Server: server, AppID: appID, Track: "stable"}).Marshal()
	require.NoError(t, err)

	return value
}

func TestTridentPrefixInControllerAndPolicy(t *testing.T) {
	t.Parallel()

	const prefix = "updates.example.com"

	dir := t.TempDir()
	require.NoError(t, render.Render(filepath.Join("..", "..", "..", "deploy", "centerpivot"), dir,
		map[string]string{"TridentAnnotationPrefix": prefix}))
	manifests := os.DirFS(dir)
	data, err := fs.ReadFile(manifests, "02-configmap.yaml")
	require.NoError(t, err)

	var cm corev1.ConfigMap
	require.NoError(t, yaml.Unmarshal(data, &cm))

	var config map[string]any
	require.NoError(t, yaml.Unmarshal([]byte(cm.Data["config.yaml"]), &config))
	require.Equal(t, prefix, config["tridentAnnotationPrefix"])

	policy := policyFrom(t, manifests, NodePolicyName)
	keys := contract.KeysFor(prefix)
	valid := request(t, server, appID)
	empty := node(map[string]any{})
	requested := node(map[string]any{keys.Request: valid})
	assert.True(t, admits(t, policy, serviceUser, "acl-1", empty, requested))
	assert.True(t, admits(t, policy, serviceUser, "acl-1", requested, empty))
	assert.False(t, admits(t, policy, serviceUser, "acl-1", empty,
		node(map[string]any{keys.Request: request(t, otherServer, appID)})))

	for _, forbidden := range []string{contract.KeysFor(names.Prefix).Request, keys.Status, keys.CommitStatus} {
		other := node(map[string]any{forbidden: valid})
		assert.False(t, admits(t, policy, serviceUser, "acl-1", empty, other), forbidden)
		assert.False(t, admits(t, policy, serviceUser, "acl-1", other, empty), forbidden)
	}
}

func TestNodePolicy(t *testing.T) {
	t.Parallel()

	policy := renderedPolicy(t, NodePolicyName)
	gpu := map[string]any{"key": "gpu", "effect": "NoSchedule"}
	info := map[string]any{names.AgentInfoAnnotation: "{}"}

	withRequest := func(value string) map[string]any {
		return map[string]any{names.AgentInfoAnnotation: "{}", contract.KeysFor(names.Prefix).Request: value}
	}

	// with returns info's annotations with pairs, a key then its value, added.
	with := func(pairs ...string) map[string]any {
		annotations := map[string]any{names.AgentInfoAnnotation: "{}"}
		for i := 0; i+1 < len(pairs); i += 2 {
			annotations[pairs[i]] = pairs[i+1]
		}

		return annotations
	}

	type nodePolicyCase struct {
		name           string
		user           string
		before, after  map[string]any
		wantAdmitted   bool
		changeMetadata func(map[string]any)
	}

	// protects returns the cases for an annotation that keeps an autoscaler
	// from removing a node, which centerpivot sets and removes with marker.
	protects := func(autoscaler, annotation, marker string) []nodePolicyCase {
		blocked := with(annotation, "true", marker, "true")

		return []nodePolicyCase{
			{name: "keep " + autoscaler + " from removing the node", before: node(info), after: node(blocked), wantAdmitted: true},
			{name: "let " + autoscaler + " remove it again", before: node(blocked), after: node(info), wantAdmitted: true},
			{name: autoscaler + "'s annotation without its marker", before: node(info), after: node(with(annotation, "true"))},
			{name: autoscaler + "'s annotation set to anything but true", before: node(info), after: node(with(annotation, "false", marker, "true"))},
			{name: "remove " + autoscaler + "'s annotation something else set", before: node(with(annotation, "true")), after: node(info)},
			{name: "claim " + autoscaler + "'s annotation something else set", before: node(with(annotation, "true")), after: node(blocked)},
			{
				// Something else removed the annotation, and left the marker.
				name:   "set " + autoscaler + "'s annotation again where its marker stayed",
				before: node(with(marker, "true")), after: node(blocked),
				wantAdmitted: true,
			},
			{
				name:   "set " + autoscaler + "'s annotation with a marker that isn't true",
				before: node(with(marker, "true")), after: node(with(annotation, "true", marker, "false")),
			},
			{
				name:   "remove " + autoscaler + "'s marker left without its annotation",
				before: node(with(marker, "true")), after: node(info),
				wantAdmitted: true,
			},
		}
	}

	both := with(names.KarpenterDoNotDisrupt, "true", names.DoNotDisruptAnnotation, "true",
		names.ClusterAutoscalerScaleDownDisabled, "true", names.ScaleDownDisabledAnnotation, "true")

	tests := []nodePolicyCase{
		{name: "add its taint", before: node(info, gpu), after: node(info, gpu, updating("NoSchedule")), wantAdmitted: true},
		{name: "remove its taint", before: node(info, updating("NoSchedule"), gpu), after: node(info, gpu), wantAdmitted: true},
		{name: "its taint with another effect", before: node(info), after: node(info, updating("NoExecute"))},
		{name: "another taint", before: node(info, gpu), after: node(info)},
		{name: "a request to an enabled Site's Nebraska", before: node(info), after: node(withRequest(request(t, server, appID))), wantAdmitted: true},
		{name: "a request for the Site's other app", before: node(info), after: node(withRequest(request(t, server, nvidiaAppID))), wantAdmitted: true},
		{
			name:   "a request to the other enabled Site's Nebraska",
			before: node(info), after: node(withRequest(request(t, otherServer, otherAppID))),
			wantAdmitted: true,
		},
		{name: "a request to another Nebraska", before: node(info), after: node(withRequest(request(t, "https://evil.example.com/v1/update", appID)))},
		{name: "a request mixing two Sites' Nebraska", before: node(info), after: node(withRequest(request(t, server, otherAppID)))},
		{name: "a request to a lookalike URL", before: node(info), after: node(withRequest(request(t, server+".evil.example.com", appID)))},
		{name: "another annotation", before: node(info), after: node(map[string]any{names.AgentInfoAnnotation: "forged"})},
		{name: "keep both autoscalers from removing the node, as centerpivot does", before: node(info), after: node(both), wantAdmitted: true},
		{name: "let both remove it again", before: node(both), after: node(info), wantAdmitted: true},
		{
			name:   "Karpenter's marker doesn't let it set the Cluster Autoscaler's annotation",
			before: node(info),
			after: node(with(names.KarpenterDoNotDisrupt, "true", names.DoNotDisruptAnnotation, "true",
				names.ClusterAutoscalerScaleDownDisabled, "true")),
		},
		{
			name: "remove Karpenter's it set, leaving the Cluster Autoscaler's something else set",
			before: node(with(names.KarpenterDoNotDisrupt, "true", names.DoNotDisruptAnnotation, "true",
				names.ClusterAutoscalerScaleDownDisabled, "true")),
			after:        node(with(names.ClusterAutoscalerScaleDownDisabled, "true")),
			wantAdmitted: true,
		},
		{
			name: "remove the Cluster Autoscaler's something else set, with Karpenter's it set",
			before: node(with(names.KarpenterDoNotDisrupt, "true", names.DoNotDisruptAnnotation, "true",
				names.ClusterAutoscalerScaleDownDisabled, "true")),
			after: node(info),
		},
		{
			name: "a label", before: node(info), after: node(info),
			changeMetadata: func(metadata map[string]any) { metadata["labels"] = map[string]any{"kubernetes.io/arch": "arm64"} },
		},
		{
			name: "a finalizer", before: node(info), after: node(info),
			changeMetadata: func(metadata map[string]any) { metadata["finalizers"] = []any{"example.com/keep"} },
		},
		{
			name: "an owner reference", before: node(info), after: node(info),
			changeMetadata: func(metadata map[string]any) {
				metadata["ownerReferences"] = []any{map[string]any{"apiVersion": "v1", "kind": "ConfigMap", "name": "owner", "uid": "1"}}
			},
		},
		{name: "anyone else", user: "system:node:acl-1", before: node(info), after: node(withRequest("anything")), wantAdmitted: true},
	}
	tests = append(tests, protects("Karpenter", names.KarpenterDoNotDisrupt, names.DoNotDisruptAnnotation)...)
	tests = append(tests, protects("the Cluster Autoscaler", names.ClusterAutoscalerScaleDownDisabled, names.ScaleDownDisabledAnnotation)...)

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			if tt.changeMetadata != nil {
				tt.changeMetadata(tt.after["metadata"].(map[string]any)) //nolint:errcheck
			}

			user := tt.user
			if user == "" {
				user = serviceUser
			}

			assert.Equal(t, tt.wantAdmitted, admits(t, policy, user, "", tt.before, tt.after))
		})
	}
}

func TestMachinePolicy(t *testing.T) {
	t.Parallel()

	policy := renderedPolicy(t, "centerpivot-machine-restriction")

	machine := func(annotations map[string]any, image string) map[string]any {
		return map[string]any{
			"metadata": map[string]any{"name": "acl-1", "annotations": annotations},
			"spec":     map[string]any{"image": image},
		}
	}
	before := machine(map[string]any{"owner": "machina"}, "acl")

	assert.True(t, admits(t, policy, serviceUser, "", before, machine(map[string]any{"owner": "machina", StateAnnotation: "{}"}, "acl")))
	assert.False(t, admits(t, policy, serviceUser, "", before, machine(map[string]any{"owner": "centerpivot"}, "acl")))
	assert.False(t, admits(t, policy, serviceUser, "", before, machine(map[string]any{"owner": "machina"}, "ubuntu")))

	finalized := machine(map[string]any{"owner": "machina"}, "acl")
	finalized["metadata"].(map[string]any)["finalizers"] = []any{"example.com/keep"} //nolint:errcheck
	assert.False(t, admits(t, policy, serviceUser, "", before, finalized), "a finalizer")

	// withFinalizers returns before, with finalizers.
	withFinalizers := func(finalizers ...any) map[string]any {
		finalized := machine(map[string]any{"owner": "machina"}, "acl")
		finalized["metadata"].(map[string]any)["finalizers"] = finalizers //nolint:errcheck

		return finalized
	}
	allocated := withFinalizers("unbounded-cloud.io/machineallocation")
	kept := withFinalizers("unbounded-cloud.io/machineallocation", names.GrantFinalizer)

	assert.True(t, admits(t, policy, serviceUser, "", allocated, kept), "its own finalizer, while the state records a grant")
	assert.True(t, admits(t, policy, serviceUser, "", kept, allocated), "and without it again")
	assert.False(t, admits(t, policy, serviceUser, "", kept, withFinalizers(names.GrantFinalizer)), "another's finalizer")
}

func TestNodeInfoPolicy(t *testing.T) {
	t.Parallel()

	policy := renderedPolicy(t, "centerpivot-node-info-restriction")
	before := node(map[string]any{"other": "x"})

	withInfo := node(map[string]any{"other": "x", names.AgentInfoAnnotation: "{}"})
	assert.True(t, admits(t, policy, nodeInfoUser, "acl-1", before, withInfo), "its own Node's agent-info")
	assert.False(t, admits(t, policy, nodeInfoUser, "acl-2", before, withInfo), "another Node")
	assert.False(t, admits(t, policy, nodeInfoUser, "acl-1", before, node(map[string]any{"other": "y"})), "another annotation")
	assert.False(t, admits(t, policy, nodeInfoUser, "acl-1", before, node(map[string]any{"other": "x"}, updating("NoSchedule"))), "a taint")

	finalized := node(map[string]any{"other": "x", names.AgentInfoAnnotation: "{}"})
	finalized["metadata"].(map[string]any)["finalizers"] = []any{"example.com/keep"} //nolint:errcheck
	assert.False(t, admits(t, policy, nodeInfoUser, "acl-1", before, finalized), "a finalizer")
}

func TestMachineStateProtection(t *testing.T) {
	t.Parallel()

	policy := renderedPolicy(t, "centerpivot-machine-state-protection")
	daemon := "system:serviceaccount:unbounded-system:unbounded-agent-daemon"

	machine := func(annotations map[string]any) map[string]any {
		return map[string]any{"metadata": map[string]any{"name": "acl-1", "annotations": annotations}, "spec": map[string]any{}}
	}
	held := map[string]any{"owner": "machina", StateAnnotation: `{"phase":"Held","heldApp":"app"}`}
	idle := map[string]any{"owner": "machina", StateAnnotation: `{"phase":"Idle"}`}
	none := map[string]any{"owner": "machina"}

	tests := []struct {
		name          string
		user          string
		operation     string
		before, after map[string]any
		wantAdmitted  bool
	}{
		{name: "create a Machine", user: daemon, operation: "CREATE", after: machine(none), wantAdmitted: true},
		{name: "create a Machine with a state", user: daemon, operation: "CREATE", after: machine(held)},
		{name: "add a state", user: daemon, operation: "UPDATE", before: machine(none), after: machine(held)},
		{name: "change a state", user: "admin", operation: "UPDATE", before: machine(idle), after: machine(held)},
		{name: "clear a hold", user: "admin", operation: "UPDATE", before: machine(held), after: machine(none), wantAdmitted: true},
		{
			name: "change something else", user: "admin", operation: "UPDATE",
			before: machine(held), after: machine(map[string]any{"owner": "someone", StateAnnotation: held[StateAnnotation]}), wantAdmitted: true,
		},
		{name: "centerpivot writes its state", user: serviceUser, operation: "UPDATE", before: machine(none), after: machine(held), wantAdmitted: true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			assert.Equal(t, tt.wantAdmitted, admitsOperation(t, policy, tt.operation, tt.user, "", tt.before, tt.after))
		})
	}
}
