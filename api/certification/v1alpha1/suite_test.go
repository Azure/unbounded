// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"math"
	"strings"
	"testing"
	"time"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

func intPtr(v int64) *int64   { return &v }
func strPtr(v string) *string { return &v }
func boolPtr(v bool) *bool    { return &v }

func TestValidateSuiteSpec(t *testing.T) {
	t.Parallel()

	valid := &CertificationSuiteSpec{
		Participants: 2,
		Scripts:      map[string]string{"a.sh": "#!/bin/sh\necho ok\n"},
		Stages: []CertificationStage{
			{Name: "stage-a", Image: "img:1", Script: "a.sh"},
			{
				Name:         "stage-b",
				Image:        "img:1",
				Command:      []string{"/bin/true"},
				Participants: 1,
				DependsOn:    []StageDependency{{Stage: "stage-a", Condition: StageDependencyConditionCompleted}},
				Security: StageSecurity{
					HostPaths: []HostPathMount{{Path: "/var/lib/data", MountPath: "/data", ReadOnly: true}},
				},
				Assertions: []StageAssertion{
					{Name: "zero-err", Metric: "errs", Operator: AssertionOperatorMaximum, Expected: &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(0)}},
				},
			},
		},
	}
	if err := ValidateSuiteSpec(valid); err != nil {
		t.Fatalf("valid suite rejected: %v", err)
	}

	t.Run("missing script", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[0].Script = "missing.sh"
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for missing script")
		}
	})

	t.Run("dependency cycle", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[0].DependsOn = []StageDependency{{Stage: "stage-b"}}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for dependency cycle")
		}
	})

	t.Run("reserved hostPath mount", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[1].Security.HostPaths[0].MountPath = "/results/sub"
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for reserved hostPath mount")
		}
	})

	t.Run("stage participants exceed suite", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[1].Participants = 4
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error when stage participants exceed suite participants")
		}
	})

	t.Run("negative suite participants", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Participants = -1
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for negative suite participants")
		}
	})

	t.Run("topology config validation", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Topology = &TopologyConfig{
			LabelKey:               "unbounded-cloud.io/topology-group",
			MinParticipants:        2,
			MaxParticipants:        18,
			SettleWindow:           &metav1.Duration{Duration: 90 * time.Second},
			MaxWaitWindow:          &metav1.Duration{Duration: 10 * time.Minute},
			ContinuousFabricPolicy: ContinuousFabricPolicyIdleAnchor,
			FailureIsolation:       FailureIsolationPolicyBisect,
		}
		if err := ValidateSuiteSpec(s); err != nil {
			t.Fatalf("valid topology rejected: %v", err)
		}

		for name, mutate := range map[string]func(*TopologyConfig){
			"empty labelKey":      func(tc *TopologyConfig) { tc.LabelKey = "" },
			"invalid labelKey":    func(tc *TopologyConfig) { tc.LabelKey = "bad label key!" },
			"minParticipants < 2": func(tc *TopologyConfig) { tc.MinParticipants = 1 },
			"max < min":           func(tc *TopologyConfig) { tc.MinParticipants, tc.MaxParticipants = 4, 2 },
			"maxWait < settle": func(tc *TopologyConfig) {
				tc.SettleWindow = &metav1.Duration{Duration: 5 * time.Minute}
				tc.MaxWaitWindow = &metav1.Duration{Duration: time.Minute}
			},
			"bad continuous policy": func(tc *TopologyConfig) { tc.ContinuousFabricPolicy = "Bad" },
			"bad failure isolation": func(tc *TopologyConfig) { tc.FailureIsolation = "Bad" },
		} {
			bad := s.DeepCopy()
			mutate(bad.Topology)

			if err := ValidateSuiteSpec(bad); err == nil {
				t.Fatalf("expected topology validation failure for %s", name)
			}
		}
	})

	t.Run("invalid script keys", func(t *testing.T) {
		for _, badKey := range []string{"", ".", "..", "dir/a.sh", "bad key.sh"} {
			s := valid.DeepCopy()

			s.Scripts[badKey] = "#!/bin/sh\n"
			if err := ValidateSuiteSpec(s); err == nil {
				t.Fatalf("expected error for invalid script key %q", badKey)
			}
		}
	})

	t.Run("both script and command", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[0].Command = []string{"/bin/true"}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error when both script and command are set")
		}
	})

	t.Run("empty command[0]", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[1].Command = []string{"  "}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for empty command[0]")
		}
	})

	t.Run("image with whitespace", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[0].Image = "img:1 extra"
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for whitespace in image")
		}
	})

	t.Run("timeout below 1s", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[0].Timeout = &metav1.Duration{Duration: 500 * time.Millisecond}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for sub-second timeout")
		}
	})

	t.Run("negative completedRunTTL", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Retention = &CertificationRetentionPolicy{CompletedRunTTL: &metav1.Duration{Duration: -time.Minute}}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for negative completedRunTTL")
		}
	})

	t.Run("invalid selector", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Selector = metav1.LabelSelector{
			MatchExpressions: []metav1.LabelSelectorRequirement{{Key: "k", Operator: "InvalidOp"}},
		}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for invalid selector")
		}
	})

	t.Run("whitespace kueue localQueue", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Kueue = &KueueConfig{LocalQueue: "   "}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for whitespace-only kueue.localQueue")
		}
	})

	t.Run("duplicate dependsOn", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[1].DependsOn = []StageDependency{{Stage: "stage-a"}, {Stage: "stage-a", Condition: StageDependencyConditionCompleted}}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for duplicate dependsOn")
		}
	})

	t.Run("metrics validation", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[0].Metrics = []MetricDefinition{{Name: "m", Type: "Bogus"}}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for invalid metric type")
		}

		s2 := valid.DeepCopy()

		s2.Stages[0].Metrics = []MetricDefinition{{Name: "m", Type: MetricValueTypeCount}, {Name: "m", Type: MetricValueTypeCount}}
		if err := ValidateSuiteSpec(s2); err == nil {
			t.Fatal("expected error for duplicate metric")
		}
	})

	t.Run("empty env key", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[0].Env = map[string]string{"": "v"}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for empty env key")
		}
	})

	t.Run("hostPath root, ipcLock /dev/shm conflict, duplicate mountPath, deterministic order", func(t *testing.T) {
		s := valid.DeepCopy()

		s.Stages[1].Security.HostPaths = []HostPathMount{{Path: "/var/data", MountPath: "/"}}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for root mountPath")
		}

		s2 := valid.DeepCopy()
		s2.Stages[1].Security.IPCLock = true

		s2.Stages[1].Security.HostPaths = []HostPathMount{{Path: "/var/shm", MountPath: "/dev/shm"}}
		if err := ValidateSuiteSpec(s2); err == nil {
			t.Fatal("expected error for /dev/shm conflict with ipcLock")
		}

		s3 := valid.DeepCopy()

		s3.Stages[1].Security.HostPaths = []HostPathMount{
			{Path: "/a", MountPath: "/data"},
			{Path: "/b", MountPath: "/data"},
		}
		if err := ValidateSuiteSpec(s3); err == nil {
			t.Fatal("expected error for duplicate mountPath")
		}

		s4 := valid.DeepCopy()
		s4.Stages[1].Security.HostPaths = []HostPathMount{{Path: "rel", MountPath: "rel2"}}

		err := ValidateSuiteSpec(s4)
		if err == nil || !strings.Contains(err.Error(), "hostPath path") {
			t.Fatalf("expected deterministic path error first, got %v", err)
		}
	})

	t.Run("assertion validation", func(t *testing.T) {
		// Unused operand on Minimum
		s := valid.DeepCopy()

		s.Stages[1].Assertions[0].Minimum = &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(0)}
		if err := ValidateSuiteSpec(s); err == nil {
			t.Fatal("expected error for unused minimum on Maximum operator")
		}
		// Multi-field TypedValue
		s2 := valid.DeepCopy()

		s2.Stages[1].Assertions[0].Expected = &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(1), StringValue: strPtr("x")}
		if err := ValidateSuiteSpec(s2); err == nil {
			t.Fatal("expected error for multi-field TypedValue")
		}
		// Operator/type mismatch
		s3 := valid.DeepCopy()

		s3.Stages[1].Assertions[0] = StageAssertion{Name: "a", Metric: "m", Operator: AssertionOperatorBooleanEquals, Expected: &TypedValue{Type: TypedValueTypeString, StringValue: strPtr("true")}}
		if err := ValidateSuiteSpec(s3); err == nil {
			t.Fatal("expected error for BooleanEquals with String expected")
		}
		// Range Minimum > Maximum
		s4 := valid.DeepCopy()

		s4.Stages[1].Assertions[0] = StageAssertion{
			Name:     "r",
			Metric:   "m",
			Operator: AssertionOperatorRange,
			Minimum:  &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(10)},
			Maximum:  &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(5)},
		}
		if err := ValidateSuiteSpec(s4); err == nil {
			t.Fatal("expected error for Range minimum > maximum")
		}
		// Duplicate assertion name
		s5 := valid.DeepCopy()

		s5.Stages[1].Assertions = append(s5.Stages[1].Assertions, s5.Stages[1].Assertions[0])
		if err := ValidateSuiteSpec(s5); err == nil {
			t.Fatal("expected error for duplicate assertion name")
		}
	})
}

