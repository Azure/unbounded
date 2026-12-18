// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"cmp"
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"maps"
	"math"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"text/tabwriter"
	"time"

	"github.com/spf13/cobra"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/util/validation"
	"k8s.io/cli-runtime/pkg/genericclioptions"
	"k8s.io/client-go/dynamic"
	"sigs.k8s.io/yaml"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

var (
	certificationSuiteResource = certv1.GroupVersion.WithResource("certificationsuites")
	defaultRuntimes            = map[string]string{
		"pytorch": "nvcr.io/nvidia/pytorch@sha256:38ed2ecb2c16d10677006d73fb0a150855d6ec81db8fc66e800b5ae92741007e",
		"dcgm":    "nvcr.io/nvidia/cloud-native/dcgm@sha256:6f5d890a7784855476683295f4eaf51f6a3e1c29d056495b42bc8168dedd65da",
	}
)

type SuiteConfig struct {
	Name            string               `json:"name"`
	DisplayName     string               `json:"displayName,omitempty"`
	ScriptsDir      string               `json:"scriptsDir,omitempty"`
	Runtimes        map[string]string    `json:"runtimes,omitempty"`
	DefaultRuntime  string               `json:"defaultRuntime,omitempty"`
	DefaultTimeout  string               `json:"defaultTimeout,omitempty"`
	GPUs            int                  `json:"gpus,omitempty"`
	Participants    int32                `json:"participants,omitempty"`
	Topology        *SuiteTopologyConfig `json:"topology,omitempty"`
	Selector        map[string]string    `json:"selector,omitempty"`
	Kueue           *SuiteKueueConfig    `json:"kueue,omitempty"`
	CompletedRunTTL string               `json:"completedRunTTL,omitempty"`
	Env             map[string]string    `json:"env,omitempty"`
	Stages          []SuiteStageConfig   `json:"stages,omitempty"`
	Phases          []SuitePhaseConfig   `json:"phases,omitempty"`
	Profiles        []SuiteProfileConfig `json:"profiles,omitempty"`
}

type SuitePhaseConfig struct {
	Name   string             `json:"name"`
	Stages []SuiteStageConfig `json:"stages"`
}

type SuiteStageConfig struct {
	Name         string                       `json:"name,omitempty"`
	DisplayName  string                       `json:"displayName,omitempty"`
	Script       string                       `json:"script,omitempty"`
	Command      []string                     `json:"command,omitempty"`
	Args         []string                     `json:"args,omitempty"`
	Runtime      string                       `json:"runtime,omitempty"`
	Image        string                       `json:"image,omitempty"`
	GPUs         *int                         `json:"gpus,omitempty"`
	Participants int32                        `json:"participants,omitempty"`
	Matrix       map[string][]any             `json:"matrix,omitempty"`
	Resources    *corev1.ResourceRequirements `json:"resources,omitempty"`
	Security     *certv1.StageSecurity        `json:"security,omitempty"`
	Metrics      map[string]string            `json:"metrics,omitempty"`
	Timeout      string                       `json:"timeout,omitempty"`
	Retries      int32                        `json:"retries,omitempty"`
	Optional     bool                         `json:"optional,omitempty"`
	Requires     []string                     `json:"requires,omitempty"`
	DependsOn    []string                     `json:"dependsOn,omitempty"`
	Env          map[string]string            `json:"env,omitempty"`
	Assertions   []SuiteAssertionConfig       `json:"assertions,omitempty"`
}

type SuiteAssertionConfig struct {
	Name     string `json:"name"`
	Metric   string `json:"metric"`
	Operator string `json:"operator"`
	Expected any    `json:"expected,omitempty"`
	Minimum  any    `json:"minimum,omitempty"`
	Maximum  any    `json:"maximum,omitempty"`
}

type SuiteKueueConfig struct {
	LocalQueue            string `json:"localQueue"`
	WorkloadPriorityClass string `json:"workloadPriorityClass,omitempty"`
}

type SuiteTopologyConfig struct {
	LabelKey                 string `json:"labelKey"`
	MinParticipants          int32  `json:"minParticipants,omitempty"`
	MaxParticipants          int32  `json:"maxParticipants,omitempty"`
	SettleWindow             string `json:"settleWindow,omitempty"`
	MaxWaitWindow            string `json:"maxWaitWindow,omitempty"`
	RequireNodeCertification *bool  `json:"requireNodeCertification,omitempty"`
	ContinuousFabricPolicy   string `json:"continuousFabricPolicy,omitempty"`
	MinAnchors               int32  `json:"minAnchors,omitempty"`
	FailureIsolation         string `json:"failureIsolation,omitempty"`
	MaxBisectDepth           int32  `json:"maxBisectDepth,omitempty"`
}

type SuiteProfileConfig struct {
	Name         string               `json:"name"`
	Participants int32                `json:"participants,omitempty"`
	Topology     *SuiteTopologyConfig `json:"topology,omitempty"`
	Selector     map[string]string    `json:"selector,omitempty"`
	Kueue        *SuiteKueueConfig    `json:"kueue,omitempty"`
}

type suiteApplyOptions struct {
	filename, registry, queue, priorityClass                string
	apply, registrySet, gpusSet, queueSet, priorityClassSet bool
	runtimes, enable                                        []string
	gpus                                                    int
}

func dynamicClientFor(configFlags *genericclioptions.ConfigFlags) (dynamic.Interface, error) {
	restConfig, err := configFlags.ToRESTConfig()
	if err != nil {
		return nil, fmt.Errorf("load kubeconfig: %w", err)
	}

	return dynamic.NewForConfig(restConfig)
}

