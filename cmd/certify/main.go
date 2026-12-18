// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Command certify runs Unbounded single-node GPU pre-certification suites
// directly on a local or SSH-attached GPU machine using docker, podman,
// nerdctl, or containerd (ctr), with an interactive TUI and zero Kubernetes
// dependencies.
package main

import (
	"cmp"
	"context"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
	"text/tabwriter"

	"github.com/spf13/cobra"

	"github.com/Azure/unbounded/cmd/certify/internal/engine"
	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/cmd/certify/internal/report"
	"github.com/Azure/unbounded/cmd/certify/internal/runner"
	"github.com/Azure/unbounded/cmd/certify/internal/suite"
	"github.com/Azure/unbounded/cmd/certify/internal/tui"
	"github.com/Azure/unbounded/deploy/certification/suites"
	"github.com/Azure/unbounded/internal/version"
)

type compileFlags struct {
	suiteRef string
	profile  string
	soakMode string
	registry string
	runtimes []string
	enable   []string
	stages   []string
	gpus     int
}

type runFlags struct {
	compileFlags
	gpuDevices   string
	enginePref   string
	ctrNamespace string
	outputDir    string
	noTUI        bool
	verbose      bool
	force        bool
	pullAlways   bool
}

func main() {
	cmd := newRootCommand()
	cmd.Version = version.Version + " (commit: " + version.GitCommit + ")"
	cmd.CompletionOptions.DisableDefaultCmd = true

	if err := cmd.Execute(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func newRootCommand() *cobra.Command {
	var flags runFlags

	root := &cobra.Command{
		Use:   "certify",
		Short: "Run Unbounded single-node GPU pre-certification suites locally",
		Long: "certify runs embedded Unbounded single-node GPU pre-certification suites\n" +
			"directly via docker, podman, nerdctl, or containerd (ctr).\n\n" +
			"Run `certify` on a terminal for the interactive launcher, or use `certify run`:\n" +
			"  certify run                                       # quick recurring health check (~1m)\n" +
			"  certify run --suite gpu-extended                  # sustained presoak (~10m)\n" +
			"  certify run --suite gpu-extended --soak full      # full thermal + 2h burn soak (~3h)",
		SilenceUsage:  true,
		SilenceErrors: true,
		RunE: func(cmd *cobra.Command, _ []string) error {
			return executeRun(cmd, &flags, true)
		},
	}

	root.Flags().StringVar(&flags.profile, "profile", "auto", "Hardware benchmark profile name (e.g. gb200, gb200-single-tray, b200, h100) or YAML file path")
	root.Flags().StringVar(&flags.gpuDevices, "gpu-devices", "all", "GPU devices to test: 'all' or comma-separated indices/UUIDs (e.g. 0,2,3)")
	root.Flags().StringVar(&flags.enginePref, "engine", "auto", "Container runtime: auto, docker, podman, nerdctl, or ctr")
	root.Flags().StringVar(&flags.ctrNamespace, "containerd-namespace", "k8s.io", "containerd namespace when using --engine=ctr")
	root.Flags().StringVarP(&flags.outputDir, "output-dir", "o", "", "Output directory for summary.json, report.md, and logs")
	root.Flags().BoolVar(&flags.force, "force", false, "Bypass active-GPU workload and DCGM subset safety checks")

	root.AddCommand(
		newRunCommand(),
		newListCommand(),
		newProfilesCommand(),
		newInspectCommand(),
		newStatusCommand(),
		newReportCommand(),
	)

	return root
}

func newRunCommand() *cobra.Command {
	var flags runFlags

	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run a single-node GPU pre-certification suite (defaults to gpu-recurring)",
		Example: "  certify run\n" +
			"  certify run --suite gpu-extended\n" +
			"  certify run --suite gpu-extended --profile gb200-single-tray --soak full\n" +
			"  certify run --suite gpu-extended --gpu-devices 2,3 --no-tui -o ./cert-out",
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			return executeRun(cmd, &flags, false)
		},
	}

	bindCompileFlags(cmd, &flags.compileFlags)
	cmd.Flags().StringVar(&flags.gpuDevices, "gpu-devices", "all", "GPU devices to test: 'all' or comma-separated indices/UUIDs (e.g. 0,2,3)")
	cmd.Flags().StringVar(&flags.enginePref, "engine", "auto", "Container runtime: auto, docker, podman, nerdctl, or ctr")
	cmd.Flags().StringVar(&flags.ctrNamespace, "containerd-namespace", "k8s.io", "containerd namespace when using --engine=ctr")
	cmd.Flags().StringVarP(&flags.outputDir, "output-dir", "o", "", "Directory to write summary.json, report.md, logs, and results")
	cmd.Flags().BoolVar(&flags.noTUI, "no-tui", false, "Disable interactive TUI and stream plain text progress")
	cmd.Flags().BoolVarP(&flags.verbose, "verbose", "v", false, "Stream full container logs in --no-tui mode")
	cmd.Flags().BoolVar(&flags.force, "force", false, "Bypass active-GPU workload and DCGM subset safety checks")
	cmd.Flags().BoolVar(&flags.pullAlways, "pull-always", false, "Always pull stage images even if present in local cache")

	return cmd
}

