// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package suite loads, compiles, and evaluates declarative GPU certification
// suite YAML files for local container execution.
package suite

import (
	"cmp"
	"encoding/json"
	"fmt"
	"maps"
	"math"
	"math/big"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"

	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/deploy/certification/suites"
)

// DefaultRuntimes maps built-in runtime aliases to multi-arch digest-pinned NGC
// container images matching the upstream CertificationSuite compiler.
var DefaultRuntimes = map[string]string{
	"pytorch": "nvcr.io/nvidia/pytorch@sha256:38ed2ecb2c16d10677006d73fb0a150855d6ec81db8fc66e800b5ae92741007e",
	"dcgm":    "nvcr.io/nvidia/cloud-native/dcgm@sha256:6f5d890a7784855476683295f4eaf51f6a3e1c29d056495b42bc8168dedd65da",
}

// TopologyConfig identifies multi-node topology-group fabric suites.
type TopologyConfig struct {
	LabelKey        string `json:"labelKey"`
	MinParticipants int32  `json:"minParticipants,omitempty"`
}

// Config mirrors the declarative suite.yaml schema.
type Config struct {
	Name           string            `json:"name"`
	DisplayName    string            `json:"displayName,omitempty"`
	ScriptsDir     string            `json:"scriptsDir,omitempty"`
	Runtimes       map[string]string `json:"runtimes,omitempty"`
	DefaultRuntime string            `json:"defaultRuntime,omitempty"`
	DefaultTimeout string            `json:"defaultTimeout,omitempty"`
	GPUs           int               `json:"gpus,omitempty"`
	Participants   int32             `json:"participants,omitempty"`
	Topology       *TopologyConfig   `json:"topology,omitempty"`
	Env            map[string]string `json:"env,omitempty"`
	Stages         []StageConfig     `json:"stages,omitempty"`
	Phases         []PhaseConfig     `json:"phases,omitempty"`
}

// PhaseConfig groups ordered stages under a logical phase name.
type PhaseConfig struct {
	Name   string        `json:"name"`
	Stages []StageConfig `json:"stages"`
}

// StageConfig describes a single stage (or matrix template) in suite.yaml.
type StageConfig struct {
	Name         string            `json:"name,omitempty"`
	DisplayName  string            `json:"displayName,omitempty"`
	Script       string            `json:"script,omitempty"`
	Command      []string          `json:"command,omitempty"`
	Args         []string          `json:"args,omitempty"`
	Runtime      string            `json:"runtime,omitempty"`
	Image        string            `json:"image,omitempty"`
	GPUs         *int              `json:"gpus,omitempty"`
	Participants int32             `json:"participants,omitempty"`
	Matrix       map[string][]any  `json:"matrix,omitempty"`
	Security     *StageSecurity    `json:"security,omitempty"`
	Metrics      map[string]string `json:"metrics,omitempty"`
	Timeout      string            `json:"timeout,omitempty"`
	Retries      int32             `json:"retries,omitempty"`
	Optional     bool              `json:"optional,omitempty"`
	Requires     []string          `json:"requires,omitempty"`
	DependsOn    []string          `json:"dependsOn,omitempty"`
	Env          map[string]string `json:"env,omitempty"`
	Assertions   []AssertionConfig `json:"assertions,omitempty"`
}

// StageSecurity controls container capabilities and host mounts.
type StageSecurity struct {
	Privileged  bool        `json:"privileged,omitempty"`
	HostNetwork bool        `json:"hostNetwork,omitempty"`
	IPCLock     bool        `json:"ipcLock,omitempty"`
	HostPaths   []HostMount `json:"hostPaths,omitempty"`
}

// HostMount binds a host path into the stage container.
type HostMount struct {
	Path      string `json:"path"`
	MountPath string `json:"mountPath"`
	ReadOnly  bool   `json:"readOnly,omitempty"`
}

