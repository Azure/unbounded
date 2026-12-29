// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package override

import (
	"reflect"
	"strings"
	"testing"

	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/components/racer"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
)

func TestApplyWorkloadNameScopesSameComponentAndKind(t *testing.T) {
	for _, tc := range []struct {
		name string
		want int
	}{
		{name: "gantry", want: 1},
		{name: "", want: 2},
		{name: "missing", want: 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			plan := component.NewPlan()

			for _, name := range []string{"gantry", "gantry-overlaybd-config"} {
				workload := testWorkload("west")
				workload.SetKind("DaemonSet")
				workload.SetName(name)
				plan.Add(component.Operation{
					Kind: component.OpApply, Object: workload, Component: "gantry", Overridable: true,
				})
			}

			entries, err := parseAll(map[string]string{"image.yaml": `
apiVersion: overrides.unbounded-cloud.io/v1alpha1
overrides:
  - component: gantry
    kind: DaemonSet
    name: "` + tc.name + `"
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                image: example.com/gantry:custom
`})
			if err != nil {
				t.Fatal(err)
			}

			report := Apply(plan, entries, nil)
			if report.Failed() || len(report.Workloads) != tc.want || len(plan.Operations) != 2 {
				t.Fatalf("unexpected scoped override: %+v", report)
			}

			for _, op := range plan.Operations {
				changed := podSpec(t, op.Object).Containers[0].Image == "example.com/gantry:custom"
				if changed != (tc.name == "" || tc.name == op.Object.GetName()) {
					t.Fatalf("workload %s changed=%v for selector %q", op.Object.GetName(), changed, tc.name)
				}
			}

			if tc.want == 0 && len(report.InertEntries) != 1 {
				t.Fatal("unmatched name must be reported as inert")
			}
		})
	}
}