func newSuiteApplyCommand(configFlags *genericclioptions.ConfigFlags) *cobra.Command {
	var opts suiteApplyOptions

	cmd := &cobra.Command{Use: "apply -f suite.yaml", Short: "Preview or reconcile a CertificationSuite from suite.yaml", Args: cobra.NoArgs, RunE: func(cmd *cobra.Command, _ []string) error {
		opts.gpusSet, opts.registrySet = cmd.Flags().Changed("gpus"), cmd.Flags().Changed("registry")
		opts.queueSet, opts.priorityClassSet = cmd.Flags().Changed("queue"), cmd.Flags().Changed("priority-class")

		var client dynamic.Interface

		if opts.apply {
			var err error
			if client, err = dynamicClientFor(configFlags); err != nil {
				return err
			}
		}

		return runSuiteApply(cmd.Context(), client, opts, cmd.OutOrStdout())
	}}
	f := cmd.Flags()
	f.StringVarP(&opts.filename, "file", "f", "", "Path to suite.yaml")
	f.BoolVar(&opts.apply, "apply", false, "Apply CertificationSuite(s) to the cluster (default: preview only)")
	f.StringVar(&opts.registry, "registry", "", "Rewrite nvcr.io and registry.example.invalid image references to this mirror registry")
	f.StringArrayVar(&opts.runtimes, "runtime", nil, "Override or add runtime image mapping (key=image); repeatable")
	f.StringSliceVar(&opts.enable, "enable", nil, "Enable optional stage feature gates (e.g. --enable certification-storage)")
	f.IntVar(&opts.gpus, "gpus", 0, "Override default GPU count per stage")
	f.StringVar(&opts.queue, "queue", "", "Override Kueue LocalQueue name")
	f.StringVar(&opts.priorityClass, "priority-class", "", "Override Kueue WorkloadPriorityClass name")

	if err := cmd.MarkFlagRequired("file"); err != nil {
		panic(err)
	}

	return cmd
}

func newSuiteExportCommand(configFlags *genericclioptions.ConfigFlags) *cobra.Command {
	var scriptsDir string

	cmd := &cobra.Command{Use: "export <suite-name>", Short: "Export a live CertificationSuite back to suite.yaml", Args: cobra.ExactArgs(1), RunE: func(cmd *cobra.Command, args []string) error {
		client, err := dynamicClientFor(configFlags)
		if err != nil {
			return err
		}

		return runSuiteExport(cmd.Context(), client, args[0], scriptsDir, cmd.OutOrStdout(), cmd.ErrOrStderr())
	}}
	cmd.Flags().StringVar(&scriptsDir, "scripts-dir", "", "Directory to write embedded scripts into for apply round-trip")

	return cmd
}

func loadSuiteConfig(path string) (*SuiteConfig, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read %s: %w", path, err)
	}

	var cfg SuiteConfig
	if err := yaml.UnmarshalStrict(raw, &cfg); err != nil {
		return nil, fmt.Errorf("parse %s: %w", path, err)
	}

	if strings.TrimSpace(cfg.Name) == "" {
		return nil, fmt.Errorf("suite.yaml requires name")
	}

	return &cfg, nil
}

func mergeMaps[K comparable, V any](ms ...map[K]V) map[K]V {
	out := map[K]V{}
	for _, m := range ms {
		maps.Copy(out, m)
	}

	return out
}

func parseDuration(raw string, min, fallback time.Duration, label string) (time.Duration, error) {
	if raw == "" {
		return fallback, nil
	}

	d, err := time.ParseDuration(raw)
	if err != nil || d < min {
		return 0, fmt.Errorf("invalid %s %q", label, raw)
	}

	return d, nil
}