// AssertionConfig declares a typed pass/fail check over a stage measurement.
type AssertionConfig struct {
	Name     string `json:"name"`
	Metric   string `json:"metric"`
	Operator string `json:"operator"`
	Expected any    `json:"expected,omitempty"`
	Minimum  any    `json:"minimum,omitempty"`
	Maximum  any    `json:"maximum,omitempty"`
}

// SoakMode controls whether long-running thermal and power stress soak stages
// (dcgm-level4, cutlass-gemm, r15-gpu-burn) are included.
const (
	SoakPresoak = "presoak"
	SoakFull    = "full"
)

// LoadOptions customizes suite compilation.
type LoadOptions struct {
	Registry       string
	Runtimes       []string         // name=image overrides
	Enable         []string         // enabled requirement flags (e.g. certification-storage)
	Profile        *host.GPUProfile // optional loaded declarative hardware benchmark profile
	GPUType        string           // optional SKU profile name or path (e.g. gb200, gb200-single-tray, ./custom.yaml)
	ProductRegex   string           // optional EXPECTED_GPU_PRODUCT_REGEX injected into inventory stages
	SoakMode       string           // "" (default all), "presoak" (skip thermal/burn soaks), or "full"
	GPUs           int
	GPUsSet        bool
	StageFilter    []string // optional subset of stage names to run
	DefaultTimeout time.Duration
}

// CompiledSuite is the resolved, ready-to-execute representation of a suite.
type CompiledSuite struct {
	Name                  string          `json:"name"`
	DisplayName           string          `json:"displayName"`
	Source                string          `json:"source"`
	GPUType               string          `json:"gpuType,omitempty"`
	SoakMode              string          `json:"soakMode,omitempty"`
	ExpectedGPUs          int             `json:"expectedGPUs,omitempty"`
	Participants          int32           `json:"participants"`
	ScriptsDir            string          `json:"scriptsDir,omitempty"` // non-empty if external file suite
	StageFilter           []string        `json:"stageFilter,omitempty"`
	OptionalRequirements  []string        `json:"optionalRequirements,omitempty"`
	ExcludedThermalStages []string        `json:"excludedThermalStages,omitempty"`
	Stages                []CompiledStage `json:"stages"`
}

// IsSingleNode reports whether the suite targets a single node.
func (s *CompiledSuite) IsSingleNode() bool {
	return s.Participants <= 1
}

// Dependency captures a parsed dependsOn edge.
type Dependency struct {
	Stage     string `json:"stage"`
	Condition string `json:"condition"` // "Succeeded" or "Completed"
}

// CompiledStage is an expanded, concrete container stage.
type CompiledStage struct {
	Name        string            `json:"name"`
	Phase       string            `json:"phase,omitempty"`
	DisplayName string            `json:"displayName"`
	Image       string            `json:"image"`
	Script      string            `json:"script,omitempty"` // basename under /certification/scripts
	Command     []string          `json:"command,omitempty"`
	Args        []string          `json:"args,omitempty"`
	GPUs        int               `json:"gpus"`
	Timeout     time.Duration     `json:"timeout"`
	Optional    bool              `json:"optional,omitempty"`
	Security    StageSecurity     `json:"security"`
	Env         map[string]string `json:"env"`
	DependsOn   []Dependency      `json:"dependsOn,omitempty"`
	Assertions  []AssertionConfig `json:"assertions,omitempty"`
}

// AssertionResult holds the outcome of evaluating one assertion.
type AssertionResult struct {
	Name    string `json:"name"`
	Metric  string `json:"metric"`
	Passed  bool   `json:"passed"`
	Message string `json:"message,omitempty"`
}

// Load reads either an embedded suite by name (e.g. "gpu-recurring") or a local
// YAML file path, expands phases and matrix stages, resolves images, and applies
// overrides.
func Load(ref string, opts LoadOptions) (*CompiledSuite, error) {
	raw, source, externalDir, err := readSuiteRef(ref)
	if err != nil {
		return nil, err
	}

	var cfg Config
	if err := yaml.Unmarshal(raw, &cfg); err != nil {
		return nil, fmt.Errorf("parse suite %s: %w", source, err)
	}

	return Compile(&cfg, source, externalDir, opts)
}