func TestEvaluateAssertionsEdgeCases(t *testing.T) {
	t.Parallel()

	measurements := map[string]TypedValue{
		"ok":    {Type: TypedValueTypeBoolean, BooleanValue: boolPtr(true)},
		"st":    {Type: TypedValueTypeString, StringValue: strPtr("Pass")},
		"empty": {Type: TypedValueTypeString},
		"none":  {},
	}

	// Must not panic when Expected is nil or wrong type for BooleanEquals / StatusEquals.
	res := EvaluateAssertions([]StageAssertion{
		{Name: "nil-bool", Metric: "ok", Operator: AssertionOperatorBooleanEquals, Expected: nil},
		{Name: "badtype-bool", Metric: "ok", Operator: AssertionOperatorBooleanEquals, Expected: &TypedValue{Type: TypedValueTypeString, StringValue: strPtr("true")}},
		{Name: "nil-status", Metric: "st", Operator: AssertionOperatorStatusEquals, Expected: nil},
		{Name: "badtype-status", Metric: "st", Operator: AssertionOperatorStatusEquals, Expected: &TypedValue{Type: TypedValueTypeBoolean, BooleanValue: boolPtr(true)}},
		{Name: "nil-ptr-eq", Metric: "empty", Operator: AssertionOperatorEquals, Expected: &TypedValue{Type: TypedValueTypeString}},
		{Name: "nil-ptr-neq", Metric: "empty", Operator: AssertionOperatorNotEquals, Expected: &TypedValue{Type: TypedValueTypeString}},
		{Name: "unknown-type-neq", Metric: "none", Operator: AssertionOperatorNotEquals, Expected: &TypedValue{}},
	}, measurements)

	for _, r := range res {
		if r.Passed {
			t.Fatalf("expected assertion %s to fail, but it passed", r.Name)
		}
	}
}

