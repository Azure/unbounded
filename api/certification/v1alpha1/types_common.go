// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"cmp"
	"fmt"
	"maps"
	"math"
	"math/big"
	"path"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/validation"
)

const (
	DefaultStageTimeout      = 30 * time.Minute
	WorkflowDeadlineOverhead = 5 * time.Minute
	MaxDecimalLength         = 128
	DigestPinnedImagePattern = `^[^@\s]+@sha256:[0-9a-f]{64}$`

	TypedValueTypeBoolean TypedValueType = "Boolean"
	TypedValueTypeInteger TypedValueType = "Integer"
	TypedValueTypeDecimal TypedValueType = "Decimal"
	TypedValueTypeString  TypedValueType = "String"

	MetricValueTypeBoolean    MetricValueType = "Boolean"
	MetricValueTypeCount      MetricValueType = "Count"
	MetricValueTypeGauge      MetricValueType = "Gauge"
	MetricValueTypeRate       MetricValueType = "Rate"
	MetricValueTypeLatency    MetricValueType = "Latency"
	MetricValueTypeBandwidth  MetricValueType = "Bandwidth"
	MetricValueTypeThroughput MetricValueType = "Throughput"
	MetricValueTypeStatus     MetricValueType = "Status"
	MetricValueTypeRatio      MetricValueType = "Ratio"

	AssertionOperatorMinimum       AssertionOperator = "Minimum"
	AssertionOperatorMaximum       AssertionOperator = "Maximum"
	AssertionOperatorRange         AssertionOperator = "Range"
	AssertionOperatorEquals        AssertionOperator = "Equals"
	AssertionOperatorNotEquals     AssertionOperator = "NotEquals"
	AssertionOperatorStatusEquals  AssertionOperator = "StatusEquals"
	AssertionOperatorBooleanEquals AssertionOperator = "BooleanEquals"

	StageDependencyConditionSucceeded StageDependencyCondition = "Succeeded"
	StageDependencyConditionCompleted StageDependencyCondition = "Completed"
)

var (
	stageNamePattern         = regexp.MustCompile(`^[a-z0-9]([-a-z0-9]*[a-z0-9])?$`)
	decimalValuePattern      = regexp.MustCompile(`^-?(0|[1-9][0-9]*)(\.[0-9]+)?$`)
	digestPinnedImagePattern = regexp.MustCompile(DigestPinnedImagePattern)
)

// +kubebuilder:validation:Enum=Boolean;Integer;Decimal;String
type TypedValueType string

// +kubebuilder:validation:Enum=Boolean;Count;Gauge;Rate;Latency;Bandwidth;Throughput;Status;Ratio
type MetricValueType string

// +kubebuilder:validation:Enum=Minimum;Maximum;Range;Equals;NotEquals;StatusEquals;BooleanEquals
type AssertionOperator string

// +kubebuilder:validation:Enum=Succeeded;Completed
type StageDependencyCondition string

type TypedValue struct {
	Type TypedValueType `json:"type"`
	// +optional
	BooleanValue *bool `json:"booleanValue,omitempty"`
	// +optional
	IntegerValue *int64 `json:"integerValue,omitempty"`
	// +optional
	// +kubebuilder:validation:Pattern=`^-?(0|[1-9][0-9]*)(\.[0-9]+)?$`
	DecimalValue *string `json:"decimalValue,omitempty"`
	// +optional
	StringValue *string `json:"stringValue,omitempty"`
}

type MetricDefinition struct {
	// +kubebuilder:validation:MinLength=1
	Name string          `json:"name"`
	Type MetricValueType `json:"type"`
	// +optional
	Unit string `json:"unit,omitempty"`
}

type StageAssertion struct {
	// +kubebuilder:validation:MinLength=1
	Name string `json:"name"`
	// +kubebuilder:validation:MinLength=1
	Metric   string            `json:"metric"`
	Operator AssertionOperator `json:"operator"`
	// +optional
	Expected *TypedValue `json:"expected,omitempty"`
	// +optional
	Minimum *TypedValue `json:"minimum,omitempty"`
	// +optional
	Maximum *TypedValue `json:"maximum,omitempty"`
}