func bindCompileFlags(cmd *cobra.Command, f *compileFlags) {
	cmd.Flags().StringVarP(&f.suiteRef, "suite", "s", "gpu-recurring", "Single-node suite name (gpu-recurring, gpu-burnin, gpu-extended) or YAML file path")
	cmd.Flags().StringVar(&f.profile, "profile", "auto", "Hardware benchmark profile (auto, h100, h200, b200, b300, gb200, gb200-single-tray, gb300, or YAML path)")
	cmd.Flags().StringVar(&f.soakMode, "soak", suite.SoakPresoak, "Soak depth: 'presoak' (default: skips multi-hour thermal/burn soaks) or 'full'")
	cmd.Flags().IntVar(&f.gpus, "gpus", 0, "Explicit expected GPU count override (defaults to selected devices or profile)")
	cmd.Flags().StringVar(&f.registry, "registry", "", "Rewrite image registry prefix (e.g. myacr.azurecr.io/mirror)")
	cmd.Flags().StringArrayVar(&f.runtimes, "runtime", nil, "Override runtime image (name=image@sha256:..., repeatable)")
	cmd.Flags().StringArrayVar(&f.enable, "enable", nil, "Enable optional suite requirements (e.g. certification-storage, repeatable)")
	cmd.Flags().StringArrayVar(&f.stages, "stage", nil, "Run only specific stage name(s) (comma-separated or repeatable)")
}