func TestApplyRacerEnvironmentParity(t *testing.T) {
	env := []any{
		map[string]any{"name": "POD_NAMESPACE", "valueFrom": map[string]any{"fieldRef": map[string]any{"fieldPath": "metadata.namespace"}}},
	}
	envFrom := []any{
		map[string]any{"configMapRef": map[string]any{"name": "racer-settings"}},
		map[string]any{"configMapRef": map[string]any{"name": "defaults"}, "prefix": "DEFAULT_"},
	}

	for _, tt := range []struct {
		name           string
		container      map[string]any
		component      string
		bypassValidate bool
		wantError      string
	}{
		{name: "resources and security", container: map[string]any{"resources": map[string]any{"limits": map[string]any{"memory": "512Mi"}}, "securityContext": map[string]any{"runAsNonRoot": true}}},
		{name: "identical environment", container: map[string]any{"env": env, "envFrom": envFrom}},
		{name: "added env", container: map[string]any{"env": []any{map[string]any{"name": "RACER_ENABLE_GPU", "value": "false"}}}},
		{name: "unknown env", container: map[string]any{"env": []any{map[string]any{"name": "RACER_EXTRA", "value": "1"}}}, wantError: "RACER_EXTRA"},
		{name: "explicit env", container: map[string]any{"env": []any{map[string]any{"name": "RACER_CONTROL_SEATS", "value": "16"}}}, wantError: "env"},
		{name: "env field source", container: map[string]any{"env": []any{map[string]any{"name": "POD_NAMESPACE", "valueFrom": map[string]any{"fieldRef": map[string]any{"fieldPath": "metadata.name"}}}}}, wantError: "env"},
		{name: "envFrom source", container: map[string]any{"envFrom": []any{map[string]any{"secretRef": map[string]any{"name": "other"}}}}, wantError: "envFrom"},
		{name: "envFrom configMap name", container: map[string]any{"envFrom": []any{map[string]any{"configMapRef": map[string]any{"name": "other"}}, envFrom[1]}}, wantError: "envFrom"},
		{name: "envFrom optional", container: map[string]any{"envFrom": []any{map[string]any{"configMapRef": map[string]any{"name": "racer-settings", "optional": true}}, envFrom[1]}}, wantError: "envFrom"},
		{name: "envFrom order", container: map[string]any{"envFrom": []any{envFrom[1], envFrom[0]}}, wantError: "envFrom"},
		{name: "envFrom prefix", container: map[string]any{"envFrom": []any{map[string]any{"configMapRef": map[string]any{"name": "racer-settings"}, "prefix": "OTHER_"}, envFrom[1]}}, wantError: "envFrom"},
		{name: "envFrom removal", container: map[string]any{"envFrom": []any{}}, wantError: "envFrom"},
		{name: "container replacement removes env", container: map[string]any{"image": "racer:test"}, bypassValidate: true, wantError: "env"},
		{name: "controller removal", container: map[string]any{"$patch": "delete"}, bypassValidate: true, wantError: "exactly one"},
		{name: "other component env", component: "machina", container: map[string]any{"env": []any{map[string]any{"name": "RACER_CLUSTER", "value": "other"}}}},
		{name: "other component envFrom", component: "machina", container: map[string]any{"envFrom": []any{map[string]any{"configMapRef": map[string]any{"name": "other"}}}}},
	} {
		t.Run(tt.name, func(t *testing.T) {
			componentName := tt.component
			if componentName == "" {
				componentName = "racer"
			}

			workload := testWorkload("racer")
			workload.SetName("racer")

			if componentName == "racer" {
				workload.SetKind("DaemonSet")
			}

			if err := setNestedSlice(workload.Object, []any{map[string]any{"name": "dataplane", "image": "racer:test", "env": env, "envFrom": envFrom}}, "spec", "template", "spec", "containers"); err != nil {
				t.Fatal(err)
			}

			original := workload.DeepCopy()

			plan := component.NewPlan()

			op := component.Operation{Kind: component.OpApply, Object: workload, Component: componentName, Overridable: true}
			if componentName == "racer" {
				op.ValidateOverride = racer.ValidateDataplaneOverride
			}

			plan.Add(op)

			unrelated := testWorkload("unrelated")
			plan.Add(component.Operation{Kind: component.OpApply, Object: unrelated, Component: "metalman", Site: "unrelated", Overridable: true})

			container := deepCopyMap(tt.container)
			container["name"] = "dataplane"

			patch := map[string]any{"spec": map[string]any{"template": map[string]any{"spec": map[string]any{
				"priorityClassName": "high-priority",
				"containers":        []any{container, map[string]any{"name": "sidecar", "image": "sidecar:test", "env": []any{map[string]any{"name": "SIDECAR_SETTING", "value": "allowed"}}}},
			}}}}
			if tt.name == "container replacement removes env" {
				if err := setNestedSlice(patch, []any{map[string]any{"$patch": "replace"}, container}, "spec", "template", "spec", "containers"); err != nil {
					t.Fatal(err)
				}
			}

			entries := []SourcedEntry{{Source: Source{Key: "racer.yaml", Index: 0}, Entry: Entry{Component: componentName, Kind: workload.GetKind(), Patch: patch, AddContainers: []string{"sidecar"}}}}

			if !tt.bypassValidate {
				if err := ValidateErr(entries); err != nil {
					t.Fatalf("preflight: %v", err)
				}
			}

			report := Apply(plan, entries, nil)
			if tt.wantError != "" {
				if !report.Failed() || !strings.Contains(report.Err().Error(), tt.wantError) || !strings.Contains(report.Err().Error(), "ConfigMap racer-settings") {
					t.Fatalf("error = %v, want %q and tuning interface", report.Err(), tt.wantError)
				}

				if len(plan.Operations) != 1 || plan.Operations[0].Object != unrelated {
					t.Fatal("failed racer Deployment must be withheld without dropping unrelated operations")
				}

				if len(report.Withheld) != 1 || report.Withheld[0].Component != "racer" || report.Withheld[0].Ref.Name != "racer" || report.Workloads[0].Hash == "" {
					t.Fatalf("failure attribution = %+v", report)
				}
			} else {
				if report.Failed() || len(plan.Operations) != 2 || len(report.Withheld) != 0 {
					t.Fatalf("valid tuning failed: %+v", report)
				}

				pod := podSpec(t, plan.Operations[0].Object)
				if pod.PriorityClassName != "high-priority" || len(pod.Containers) != 2 {
					t.Fatalf("pod tuning or sidecar lost: %+v", pod)
				}

				if tt.name == "resources and security" {
					for _, controller := range pod.Containers {
						if controller.Name == "dataplane" && (controller.Resources.Limits.Memory().String() != "512Mi" || controller.SecurityContext == nil || controller.SecurityContext.RunAsNonRoot == nil || !*controller.SecurityContext.RunAsNonRoot) {
							t.Fatalf("controller resources or security settings lost: %+v", controller)
						}
					}
				}
			}

			if !reflect.DeepEqual(workload.Object, original.Object) {
				t.Fatal("override mutated the original workload")
			}
		})
	}
}