func readSuiteRef(ref string) ([]byte, string, string, error) {
	if ref == "" {
		return nil, "", "", fmt.Errorf("suite name or path is required")
	}

	// If a local file exists at ref, load it directly.
	if info, err := os.Stat(ref); err == nil && !info.IsDir() {
		raw, readErr := os.ReadFile(ref)
		if readErr != nil {
			return nil, "", "", fmt.Errorf("read suite file %s: %w", ref, readErr)
		}

		abs, absErr := filepath.Abs(ref)
		if absErr != nil {
			abs = ref
		}

		return raw, abs, filepath.Dir(abs), nil
	}

	// Otherwise look up in embedded suites.
	raw, err := suites.ReadSuite(ref)
	if err != nil {
		avail, listErr := suites.List()
		if listErr == nil && len(avail) > 0 {
			return nil, "", "", fmt.Errorf("unknown suite %q (available embedded suites: %s, or pass a file path)", ref, strings.Join(avail, ", "))
		}

		return nil, "", "", err
	}

	short := strings.TrimSuffix(strings.TrimSpace(ref), ".yaml")

	return raw, "embedded:" + short, "", nil
}

// Compile turns a parsed Config into a CompiledSuite.
func Compile(cfg *Config, source, externalDir string, opts LoadOptions) (*CompiledSuite, error) {
	if cfg.Name == "" {
		return nil, fmt.Errorf("suite %s: name is required", source)
	}

	runtimes := make(map[string]string)
	maps.Copy(runtimes, DefaultRuntimes)
	maps.Copy(runtimes, cfg.Runtimes)

	if opts.Registry != "" {
		for k, img := range runtimes {
			runtimes[k] = RewriteRegistry(img, opts.Registry)
		}
	}

	for _, kv := range opts.Runtimes {
		k, v, ok := strings.Cut(kv, "=")
		if !ok || strings.TrimSpace(k) == "" || strings.TrimSpace(v) == "" {
			return nil, fmt.Errorf("invalid --runtime %q (expected name=image)", kv)
		}

		runtimes[strings.TrimSpace(k)] = strings.TrimSpace(v)
	}

	defaultRuntime := cmp.Or(cfg.DefaultRuntime, "pytorch")
	defaultTimeout := cmp.Or(opts.DefaultTimeout, 30*time.Minute)

	if cfg.DefaultTimeout != "" {
		d, err := time.ParseDuration(cfg.DefaultTimeout)
		if err != nil {
			return nil, fmt.Errorf("invalid defaultTimeout %q: %w", cfg.DefaultTimeout, err)
		}

		defaultTimeout = d
	}

	enabled := make(map[string]bool, len(opts.Enable))
	for _, req := range opts.Enable {
		if r := strings.TrimSpace(req); r != "" {
			enabled[r] = true
		}
	}

	suiteGPUs := cfg.GPUs
	if opts.GPUsSet {
		suiteGPUs = opts.GPUs
	}

	type rawEntry struct {
		phase string
		stage StageConfig
	}

	var entries []rawEntry

	for _, s := range cfg.Stages {
		entries = append(entries, rawEntry{stage: s})
	}

	for _, p := range cfg.Phases {
		for _, s := range p.Stages {
			entries = append(entries, rawEntry{phase: p.Name, stage: s})
		}
	}

	// Collect all declared optional requirements and reject unknown --enable flags.
	declaredReqs := make(map[string]bool)

	for _, e := range entries {
		for _, r := range e.stage.Requires {
			declaredReqs[r] = true
		}
	}

	for req := range enabled {
		if !declaredReqs[req] {
			avail := slices.Sorted(maps.Keys(declaredReqs))
			if len(avail) == 0 {
				return nil, fmt.Errorf("unknown --enable %q (suite %s defines no optional requirements)", req, cfg.Name)
			}

			return nil, fmt.Errorf("unknown --enable %q (available for %s: %s)", req, cfg.Name, strings.Join(avail, ", "))
		}
	}

	prof := resolveProfile(opts)

	var compiled []CompiledStage

	var excludedThermal []string

	includedNames := make(map[string]bool)
	excludedNames := make(map[string]bool)

	for _, e := range entries {
		expanded, err := expandMatrix(e.stage)
		if err != nil {
			return nil, fmt.Errorf("stage %q matrix expansion: %w", e.stage.Name, err)
		}

		for _, st := range expanded {
			if !requirementsMet(st.Requires, enabled) {
				excludedNames[st.Name] = true

				continue
			}

			if strings.EqualFold(opts.SoakMode, SoakPresoak) && IsThermalSoakStage(st.Name) {
				excludedNames[st.Name] = true
				excludedThermal = append(excludedThermal, st.Name)

				continue
			}

			cs, err := compileStage(st, e.phase, cfg, runtimes, defaultRuntime, defaultTimeout, suiteGPUs, prof, opts)
			if err != nil {
				return nil, err
			}

			if includedNames[cs.Name] {
				return nil, fmt.Errorf("duplicate stage name %q", cs.Name)
			}

			includedNames[cs.Name] = true
			compiled = append(compiled, cs)
		}
	}

	// Validate dependencies: prune edges targeting intentionally excluded optional/thermal
	// stages, but fail closed on unknown dependency stage names.
	for i := range compiled {
		var kept []Dependency

		for _, d := range compiled[i].DependsOn {
			switch {
			case includedNames[d.Stage]:
				kept = append(kept, d)
			case excludedNames[d.Stage]:
				continue
			default:
				return nil, fmt.Errorf("stage %q depends on unknown stage %q", compiled[i].Name, d.Stage)
			}
		}

		compiled[i].DependsOn = kept
	}

	var parsedFilter []string

	if len(opts.StageFilter) > 0 {
		filtered, names, err := filterStages(compiled, opts.StageFilter, excludedThermal)
		if err != nil {
			return nil, err
		}

		compiled = filtered
		parsedFilter = names
	}

	if len(compiled) == 0 {
		return nil, fmt.Errorf("suite %s compiled to 0 runnable stages", cfg.Name)
	}

	scriptsDir := ""

	if externalDir != "" {
		if cfg.ScriptsDir != "" {
			if filepath.IsAbs(cfg.ScriptsDir) {
				scriptsDir = cfg.ScriptsDir
			} else {
				scriptsDir = filepath.Join(externalDir, cfg.ScriptsDir)
			}
		} else {
			candidate := filepath.Join(externalDir, "scripts")
			if info, err := os.Stat(candidate); err == nil && info.IsDir() {
				scriptsDir = candidate
			}
		}
	}

	participants := max(1, cfg.Participants)
	if cfg.Topology != nil {
		participants = max(participants, max(2, cfg.Topology.MinParticipants))
	}

	return &CompiledSuite{
		Name:                  cfg.Name,
		DisplayName:           cmp.Or(cfg.DisplayName, cfg.Name),
		Source:                source,
		GPUType:               opts.GPUType,
		SoakMode:              cmp.Or(opts.SoakMode, SoakFull),
		ExpectedGPUs:          suiteGPUs,
		Participants:          participants,
		ScriptsDir:            scriptsDir,
		StageFilter:           parsedFilter,
		OptionalRequirements:  slices.Sorted(maps.Keys(declaredReqs)),
		ExcludedThermalStages: excludedThermal,
		Stages:                compiled,
	}, nil
}