func executeRun(cmd *cobra.Command, f *runFlags, interactiveLauncher bool) error {
	ctx, stop := signal.NotifyContext(cmd.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	eng, err := engine.Detect(f.enginePref, f.ctrNamespace)
	if err != nil {
		return err
	}

	inv, invErr := host.Detect(ctx)
	useTUI := !f.noTUI && tui.IsTTY(os.Stdin) && tui.IsTTY(os.Stdout)
	gpusSet := cmd.Flags().Changed("gpus")

	if interactiveLauncher {
		if !useTUI {
			return fmt.Errorf("interactive launcher requires a TTY (use `certify run --suite <name> --no-tui` in non-interactive shells)")
		}

		choices, cErr := buildSuiteChoices(true)
		if cErr != nil {
			return cErr
		}

		picked, pErr := tui.ConfigureAndSelect(choices, inv, eng.Name(), tui.LaunchConfig{
			Suite:      f.suiteRef,
			Profile:    f.profile,
			SoakMode:   f.soakMode,
			GPUs:       f.gpus,
			GPUsSet:    gpusSet,
			GPUDevices: f.gpuDevices,
			Registry:   f.registry,
			Enable:     f.enable,
			Stages:     f.stages,
		})
		if pErr != nil {
			return pErr
		}

		f.suiteRef = picked.Suite
		f.profile = picked.Profile
		f.soakMode = picked.SoakMode
		f.gpus = picked.GPUs
		gpusSet = picked.GPUsSet
		f.gpuDevices = picked.GPUDevices

		// Refresh GPU & active-workload inventory immediately before launching.
		inv, invErr = host.Detect(ctx)
	}

	// P0: Fail closed if host GPU / active compute process detection failed unless --force is passed.
	if invErr != nil || inv == nil || !inv.AppsChecked {
		if !f.force {
			return fmt.Errorf("host GPU / active-workload preflight failed (%v); pass --force to bypass safety guard", invErr)
		}
	}

	// Always validate --gpu-devices selection (even with --force) and resolve count BEFORE compiling.
	var selectedCount int

	if inv != nil && len(inv.GPUs) > 0 {
		sel, selErr := inv.SelectedGPUs(f.gpuDevices)
		if selErr != nil {
			return selErr
		}

		selectedCount = len(sel)
		if gpusSet && f.gpus > 0 && f.gpus != selectedCount {
			return fmt.Errorf("--gpus %d does not match %d selected GPU device(s) (%s)", f.gpus, selectedCount, f.gpuDevices)
		}

		if !f.force {
			busy, bErr := inv.BusyAppsForSelection(f.gpuDevices)
			if bErr != nil {
				return bErr
			}

			if len(busy) > 0 {
				var lines []string
				for _, app := range busy {
					lines = append(lines, fmt.Sprintf("  - GPU %d (%s): pid %d (%s, %d MiB)",
						app.GPUIndex, app.GPUUUID, app.PID, app.ProcessName, app.UsedMemMiB))
				}

				hint := "Pass --force to run anyway"
				if idle := inv.IdleDeviceSpec(); idle != "" {
					hint += fmt.Sprintf(", or target idle GPUs with --gpu-devices %s", idle)
				}

				return fmt.Errorf("active GPU workload(s) detected on selected GPUs:\n%s\n%s",
					strings.Join(lines, "\n"), hint)
			}
		}
	}

	compiled, resolvedProfile, effectiveGPUsSet, err := compileSuite(&f.compileFlags, gpusSet, selectedCount, inv)
	if err != nil {
		return err
	}

	if !compiled.IsSingleNode() {
		return fmt.Errorf("suite %q requires %d nodes (multi-node fabric qualification); `certify` is for single-node GPU pre-certification only",
			compiled.Name, compiled.Participants)
	}

	runCtx, cancelRun := context.WithCancel(ctx)
	defer cancelRun()

	var onEvent func(runner.Event)

	var dash *tui.Dashboard

	if useTUI {
		dash = tui.NewDashboard(compiled, inv, eng.Name(), resolvedProfile, f.gpuDevices, cancelRun)
		if startErr := dash.Start(); startErr != nil {
			dash = nil
			useTUI = false
		} else {
			onEvent = dash.HandleEvent
		}
	}

	if !useTUI {
		rep := tui.NewPlainReporter(cmd.OutOrStdout(), f.verbose)
		onEvent = rep.HandleEvent

		if _, wErr := fmt.Fprintf(cmd.OutOrStdout(), "Single-node GPU pre-certification: suite=%s (%d stages, soak=%s) host=%s profile=%s gpus=%d devices=%s engine=%s\n",
			compiled.Name, len(compiled.Stages), compiled.SoakMode, cmp.Or(hostName(inv), "localhost"),
			cmp.Or(resolvedProfile, "auto"), compiled.ExpectedGPUs, cmp.Or(f.gpuDevices, "all"), eng.Name()); wErr != nil {
			return wErr
		}
	}

	summary, runErr := runner.Run(runCtx, runner.Options{
		Suite:           compiled,
		Engine:          eng,
		Inventory:       inv,
		GPUType:         resolvedProfile,
		ExplicitGPUsSet: effectiveGPUsSet,
		GPUDevices:      f.gpuDevices,
		OutputDir:       f.outputDir,
		PullAlways:      f.pullAlways,
		Force:           f.force,
		OnEvent:         onEvent,
	})

	// Write report.md immediately on completion (before waiting for TUI exit) and surface errors.
	var reportPath string

	var reportErr error

	if summary != nil {
		reportPath, reportErr = report.WriteMarkdown(summary.OutputDir, summary)
	}

	if dash != nil {
		finalStatus := "Finished"
		if summary != nil {
			finalStatus = summary.Status
		} else if runErr != nil {
			finalStatus = "Failed"
		}

		dash.MarkFinished(finalStatus)
		dash.WaitUntilExit(ctx)
		dash.Stop()
	}

	if summary != nil {
		tui.RenderSummary(cmd.OutOrStdout(), summary)

		if reportErr != nil {
			_, _ = fmt.Fprintf(os.Stderr, "warning: failed to write report.md: %v\n", reportErr)
		} else if reportPath != "" {
			if _, wErr := fmt.Fprintf(cmd.OutOrStdout(), "Markdown report saved: %s (run `certify report %s` to print)\n", reportPath, summary.OutputDir); wErr != nil {
				return wErr
			}
		}
	}

	if runErr != nil {
		return runErr
	}

	if reportErr != nil {
		return reportErr
	}

	if summary != nil && summary.Status != "Passed" {
		return fmt.Errorf("single-node pre-certification suite %s finished with status %s (artifacts: %s)",
			summary.SuiteName, summary.Status, summary.OutputDir)
	}

	return nil
}

func compileSuite(f *compileFlags, gpusSet bool, selectedCount int, inv *host.Inventory) (*suite.CompiledSuite, string, bool, error) {
	soakMode, err := normalizeSoakMode(f.soakMode)
	if err != nil {
		return nil, "", false, err
	}

	prof, err := resolveGPUProfile(f.profile, inv)
	if err != nil {
		return nil, "", false, err
	}

	resolvedType, productRegex, defaultGPUs := "", "", 0
	if prof != nil {
		resolvedType, productRegex, defaultGPUs = prof.Type, prof.ProductRegex, prof.DefaultGPUs
	}

	effectiveGPUs := f.gpus
	effectiveGPUsSet := gpusSet

	if !effectiveGPUsSet {
		switch {
		case selectedCount > 0:
			effectiveGPUs = selectedCount
			effectiveGPUsSet = true
		case defaultGPUs > 0:
			effectiveGPUs = defaultGPUs
			effectiveGPUsSet = true
		}
	}

	compiled, err := suite.Load(f.suiteRef, suite.LoadOptions{
		Registry:     f.registry,
		Runtimes:     f.runtimes,
		Enable:       f.enable,
		Profile:      prof,
		GPUType:      resolvedType,
		ProductRegex: productRegex,
		SoakMode:     soakMode,
		GPUs:         effectiveGPUs,
		GPUsSet:      effectiveGPUsSet,
		StageFilter:  f.stages,
	})
	if err != nil {
		return nil, "", false, err
	}

	return compiled, resolvedType, effectiveGPUsSet, nil
}

func normalizeSoakMode(raw string) (string, error) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "", suite.SoakPresoak:
		return suite.SoakPresoak, nil
	case suite.SoakFull:
		return suite.SoakFull, nil
	default:
		return "", fmt.Errorf("invalid --soak %q (supported: presoak, full)", raw)
	}
}