func TestApplyRacerManifestEnvironmentParity(t *testing.T) {
	ds, err := workload.DaemonSet(workload.DefaultConfig("unbounded-system", "racer:test"))
	if err != nil {
		t.Fatal(err)
	}

	canonical := component.ToUnstructured(ds)

	for _, tt := range []struct {
		name      string
		field     string
		value     any
		wantEnv   map[string]string
		wantError bool
	}{
		{name: "valid resources", field: "resources", value: map[string]any{"limits": map[string]any{"memory": "512Mi"}}},
		{name: "added env", field: "env", value: []any{map[string]any{"name": "RACER_ENABLE_GPU", "value": "false"}}, wantEnv: map[string]string{"RACER_ENABLE_GPU": "false"}},
		{name: "retired env", field: "env", value: []any{map[string]any{"name": "RACER_SHARES", "value": "4"}}, wantEnv: map[string]string{"RACER_SHARES": "4"}},
		{name: "unknown env", field: "env", value: []any{map[string]any{"name": "RACER_EXTRA", "value": "1"}}, wantError: true},
		{name: "explicit env override", field: "env", value: []any{map[string]any{"name": "RACER_CONTROL_SEATS", "value": "16"}}, wantError: true},
		{name: "volume mount override", field: "volumeMounts", value: []any{map[string]any{"name": "token", "mountPath": "/elsewhere"}}, wantError: true},
		{name: "envFrom override", field: "envFrom", value: []any{map[string]any{"configMapRef": map[string]any{"name": "other"}}}, wantError: true},
	} {
		t.Run(tt.name, func(t *testing.T) {
			plan := component.NewPlan()
			plan.Add(component.Operation{Kind: component.OpApply, Component: "racer", Object: canonical.DeepCopy(), Overridable: true, ValidateOverride: racer.ValidateDataplaneOverride})

			patch := map[string]any{}
			if err := setNestedSlice(patch, []any{map[string]any{"name": "dataplane", tt.field: tt.value}}, "spec", "template", "spec", "containers"); err != nil {
				t.Fatal(err)
			}

			entries := []SourcedEntry{{Source: Source{Key: "racer.yaml", Index: 0}, Entry: Entry{Component: "racer", Kind: "DaemonSet", Patch: patch}}}
			if err := ValidateErr(entries); err != nil {
				t.Fatal(err)
			}

			report := Apply(plan, entries, nil)
			if report.Failed() != tt.wantError {
				t.Fatalf("error = %v, want failure %v", report.Err(), tt.wantError)
			}

			if tt.wantError {
				if len(plan.Operations) != 0 || len(report.Withheld) != 1 || !strings.Contains(report.Err().Error(), "ConfigMap racer-settings") {
					t.Fatalf("invalid manifest override was not withheld: %+v", report)
				}

				return
			}

			if len(plan.Operations) != 1 {
				t.Fatal("valid manifest override was withheld")
			}

			before := podSpec(t, canonical)

			after := podSpec(t, plan.Operations[0].Object)
			if len(after.Containers) != 1 || after.Containers[0].Name != "dataplane" || (tt.name == "valid resources" && after.Containers[0].Resources.Limits.Memory().String() != "512Mi") {
				t.Fatalf("valid resource override did not apply: %+v", after.Containers)
			}

			if len(tt.wantEnv) == 0 {
				if !reflect.DeepEqual(before.Containers[0].Env, after.Containers[0].Env) {
					t.Fatal("canonical manifest environment changed")
				}
			} else {
				if len(after.Containers[0].Env) != len(before.Containers[0].Env)+len(tt.wantEnv) {
					t.Fatalf("dataplane env = %v, want canonical env plus %v", after.Containers[0].Env, tt.wantEnv)
				}

				for name, value := range tt.wantEnv {
					found := false

					for _, env := range after.Containers[0].Env {
						if env.Name == name && env.Value == value {
							found = true
							break
						}
					}

					if !found {
						t.Fatalf("override env %s=%q did not reach the dataplane container: %v", name, value, after.Containers[0].Env)
					}
				}
			}

			if !reflect.DeepEqual(before.Containers[0].EnvFrom, after.Containers[0].EnvFrom) {
				t.Fatal("canonical manifest envFrom changed")
			}
		})
	}
}

// multiSitePlan builds a plan with one metalman Deployment per Site plus a
// cluster-singleton net DaemonSet, so Site selection can be exercised.
func multiSitePlan(sites ...string) *component.Plan {
	plan := component.NewPlan()

	for _, site := range sites {
		plan.Add(component.Operation{
			Kind:        component.OpApply,
			Object:      testWorkload(site),
			Component:   "metalman",
			Site:        site,
			Overridable: true,
		})
	}

	netNode := testWorkload("cluster")
	netNode.SetName("unbounded-net-node")
	netNode.SetKind("DaemonSet")

	plan.Add(component.Operation{
		Kind:        component.OpApply,
		Object:      netNode,
		Component:   "net",
		Overridable: true,
	})

	// A non-overridable operation must never be a merge candidate.
	rbac := &unstructured.Unstructured{Object: map[string]any{
		"apiVersion": "rbac.authorization.k8s.io/v1",
		"kind":       "ClusterRole",
		"metadata":   map[string]any{"name": "metalman"},
	}}

	plan.Add(component.Operation{Kind: component.OpApply, Object: rbac, Component: "metalman"})

	return plan
}