func TestTypedValueDecimalSafety(t *testing.T) {
	t.Parallel()

	for _, bad := range []string{"1e9999999", "NaN", "Inf", "-Inf", "01", ".5", "1.", strings.Repeat("9", 129)} {
		tv := TypedValue{Type: TypedValueTypeDecimal, DecimalValue: strPtr(bad)}
		if _, err := tv.Rat(); err == nil {
			t.Fatalf("Rat() accepted invalid decimal %q", bad)
		}

		if _, ok := tv.NumericFloat(); ok {
			t.Fatalf("NumericFloat() accepted invalid decimal %q", bad)
		}
	}

	good := TypedValue{Type: TypedValueTypeDecimal, DecimalValue: strPtr("-42.25")}
	if _, err := good.Rat(); err != nil {
		t.Fatalf("Rat() rejected valid decimal: %v", err)
	}

	if f, ok := good.NumericFloat(); !ok || f != -42.25 {
		t.Fatalf("NumericFloat() = (%v, %v), want (-42.25, true)", f, ok)
	}
}

func TestEvaluateAssertions(t *testing.T) {
	t.Parallel()

	measurements := map[string]TypedValue{
		"scriptResult": {Type: TypedValueTypeString, StringValue: strPtr("Pass")},
		"ecc":          {Type: TypedValueTypeInteger, IntegerValue: intPtr(0)},
		"bw":           {Type: TypedValueTypeDecimal, DecimalValue: strPtr("412.5")},
		"ok":           {Type: TypedValueTypeBoolean, BooleanValue: boolPtr(true)},
	}
	assertions := []StageAssertion{
		{Name: "status", Metric: "scriptResult", Operator: AssertionOperatorStatusEquals, Expected: &TypedValue{Type: TypedValueTypeString, StringValue: strPtr("Pass")}},
		{Name: "ecc", Metric: "ecc", Operator: AssertionOperatorMaximum, Expected: &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(0)}},
		{Name: "bw-min", Metric: "bw", Operator: AssertionOperatorMinimum, Expected: &TypedValue{Type: TypedValueTypeDecimal, DecimalValue: strPtr("400")}},
		{Name: "bw-range", Metric: "bw", Operator: AssertionOperatorRange, Minimum: &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(400)}, Maximum: &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(500)}},
		{Name: "bool", Metric: "ok", Operator: AssertionOperatorBooleanEquals, Expected: &TypedValue{Type: TypedValueTypeBoolean, BooleanValue: boolPtr(true)}},
		{Name: "missing", Metric: "nope", Operator: AssertionOperatorMinimum, Expected: &TypedValue{Type: TypedValueTypeInteger, IntegerValue: intPtr(1)}},
	}

	results := EvaluateAssertions(assertions, measurements)
	if len(results) != len(assertions) {
		t.Fatalf("len(results) = %d, want %d", len(results), len(assertions))
	}

	for i := 0; i < 5; i++ {
		if !results[i].Passed {
			t.Fatalf("assertion %s failed unexpectedly: %s", results[i].Name, results[i].Message)
		}
	}

	if results[5].Passed {
		t.Fatal("missing metric assertion should have failed")
	}
}

func TestDeriveSuiteDeadline(t *testing.T) {
	t.Parallel()

	d := DeriveSuiteDeadline([]CertificationStage{
		{Name: "a", Timeout: &metav1.Duration{Duration: 10 * time.Minute}, Retries: 1},
		{Name: "b", Retries: -5},
	})

	want := 20*time.Minute + DefaultStageTimeout + WorkflowDeadlineOverhead
	if d != want {
		t.Fatalf("deadline = %v, want %v", d, want)
	}

	overflow := DeriveSuiteDeadline([]CertificationStage{
		{Name: "huge", Timeout: &metav1.Duration{Duration: time.Duration(math.MaxInt64 / 2)}, Retries: 10},
	})
	if overflow != time.Duration(math.MaxInt64) {
		t.Fatalf("overflow deadline = %v, want MaxInt64", overflow)
	}
}