func resolveGPUProfile(rawRef string, inv *host.Inventory) (*host.GPUProfile, error) {
	trimmed := strings.TrimSpace(rawRef)
	if trimmed == "" || strings.EqualFold(trimmed, "auto") {
		if p, ok := inv.DetectProfile(); ok {
			return &p, nil
		}

		return nil, nil
	}

	p, err := host.LookupProfile(trimmed)
	if err != nil {
		return nil, err
	}

	return &p, nil
}

func newListCommand() *cobra.Command {
	return &cobra.Command{
		Use:   "list",
		Short: "List embedded single-node GPU pre-certification suites",
		Args:  cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			choices, err := buildSuiteChoices(true)
			if err != nil {
				return err
			}

			tw := tabwriter.NewWriter(cmd.OutOrStdout(), 0, 0, 2, ' ', 0)
			if _, err := fmt.Fprintln(tw, "SUITE\tPRESOAK\tFULL SOAK\tDESCRIPTION"); err != nil {
				return err
			}

			for _, c := range choices {
				presoak := fmt.Sprintf("%d stg (%s)", len(c.PresoakStages), c.PresoakEstimate)

				full := fmt.Sprintf("%d stg (%s)", len(c.FullStages), c.FullEstimate)
				if _, err := fmt.Fprintf(tw, "%s\t%s\t%s\t%s\n", c.Name, presoak, full, c.Summary); err != nil {
					return err
				}
			}

			return tw.Flush()
		},
	}
}