func TestResolveSelectsSites(t *testing.T) {
	plan := multiSitePlan("rack-a", "rack-b", "rack-c")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    sites: [rack-a, rack-c]
    extraArgs:
      run: ["--selected"]
`))

	resolution := Resolve(plan, entries, []string{"rack-a", "rack-b", "rack-c"})
	if len(resolution.Targets) != 2 {
		t.Fatalf("targets = %d, want 2", len(resolution.Targets))
	}

	for _, target := range resolution.Targets {
		if strings.Contains(target.Ref.Name, "rack-b") {
			t.Fatalf("rack-b was selected but not listed: %s", target.Ref)
		}
	}
}

// TestResolveOmittedSitesMatchesEverySite covers the documented distinction
// between an absent selector and an empty one.
func TestResolveOmittedSitesMatchesEverySite(t *testing.T) {
	plan := multiSitePlan("rack-a", "rack-b")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    extraArgs:
      run: ["--all"]
`))

	resolution := Resolve(plan, entries, []string{"rack-a", "rack-b"})
	if len(resolution.Targets) != 2 {
		t.Fatalf("targets = %d, want every Site", len(resolution.Targets))
	}
}

// TestResolveIgnoresNonOverridableOperations is what confines overrides to the
// workloads the operator generates: RBAC, Services and ConfigMaps are never
// merge candidates.
func TestResolveIgnoresNonOverridableOperations(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := []SourcedEntry{{
		Source: Source{Key: "a.yaml", Index: 0},
		Entry:  Entry{Component: "metalman", Kind: "ClusterRole", ExtraArgs: map[string][]string{"x": {"--y"}}},
	}}

	resolution := Resolve(plan, entries, []string{"rack-a"})
	if len(resolution.Targets) != 0 {
		t.Fatalf("targets = %d, want 0; only overridable operations may be targeted", len(resolution.Targets))
	}
}

// TestResolveReportsUnmatchedSitesWithoutFailing covers the deliberate choice
// that a document may be written before its Site exists, and that deleting a
// Site must not retroactively invalidate an unrelated override.
func TestResolveReportsUnmatchedSitesWithoutFailing(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    sites: [rack-a, not-yet-created]
    extraArgs:
      run: ["--x"]
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("an unmatched Site name must not fail the document: %v", report.Err())
	}

	if len(report.UnmatchedSites) != 1 || report.UnmatchedSites[0] != "not-yet-created" {
		t.Fatalf("unmatched = %v, want [not-yet-created]", report.UnmatchedSites)
	}
}

// TestApplyRejectsMisspelledContainer is the add-versus-modify distinction.
//
// Strategic merge cannot tell a sidecar from a typo, so without explicit intent
// this patch would add an image-less container named machina-contoller and
// leave the real limit untouched.
func TestApplyRejectsMisspelledContainer(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            containers:
              - name: rnu
                resources:
                  limits:
                    memory: 512Mi
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if !report.Failed() {
		t.Fatal("a patch naming a container that does not exist must fail")
	}

	if !strings.Contains(report.Err().Error(), "addContainers") {
		t.Fatalf("error = %v, want it to point at addContainers", report.Err())
	}
}

// TestApplyAcceptsDeclaredSidecar is the other half: an addition works when the
// intent is explicit.
func TestApplyAcceptsDeclaredSidecar(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    addContainers: [log-shipper]
    patch:
      spec:
        template:
          spec:
            containers:
              - name: log-shipper
                image: fluent/fluent-bit:3.1
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("a declared sidecar must be accepted: %v", report.Err())
	}

	spec := podSpec(t, plan.Operations[0].Object)
	if len(spec.Containers) != 2 {
		t.Fatalf("containers = %d, want the operator's plus the sidecar", len(spec.Containers))
	}
}

// TestApplyRejectsAddingAnExistingContainer covers the inverse mistake.
func TestApplyRejectsAddingAnExistingContainer(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    addContainers: [run]
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                image: other:v1
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if !report.Failed() {
		t.Fatal("declaring an existing container as an addition must fail")
	}

	if !strings.Contains(report.Err().Error(), "already has one with that name") {
		t.Fatalf("error = %v", report.Err())
	}
}

