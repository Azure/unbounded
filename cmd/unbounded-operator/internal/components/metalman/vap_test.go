// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package metalman

import (
	"testing"

	"github.com/google/cel-go/cel"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	machinamanifests "github.com/Azure/unbounded/deploy/machina"
)

const (
	bootstrapPolicyName = "metalman-bootstrap-machine-restriction"
	daemonPolicyName    = "unbounded-daemon-machine-trust-restriction"
	bootstrapSAUsername = "system:serviceaccount:unbounded-system:metalman-bootstrap"
	credentialIDExtra   = "authentication.kubernetes.io/credential-id"
)

func supportObject(t *testing.T, kind, name string) *unstructured.Unstructured {
	t.Helper()

	env := &component.Env{
		Client:    fake.NewClientBuilder().WithScheme(testScheme(t)).Build(),
		Namespace: component.DefaultNamespace,
	}

	objs, err := env.DecodeManifestFS(machinamanifests.Manifests, mutateSupportObject)
	if err != nil {
		t.Fatalf("decode: %v", err)
	}

	for _, obj := range objs {
		if obj.GetKind() == kind && obj.GetName() == name {
			return obj
		}
	}

	t.Fatalf("support objects do not contain %s/%s", kind, name)

	return nil
}

func manifestObject(t *testing.T, kind, name string) *unstructured.Unstructured {
	t.Helper()

	env := &component.Env{
		Client:    fake.NewClientBuilder().WithScheme(testScheme(t)).Build(),
		Namespace: component.DefaultNamespace,
	}

	objs, err := env.DecodeManifestFS(machinamanifests.Manifests, func(*unstructured.Unstructured) error { return nil })
	if err != nil {
		t.Fatalf("decode: %v", err)
	}

	for _, obj := range objs {
		if obj.GetKind() == kind && obj.GetName() == name {
			return obj
		}
	}

	t.Fatalf("manifests do not contain %s/%s", kind, name)

	return nil
}

func TestBootstrapPolicyBinding(t *testing.T) {
	binding := supportObject(t, "ValidatingAdmissionPolicyBinding", bootstrapPolicyName)

	policyName, _, _ := unstructured.NestedString(binding.Object, "spec", "policyName")
	if policyName != bootstrapPolicyName {
		t.Fatalf("policyName = %q", policyName)
	}

	actions, _, _ := unstructured.NestedStringSlice(binding.Object, "spec", "validationActions")
	if len(actions) != 1 || actions[0] != "Deny" {
		t.Fatalf("validationActions = %v, want [Deny]", actions)
	}

	policy := supportObject(t, "ValidatingAdmissionPolicy", bootstrapPolicyName)

	failurePolicy, _, _ := unstructured.NestedString(policy.Object, "spec", "failurePolicy")
	if failurePolicy != "Fail" {
		t.Fatalf("failurePolicy = %q, want Fail", failurePolicy)
	}

	rules, _, _ := unstructured.NestedSlice(policy.Object, "spec", "matchConstraints", "resourceRules")
	if len(rules) != 1 {
		t.Fatalf("resourceRules = %v", rules)
	}

	rule := rules[0].(map[string]any) //nolint:errcheck

	resources, _, _ := unstructured.NestedStringSlice(rule, "resources")
	ops, _, _ := unstructured.NestedStringSlice(rule, "operations")

	if !equalSet(resources, []string{"machines", "machines/status"}) || !equalSet(ops, []string{"CREATE", "UPDATE", "DELETE"}) {
		t.Fatalf("resources = %v operations = %v", resources, ops)
	}
}