func compileSuiteConfigs(cfg *SuiteConfig, baseDir string, opts suiteApplyOptions) ([]*certv1.CertificationSuite, error) {
	registry := strings.TrimRight(strings.TrimSpace(opts.registry), "/")
	switch {
	case opts.gpus < 0:
		return nil, fmt.Errorf("--gpus must be non-negative (got %d)", opts.gpus)
	case cfg.GPUs < 0:
		return nil, fmt.Errorf("gpus must be non-negative (got %d)", cfg.GPUs)
	case cfg.Participants < 0:
		return nil, fmt.Errorf("participants must be non-negative (got %d)", cfg.Participants)
	case len(cfg.Stages) > 0 && len(cfg.Phases) > 0:
		return nil, fmt.Errorf("suite.yaml cannot specify both stages and phases")
	case (opts.registrySet || opts.registry != "") && registry == "":
		return nil, fmt.Errorf("--registry must not be empty")
	}

	runtimes := maps.Clone(defaultRuntimes)
	for k, v := range cfg.Runtimes {
		runtimes[strings.TrimSpace(k)] = strings.TrimSpace(v)
	}

	for _, item := range opts.runtimes {
		k, v, ok := strings.Cut(item, "=")
		if k, v = strings.TrimSpace(k), strings.TrimSpace(v); !ok || k == "" || v == "" {
			return nil, fmt.Errorf("invalid --runtime %q (expected key=image)", item)
		}

		runtimes[k] = v
	}

	for k, img := range runtimes {
		runtimes[k] = rewriteRegistry(strings.TrimSpace(img), registry)
	}

	phases := cfg.Phases
	if len(phases) == 0 && len(cfg.Stages) > 0 {
		phases = []SuitePhaseConfig{{Name: "default", Stages: cfg.Stages}}
	}

	if len(phases) == 0 {
		return nil, fmt.Errorf("suite.yaml must define stages or phases")
	}

	var err error
	if phases, err = filterPhasesByFeatures(phases, opts.enable); err != nil {
		return nil, err
	}

	if phases, err = expandStageMatrices(phases); err != nil {
		return nil, err
	}

	defaultTimeout, err := parseDuration(cfg.DefaultTimeout, time.Second, certv1.DefaultStageTimeout, "defaultTimeout")
	if err != nil {
		return nil, err
	}

	defaultRuntime, suiteGPUs, scriptsDir := cmp.Or(strings.TrimSpace(cfg.DefaultRuntime), "pytorch"), cfg.GPUs, resolveRel(baseDir, cfg.ScriptsDir)
	if opts.gpusSet || opts.gpus > 0 {
		suiteGPUs = opts.gpus
	}

	scripts := map[string]string{}

	var compiledStages []certv1.CertificationStage

	for _, phase := range phases {
		for _, st := range phase.Stages {
			name := resolvedStageName(st)
			switch {
			case name == "":
				return nil, fmt.Errorf("every stage requires name or script")
			case st.Participants < 0:
				return nil, fmt.Errorf("stage %s: participants must be non-negative (got %d)", name, st.Participants)
			case st.GPUs != nil && *st.GPUs < 0:
				return nil, fmt.Errorf("stage %s: gpus must be non-negative (got %d)", name, *st.GPUs)
			}

			img := rewriteRegistry(strings.TrimSpace(st.Image), registry)
			if img == "" {
				rt := cmp.Or(strings.TrimSpace(st.Runtime), defaultRuntime)
				if img = strings.TrimSpace(runtimes[rt]); img == "" {
					return nil, fmt.Errorf("stage %s: unknown runtime %q", name, rt)
				}
			}

			timeout, err := parseDuration(st.Timeout, time.Second, defaultTimeout, "timeout")
			if err != nil {
				return nil, fmt.Errorf("stage %s: %w", name, err)
			}

			var env map[string]string
			if len(cfg.Env) > 0 || len(st.Env) > 0 {
				env = mergeMaps(cfg.Env, st.Env)
			}

			cs := certv1.CertificationStage{
				Name: name, DisplayName: st.DisplayName, Phase: phase.Name, Image: img,
				Command: slices.Clone(st.Command), Args: slices.Clone(st.Args), Env: env,
				Timeout: &metav1.Duration{Duration: timeout}, Participants: st.Participants, Optional: st.Optional, Retries: st.Retries,
			}
			if st.Script != "" {
				p := resolveRel(scriptsDir, st.Script)

				content, err := os.ReadFile(p)
				if err != nil {
					return nil, fmt.Errorf("stage %s: read script %s: %w", name, p, err)
				}

				cs.Script = allocateScriptKey(st.Script, string(content), scripts)
				scripts[cs.Script] = string(content)
			}

			if st.Resources != nil {
				cs.Resources = *st.Resources.DeepCopy()
			}

			if st.Security != nil {
				cs.Security = *st.Security.DeepCopy()
			}

			stageGPUs := suiteGPUs
			if st.GPUs != nil {
				stageGPUs = *st.GPUs
			}

			if stageGPUs > 0 {
				q := corev1.ResourceList{"nvidia.com/gpu": *resource.NewQuantity(int64(stageGPUs), resource.DecimalSI)}

				cs.Resources.Requests, cs.Resources.Limits = mergeMaps(cs.Resources.Requests, q), mergeMaps(cs.Resources.Limits, q)
				if _, ok := cs.Env["EXPECTED_GPU_COUNT"]; !ok {
					if cs.Env == nil {
						cs.Env = map[string]string{}
					}

					cs.Env["EXPECTED_GPU_COUNT"] = strconv.Itoa(stageGPUs)
				}
			}

			for _, rawDep := range st.DependsOn {
				depStage, cond, err := parseStageDependency(rawDep)
				if err != nil {
					return nil, fmt.Errorf("stage %s: %w", name, err)
				}

				cs.DependsOn = append(cs.DependsOn, certv1.StageDependency{Stage: depStage, Condition: cond})
			}

			for _, mName := range slices.Sorted(maps.Keys(st.Metrics)) {
				typ, unit, _ := strings.Cut(strings.TrimSpace(st.Metrics[mName]), ":")

				mt := certv1.MetricValueType(strings.TrimSpace(typ))
				if strings.TrimSpace(mName) == "" || !certv1.IsValidMetricValueType(mt) {
					return nil, fmt.Errorf("stage %s: metric %q has invalid name or type %q", name, mName, mt)
				}

				cs.Metrics = append(cs.Metrics, certv1.MetricDefinition{Name: mName, Type: mt, Unit: strings.TrimSpace(unit)})
			}

			for _, item := range st.Assertions {
				a := certv1.StageAssertion{Name: item.Name, Metric: item.Metric, Operator: certv1.AssertionOperator(item.Operator)}

				dsts := [3]**certv1.TypedValue{&a.Expected, &a.Minimum, &a.Maximum}
				for i, v := range [3]any{item.Expected, item.Minimum, item.Maximum} {
					if v != nil {
						tv, err := plainToTypedValue(v)
						if err != nil {
							return nil, fmt.Errorf("stage %s: assertion %s: %w", name, item.Name, err)
						}

						*dsts[i] = &tv
					}
				}

				cs.Assertions = append(cs.Assertions, a)
			}

			compiledStages = append(compiledStages, cs)
		}
	}

	var retention *certv1.CertificationRetentionPolicy

	if cfg.CompletedRunTTL != "" {
		d, err := parseDuration(cfg.CompletedRunTTL, 0, 0, "completedRunTTL")
		if err != nil {
			return nil, err
		}

		retention = &certv1.CertificationRetentionPolicy{CompletedRunTTL: &metav1.Duration{Duration: d}}
	}

	if cfg.Kueue != nil && strings.TrimSpace(cfg.Kueue.LocalQueue) == "" {
		return nil, fmt.Errorf("kueue.localQueue must not be empty")
	}

	baseSuiteName := strings.TrimSpace(cfg.Name)

	targets := cfg.Profiles
	if len(targets) == 0 {
		targets = []SuiteProfileConfig{{Name: baseSuiteName, Participants: cfg.Participants, Topology: cfg.Topology, Selector: cfg.Selector, Kueue: cfg.Kueue}}
	}

	seenNames, out := map[string]bool{}, make([]*certv1.CertificationSuite, 0, len(targets))
	for _, t := range targets {
		name := cmp.Or(strings.TrimSpace(t.Name), baseSuiteName)
		if name == "" || seenNames[name] {
			return nil, fmt.Errorf("invalid or duplicate profile name %q", name)
		}

		seenNames[name] = true
		if t.Participants < 0 {
			return nil, fmt.Errorf("profile %s: participants must be non-negative (got %d)", name, t.Participants)
		}

		sel := t.Selector
		if len(sel) == 0 {
			sel = cfg.Selector
		}

		var kueue *certv1.KueueConfig

		if k := cmp.Or(t.Kueue, cfg.Kueue); k != nil {
			lq := strings.TrimSpace(k.LocalQueue)
			if lq == "" {
				return nil, fmt.Errorf("suite %s: kueue.localQueue must not be empty", name)
			}

			kueue = &certv1.KueueConfig{LocalQueue: lq, WorkloadPriorityClass: strings.TrimSpace(k.WorkloadPriorityClass)}
		}

		if opts.queueSet {
			lq := strings.TrimSpace(opts.queue)
			if lq == "" {
				return nil, fmt.Errorf("--queue must not be empty")
			}

			if kueue == nil {
				kueue = &certv1.KueueConfig{}
			}

			kueue.LocalQueue = lq
		}

		if opts.priorityClassSet {
			if kueue == nil || kueue.LocalQueue == "" {
				return nil, fmt.Errorf("--priority-class requires a Kueue localQueue")
			}

			kueue.WorkloadPriorityClass = strings.TrimSpace(opts.priorityClass)
		}

		topo, err := compileTopologyConfig(cmp.Or(t.Topology, cfg.Topology))
		if err != nil {
			return nil, fmt.Errorf("suite %s: %w", name, err)
		}

		stagesCopy := make([]certv1.CertificationStage, len(compiledStages))
		for i := range compiledStages {
			compiledStages[i].DeepCopyInto(&stagesCopy[i])
		}

		var retCopy *certv1.CertificationRetentionPolicy
		if retention != nil {
			retCopy = retention.DeepCopy()
		}

		suite := &certv1.CertificationSuite{
			TypeMeta: metav1.TypeMeta{APIVersion: certv1.GroupVersion.String(), Kind: "CertificationSuite"}, ObjectMeta: metav1.ObjectMeta{Name: name},
			Spec: certv1.CertificationSuiteSpec{DisplayName: cfg.DisplayName, Selector: metav1.LabelSelector{MatchLabels: maps.Clone(sel)}, Participants: cmp.Or(t.Participants, cfg.Participants, int32(1)), Topology: topo, Kueue: kueue, Retention: retCopy, Scripts: maps.Clone(scripts), Stages: stagesCopy},
		}
		if err := certv1.ValidateSuiteSpec(&suite.Spec); err != nil {
			return nil, fmt.Errorf("suite %s: %w", name, err)
		}

		out = append(out, suite)
	}

	return out, nil
}