// TestApplyRejectsMountPathCollision covers the bypass that protecting mounts
// by name would have allowed: volumeMounts merge on mountPath, so a differently
// named mount on a colliding path repoints an operator-managed mount.
func TestApplyRejectsMountPathCollision(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                volumeMounts:
                  - name: attacker-volume
                    mountPath: /etc/metalman
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if !report.Failed() {
		t.Fatal("repointing an operator mount by colliding on mountPath must fail")
	}

	if !strings.Contains(report.Err().Error(), "merge on mountPath") {
		t.Fatalf("error = %v, want it to explain the merge key", report.Err())
	}
}

// TestApplyAcceptsNewMountPath confirms the check is targeted rather than a
// blanket ban on adding mounts.
func TestApplyAcceptsNewMountPath(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            volumes:
              - name: extra
                emptyDir: {}
            containers:
              - name: run
                volumeMounts:
                  - name: extra
                    mountPath: /var/extra
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("adding a mount at a fresh path must be accepted: %v", report.Err())
	}
}

// TestApplyComposesDisjointContributors covers the ownership-split use case:
// two teams owning separate ConfigMap keys must compose without conflict.
func TestApplyComposesDisjointContributors(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries, err := parseAll(map[string]string{
		"resources.yaml": doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                resources:
                  limits:
                    memory: 512Mi
`),
		"scheduling.yaml": doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            tolerations:
              - key: edge
                operator: Exists
`),
	})
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}

	if err := ValidateErr(entries); err != nil {
		t.Fatalf("Validate: %v", err)
	}

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("disjoint contributors must compose: %v", report.Err())
	}

	spec := podSpec(t, plan.Operations[0].Object)
	if spec.Containers[0].Resources.Limits.Memory().String() != "512Mi" {
		t.Fatal("resources contributor was lost")
	}

	if len(spec.Tolerations) != 1 {
		t.Fatalf("tolerations = %+v, want the scheduling contributor", spec.Tolerations)
	}
}

// TestApplyIdenticalValuesDoNotConflict matters for the ownership-split case:
// two teams independently setting the same limit is not an error, and failing
// it would make the case unusable.
func TestApplyIdenticalValuesDoNotConflict(t *testing.T) {
	plan := multiSitePlan("rack-a")

	sameLimit := doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                resources:
                  limits:
                    memory: 512Mi
`)

	entries, err := parseAll(map[string]string{"a.yaml": sameLimit, "b.yaml": sameLimit})
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("identical values must not conflict: %v", report.Err())
	}
}

// TestApplyRejectsTrueConflict covers the opposite: where composition would be
// order-dependent, the result is rejected rather than resolved by ConfigMap key
// ordering.
func TestApplyRejectsTrueConflict(t *testing.T) {
	plan := multiSitePlan("rack-a")

	limit := func(memory string) string {
		return doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                resources:
                  limits:
                    memory: ` + memory + "\n")
	}

	entries, err := parseAll(map[string]string{"a.yaml": limit("512Mi"), "b.yaml": limit("1Gi")})
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}

	report := Apply(plan, entries, []string{"rack-a"})
	if !report.Failed() {
		t.Fatal("two contributors setting one leaf to different values must conflict")
	}

	message := report.Err().Error()
	for _, want := range []string{"a.yaml[0]", "b.yaml[0]", "do not resolve disagreement by ordering"} {
		if !strings.Contains(message, want) {
			t.Fatalf("error = %q, want it to contain %q", message, want)
		}
	}
}

// TestApplyConflictIsScopedToOneObject covers the partial-overlap case: two
// entries selecting [rack-a, rack-b] and [rack-b, rack-c] conflict only on
// rack-b, and the other two Sites must still reconcile.
func TestApplyConflictIsScopedToOneObject(t *testing.T) {
	plan := multiSitePlan("rack-a", "rack-b", "rack-c")

	entries, err := parseAll(map[string]string{
		"a.yaml": doc(`  - component: metalman
    kind: Deployment
    sites: [rack-a, rack-b]
    extraArgs:
      run: ["--from-a"]
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                image: image-a
`),
		"b.yaml": doc(`  - component: metalman
    kind: Deployment
    sites: [rack-b, rack-c]
    extraArgs:
      run: ["--from-b"]
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                image: image-b
`),
	})
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}

	before := len(plan.Operations)

	report := Apply(plan, entries, []string{"rack-a", "rack-b", "rack-c"})
	if !report.Failed() {
		t.Fatal("rack-b has two contributors setting different images and must conflict")
	}

	// Exactly one operation is dropped, and it is rack-b's.
	if got := len(plan.Operations); got != before-1 {
		t.Fatalf("operations = %d, want %d; only the conflicting object may be dropped", got, before-1)
	}

	for _, op := range plan.Operations {
		if strings.Contains(op.Object.GetName(), "rack-b") {
			t.Fatal("the conflicting rack-b workload must be dropped from the plan")
		}
	}

	// rack-a and rack-c must have been merged normally.
	var merged int

	for _, op := range plan.Operations {
		if op.Object.GetAnnotations()[HashAnnotation] != "" {
			merged++
		}
	}

	if merged != 2 {
		t.Fatalf("merged workloads = %d, want rack-a and rack-c", merged)
	}
}