func filterStages(stages []CompiledStage, filter, excludedThermal []string) ([]CompiledStage, []string, error) {
	want := make(map[string]bool, len(filter))

	var orderedFilter []string

	for _, f := range filter {
		for part := range strings.SplitSeq(f, ",") {
			if s := strings.TrimSpace(part); s != "" && !want[s] {
				want[s] = true
				orderedFilter = append(orderedFilter, s)
			}
		}
	}

	available := make(map[string]bool, len(stages))
	for _, s := range stages {
		available[s.Name] = true
	}

	for _, name := range orderedFilter {
		if !available[name] {
			if slices.Contains(excludedThermal, name) {
				return nil, nil, fmt.Errorf("stage %q is a thermal/burn soak excluded in presoak mode (pass --soak full to run it)", name)
			}

			return nil, nil, fmt.Errorf("requested stage %q not found in suite", name)
		}
	}

	var out []CompiledStage

	for _, s := range stages {
		if !want[s.Name] {
			continue
		}

		var deps []Dependency

		for _, d := range s.DependsOn {
			if want[d.Stage] {
				deps = append(deps, d)
			}
		}

		s.DependsOn = deps
		out = append(out, s)
	}

	return out, orderedFilter, nil
}

func requirementsMet(reqs []string, enabled map[string]bool) bool {
	for _, r := range reqs {
		if !enabled[r] {
			return false
		}
	}

	return true
}