func newProfilesCommand() *cobra.Command {
	cmd := &cobra.Command{
		Use:   "profiles",
		Short: "List embedded single-node GPU benchmark profiles (`certify profiles show <name>` prints YAML)",
		Args:  cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			tw := tabwriter.NewWriter(cmd.OutOrStdout(), 0, 0, 2, ' ', 0)
			if _, err := fmt.Fprintln(tw, "PROFILE\tGPUS\tARCH\tNVLINKS\tBF16 TF/s\tFP8 TF/s\tNVL 32G GB/s\tHBM GiB"); err != nil {
				return err
			}

			for _, p := range host.Profiles {
				hbmGiB := float64(p.Benchmarks.HBMMinBytesPerGPU) / (1024 * 1024 * 1024)
				if _, err := fmt.Fprintf(tw, "%s\t%d\t%s\t%d\t%.0f\t%.0f\t%.1f\t%.0f\n",
					p.Type, p.DefaultGPUs, p.HostArch, len(p.Links.NVLinkIndices),
					p.Benchmarks.BF16MinTflops, p.Benchmarks.FP8MinTflops,
					p.Benchmarks.NVLink32GiBMinGBps, hbmGiB,
				); err != nil {
					return err
				}
			}

			return tw.Flush()
		},
	}

	cmd.AddCommand(&cobra.Command{
		Use:   "show <profile-name>",
		Short: "Print the embedded YAML benchmark config for a GPU profile",
		Args:  cobra.ExactArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			raw, err := suites.ReadProfile(args[0])
			if err != nil {
				return err
			}

			_, err = fmt.Fprint(cmd.OutOrStdout(), string(raw))

			return err
		},
	})

	return cmd
}

func newInspectCommand() *cobra.Command {
	var flags compileFlags

	cmd := &cobra.Command{
		Use:   "inspect",
		Short: "Preview compiled stages, benchmark profile, soak mode, and optional requirements",
		Args:  cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			compiled, resolvedType, _, err := compileSuite(&flags, cmd.Flags().Changed("gpus"), 0, nil)
			if err != nil {
				return err
			}

			scope := "single-node"
			if !compiled.IsSingleNode() {
				scope = fmt.Sprintf("multi-node (%d participants)", compiled.Participants)
			}

			out := cmd.OutOrStdout()
			if _, err := fmt.Fprintf(out, "Suite:     %s (%s)\nScope:     %s\nSoak Mode: %s\nProfile:   %s (expected GPUs: %d)\nSource:    %s\n",
				compiled.Name, compiled.DisplayName, scope, compiled.SoakMode, cmp.Or(resolvedType, "auto"), compiled.ExpectedGPUs, compiled.Source); err != nil {
				return err
			}

			if len(compiled.ExcludedThermalStages) > 0 {
				if _, err := fmt.Fprintf(out, "Excluded:  %s (pass --soak full to include)\n", strings.Join(compiled.ExcludedThermalStages, ", ")); err != nil {
					return err
				}
			}

			if len(compiled.OptionalRequirements) > 0 {
				if _, err := fmt.Fprintf(out, "Optional:  --enable %s\n", strings.Join(compiled.OptionalRequirements, ", ")); err != nil {
					return err
				}
			}

			if _, err := fmt.Fprintln(out); err != nil {
				return err
			}

			tw := tabwriter.NewWriter(out, 0, 0, 2, ' ', 0)
			if _, err := fmt.Fprintln(tw, "STAGE\tPHASE\tGPUS\tTIMEOUT\tIMAGE"); err != nil {
				return err
			}

			for _, st := range compiled.Stages {
				if _, err := fmt.Fprintf(tw, "%s\t%s\t%d\t%s\t%s\n", st.Name, cmp.Or(st.Phase, "-"), st.GPUs, st.Timeout, st.Image); err != nil {
					return err
				}
			}

			return tw.Flush()
		},
	}

	bindCompileFlags(cmd, &flags)

	return cmd
}