func TestBootstrapPolicyMatchCondition(t *testing.T) {
	policy := supportObject(t, "ValidatingAdmissionPolicy", bootstrapPolicyName)

	conditions, _, _ := unstructured.NestedSlice(policy.Object, "spec", "matchConditions")
	if len(conditions) != 1 {
		t.Fatalf("matchConditions = %v", conditions)
	}

	expr := conditions[0].(map[string]any)["expression"].(string) //nolint:errcheck

	for user, want := range map[string]bool{
		bootstrapSAUsername: true,
		"system:serviceaccount:unbounded-system:metalman-controller": false,
		"system:serviceaccount:other:metalman-bootstrap":             false,
		"system:node:node-a": false,
	} {
		got := evalPolicyCEL(t, expr, map[string]any{"request": map[string]any{"userInfo": map[string]any{"username": user}}})
		if got != want {
			t.Fatalf("match(%q) = %v, want %v", user, got, want)
		}
	}
}

func TestBootstrapPolicyValidations(t *testing.T) {
	policy := supportObject(t, "ValidatingAdmissionPolicy", bootstrapPolicyName)

	tpm := map[string]any{"ekPublicKey": "pem-a"}
	redfish := map[string]any{"certFingerprint": "fp-a"}
	boot := map[string]any{"credentialID": "JTI=a", "issuedAt": "2026-01-01T00:00:00Z"}

	machine := func(status map[string]any) map[string]any {
		obj := map[string]any{"metadata": map[string]any{"name": "node-a"}}
		if status != nil {
			obj["status"] = status
		}

		return obj
	}

	attested := machine(map[string]any{"tpm": tpm, "bootstrap": boot})
	withCondition := machine(map[string]any{"tpm": tpm, "bootstrap": boot, "conditions": []any{map[string]any{"type": "AgentBootstrapped"}}})
	extra := func(ids ...string) map[string]any { return map[string]any{credentialIDExtra: toAny(ids)} }

	tests := []struct {
		name        string
		operation   string
		subResource string
		extra       map[string]any
		oldObject   any
		object      any
		want        bool
	}{
		{name: "own status update", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"), oldObject: attested, object: withCondition, want: true},
		{name: "other credential", operation: "UPDATE", subResource: "status", extra: extra("JTI=b"), oldObject: attested, object: withCondition},
		{name: "no extra", operation: "UPDATE", subResource: "status", extra: map[string]any{}, oldObject: attested, object: withCondition},
		{name: "empty credential list", operation: "UPDATE", subResource: "status", extra: extra(), oldObject: attested, object: withCondition},
		{name: "machine without status", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"), oldObject: machine(nil), object: machine(map[string]any{"conditions": []any{}})},
		{name: "machine without bootstrap", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"), oldObject: machine(map[string]any{"tpm": tpm}), object: machine(map[string]any{"tpm": tpm})},
		{
			name: "machine with empty credential", operation: "UPDATE", subResource: "status", extra: extra(""),
			oldObject: machine(map[string]any{"bootstrap": map[string]any{"credentialID": ""}}),
			object:    machine(map[string]any{"bootstrap": map[string]any{"credentialID": ""}}),
		},
		{name: "changes tpm", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"), oldObject: attested, object: machine(map[string]any{"tpm": map[string]any{"ekPublicKey": "pem-b"}, "bootstrap": boot})},
		{name: "removes tpm", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"), oldObject: attested, object: machine(map[string]any{"bootstrap": boot})},
		{
			name: "adds tpm", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"),
			oldObject: machine(map[string]any{"bootstrap": boot}), object: machine(map[string]any{"bootstrap": boot, "tpm": tpm}),
		},
		{
			name: "no tpm unchanged", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"),
			oldObject: machine(map[string]any{"bootstrap": boot}), object: machine(map[string]any{"bootstrap": boot}), want: true,
		},
		{
			name: "changes redfish", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"),
			oldObject: machine(map[string]any{"redfish": redfish, "bootstrap": boot}),
			object:    machine(map[string]any{"redfish": map[string]any{"certFingerprint": "fp-b"}, "bootstrap": boot}),
		},
		{
			name: "removes redfish", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"),
			oldObject: machine(map[string]any{"redfish": redfish, "bootstrap": boot}),
			object:    machine(map[string]any{"bootstrap": boot}),
		},
		{
			name: "adds redfish", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"),
			oldObject: machine(map[string]any{"bootstrap": boot}),
			object:    machine(map[string]any{"redfish": redfish, "bootstrap": boot}),
		},
		{
			name: "redfish unchanged", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"),
			oldObject: machine(map[string]any{"redfish": redfish, "bootstrap": boot}),
			object: machine(map[string]any{
				"redfish": redfish, "bootstrap": boot,
				"conditions": []any{map[string]any{"type": "AgentBootstrapped"}},
			}),
			want: true,
		},
		{
			name: "changes bootstrap", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"),
			oldObject: attested, object: machine(map[string]any{"tpm": tpm, "bootstrap": map[string]any{"credentialID": "JTI=b"}}),
		},
		{name: "removes bootstrap", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"), oldObject: attested, object: machine(map[string]any{"tpm": tpm})},
		{name: "drops whole status", operation: "UPDATE", subResource: "status", extra: extra("JTI=a"), oldObject: attested, object: machine(nil)},
		{name: "create machine", operation: "CREATE", extra: extra("JTI=a"), oldObject: nil, object: attested},
		{name: "update machine", operation: "UPDATE", extra: extra("JTI=a"), oldObject: attested, object: attested},
		{name: "delete machine", operation: "DELETE", extra: extra("JTI=a"), oldObject: attested, object: nil},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			activation := map[string]any{
				"request": map[string]any{
					"operation":   tt.operation,
					"subResource": tt.subResource,
					"userInfo":    map[string]any{"username": bootstrapSAUsername, "extra": tt.extra},
				},
				"oldObject": tt.oldObject,
				"object":    tt.object,
			}

			if got := policyAllows(t, policy, activation); got != tt.want {
				t.Fatalf("allowed = %v, want %v", got, tt.want)
			}
		})
	}
}

func TestDaemonPolicyMatchCondition(t *testing.T) {
	policy := manifestObject(t, "ValidatingAdmissionPolicy", daemonPolicyName)

	conditions, _, _ := unstructured.NestedSlice(policy.Object, "spec", "matchConditions")
	if len(conditions) != 1 {
		t.Fatalf("matchConditions = %v", conditions)
	}

	expr := conditions[0].(map[string]any)["expression"].(string) //nolint:errcheck

	for _, tt := range []struct {
		name   string
		groups []any
		want   bool
	}{
		{name: "daemon", groups: []any{"system:nodes", "unbounded-agent-daemons"}, want: true},
		{name: "bootstrap group", groups: []any{"system:bootstrappers:unbounded-agent-daemons"}},
		{name: "unrelated", groups: []any{"system:authenticated"}},
	} {
		t.Run(tt.name, func(t *testing.T) {
			activation := map[string]any{
				"request": map[string]any{"userInfo": map[string]any{"groups": tt.groups}},
			}
			if got := evalPolicyCEL(t, expr, activation); got != tt.want {
				t.Fatalf("match = %v, want %v", got, tt.want)
			}
		})
	}
}

func TestDaemonPolicyMatchConstraints(t *testing.T) {
	policy := manifestObject(t, "ValidatingAdmissionPolicy", daemonPolicyName)

	rules, _, _ := unstructured.NestedSlice(policy.Object, "spec", "matchConstraints", "resourceRules")
	if len(rules) != 3 {
		t.Fatalf("resourceRules = %v", rules)
	}

	want := map[string]struct {
		resources []string
		ops       []string
	}{
		"machines":        {resources: []string{"machines"}, ops: []string{"CREATE", "UPDATE"}},
		"machines/status": {resources: []string{"machines/status"}, ops: []string{"UPDATE"}},
		"machineoperations/status": {
			resources: []string{"machineoperations/status"}, ops: []string{"UPDATE"},
		},
	}

	for _, raw := range rules {
		rule := raw.(map[string]any) //nolint:errcheck
		resources, _, _ := unstructured.NestedStringSlice(rule, "resources")
		ops, _, _ := unstructured.NestedStringSlice(rule, "operations")

		if len(resources) != 1 {
			t.Fatalf("resources = %v", resources)
		}

		expected, ok := want[resources[0]]
		if !ok {
			t.Fatalf("unexpected resource rule %v", resources)
		}

		if !equalSet(ops, expected.ops) {
			t.Fatalf("operations for %s = %v, want %v", resources[0], ops, expected.ops)
		}

		delete(want, resources[0])
	}

	if len(want) != 0 {
		t.Fatalf("missing resource rules: %v", want)
	}
}

func TestDaemonPolicyNetbootSpec(t *testing.T) {
	policy := manifestObject(t, "ValidatingAdmissionPolicy", daemonPolicyName)

	machine := func(spec map[string]any) map[string]any {
		obj := map[string]any{"metadata": map[string]any{"name": "node-a"}}
		if spec != nil {
			obj["spec"] = spec
		}

		return obj
	}

	netboot := map[string]any{
		"redfish": map[string]any{
			"url":             "https://attacker.example",
			"certFingerprint": "fp-a",
			"passwordRef":     map[string]any{"name": "victim-secret"},
		},
	}

	tests := []struct {
		name        string
		operation   string
		subResource string
		oldObject   any
		object      any
		want        bool
	}{
		{
			name:      "create minimal machine",
			operation: "CREATE",
			object: machine(map[string]any{
				"kubernetes": map[string]any{"nodeRef": map[string]any{"name": "node-a"}},
			}),
			want: true,
		},
		{
			name:      "create with host netboot",
			operation: "CREATE",
			object:    machine(map[string]any{"host": map[string]any{"netboot": netboot}}),
		},
		{
			name:      "create with legacy pxe",
			operation: "CREATE",
			object:    machine(map[string]any{"pxe": netboot}),
		},
		{
			name:      "update spec with netboot",
			operation: "UPDATE",
			oldObject: machine(map[string]any{"host": map[string]any{"netboot": netboot}}),
			object:    machine(map[string]any{"host": map[string]any{"netboot": netboot}}),
		},
		{
			name:        "status update may carry existing netboot",
			operation:   "UPDATE",
			subResource: "status",
			oldObject:   machine(map[string]any{"host": map[string]any{"netboot": netboot}}),
			object:      machine(map[string]any{"host": map[string]any{"netboot": netboot}}),
			want:        true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			activation := map[string]any{
				"request": map[string]any{
					"operation": tt.operation, "subResource": tt.subResource,
					"resource": map[string]any{"resource": "machines"},
				},
				"oldObject": tt.oldObject,
				"object":    tt.object,
			}
			if got := policyAllows(t, policy, activation); got != tt.want {
				t.Fatalf("allowed = %v, want %v", got, tt.want)
			}
		})
	}
}

func TestDaemonPolicyValidations(t *testing.T) {
	policy := manifestObject(t, "ValidatingAdmissionPolicy", daemonPolicyName)

	redfish := map[string]any{"certFingerprint": "fp-a"}
	boot := map[string]any{"credentialID": "JTI=a"}

	machine := func(status map[string]any) map[string]any {
		return map[string]any{"metadata": map[string]any{"name": "node-a"}, "status": status}
	}

	old := machine(map[string]any{
		"redfish": redfish, "bootstrap": boot,
		"conditions": []any{map[string]any{"type": "IsolationDrift"}},
	})

	tests := []struct {
		name   string
		object map[string]any
		want   bool
	}{
		{
			name: "status fields other than trust anchors",
			object: machine(map[string]any{
				"redfish": redfish, "bootstrap": boot,
				"conditions": []any{map[string]any{"type": "IsolationDrift", "status": "True"}},
			}),
			want: true,
		},
		{name: "changes redfish", object: machine(map[string]any{"redfish": map[string]any{"certFingerprint": "fp-b"}, "bootstrap": boot})},
		{name: "changes bootstrap", object: machine(map[string]any{"redfish": redfish, "bootstrap": map[string]any{"credentialID": "JTI=b"}})},
		{name: "drops status", object: map[string]any{"metadata": map[string]any{"name": "node-a"}}},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			activation := map[string]any{
				"request":   map[string]any{"operation": "UPDATE", "subResource": "status", "resource": map[string]any{"resource": "machines"}},
				"oldObject": old,
				"object":    tt.object,
			}
			if got := policyAllows(t, policy, activation); got != tt.want {
				t.Fatalf("allowed = %v, want %v", got, tt.want)
			}
		})
	}
}

func TestDaemonPolicyMachineOperationBootMedia(t *testing.T) {
	policy := manifestObject(t, "ValidatingAdmissionPolicy", daemonPolicyName)

	bootMedia := map[string]any{
		"certFingerprint": "fp-a",
		"netboot": map[string]any{
			"redfish": map[string]any{"certFingerprint": "fp-a"},
		},
	}

	operation := func(kind, machineRef string, targets []any) map[string]any {
		spec := map[string]any{"operationKind": kind}
		if machineRef != "" {
			spec["machineRef"] = machineRef
		} else {
			spec["machineSelector"] = map[string]any{
				"matchLabels": map[string]any{"site": "a"},
			}
		}

		status := map[string]any{"phase": "InProgress"}
		if targets != nil {
			status["targets"] = targets
		}

		return map[string]any{
			"metadata": map[string]any{"name": "op-a"},
			"spec":     spec,
			"status":   status,
		}
	}

	soft := func(targets []any) map[string]any {
		return operation("HostSoftReboot", "node-a", targets)
	}

	old := soft([]any{
		map[string]any{"machineRef": "node-a", "bootMedia": bootMedia, "phase": "Preparing"},
	})

	tests := []struct {
		name   string
		oldObj map[string]any
		newObj map[string]any
		want   bool
	}{
		{
			name:   "top-level status only",
			oldObj: old,
			newObj: soft([]any{
				map[string]any{"machineRef": "node-a", "bootMedia": bootMedia, "phase": "Complete"},
			}),
			want: true,
		},
		{
			name:   "changed boot media",
			oldObj: old,
			newObj: soft([]any{
				map[string]any{"machineRef": "node-a", "bootMedia": map[string]any{"certFingerprint": "fp-b"}, "phase": "Complete"},
			}),
		},
		{
			name:   "added own target without boot media",
			oldObj: soft(nil),
			newObj: soft([]any{
				map[string]any{"machineRef": "node-a", "phase": "Pending"},
			}),
			want: true,
		},
		{
			name:   "added other target to direct operation",
			oldObj: old,
			newObj: soft([]any{
				map[string]any{"machineRef": "node-a", "bootMedia": bootMedia, "phase": "Preparing"},
				map[string]any{"machineRef": "node-b", "phase": "Pending"},
			}),
		},
		{
			name: "existing target on another machine",
			oldObj: soft([]any{
				map[string]any{"machineRef": "node-b", "phase": "Pending"},
			}),
			newObj: soft([]any{
				map[string]any{"machineRef": "node-b", "phase": "Complete"},
			}),
		},
		{
			name:   "added target to selector operation",
			oldObj: operation("HostSoftReboot", "", []any{}),
			newObj: operation("HostSoftReboot", "", []any{
				map[string]any{"machineRef": "node-b", "phase": "Pending"},
			}),
		},
		{
			name:   "added target with boot media",
			oldObj: old,
			newObj: soft([]any{
				map[string]any{"machineRef": "node-a", "bootMedia": bootMedia, "phase": "Preparing"},
				map[string]any{"machineRef": "node-b", "bootMedia": bootMedia, "phase": "Pending"},
			}),
		},
		{
			name:   "removed target",
			oldObj: old,
			newObj: soft(nil),
		},
		{
			name:   "first target with boot media",
			oldObj: soft(nil),
			newObj: soft([]any{
				map[string]any{"machineRef": "node-a", "bootMedia": bootMedia, "phase": "Pending"},
			}),
		},
		{
			name:   "no targets before or after",
			oldObj: soft(nil),
			newObj: soft(nil),
			want:   true,
		},
		{
			name:   "node reboot status without targets",
			oldObj: operation("NodeReboot", "node-a", nil),
			newObj: operation("NodeReboot", "node-a", nil),
			want:   true,
		},
		{
			name:   "node reboot target injection",
			oldObj: operation("NodeReboot", "node-a", nil),
			newObj: operation("NodeReboot", "node-a", []any{
				map[string]any{"machineRef": "node-b", "phase": "Pending"},
			}),
		},
		{
			name: "agent upgrade target mutation",
			oldObj: operation("AgentUpgrade", "node-a", []any{
				map[string]any{"machineRef": "node-a", "phase": "Preparing"},
			}),
			newObj: operation("AgentUpgrade", "node-a", []any{
				map[string]any{"machineRef": "node-a", "phase": "Complete"},
			}),
		},
		{
			name:   "agent reset status without targets",
			oldObj: operation("AgentReset", "node-a", nil),
			newObj: operation("AgentReset", "node-a", nil),
			want:   true,
		},
		{
			name:   "host replace status denied",
			oldObj: operation("HostReplace", "node-a", nil),
			newObj: operation("HostReplace", "node-a", nil),
		},
		{
			name:   "host power status denied",
			oldObj: operation("HostPowerOff", "node-a", nil),
			newObj: operation("HostPowerOff", "node-a", nil),
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			activation := map[string]any{
				"request": map[string]any{
					"operation": "UPDATE", "subResource": "status",
					"resource": map[string]any{"resource": "machineoperations"},
				},
				"oldObject": tt.oldObj,
				"object":    tt.newObj,
			}
			if got := policyAllows(t, policy, activation); got != tt.want {
				t.Fatalf("allowed = %v, want %v", got, tt.want)
			}
		})
	}
}