func compileStage(
	st StageConfig,
	phase string,
	cfg *Config,
	runtimes map[string]string,
	defaultRuntime string,
	defaultTimeout time.Duration,
	suiteGPUs int,
	prof *host.GPUProfile,
	opts LoadOptions,
) (CompiledStage, error) {
	if st.Name == "" {
		return CompiledStage{}, fmt.Errorf("stage is missing name")
	}

	img := st.Image
	if img == "" {
		rt := cmp.Or(st.Runtime, defaultRuntime)

		resolved, ok := runtimes[rt]
		if !ok {
			return CompiledStage{}, fmt.Errorf("stage %q references unknown runtime %q", st.Name, rt)
		}

		img = resolved
	} else if opts.Registry != "" {
		img = RewriteRegistry(img, opts.Registry)
	}

	timeout := defaultTimeout

	if st.Timeout != "" {
		d, err := time.ParseDuration(st.Timeout)
		if err != nil {
			return CompiledStage{}, fmt.Errorf("stage %q invalid timeout %q: %w", st.Name, st.Timeout, err)
		}

		timeout = d
	}

	gpus := suiteGPUs
	if st.GPUs != nil && !opts.GPUsSet {
		gpus = *st.GPUs
	}

	env := make(map[string]string)
	maps.Copy(env, cfg.Env)
	maps.Copy(env, st.Env)

	var deps []Dependency

	for _, rawDep := range st.DependsOn {
		name, cond, hasCond := strings.Cut(rawDep, ":")
		if !hasCond || cond == "" {
			cond = "Succeeded"
		}

		deps = append(deps, Dependency{Stage: strings.TrimSpace(name), Condition: strings.TrimSpace(cond)})
	}

	var sec StageSecurity
	if st.Security != nil {
		sec = *st.Security
	}

	var scriptBase string

	cmd := slices.Clone(st.Command)
	args := slices.Clone(st.Args)

	if st.Script != "" {
		scriptBase = filepath.Base(st.Script)
		if len(cmd) == 0 {
			cmd = []string{"/bin/bash", "/certification/scripts/" + scriptBase}
		}
	}

	assertions := slices.Clone(st.Assertions)
	if len(assertions) == 0 {
		assertions = []AssertionConfig{{
			Name:     "canonical-script-pass",
			Metric:   "scriptResult",
			Operator: "StatusEquals",
			Expected: "Pass",
		}}
	}

	gpus, assertions = adaptStageForHardware(st, gpus, env, assertions, prof, opts)

	return CompiledStage{
		Name:        st.Name,
		Phase:       phase,
		DisplayName: cmp.Or(st.DisplayName, st.Name),
		Image:       img,
		Script:      scriptBase,
		Command:     cmd,
		Args:        args,
		GPUs:        gpus,
		Timeout:     timeout,
		Optional:    st.Optional,
		Security:    sec,
		Env:         env,
		DependsOn:   deps,
		Assertions:  assertions,
	}, nil
}