type AssertionResult struct {
	Name   string `json:"name"`
	Metric string `json:"metric"`
	Passed bool   `json:"passed"`
	// +optional
	Message string `json:"message,omitempty"`
}

type StageDependency struct {
	// +kubebuilder:validation:MinLength=1
	Stage string `json:"stage"`
	// +optional
	Condition StageDependencyCondition `json:"condition,omitempty"`
}

type HostPathMount struct {
	// +kubebuilder:validation:MinLength=1
	Path string `json:"path"`
	// +kubebuilder:validation:MinLength=1
	MountPath string `json:"mountPath"`
	// +optional
	ReadOnly bool `json:"readOnly,omitempty"`
}

type StageSecurity struct {
	// +optional
	HostNetwork bool `json:"hostNetwork,omitempty"`
	// +optional
	IPCLock bool `json:"ipcLock,omitempty"`
	// +optional
	Privileged bool `json:"privileged,omitempty"`
	// +optional
	RunAsRoot bool `json:"runAsRoot,omitempty"`
	// +optional
	// +listType=map
	// +listMapKey=mountPath
	HostPaths []HostPathMount `json:"hostPaths,omitempty"`
}

type KueueConfig struct {
	// +kubebuilder:validation:MinLength=1
	LocalQueue string `json:"localQueue"`
	// +optional
	WorkloadPriorityClass string `json:"workloadPriorityClass,omitempty"`
}

func IsDigestPinnedImage(value string) bool { return digestPinnedImagePattern.MatchString(value) }
func validDecimalString(s string) bool {
	return len(s) <= MaxDecimalLength && decimalValuePattern.MatchString(s)
}

func (v TypedValue) isNumeric() bool {
	return v.Type == TypedValueTypeInteger || v.Type == TypedValueTypeDecimal
}
func hasPathPrefix(p, prefix string) bool { return p == prefix || strings.HasPrefix(p, prefix+"/") }

func IsValidMetricValueType(t MetricValueType) bool {
	return slices.Contains([]MetricValueType{
		MetricValueTypeBoolean, MetricValueTypeCount, MetricValueTypeGauge, MetricValueTypeRate,
		MetricValueTypeLatency, MetricValueTypeBandwidth, MetricValueTypeThroughput, MetricValueTypeStatus, MetricValueTypeRatio,
	}, t)
}

func (v TypedValue) NumericFloat() (float64, bool) {
	if r, err := v.Rat(); err == nil {
		if f, _ := r.Float64(); !math.IsNaN(f) && !math.IsInf(f, 0) {
			return f, true
		}
	}

	return 0, false
}

func (v TypedValue) Rat() (*big.Rat, error) {
	if v.Type == TypedValueTypeInteger && v.IntegerValue != nil {
		return new(big.Rat).SetInt64(*v.IntegerValue), nil
	}

	if v.Type == TypedValueTypeDecimal && v.DecimalValue != nil && validDecimalString(*v.DecimalValue) {
		if r, ok := new(big.Rat).SetString(*v.DecimalValue); ok {
			return r, nil
		}
	}

	return nil, fmt.Errorf("invalid numeric value of type %q", v.Type)
}

func (v TypedValue) Display() string {
	switch {
	case v.Type == TypedValueTypeBoolean && v.BooleanValue != nil:
		return strconv.FormatBool(*v.BooleanValue)
	case v.Type == TypedValueTypeInteger && v.IntegerValue != nil:
		return strconv.FormatInt(*v.IntegerValue, 10)
	case v.Type == TypedValueTypeDecimal && v.DecimalValue != nil:
		return *v.DecimalValue
	case v.Type == TypedValueTypeString && v.StringValue != nil:
		return *v.StringValue
	}

	return ""
}

type checkRule struct {
	fail bool
	msg  string
}

func checkRules(prefix string, rules ...checkRule) error {
	for _, r := range rules {
		if r.fail {
			return fmt.Errorf("%s%s", prefix, r.msg)
		}
	}

	return nil
}