// TestApplyDropsRatherThanRevertsOnFailure is the failure-scoping guarantee: a
// workload whose overrides cannot be applied is left alone rather than written
// without them, so a mistake does not rewrite running infrastructure.
func TestApplyDropsRatherThanRevertsOnFailure(t *testing.T) {
	plan := multiSitePlan("rack-a")
	before := len(plan.Operations)

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            containers:
              - name: typo
                image: x
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if !report.Failed() {
		t.Fatal("expected the resolution failure")
	}

	if got := len(plan.Operations); got != before-1 {
		t.Fatalf("operations = %d, want %d", got, before-1)
	}

	for _, op := range plan.Operations {
		if op.Overridable && op.Component == "metalman" {
			t.Fatal("the failed workload must be dropped, not applied un-overridden")
		}
	}
}

// TestApplyStampsAnnotations covers the observability contract: an overridden
// workload names its contributors and its hash.
func TestApplyStampsAnnotations(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    extraArgs:
      run: ["--x"]
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("Apply: %v", report.Err())
	}

	annotations := plan.Operations[0].Object.GetAnnotations()
	if annotations[HashAnnotation] == "" {
		t.Fatal("override hash was not stamped")
	}

	if annotations[SourceAnnotation] != "overrides.yaml[0]" {
		t.Fatalf("source = %q, want overrides.yaml[0]", annotations[SourceAnnotation])
	}

	if annotations[VersionDriftAnnotation] != "" {
		t.Fatalf("version drift = %q, want none for an args-only override", annotations[VersionDriftAnnotation])
	}
}

// TestApplyReportsImageDrift covers the loudest signal in the design: a pinned
// image survives operator upgrades and is the likeliest cause of an install
// behaving unlike its reported version.
func TestApplyReportsImageDrift(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            containers:
              - name: run
                image: registry.example.com/metalman:pinned
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("Apply: %v", report.Err())
	}

	if report.Workloads[0].VersionDrift != "run=registry.example.com/metalman:pinned" {
		t.Fatalf("drift = %q", report.Workloads[0].VersionDrift)
	}

	if got := plan.Operations[0].Object.GetAnnotations()[VersionDriftAnnotation]; got == "" {
		t.Fatal("version drift must be visible on the workload itself")
	}
}

// TestApplyHashesAreComparablePerWorkload is a regression test for a specific
// defect: hashing a per-object applied set against a desired hash covering the
// whole ConfigMap made the two differ whenever a document targeted more than
// one workload, so the divergence signal was permanently on.
func TestApplyHashesAreComparablePerWorkload(t *testing.T) {
	plan := multiSitePlan("rack-a", "rack-b")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    extraArgs:
      run: ["--all"]
`))

	report := Apply(plan, entries, []string{"rack-a", "rack-b"})
	if report.Failed() {
		t.Fatalf("Apply: %v", report.Err())
	}

	if len(report.Workloads) != 2 {
		t.Fatalf("workloads = %d, want 2", len(report.Workloads))
	}

	// Both workloads have the same single contributor, so their hashes match
	// each other and the annotation each carries.
	for i, workload := range report.Workloads {
		if workload.Hash == "" {
			t.Fatalf("workload %d has no hash", i)
		}

		if workload.Hash != report.Workloads[0].Hash {
			t.Fatal("identical contributor sets must hash identically")
		}
	}

	for _, op := range plan.Operations {
		if !op.Overridable || op.Component != "metalman" {
			continue
		}

		if op.Object.GetAnnotations()[HashAnnotation] != report.Workloads[0].Hash {
			t.Fatal("the annotation and the reported hash must agree")
		}
	}
}

// TestApplyHashChangesWithContent confirms the hash is sensitive to what it
// covers, or divergence would never be detected.
func TestApplyHashChangesWithContent(t *testing.T) {
	hashFor := func(arg string) string {
		plan := multiSitePlan("rack-a")

		entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    extraArgs:
      run: ["`+arg+`"]
`))

		report := Apply(plan, entries, []string{"rack-a"})
		if report.Failed() {
			t.Fatalf("Apply: %v", report.Err())
		}

		return report.Workloads[0].Hash
	}

	if hashFor("--one") == hashFor("--two") {
		t.Fatal("different override content must hash differently")
	}
}