func expandMatrix(st StageConfig) ([]StageConfig, error) {
	if len(st.Matrix) == 0 {
		return []StageConfig{st}, nil
	}

	keys := slices.Sorted(maps.Keys(st.Matrix))
	combos := []map[string]string{{}}

	for _, k := range keys {
		vals := st.Matrix[k]
		if len(vals) == 0 {
			return nil, fmt.Errorf("matrix key %q has no values", k)
		}

		var next []map[string]string

		for _, c := range combos {
			for _, v := range vals {
				cp := maps.Clone(c)
				cp[k] = fmt.Sprint(v)
				next = append(next, cp)
			}
		}

		combos = next
	}

	out := make([]StageConfig, 0, len(combos))

	for _, c := range combos {
		cp := st
		cp.Matrix = nil
		cp.Name = sanitizeName(substituteVars(st.Name, c))
		cp.DisplayName = substituteVars(st.DisplayName, c)

		if len(st.Env) > 0 {
			cp.Env = make(map[string]string, len(st.Env))
			for k, v := range st.Env {
				cp.Env[k] = substituteVars(v, c)
			}
		}

		if len(st.Args) > 0 {
			cp.Args = make([]string, len(st.Args))
			for i, a := range st.Args {
				cp.Args[i] = substituteVars(a, c)
			}
		}

		out = append(out, cp)
	}

	return out, nil
}

func substituteVars(s string, vars map[string]string) string {
	for k, v := range vars {
		s = strings.ReplaceAll(s, "${"+k+"}", v)
	}

	return s
}

func sanitizeName(raw string) string {
	var b strings.Builder

	lastDash := false

	for _, r := range strings.ToLower(raw) {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') {
			b.WriteRune(r)

			lastDash = false
		} else if !lastDash && b.Len() > 0 {
			b.WriteByte('-')

			lastDash = true
		}
	}

	return strings.Trim(b.String(), "-")
}

// RewriteRegistry replaces the registry host/prefix of an image reference while
// preserving the repository path and tag/digest.
func RewriteRegistry(image, registry string) string {
	reg := strings.TrimRight(strings.TrimSpace(registry), "/")
	if reg == "" || image == "" {
		return image
	}

	// Strip existing registry host if the first path segment contains '.' or ':' or is "localhost".
	first, rest, hasSlash := strings.Cut(image, "/")
	if hasSlash && (strings.ContainsAny(first, ".:") || first == "localhost") {
		return reg + "/" + rest
	}

	return reg + "/" + image
}

// ParseMeasurements decodes /results/measurements.json into a map of values.
func ParseMeasurements(raw []byte) (map[string]any, error) {
	trimmed := strings.TrimSpace(string(raw))
	if trimmed == "" {
		return map[string]any{}, nil
	}

	dec := json.NewDecoder(strings.NewReader(trimmed))
	dec.UseNumber()

	var m map[string]any
	if err := dec.Decode(&m); err != nil {
		return nil, fmt.Errorf("parse measurements.json: %w", err)
	}

	if m == nil {
		return map[string]any{}, nil
	}

	return m, nil
}

// EvaluateAssertions checks every stage assertion against reported measurements.
func EvaluateAssertions(assertions []AssertionConfig, measurements map[string]any) []AssertionResult {
	if len(assertions) == 0 {
		return nil
	}

	results := make([]AssertionResult, len(assertions))

	for i, a := range assertions {
		r := AssertionResult{Name: a.Name, Metric: a.Metric}

		actual, ok := measurements[a.Metric]
		if !ok {
			r.Message = fmt.Sprintf("metric %s not reported", a.Metric)
		} else {
			passed, msg := evaluateOne(a, actual)
			r.Passed = passed

			if !passed {
				r.Message = msg
			}
		}

		results[i] = r
	}

	return results
}