func uniqueCheck[T any](items []T, stage, kind string, check func(T) (string, error)) error {
	seen := make(map[string]bool, len(items))
	for _, item := range items {
		key, err := check(item)
		if err != nil {
			return err
		}

		if seen[key] {
			return fmt.Errorf("stage %s has duplicate %s %q", stage, kind, key)
		}

		seen[key] = true
	}

	return nil
}

func ValidateSuiteSpec(spec *CertificationSuiteSpec) error {
	if spec == nil {
		return fmt.Errorf("suite spec is required")
	}

	if err := checkRules("",
		checkRule{spec.Participants < 0, "participants must be positive"},
		checkRule{spec.Kueue != nil && strings.TrimSpace(spec.Kueue.LocalQueue) == "", "kueue.localQueue must not be empty"},
		checkRule{spec.Retention != nil && spec.Retention.CompletedRunTTL != nil && spec.Retention.CompletedRunTTL.Duration < 0, "retention.completedRunTTL must be non-negative"},
		checkRule{len(spec.Stages) == 0, "suite must define at least one stage"},
	); err != nil {
		return err
	}

	if _, err := metav1.LabelSelectorAsSelector(&spec.Selector); err != nil {
		return fmt.Errorf("invalid selector: %w", err)
	}

	if err := validateTopologyConfig(spec.Topology); err != nil {
		return err
	}

	for _, key := range slices.Sorted(maps.Keys(spec.Scripts)) {
		if errs := validation.IsConfigMapKey(key); len(errs) > 0 {
			return fmt.Errorf("invalid script key %q: %s", key, strings.Join(errs, "; "))
		}
	}

	participants := spec.EffectiveParticipants()
	maxStageParticipants := participants

	if spec.Topology != nil {
		if spec.Topology.MaxParticipants > 0 {
			maxStageParticipants = max(participants, spec.Topology.MaxParticipants)
		} else {
			maxStageParticipants = math.MaxInt32
		}
	}

	stageIndex := make(map[string]int, len(spec.Stages))
	for i := range spec.Stages {
		s := &spec.Stages[i]
		_, dup := stageIndex[s.Name]
		stageIndex[s.Name] = i

		_, hasScript := spec.Scripts[s.Script]
		if err := checkRules("stage "+s.Name+" ",
			checkRule{!stageNamePattern.MatchString(s.Name) || len(s.Name) > 63, "must be a valid DNS-1123 label"},
			checkRule{dup, "duplicate stage name"},
			checkRule{s.Image == "" || strings.IndexFunc(s.Image, unicode.IsSpace) >= 0, "image must be non-empty and contain no whitespace"},
			checkRule{(s.Script == "") == (len(s.Command) == 0), "must specify exactly one of script or command"},
			checkRule{len(s.Command) > 0 && strings.TrimSpace(s.Command[0]) == "", "command[0] must not be empty"},
			checkRule{s.Script != "" && !hasScript, fmt.Sprintf("references missing script %q", s.Script)},
			checkRule{s.Participants < 0 || s.Participants > maxStageParticipants, fmt.Sprintf("participants (%d) must be in [0, %d]", s.Participants, maxStageParticipants)},
			checkRule{s.Timeout != nil && s.Timeout.Duration < time.Second, "timeout must be at least 1s"},
			checkRule{s.Retries < 0, "retries must be non-negative"},
		); err != nil {
			return err
		}

		for k := range s.Env {
			if strings.TrimSpace(k) == "" {
				return fmt.Errorf("stage %s env key must not be empty", s.Name)
			}
		}

		if err := uniqueCheck(s.Security.HostPaths, s.Name, "hostPath mountPath", func(hp HostPathMount) (string, error) {
			return hp.MountPath, validateHostPath(s.Name, hp, s.Security.IPCLock)
		}); err != nil {
			return err
		}

		if err := uniqueCheck(s.Metrics, s.Name, "metric", func(m MetricDefinition) (string, error) {
			if strings.TrimSpace(m.Name) == "" || !IsValidMetricValueType(m.Type) {
				return "", fmt.Errorf("stage %s has invalid metric %q (%q)", s.Name, m.Name, m.Type)
			}

			return m.Name, nil
		}); err != nil {
			return err
		}

		if err := uniqueCheck(s.Assertions, s.Name, "assertion", func(a StageAssertion) (string, error) {
			return a.Name, validateAssertion(s.Name, a)
		}); err != nil {
			return err
		}
	}

	visit := make([]int, len(spec.Stages)) // 0=unvisited, 1=visiting, 2=done

	var checkCycle func(int) error

	checkCycle = func(idx int) error {
		if visit[idx] == 2 {
			return nil
		}

		visit[idx] = 1
		s := &spec.Stages[idx]

		seenDeps := make(map[string]bool, len(s.DependsOn))
		for _, dep := range s.DependsOn {
			target, ok := stageIndex[dep.Stage]
			if !ok || seenDeps[dep.Stage] || (dep.Condition != "" && dep.Condition != StageDependencyConditionSucceeded && dep.Condition != StageDependencyConditionCompleted) {
				return fmt.Errorf("stage %s has invalid or duplicate dependency %q (%q)", s.Name, dep.Stage, dep.Condition)
			}

			seenDeps[dep.Stage] = true
			if visit[target] == 1 {
				return fmt.Errorf("dependency cycle involving stage %s -> %s", s.Name, dep.Stage)
			}

			if err := checkCycle(target); err != nil {
				return err
			}
		}

		visit[idx] = 2

		return nil
	}
	for i := range spec.Stages {
		if err := checkCycle(i); err != nil {
			return err
		}
	}

	return nil
}