// TestApplyAddContainerConflicts covers the one conflict rule that is not a
// leaf comparison: two contributors may add the same sidecar, but only if they
// describe it identically.
func TestApplyAddContainerConflicts(t *testing.T) {
	sidecar := func(image string) string {
		return doc(`  - component: metalman
    kind: Deployment
    addContainers: [log-shipper]
    patch:
      spec:
        template:
          spec:
            containers:
              - name: log-shipper
                image: ` + image + "\n")
	}

	t.Run("identical additions compose", func(t *testing.T) {
		plan := multiSitePlan("rack-a")

		entries, err := parseAll(map[string]string{"a.yaml": sidecar("fluent:1"), "b.yaml": sidecar("fluent:1")})
		if err != nil {
			t.Fatalf("Parse: %v", err)
		}

		if report := Apply(plan, entries, []string{"rack-a"}); report.Failed() {
			t.Fatalf("identical additions must compose: %v", report.Err())
		}
	})

	t.Run("differing additions conflict", func(t *testing.T) {
		plan := multiSitePlan("rack-a")

		entries, err := parseAll(map[string]string{"a.yaml": sidecar("fluent:1"), "b.yaml": sidecar("fluent:2")})
		if err != nil {
			t.Fatalf("Parse: %v", err)
		}

		report := Apply(plan, entries, []string{"rack-a"})
		if !report.Failed() {
			t.Fatal("two contributors adding one container differently must conflict")
		}

		if !strings.Contains(report.Err().Error(), "different definitions") {
			t.Fatalf("error = %v", report.Err())
		}
	})
}

// TestApplyInitContainers covers the separate add list, which exists because
// containers and initContainers are separate merge-keyed lists.
func TestApplyInitContainers(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    addInitContainers: [setup]
    patch:
      spec:
        template:
          spec:
            initContainers:
              - name: setup
                image: busybox:1
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("a declared init container must be accepted: %v", report.Err())
	}

	spec := podSpec(t, plan.Operations[0].Object)
	if len(spec.InitContainers) != 1 || spec.InitContainers[0].Name != "setup" {
		t.Fatalf("initContainers = %+v", spec.InitContainers)
	}
}