func policyAllows(t *testing.T, policy *unstructured.Unstructured, activation map[string]any) bool {
	t.Helper()

	validations, found, err := unstructured.NestedSlice(policy.Object, "spec", "validations")
	if err != nil || !found || len(validations) == 0 {
		t.Fatalf("read spec.validations: found=%v err=%v", found, err)
	}

	for _, v := range validations {
		fields := v.(map[string]any) //nolint:errcheck
		if fields["reason"] != "Forbidden" {
			t.Fatalf("validation %q reason = %v, want Forbidden", fields["message"], fields["reason"])
		}

		if !evalPolicyCEL(t, fields["expression"].(string), activation) { //nolint:errcheck
			return false
		}
	}

	return true
}

// evalPolicyCEL compiles and evaluates expression the way the API server does
// for a dynamically typed object. An evaluation error fails the test: with
// failurePolicy Fail it would deny, and the policy is written so expected
// requests never error.
func evalPolicyCEL(t *testing.T, expression string, activation map[string]any) bool {
	t.Helper()

	env, err := cel.NewEnv(
		cel.Variable("object", cel.DynType),
		cel.Variable("oldObject", cel.DynType),
		cel.Variable("request", cel.DynType),
	)
	if err != nil {
		t.Fatalf("create CEL environment: %v", err)
	}

	ast, issues := env.Compile(expression)
	if issues.Err() != nil {
		t.Fatalf("compile CEL expression %q: %v", expression, issues.Err())
	}

	program, err := env.Program(ast)
	if err != nil {
		t.Fatalf("create CEL program: %v", err)
	}

	for _, key := range []string{"object", "oldObject"} {
		if _, ok := activation[key]; !ok {
			activation[key] = nil
		}
	}

	result, _, err := program.Eval(activation)
	if err != nil {
		t.Fatalf("evaluate CEL expression %q: %v", expression, err)
	}

	allowed, ok := result.Value().(bool)
	if !ok {
		t.Fatalf("CEL result = %T(%v), want bool", result.Value(), result.Value())
	}

	return allowed
}

func toAny(in []string) []any {
	out := make([]any, len(in))
	for i, s := range in {
		out[i] = s
	}

	return out
}

func equalSet(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}

	seen := map[string]int{}
	for _, s := range a {
		seen[s]++
	}

	for _, s := range b {
		seen[s]--
		if seen[s] < 0 {
			return false
		}
	}

	return true
}