func validateTopologyConfig(t *TopologyConfig) error {
	if t == nil {
		return nil
	}

	labelKey := strings.TrimSpace(t.LabelKey)
	if labelKey == "" {
		return fmt.Errorf("topology.labelKey is required")
	}

	if errs := validation.IsQualifiedName(labelKey); len(errs) > 0 {
		return fmt.Errorf("invalid topology.labelKey %q: %s", t.LabelKey, strings.Join(errs, "; "))
	}

	minP := t.EffectiveMinParticipants()
	if err := checkRules("topology.",
		checkRule{t.MinParticipants != 0 && t.MinParticipants < DefaultTopologyMinParticipants, "minParticipants must be at least 2"},
		checkRule{t.MaxParticipants < 0, "maxParticipants must be non-negative"},
		checkRule{t.MaxParticipants > 0 && t.MaxParticipants < minP, fmt.Sprintf("maxParticipants (%d) must be >= minParticipants (%d)", t.MaxParticipants, minP)},
		checkRule{t.SettleWindow != nil && t.SettleWindow.Duration < 0, "settleWindow must be non-negative"},
		checkRule{t.MaxWaitWindow != nil && t.MaxWaitWindow.Duration < 0, "maxWaitWindow must be non-negative"},
		checkRule{t.SettleWindow != nil && t.MaxWaitWindow != nil && t.MaxWaitWindow.Duration < t.SettleWindow.Duration, "maxWaitWindow must be >= settleWindow"},
		checkRule{t.ContinuousFabricPolicy != "" && t.ContinuousFabricPolicy != ContinuousFabricPolicyManual && t.ContinuousFabricPolicy != ContinuousFabricPolicyIdleAnchor, fmt.Sprintf("unsupported continuousFabricPolicy %q", t.ContinuousFabricPolicy)},
		checkRule{t.MinAnchors < 0, "minAnchors must be non-negative"},
		checkRule{t.FailureIsolation != "" && t.FailureIsolation != FailureIsolationPolicyNone && t.FailureIsolation != FailureIsolationPolicyBisect, fmt.Sprintf("unsupported failureIsolation %q", t.FailureIsolation)},
		checkRule{t.MaxBisectDepth < 0, "maxBisectDepth must be non-negative"},
	); err != nil {
		return err
	}

	return nil
}