func runSuiteApply(ctx context.Context, client dynamic.Interface, opts suiteApplyOptions, out io.Writer) error {
	cfg, err := loadSuiteConfig(opts.filename)
	if err != nil {
		return err
	}

	suites, err := compileSuiteConfigs(cfg, filepath.Dir(opts.filename), opts)
	if err != nil {
		return err
	}

	tw := tabwriter.NewWriter(out, 0, 2, 2, ' ', 0)
	if _, err := fmt.Fprintln(tw, "ACTION\tKIND\tNAME\tDETAILS"); err != nil {
		return err
	}

	for _, suite := range suites {
		action := "preview"
		if opts.apply {
			if action, err = reconcileSuite(ctx, client, suite); err != nil {
				if flushErr := tw.Flush(); flushErr != nil {
					return fmt.Errorf("%w (flush: %v)", err, flushErr)
				}

				return err
			}
		}

		if _, err := fmt.Fprintf(tw, "%s\tCertificationSuite\t%s\t%d stages, %d scripts\n", action, suite.Name, len(suite.Spec.Stages), len(suite.Spec.Scripts)); err != nil {
			return err
		}
	}

	return tw.Flush()
}

func reconcileSuite(ctx context.Context, client dynamic.Interface, suite *certv1.CertificationSuite) (string, error) {
	raw, err := runtime.DefaultUnstructuredConverter.ToUnstructured(suite)
	if err != nil {
		return "", err
	}

	obj, res := &unstructured.Unstructured{Object: raw}, client.Resource(certificationSuiteResource)

	existing, err := res.Get(ctx, suite.Name, metav1.GetOptions{})
	if apierrors.IsNotFound(err) {
		_, err = res.Create(ctx, obj, metav1.CreateOptions{})
		return "created", err
	}

	if err != nil {
		return "", fmt.Errorf("get CertificationSuite %s: %w", suite.Name, err)
	}

	obj.SetResourceVersion(existing.GetResourceVersion())

	if l := existing.GetLabels(); len(l) > 0 {
		obj.SetLabels(mergeMaps(l, obj.GetLabels()))
	}

	if a := existing.GetAnnotations(); len(a) > 0 {
		obj.SetAnnotations(mergeMaps(a, obj.GetAnnotations()))
	}

	if f := existing.GetFinalizers(); len(f) > 0 {
		obj.SetFinalizers(slices.Clone(f))
	}

	if o := existing.GetOwnerReferences(); len(o) > 0 {
		obj.SetOwnerReferences(slices.Clone(o))
	}

	_, err = res.Update(ctx, obj, metav1.UpdateOptions{})

	return "updated", err
}