func newStatusCommand() *cobra.Command {
	return &cobra.Command{
		Use:   "status <output-dir>",
		Short: "Display the compact single-node pre-certification scorecard for an active or completed run",
		Args:  cobra.ExactArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			summary, err := runner.LoadSummary(args[0])
			if err != nil {
				return err
			}

			tui.RenderSummary(cmd.OutOrStdout(), summary)

			return nil
		},
	}
}

func newReportCommand() *cobra.Command {
	return &cobra.Command{
		Use:   "report <output-dir>",
		Short: "Print (and refresh report.md in <output-dir>) using AKS certification report categories",
		Args:  cobra.ExactArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			summary, err := runner.LoadSummary(args[0])
			if err != nil {
				return err
			}

			targetDir := args[0]
			if info, statErr := os.Stat(targetDir); statErr == nil && !info.IsDir() {
				targetDir = filepath.Dir(targetDir)
			}

			if _, wErr := report.WriteMarkdown(targetDir, summary); wErr != nil {
				return wErr
			}

			_, err = fmt.Fprint(cmd.OutOrStdout(), report.RenderMarkdown(summary))

			return err
		},
	}
}

func buildSuiteChoices(singleNodeOnly bool) ([]tui.SuiteChoice, error) {
	names, err := suites.List()
	if err != nil {
		return nil, err
	}

	orderRank := map[string]int{"gpu-recurring": 1, "gpu-burnin": 2, "gpu-extended": 3, "gpu-fabric": 4}
	ordered := slices.Clone(names)
	slices.SortFunc(ordered, func(a, b string) int {
		if c := cmp.Compare(cmp.Or(orderRank[a], 99), cmp.Or(orderRank[b], 99)); c != 0 {
			return c
		}

		return cmp.Compare(a, b)
	})

	choices := make([]tui.SuiteChoice, 0, len(ordered))

	for _, name := range ordered {
		fullCompiled, cErr := suite.Load(name, suite.LoadOptions{SoakMode: suite.SoakFull})
		if cErr != nil || (singleNodeOnly && !fullCompiled.IsSingleNode()) {
			continue
		}

		presoakCompiled, pErr := suite.Load(name, suite.LoadOptions{SoakMode: suite.SoakPresoak})
		if pErr != nil {
			presoakCompiled = fullCompiled
		}

		presoakEst, fullEst, desc := suiteMetadata(name, fullCompiled.DisplayName)
		choices = append(choices, tui.SuiteChoice{
			Name:            name,
			DisplayName:     fullCompiled.DisplayName,
			PresoakEstimate: presoakEst,
			FullEstimate:    fullEst,
			Summary:         desc,
			PresoakStages:   stageNamesOf(presoakCompiled.Stages),
			FullStages:      stageNamesOf(fullCompiled.Stages),
		})
	}

	return choices, nil
}

func stageNamesOf(stages []suite.CompiledStage) []string {
	out := make([]string, len(stages))
	for i, st := range stages {
		out[i] = st.Name
	}

	return out
}

func suiteMetadata(name, fallback string) (string, string, string) {
	switch name {
	case "gpu-recurring":
		return "~1m", "~1m", "Quick single-node sanity check: GPU inventory, ECC health, and fast intra-node NCCL all-reduce."
	case "gpu-burnin":
		return "~8m", "~1.5h", "NVCRE single-node suite: inventory + 16 GiB NCCL sweeps (presoak), plus DCGM Level 4 and 30m GEMM soak (--soak full)."
	case "gpu-extended":
		return "~10m", "~3h", "Extended single-node suite: preflight, health, BF16/FP8 GEMM, determinism, nvbandwidth, NCCL, STREAM, HBM (presoak), plus 2h burn + DCGM L4 (--soak full)."
	default:
		return "-", "-", fallback
	}
}

func hostName(inv *host.Inventory) string {
	if inv == nil {
		return ""
	}

	return inv.Hostname
}