func validateHostPath(stageName string, hp HostPathMount, ipcLock bool) error {
	for _, c := range [2][2]string{{"path", hp.Path}, {"mountPath", hp.MountPath}} {
		if !strings.HasPrefix(c[1], "/") || path.Clean(c[1]) != c[1] {
			return fmt.Errorf("stage %s hostPath %s %q must be a clean absolute path", stageName, c[0], c[1])
		}
	}

	if hp.MountPath == "/" || hasPathPrefix(hp.MountPath, "/results") || hasPathPrefix(hp.MountPath, "/certification") || ipcLock && hasPathPrefix(hp.MountPath, "/dev/shm") {
		return fmt.Errorf("stage %s hostPath mountPath %q conflicts with reserved mount", stageName, hp.MountPath)
	}

	return nil
}

func validateTypedValue(v *TypedValue) error {
	if v == nil {
		return fmt.Errorf("value is nil")
	}

	idx := slices.Index([]TypedValueType{TypedValueTypeBoolean, TypedValueTypeInteger, TypedValueTypeDecimal, TypedValueTypeString}, v.Type)
	if idx < 0 || [4]bool{v.BooleanValue != nil, v.IntegerValue != nil, v.DecimalValue != nil, v.StringValue != nil} != [4]bool{idx == 0, idx == 1, idx == 2, idx == 3} {
		return fmt.Errorf("typed value of type %q must set only its matching value field", v.Type)
	}

	if v.Type == TypedValueTypeDecimal && !validDecimalString(*v.DecimalValue) {
		return fmt.Errorf("invalid decimal value %q", *v.DecimalValue)
	}

	return nil
}

func validateAssertion(stageName string, a StageAssertion) error {
	if strings.TrimSpace(a.Name) == "" || strings.TrimSpace(a.Metric) == "" {
		return fmt.Errorf("stage %s assertion requires name and metric", stageName)
	}

	if a.Operator == AssertionOperatorRange {
		if a.Expected != nil || validateTypedValue(a.Minimum) != nil || validateTypedValue(a.Maximum) != nil {
			return fmt.Errorf("stage %s assertion %s Range requires valid minimum and maximum without expected", stageName, a.Name)
		}

		if c, err := compareNumeric(*a.Minimum, a.Maximum); err != nil || c > 0 {
			return fmt.Errorf("stage %s assertion %s Range requires numeric minimum <= maximum", stageName, a.Name)
		}

		return nil
	}

	if a.Minimum != nil || a.Maximum != nil {
		return fmt.Errorf("stage %s assertion %s must not set minimum or maximum for %s", stageName, a.Name, a.Operator)
	}

	if err := validateTypedValue(a.Expected); err != nil {
		return fmt.Errorf("stage %s assertion %s expected: %w", stageName, a.Name, err)
	}

	if !map[AssertionOperator]bool{
		AssertionOperatorEquals: true, AssertionOperatorNotEquals: true,
		AssertionOperatorMinimum: a.Expected.isNumeric(), AssertionOperatorMaximum: a.Expected.isNumeric(),
		AssertionOperatorStatusEquals: a.Expected.Type == TypedValueTypeString, AssertionOperatorBooleanEquals: a.Expected.Type == TypedValueTypeBoolean,
	}[a.Operator] {
		return fmt.Errorf("stage %s assertion %s invalid operator %q for %s expected value", stageName, a.Name, a.Operator, a.Expected.Type)
	}

	return nil
}

func DeriveSuiteDeadline(stages []CertificationStage) time.Duration {
	const maxDur = time.Duration(math.MaxInt64)

	var total time.Duration

	for _, s := range stages {
		d, attempts := s.EffectiveTimeout(), int64(max(s.Retries, 0))+1
		if int64(d) > math.MaxInt64/attempts || total > maxDur-d*time.Duration(attempts) {
			return maxDur
		}

		total += d * time.Duration(attempts)
	}

	if total <= 0 {
		total = DefaultStageTimeout
	}

	return min(total, maxDur-WorkflowDeadlineOverhead) + WorkflowDeadlineOverhead
}