func runSuiteExport(ctx context.Context, client dynamic.Interface, suiteName, scriptsDir string, out, errOut io.Writer) error {
	raw, err := client.Resource(certificationSuiteResource).Get(ctx, suiteName, metav1.GetOptions{})
	if err != nil {
		return fmt.Errorf("get CertificationSuite %s: %w", suiteName, err)
	}

	var suite certv1.CertificationSuite
	if err := runtime.DefaultUnstructuredConverter.FromUnstructured(raw.Object, &suite); err != nil {
		return err
	}

	if len(suite.Spec.Selector.MatchExpressions) > 0 && errOut != nil {
		if _, wErr := fmt.Fprintf(errOut, "warning: suite %s defines %d selector.matchExpressions entry/entries not representable in suite.yaml\n", suite.Name, len(suite.Spec.Selector.MatchExpressions)); wErr != nil {
			return wErr
		}
	}

	exported := SuiteConfig{Name: suite.Name, DisplayName: suite.Spec.DisplayName, Participants: suite.Spec.Participants, Topology: exportTopologyConfig(suite.Spec.Topology), Selector: suite.Spec.Selector.MatchLabels}
	if k := suite.Spec.Kueue; k != nil {
		exported.Kueue = &SuiteKueueConfig{LocalQueue: k.LocalQueue, WorkloadPriorityClass: k.WorkloadPriorityClass}
	}

	if r := suite.Spec.Retention; r != nil && r.CompletedRunTTL != nil {
		exported.CompletedRunTTL = r.CompletedRunTTL.Duration.String()
	}

	scriptsDir = strings.TrimSpace(scriptsDir)
	if len(suite.Spec.Scripts) > 0 {
		if scriptsDir != "" {
			keys := slices.Sorted(maps.Keys(suite.Spec.Scripts))
			for _, k := range keys {
				if filepath.Base(k) != k || len(validation.IsConfigMapKey(k)) > 0 {
					return fmt.Errorf("refusing to write unsafe script key %q", k)
				}
			}

			if err := os.MkdirAll(scriptsDir, 0o755); err != nil {
				return fmt.Errorf("create scripts dir %s: %w", scriptsDir, err)
			}

			for _, k := range keys {
				if err := os.WriteFile(filepath.Join(scriptsDir, k), []byte(suite.Spec.Scripts[k]), 0o755); err != nil {
					return fmt.Errorf("write script %s: %w", filepath.Join(scriptsDir, k), err)
				}
			}

			exported.ScriptsDir = scriptsDir
		} else if errOut != nil {
			if _, wErr := fmt.Fprintf(errOut, "warning: suite %s embeds %d script(s); pass --scripts-dir <dir> to write them for apply round-trip\n", suite.Name, len(suite.Spec.Scripts)); wErr != nil {
				return wErr
			}
		}
	}

	usePhases := slices.ContainsFunc(suite.Spec.Stages, func(st certv1.CertificationStage) bool { return st.Phase != "" && st.Phase != "default" })
	for _, st := range suite.Spec.Stages {
		sc := SuiteStageConfig{Name: st.Name, DisplayName: st.DisplayName, Image: st.Image, Script: st.Script, Command: st.Command, Args: st.Args, Env: st.Env, Participants: st.Participants, Optional: st.Optional, Retries: st.Retries}
		if len(st.Resources.Requests) > 0 || len(st.Resources.Limits) > 0 {
			sc.Resources = st.Resources.DeepCopy()
		}

		if s := st.Security; s.HostNetwork || s.IPCLock || s.Privileged || s.RunAsRoot || len(s.HostPaths) > 0 {
			sc.Security = st.Security.DeepCopy()
		}

		if len(st.Metrics) > 0 {
			sc.Metrics = make(map[string]string, len(st.Metrics))
			for _, m := range st.Metrics {
				sc.Metrics[m.Name] = strings.TrimSuffix(string(m.Type)+":"+m.Unit, ":")
			}
		}

		for _, a := range st.Assertions {
			sc.Assertions = append(sc.Assertions, SuiteAssertionConfig{Name: a.Name, Metric: a.Metric, Operator: string(a.Operator), Expected: typedValueToPlain(a.Expected), Minimum: typedValueToPlain(a.Minimum), Maximum: typedValueToPlain(a.Maximum)})
		}

		if st.Timeout != nil {
			sc.Timeout = st.Timeout.Duration.String()
		}

		for _, d := range st.DependsOn {
			sc.DependsOn = append(sc.DependsOn, formatStageDep(d.Stage, d.Condition))
		}

		if !usePhases {
			exported.Stages = append(exported.Stages, sc)
			continue
		}

		phaseName := cmp.Or(st.Phase, "default")
		if len(exported.Phases) == 0 || exported.Phases[len(exported.Phases)-1].Name != phaseName {
			exported.Phases = append(exported.Phases, SuitePhaseConfig{Name: phaseName})
		}

		exported.Phases[len(exported.Phases)-1].Stages = append(exported.Phases[len(exported.Phases)-1].Stages, sc)
	}

	data, err := yaml.Marshal(exported)
	if err != nil {
		return err
	}

	_, err = out.Write(data)

	return err
}

func formatStageDep(stage string, cond certv1.StageDependencyCondition) string {
	if cond != "" && cond != certv1.StageDependencyConditionSucceeded {
		return stage + ":" + string(cond)
	}

	return stage
}

func typedValueToPlain(tv *certv1.TypedValue) any {
	if tv == nil {
		return nil
	}

	switch {
	case tv.Type == certv1.TypedValueTypeBoolean && tv.BooleanValue != nil:
		return *tv.BooleanValue
	case tv.Type == certv1.TypedValueTypeInteger && tv.IntegerValue != nil:
		return *tv.IntegerValue
	case tv.Type == certv1.TypedValueTypeString && tv.StringValue != nil:
		return *tv.StringValue
	case tv.Type == certv1.TypedValueTypeDecimal && tv.DecimalValue != nil:
		if f, err := strconv.ParseFloat(*tv.DecimalValue, 64); err == nil && !math.IsNaN(f) && !math.IsInf(f, 0) {
			return f
		}

		return *tv.DecimalValue
	}

	return nil
}