// TestApplyRejectsMisspelledInitContainer confirms the modify-only default
// applies to initContainers too, using the right field name in the message.
func TestApplyRejectsMisspelledInitContainer(t *testing.T) {
	plan := multiSitePlan("rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            initContainers:
              - name: nonexistent
                image: busybox:1
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if !report.Failed() {
		t.Fatal("a patch naming an init container that does not exist must fail")
	}

	if !strings.Contains(report.Err().Error(), "addInitContainers") {
		t.Fatalf("error = %v, want it to name addInitContainers", report.Err())
	}
}

// TestApplyPreservesPodAntiAffinity covers the affinity sections that are
// concatenated rather than multiplied, since only required node affinity is a
// hard constraint the operator relies on.
func TestApplyPreservesPodAntiAffinity(t *testing.T) {
	workload := testWorkload("rack-a")

	affinity, _, _ := unstructured.NestedMap(workload.Object, "spec", "template", "spec", "affinity")
	affinity["podAntiAffinity"] = map[string]any{
		"preferredDuringSchedulingIgnoredDuringExecution": []any{
			map[string]any{"weight": int64(100)},
		},
	}
	_ = unstructured.SetNestedMap(workload.Object, affinity, "spec", "template", "spec", "affinity")

	plan := planWith(workload, "metalman", "rack-a")

	entries := entriesFrom(t, doc(`  - component: metalman
    kind: Deployment
    patch:
      spec:
        template:
          spec:
            affinity:
              podAntiAffinity:
                preferredDuringSchedulingIgnoredDuringExecution:
                  - weight: 50
`))

	report := Apply(plan, entries, []string{"rack-a"})
	if report.Failed() {
		t.Fatalf("Apply: %v", report.Err())
	}

	spec := podSpec(t, plan.Operations[0].Object)

	got := spec.Affinity.PodAntiAffinity.PreferredDuringSchedulingIgnoredDuringExecution
	if len(got) != 2 {
		t.Fatalf("pod anti-affinity = %d entries, want the operator's and the user's", len(got))
	}

	// The Site constraint must be untouched by an unrelated affinity section.
	terms := spec.Affinity.NodeAffinity.RequiredDuringSchedulingIgnoredDuringExecution.NodeSelectorTerms
	if len(terms) != 2 {
		t.Fatalf("node affinity terms = %d, want the operator's two", len(terms))
	}
}

// TestApplyRejectsTwoContributorsAppendingToOneContainer pins that extraArgs
// does not resolve disagreement by ConfigMap key ordering.
//
// Unlike a patch leaf, extraArgs concatenates, so two contributors do not
// overwrite one another: both lists land, ordered by sorted ConfigMap key. Two
// teams appending --log-level=debug and --log-level=warn both got their way,
// and which one the component honored was decided by its own flag parsing.
// That is exactly the silent precedence the deterministic ordering exists to
// avoid rather than to provide.
func TestApplyRejectsTwoContributorsAppendingToOneContainer(t *testing.T) {
	args := func(value string) string {
		return `apiVersion: ` + APIVersion + `
overrides:
  - component: metalman
    kind: Deployment
    extraArgs:
      run: ["--log-level=` + value + `"]
`
	}

	t.Run("differing arguments conflict", func(t *testing.T) {
		plan := multiSitePlan("rack-a")

		entries, err := parseAll(map[string]string{"a.yaml": args("debug"), "b.yaml": args("warn")})
		if err != nil {
			t.Fatalf("Parse: %v", err)
		}

		report := Apply(plan, entries, []string{"rack-a"})
		if !report.Failed() {
			t.Fatal("two contributors appending to one container must conflict")
		}

		if !strings.Contains(report.Err().Error(), "both append extraArgs to container") {
			t.Fatalf("error = %v", report.Err())
		}
	})

	// Identical lists conflict too, which is where this differs from the
	// identical-values rule for patch leaves. Setting one value twice is the
	// same as setting it once; appending the same argument twice is not.
	t.Run("identical arguments also conflict", func(t *testing.T) {
		plan := multiSitePlan("rack-a")

		entries, err := parseAll(map[string]string{"a.yaml": args("debug"), "b.yaml": args("debug")})
		if err != nil {
			t.Fatalf("Parse: %v", err)
		}

		if report := Apply(plan, entries, []string{"rack-a"}); !report.Failed() {
			t.Fatal("appending the same argument twice is not idempotent and must conflict")
		}
	})

	// The rule is per container, not per workload: splitting arguments across
	// keys by container is exactly the ownership split the format exists for.
	t.Run("different containers compose", func(t *testing.T) {
		plan := multiSitePlan("rack-a")

		sidecar := `apiVersion: ` + APIVersion + `
overrides:
  - component: metalman
    kind: Deployment
    addContainers: [log-shipper]
    extraArgs:
      log-shipper: ["--verbose"]
    patch:
      spec:
        template:
          spec:
            containers:
              - name: log-shipper
                image: fluent/fluent-bit:3.1
`

		entries, err := parseAll(map[string]string{"a.yaml": args("debug"), "b.yaml": sidecar})
		if err != nil {
			t.Fatalf("Parse: %v", err)
		}

		if report := Apply(plan, entries, []string{"rack-a"}); report.Failed() {
			t.Fatalf("entries targeting different containers must compose: %v", report.Err())
		}
	})
}

// TestInertEntriesIgnoreOutOfScopeSites is a regression test.
//
// A Site-scoped pass plans per-Site components for one Site, so every entry
// selecting a different Site resolves to nothing in it. Those were reported as
// inert, which produced a log line per entry per pass and a Normal Event on the
// ConfigMap announcing that entries "matched nothing" when they had simply not
// been looked at. Inert has to mean "matches nothing anywhere".
func TestInertEntriesIgnoreOutOfScopeSites(t *testing.T) {
	// A pass for rack-a alone: rack-b's workload is not in this plan.
	plan := multiSitePlan("rack-a")

	entry := func(site string) string {
		return `apiVersion: ` + APIVersion + `
overrides:
  - component: metalman
    kind: Deployment
    sites: [` + site + `]
    extraArgs:
      run: ["--x"]
`
	}

	entries, err := parseAll(map[string]string{
		"a.yaml": entry("rack-a"),
		"b.yaml": entry("rack-b"),
		"c.yaml": entry("ghost"),
	})
	if err != nil {
		t.Fatalf("Parse: %v", err)
	}

	resolution := Resolve(plan, entries, []string{"rack-a", "rack-b"})

	// rack-b exists and simply was not part of this pass. Only the entry naming
	// a Site that does not exist at all is genuinely inert.
	if len(resolution.InertEntries) != 1 || resolution.InertEntries[0].Key != "c.yaml" {
		t.Fatalf("inert = %+v, want only the entry naming a Site that does not exist", resolution.InertEntries)
	}

	if len(resolution.UnmatchedSites) != 1 || resolution.UnmatchedSites[0] != "ghost" {
		t.Fatalf("unmatched = %v, want [ghost]", resolution.UnmatchedSites)
	}
}