func EvaluateAssertions(assertions []StageAssertion, measurements map[string]TypedValue) []AssertionResult {
	if len(assertions) == 0 {
		return nil
	}

	results := make([]AssertionResult, len(assertions))
	for i, a := range assertions {
		r := AssertionResult{Name: a.Name, Metric: a.Metric}
		if actual, ok := measurements[a.Metric]; !ok {
			r.Message = fmt.Sprintf("metric %s not reported", a.Metric)
		} else if r.Passed, r.Message = evaluateSingleAssertion(a, actual); r.Passed {
			r.Message = ""
		}

		results[i] = r
	}

	return results
}

func evaluateSingleAssertion(a StageAssertion, actual TypedValue) (bool, string) {
	switch a.Operator {
	case AssertionOperatorBooleanEquals, AssertionOperatorStatusEquals, AssertionOperatorEquals, AssertionOperatorNotEquals:
		if a.Operator == AssertionOperatorBooleanEquals && (a.Expected == nil || a.Expected.Type != TypedValueTypeBoolean) ||
			a.Operator == AssertionOperatorStatusEquals && (a.Expected == nil || a.Expected.Type != TypedValueTypeString) {
			return false, fmt.Sprintf("invalid expected value for %s", a.Operator)
		}

		eq, err := typedValuesEqual(actual, a.Expected)
		if err != nil {
			return false, err.Error()
		}

		if a.Operator == AssertionOperatorNotEquals {
			return !eq, fmt.Sprintf("expected value != %s", a.Expected.Display())
		}

		return eq, fmt.Sprintf("expected %s, got %s", a.Expected.Display(), actual.Display())
	case AssertionOperatorMinimum, AssertionOperatorMaximum:
		c, err := compareNumeric(actual, a.Expected)
		if err != nil {
			return false, err.Error()
		}

		if a.Operator == AssertionOperatorMinimum {
			return c >= 0, fmt.Sprintf("got %s < minimum %s", actual.Display(), a.Expected.Display())
		}

		return c <= 0, fmt.Sprintf("got %s > maximum %s", actual.Display(), a.Expected.Display())
	case AssertionOperatorRange:
		lo, errLo := compareNumeric(actual, a.Minimum)

		hi, errHi := compareNumeric(actual, a.Maximum)
		if err := cmp.Or(errLo, errHi); err != nil {
			return false, err.Error()
		}

		return lo >= 0 && hi <= 0, fmt.Sprintf("got %s outside [%s, %s]", actual.Display(), a.Minimum.Display(), a.Maximum.Display())
	}

	return false, fmt.Sprintf("unsupported operator %q", a.Operator)
}

func typedValuesEqual(actual TypedValue, expected *TypedValue) (bool, error) {
	if expected == nil {
		return false, fmt.Errorf("expected value is nil")
	}

	if actual.isNumeric() && expected.isNumeric() {
		c, err := compareNumeric(actual, expected)
		return c == 0, err
	}

	if actual.Type != expected.Type {
		return false, fmt.Errorf("type mismatch: got %s, expected %s", actual.Type, expected.Type)
	}

	if actual.Type == TypedValueTypeBoolean && actual.BooleanValue != nil && expected.BooleanValue != nil {
		return *actual.BooleanValue == *expected.BooleanValue, nil
	}

	if actual.Type == TypedValueTypeString && actual.StringValue != nil && expected.StringValue != nil {
		return *actual.StringValue == *expected.StringValue, nil
	}

	return false, fmt.Errorf("invalid or nil %q typed value", actual.Type)
}

func compareNumeric(actual TypedValue, expected *TypedValue) (int, error) {
	if expected == nil {
		return 0, fmt.Errorf("expected numeric value is nil")
	}

	aRat, aErr := actual.Rat()

	eRat, eErr := expected.Rat()
	if err := cmp.Or(aErr, eErr); err != nil {
		return 0, err
	}

	return aRat.Cmp(eRat), nil
}