func allocateScriptKey(rawPath, content string, scripts map[string]string) string {
	base := filepath.Base(rawPath)
	ext := filepath.Ext(base)
	clean := func(s string) string {
		return strings.Map(func(r rune) rune {
			if (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || strings.ContainsRune("._-", r) {
				return r
			}

			return '_'
		}, s)
	}

	cExt, cStem := clean(ext), cmp.Or(strings.TrimLeft(clean(strings.TrimSuffix(base, ext)), "."), "script")
	if len(cExt) > 253-18 {
		cExt = cExt[:253-18]
	}

	fit := func(suf string) string { return cStem[:min(len(cStem), 253-len(suf)-len(cExt))] + suf + cExt }

	cand := fit("")
	if len(validation.IsConfigMapKey(cand)) > 0 {
		cand = "script" + cExt[:min(len(cExt), 253-len("script"))]
	}

	sum := sha256.Sum256([]byte(content))
	for _, key := range [2]string{cand, fit(fmt.Sprintf("-%x", sum[:4]))} {
		if prev, ok := scripts[key]; !ok || prev == content {
			return key
		}
	}

	return fit(fmt.Sprintf("-%x", sum[:8]))
}

func resolvedStageName(st SuiteStageConfig) string {
	if s := strings.TrimSpace(st.Name); s != "" || st.Script == "" {
		return s
	}

	if tok := sanitizeMatrixToken(strings.TrimSuffix(filepath.Base(st.Script), filepath.Ext(st.Script))); tok != "" {
		return boundedDNSName(tok)
	}

	return ""
}

func rewriteRegistry(image, registry string) string {
	reg := strings.TrimRight(strings.TrimSpace(registry), "/")
	if reg == "" {
		return image
	}

	for _, prefix := range [2]string{"registry.example.invalid/", "nvcr.io/"} {
		if rest, ok := strings.CutPrefix(image, prefix); ok {
			return reg + "/" + rest
		}
	}

	return image
}

func parseStageDependency(raw string) (string, certv1.StageDependencyCondition, error) {
	stage, cond, hasCond := strings.Cut(strings.TrimSpace(raw), ":")
	switch {
	case stage == "":
		return "", "", fmt.Errorf("empty dependency %q", raw)
	case !hasCond || cond == "" || cond == string(certv1.StageDependencyConditionSucceeded):
		return stage, certv1.StageDependencyConditionSucceeded, nil
	case cond == string(certv1.StageDependencyConditionCompleted):
		return stage, certv1.StageDependencyConditionCompleted, nil
	default:
		return "", "", fmt.Errorf("invalid dependency condition %q in %q", cond, raw)
	}
}

func plainToTypedValue(v any) (certv1.TypedValue, error) {
	switch val := v.(type) {
	case bool:
		return certv1.TypedValue{Type: certv1.TypedValueTypeBoolean, BooleanValue: &val}, nil
	case string:
		return certv1.TypedValue{Type: certv1.TypedValueTypeString, StringValue: &val}, nil
	case int:
		return certv1.TypedValue{Type: certv1.TypedValueTypeInteger, IntegerValue: new(int64(val))}, nil
	case int64:
		return certv1.TypedValue{Type: certv1.TypedValueTypeInteger, IntegerValue: &val}, nil
	case float64:
		if math.IsNaN(val) || math.IsInf(val, 0) {
			return certv1.TypedValue{}, fmt.Errorf("non-finite float")
		}

		if val == math.Trunc(val) && val >= -0x1p63 && val < 0x1p63 {
			return certv1.TypedValue{Type: certv1.TypedValueTypeInteger, IntegerValue: new(int64(val))}, nil
		}

		return certv1.TypedValue{Type: certv1.TypedValueTypeDecimal, DecimalValue: new(strconv.FormatFloat(val, 'f', -1, 64))}, nil
	case json.Number:
		if !strings.ContainsAny(val.String(), ".eE") {
			if i, err := val.Int64(); err == nil {
				return certv1.TypedValue{Type: certv1.TypedValueTypeInteger, IntegerValue: &i}, nil
			}
		}

		if f, err := val.Float64(); err == nil && !math.IsNaN(f) && !math.IsInf(f, 0) {
			return certv1.TypedValue{Type: certv1.TypedValueTypeDecimal, DecimalValue: new(strconv.FormatFloat(f, 'f', -1, 64))}, nil
		}

		return certv1.TypedValue{}, fmt.Errorf("invalid number %q", val.String())
	}

	return certv1.TypedValue{}, fmt.Errorf("unsupported value type %T", v)
}

func filterPhasesByFeatures(phases []SuitePhaseConfig, enabledList []string) ([]SuitePhaseConfig, error) {
	enabled, disabled := map[string]bool{}, map[string][]string{}
	for _, f := range enabledList {
		enabled[strings.TrimSpace(f)] = true
	}

	delete(enabled, "")

	var filtered []SuitePhaseConfig

	for _, p := range phases {
		var kept []SuiteStageConfig

		for _, st := range p.Stages {
			if slices.ContainsFunc(st.Requires, func(r string) bool { return !enabled[strings.TrimSpace(r)] }) {
				disabled[resolvedStageName(st)] = st.DependsOn
			} else {
				kept = append(kept, st)
			}
		}

		if len(kept) > 0 {
			filtered = append(filtered, SuitePhaseConfig{Name: p.Name, Stages: kept})
		}
	}

	if len(filtered) == 0 {
		return nil, fmt.Errorf("all stages were filtered out by feature requirements")
	}

	if len(disabled) == 0 {
		return filtered, nil
	}

	for pIdx := range filtered {
		for sIdx := range filtered[pIdx].Stages {
			st := &filtered[pIdx].Stages[sIdx]
			stageName := resolvedStageName(*st)

			var keptDeps []string

			seen, visiting := map[string]int{}, map[string]bool{stageName: true}

			var walk func([]string, certv1.StageDependencyCondition) error

			walk = func(deps []string, outer certv1.StageDependencyCondition) error {
				for _, rawDep := range deps {
					dep, cond, err := parseStageDependency(rawDep)
					if err != nil {
						return err
					}

					if outer == certv1.StageDependencyConditionCompleted {
						cond = certv1.StageDependencyConditionCompleted
					}

					if next, off := disabled[dep]; off {
						if !visiting[dep] {
							visiting[dep] = true
							err = walk(next, cond)

							delete(visiting, dep)

							if err != nil {
								return err
							}
						}

						continue
					}

					if idx, ok := seen[dep]; !ok {
						seen[dep], keptDeps = len(keptDeps), append(keptDeps, formatStageDep(dep, cond))
					} else if cond == certv1.StageDependencyConditionSucceeded {
						keptDeps[idx] = dep
					}
				}

				return nil
			}
			if err := walk(st.DependsOn, certv1.StageDependencyConditionSucceeded); err != nil {
				return nil, fmt.Errorf("stage %s: %w", stageName, err)
			}

			st.DependsOn = keptDeps
		}
	}

	return filtered, nil
}

func expandStageMatrices(phases []SuitePhaseConfig) ([]SuitePhaseConfig, error) {
	expandedNames := map[string][]string{}

	out := make([]SuitePhaseConfig, 0, len(phases))
	for _, phase := range phases {
		var stages []SuiteStageConfig

		for _, st := range phase.Stages {
			if len(st.Matrix) == 0 {
				stages = append(stages, st)
				continue
			}

			baseName, seed := resolvedStageName(st), st
			if baseName == "" {
				return nil, fmt.Errorf("matrix stage requires name or script")
			}

			if _, dup := expandedNames[baseName]; dup {
				return nil, fmt.Errorf("duplicate matrix stage name %q", baseName)
			}

			seed.Matrix, seed.Name, seed.Env = nil, baseName, mergeMaps(st.Env)
			expanded, gpusSeen, seenAxes := []SuiteStageConfig{seed}, false, map[string]bool{}

			for _, rawK := range slices.Sorted(maps.Keys(st.Matrix)) {
				k, vals := strings.TrimSpace(rawK), st.Matrix[rawK]

				isGPUs := strings.EqualFold(k, "gpus")
				if k == "" || len(vals) == 0 {
					return nil, fmt.Errorf("stage %s has invalid or empty matrix axis %q", baseName, rawK)
				}

				if isGPUs && gpusSeen {
					return nil, fmt.Errorf("stage %s has conflicting case-variant gpus matrix axes", baseName)
				}

				if !isGPUs && seenAxes[k] {
					return nil, fmt.Errorf("stage %s has duplicate matrix axis %q", baseName, k)
				}

				seenAxes[k], gpusSeen = true, gpusSeen || isGPUs

				seen, cleanVals := map[string]bool{}, make([]string, 0, len(vals))
				for _, v := range vals {
					switch v.(type) {
					case string, bool, int, int64, float64, json.Number:
					default:
						return nil, fmt.Errorf("stage %s matrix axis %q contains invalid non-scalar value %T", baseName, k, v)
					}

					s := fmt.Sprint(v)
					if f, ok := v.(float64); ok {
						s = strconv.FormatFloat(f, 'f', -1, 64)
					}

					if s = strings.TrimSpace(s); s == "" || seen[s] || sanitizeMatrixToken(s) == "" {
						return nil, fmt.Errorf("stage %s matrix axis %q has invalid or duplicate value %q", baseName, k, s)
					}

					if isGPUs {
						if g, err := strconv.Atoi(s); err != nil || g < 0 {
							return nil, fmt.Errorf("stage %s matrix gpus value %q must be non-negative integer", baseName, s)
						}
					}

					seen[s], cleanVals = true, append(cleanVals, s)
				}

				next := make([]SuiteStageConfig, 0, len(expanded)*len(cleanVals))
				for _, cur := range expanded {
					for _, s := range cleanVals {
						c := cur

						c.Name, c.Env = cur.Name+"-"+sanitizeMatrixToken(s), maps.Clone(cur.Env)
						if isGPUs {
							g, err := strconv.Atoi(s)
							if err != nil {
								return nil, err
							}

							c.GPUs = &g
						} else {
							c.Env[k] = s
						}

						next = append(next, c)
					}
				}

				expanded = next
			}

			seenNames, names := map[string]bool{}, make([]string, len(expanded))
			for i := range expanded {
				cand := boundedDNSName(expanded[i].Name)
				if seenNames[cand] {
					return nil, fmt.Errorf("stage %s matrix expansion produced colliding stage name %q", baseName, cand)
				}

				seenNames[cand], expanded[i].Name, names[i] = true, cand, cand
				if st.Resources != nil {
					expanded[i].Resources = st.Resources.DeepCopy()
				}
			}

			expandedNames[baseName] = names

			stages = append(stages, expanded...)
		}

		out = append(out, SuitePhaseConfig{Name: phase.Name, Stages: stages})
	}

	if len(expandedNames) == 0 {
		return out, nil
	}

	for pIdx := range out {
		for sIdx := range out[pIdx].Stages {
			st := &out[pIdx].Stages[sIdx]
			if len(st.DependsOn) == 0 {
				continue
			}

			deps := make([]string, 0, len(st.DependsOn))
			expandedIdx := map[string]int{}

			for _, rawDep := range st.DependsOn {
				dep, _, _ := strings.Cut(strings.TrimSpace(rawDep), ":")

				targets := expandedNames[dep]
				if len(targets) == 0 {
					deps = append(deps, rawDep)
					continue
				}

				_, cond, err := parseStageDependency(rawDep)
				if err != nil {
					return nil, fmt.Errorf("stage %s: %w", resolvedStageName(*st), err)
				}

				for _, t := range targets {
					if idx, ok := expandedIdx[t]; !ok {
						expandedIdx[t], deps = len(deps), append(deps, formatStageDep(t, cond))
					} else if cond == certv1.StageDependencyConditionSucceeded {
						deps[idx] = t
					}
				}
			}

			st.DependsOn = deps
		}
	}

	return out, nil
}

func sanitizeMatrixToken(v string) string {
	return strings.Join(strings.FieldsFunc(strings.ToLower(v), func(r rune) bool { return (r < 'a' || r > 'z') && (r < '0' || r > '9') }), "-")
}

func boundedDNSName(candidate string) string {
	if len(candidate) <= 63 {
		return candidate
	}

	sum := sha256.Sum256([]byte(candidate))

	suffix := fmt.Sprintf("%x", sum[:4])
	if prefix := strings.TrimRight(candidate[:63-len(suffix)-1], "-"); prefix != "" {
		return prefix + "-" + suffix
	}

	return suffix
}

func resolveRel(base, target string) string {
	if target == "" || filepath.IsAbs(target) {
		return cmp.Or(target, base)
	}

	return filepath.Join(base, target)
}

func compileTopologyConfig(cfg *SuiteTopologyConfig) (*certv1.TopologyConfig, error) {
	if cfg == nil {
		return nil, nil
	}

	out := &certv1.TopologyConfig{
		LabelKey:               strings.TrimSpace(cfg.LabelKey),
		MinParticipants:        cfg.MinParticipants,
		MaxParticipants:        cfg.MaxParticipants,
		ContinuousFabricPolicy: certv1.ContinuousFabricPolicy(strings.TrimSpace(cfg.ContinuousFabricPolicy)),
		MinAnchors:             cfg.MinAnchors,
		FailureIsolation:       certv1.FailureIsolationPolicy(strings.TrimSpace(cfg.FailureIsolation)),
		MaxBisectDepth:         cfg.MaxBisectDepth,
	}
	if cfg.RequireNodeCertification != nil {
		v := *cfg.RequireNodeCertification
		out.RequireNodeCertification = &v
	}

	if cfg.SettleWindow != "" {
		d, err := parseDuration(cfg.SettleWindow, 0, 0, "topology.settleWindow")
		if err != nil {
			return nil, err
		}

		out.SettleWindow = &metav1.Duration{Duration: d}
	}

	if cfg.MaxWaitWindow != "" {
		d, err := parseDuration(cfg.MaxWaitWindow, 0, 0, "topology.maxWaitWindow")
		if err != nil {
			return nil, err
		}

		out.MaxWaitWindow = &metav1.Duration{Duration: d}
	}

	return out, nil
}

func exportTopologyConfig(t *certv1.TopologyConfig) *SuiteTopologyConfig {
	if t == nil {
		return nil
	}

	out := &SuiteTopologyConfig{
		LabelKey:               t.LabelKey,
		MinParticipants:        t.MinParticipants,
		MaxParticipants:        t.MaxParticipants,
		ContinuousFabricPolicy: string(t.ContinuousFabricPolicy),
		MinAnchors:             t.MinAnchors,
		FailureIsolation:       string(t.FailureIsolation),
		MaxBisectDepth:         t.MaxBisectDepth,
	}
	if t.RequireNodeCertification != nil {
		v := *t.RequireNodeCertification
		out.RequireNodeCertification = &v
	}

	if t.SettleWindow != nil {
		out.SettleWindow = t.SettleWindow.Duration.String()
	}

	if t.MaxWaitWindow != nil {
		out.MaxWaitWindow = t.MaxWaitWindow.Duration.String()
	}

	return out
}

const suiteConfigJSONSchema = `{
  "$schema": "https://json-schema.org/draft/2020-12/schema", "title": "Unbounded Certification suite.yaml", "type": "object", "required": ["name"], "additionalProperties": false,
  "properties": {
    "name": {"type": "string", "minLength": 1}, "displayName": {"type": "string"}, "scriptsDir": {"type": "string"}, "gpus": {"type": "integer", "minimum": 0}, "participants": {"type": "integer", "minimum": 1}, "topology": {"$ref": "#/$defs/topology"}, "selector": {"type": "object", "additionalProperties": {"type": "string"}}, "kueue": {"$ref": "#/$defs/kueue"}, "runtimes": {"type": "object", "additionalProperties": {"type": "string"}},
    "defaultRuntime": {"type": "string"}, "defaultTimeout": {"type": "string"}, "completedRunTTL": {"type": "string"}, "env": {"type": "object", "additionalProperties": {"type": "string"}}, "stages": {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/stage"}}, "phases": {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/phase"}}, "profiles": {"type": "array", "items": {"$ref": "#/$defs/profile"}}
  },
  "$defs": {
    "kueue": {"type": "object", "required": ["localQueue"], "additionalProperties": false, "properties": {"localQueue": {"type": "string", "minLength": 1}, "workloadPriorityClass": {"type": "string"}}},
    "topology": {"type": "object", "required": ["labelKey"], "additionalProperties": false, "properties": {"labelKey": {"type": "string", "minLength": 1}, "minParticipants": {"type": "integer", "minimum": 2}, "maxParticipants": {"type": "integer", "minimum": 0}, "settleWindow": {"type": "string"}, "maxWaitWindow": {"type": "string"}, "requireNodeCertification": {"type": "boolean"}, "continuousFabricPolicy": {"type": "string", "enum": ["Manual", "IdleAnchor"]}, "minAnchors": {"type": "integer", "minimum": 0}, "failureIsolation": {"type": "string", "enum": ["None", "Bisect"]}, "maxBisectDepth": {"type": "integer", "minimum": 0}}},
    "hostPath": {"type": "object", "required": ["path", "mountPath"], "additionalProperties": false, "properties": {"path": {"type": "string", "minLength": 1}, "mountPath": {"type": "string", "minLength": 1}, "readOnly": {"type": "boolean"}}},
    "security": {"type": "object", "additionalProperties": false, "properties": {"hostNetwork": {"type": "boolean"}, "ipcLock": {"type": "boolean"}, "privileged": {"type": "boolean"}, "runAsRoot": {"type": "boolean"}, "hostPaths": {"type": "array", "items": {"$ref": "#/$defs/hostPath"}}}},
    "assertion": {"type": "object", "required": ["name", "metric", "operator"], "additionalProperties": false, "properties": {"name": {"type": "string", "minLength": 1}, "metric": {"type": "string", "minLength": 1}, "operator": {"type": "string", "enum": ["Minimum", "Maximum", "Range", "Equals", "NotEquals", "StatusEquals", "BooleanEquals"]}, "expected": {}, "minimum": {}, "maximum": {}}},
    "stage": {"type": "object", "additionalProperties": false, "properties": {"name": {"type": "string", "pattern": "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$", "maxLength": 63}, "displayName": {"type": "string"}, "script": {"type": "string"}, "command": {"type": "array", "items": {"type": "string"}}, "args": {"type": "array", "items": {"type": "string"}}, "runtime": {"type": "string"}, "image": {"type": "string"}, "gpus": {"type": "integer", "minimum": 0}, "participants": {"type": "integer", "minimum": 1}, "matrix": {"type": "object", "additionalProperties": {"type": "array", "minItems": 1}}, "resources": {"type": "object"}, "security": {"$ref": "#/$defs/security"}, "metrics": {"type": "object", "additionalProperties": {"type": "string"}}, "timeout": {"type": "string"}, "retries": {"type": "integer", "minimum": 0}, "optional": {"type": "boolean"}, "requires": {"type": "array", "items": {"type": "string"}}, "dependsOn": {"type": "array", "items": {"type": "string"}}, "env": {"type": "object", "additionalProperties": {"type": "string"}}, "assertions": {"type": "array", "items": {"$ref": "#/$defs/assertion"}}}},
    "phase": {"type": "object", "required": ["name", "stages"], "additionalProperties": false, "properties": {"name": {"type": "string", "minLength": 1}, "stages": {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/stage"}}}},
    "profile": {"type": "object", "required": ["name"], "additionalProperties": false, "properties": {"name": {"type": "string", "minLength": 1}, "participants": {"type": "integer", "minimum": 1}, "topology": {"$ref": "#/$defs/topology"}, "selector": {"type": "object", "additionalProperties": {"type": "string"}}, "kueue": {"$ref": "#/$defs/kueue"}}}
  }
}
`