func evaluateOne(a AssertionConfig, actual any) (bool, string) {
	switch a.Operator {
	case "StatusEquals", "Equals", "NotEquals", "BooleanEquals":
		if a.Operator == "BooleanEquals" {
			ab, aok := actual.(bool)

			eb, eok := a.Expected.(bool)
			if !aok || !eok {
				return false, fmt.Sprintf("expected boolean, got %v", actual)
			}

			return ab == eb, fmt.Sprintf("expected %v, got %v", eb, ab)
		}

		eq, err := valuesEqual(actual, a.Expected)
		if err != nil {
			return false, err.Error()
		}

		if a.Operator == "NotEquals" {
			return !eq, fmt.Sprintf("expected value != %v", a.Expected)
		}

		return eq, fmt.Sprintf("expected %v, got %v", a.Expected, actual)

	case "Minimum", "Maximum":
		c, err := compareNumeric(actual, a.Expected)
		if err != nil {
			return false, err.Error()
		}

		if a.Operator == "Minimum" {
			return c >= 0, fmt.Sprintf("got %v < minimum %v", actual, a.Expected)
		}

		return c <= 0, fmt.Sprintf("got %v > maximum %v", actual, a.Expected)

	case "Range":
		lo, errLo := compareNumeric(actual, a.Minimum)
		hi, errHi := compareNumeric(actual, a.Maximum)

		if err := cmp.Or(errLo, errHi); err != nil {
			return false, err.Error()
		}

		return lo >= 0 && hi <= 0, fmt.Sprintf("got %v outside [%v, %v]", actual, a.Minimum, a.Maximum)

	default:
		return false, fmt.Sprintf("unsupported operator %q", a.Operator)
	}
}

func valuesEqual(actual, expected any) (bool, error) {
	if expected == nil {
		return false, fmt.Errorf("expected value is nil")
	}

	if aRat, aErr := toRat(actual); aErr == nil {
		if eRat, eErr := toRat(expected); eErr == nil {
			return aRat.Cmp(eRat) == 0, nil
		}
	}

	if ab, ok := actual.(bool); ok {
		eb, eok := expected.(bool)
		if !eok {
			return false, fmt.Errorf("type mismatch: got bool, expected %T", expected)
		}

		return ab == eb, nil
	}

	if as, ok := actual.(string); ok {
		es, eok := expected.(string)
		if !eok {
			return false, fmt.Errorf("type mismatch: got string, expected %T", expected)
		}

		return as == es, nil
	}

	return fmt.Sprint(actual) == fmt.Sprint(expected), nil
}

func compareNumeric(actual, expected any) (int, error) {
	aRat, err := toRat(actual)
	if err != nil {
		return 0, fmt.Errorf("actual value %v: %w", actual, err)
	}

	eRat, err := toRat(expected)
	if err != nil {
		return 0, fmt.Errorf("expected value %v: %w", expected, err)
	}

	return aRat.Cmp(eRat), nil
}

func toRat(v any) (*big.Rat, error) {
	switch n := v.(type) {
	case json.Number:
		r, ok := new(big.Rat).SetString(n.String())
		if !ok {
			return nil, fmt.Errorf("invalid number %q", n.String())
		}

		return r, nil
	case int:
		return big.NewRat(int64(n), 1), nil
	case int64:
		return big.NewRat(n, 1), nil
	case float64:
		if math.IsNaN(n) || math.IsInf(n, 0) {
			return nil, fmt.Errorf("non-finite float %v", n)
		}

		s := strconv.FormatFloat(n, 'g', -1, 64)

		r, ok := new(big.Rat).SetString(s)
		if !ok {
			return nil, fmt.Errorf("invalid float %v", n)
		}

		return r, nil
	default:
		return nil, fmt.Errorf("not numeric (%T)", v)
	}
}
