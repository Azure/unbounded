// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package runner executes a compiled certification suite locally via a
// container engine, persists logs/results/summary.json, and emits live events
// for TUI or console rendering.
package runner

import (
	"bufio"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/Azure/unbounded/cmd/certify/internal/engine"
	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/cmd/certify/internal/suite"
	"github.com/Azure/unbounded/deploy/certification/suites"
)

// StageState represents the lifecycle phase of a local certification stage.
type StageState string

const (
	StatePending StageState = "Pending"
	StatePulling StageState = "Pulling"
	StateRunning StageState = "Running"
	StatePassed  StageState = "Passed"
	StateFailed  StageState = "Failed"
	StateError   StageState = "Error"
	StateSkipped StageState = "Skipped"
)

// StageResult captures the persisted outcome of one stage.
type StageResult struct {
	Name         string                  `json:"name"`
	Phase        string                  `json:"phase,omitempty"`
	DisplayName  string                  `json:"displayName"`
	Image        string                  `json:"image"`
	State        StageState              `json:"state"`
	Verdict      string                  `json:"verdict,omitempty"`
	Reason       string                  `json:"reason,omitempty"`
	ExitCode     *int                    `json:"exitCode,omitempty"`
	Optional     bool                    `json:"optional,omitempty"`
	StartedAt    *time.Time              `json:"startedAt,omitempty"`
	FinishedAt   *time.Time              `json:"finishedAt,omitempty"`
	DurationSecs float64                 `json:"durationSeconds,omitempty"`
	Measurements map[string]any          `json:"measurements,omitempty"`
	Assertions   []suite.AssertionResult `json:"assertions,omitempty"`
	LogFile      string                  `json:"logFile,omitempty"`
}

// Summary is persisted continuously to <output-dir>/summary.json so operators
// can inspect detached runs with `certify status <output-dir>`.
type Summary struct {
	RunID        string        `json:"runID"`
	Mode         string        `json:"mode"` // single-node
	SoakMode     string        `json:"soakMode,omitempty"`
	Partial      bool          `json:"partial,omitempty"`
	StageFilter  []string      `json:"stageFilter,omitempty"`
	SuiteName    string        `json:"suiteName"`
	Source       string        `json:"source"`
	Hostname     string        `json:"hostname"`
	Engine       string        `json:"engine"`
	GPUType      string        `json:"gpuType,omitempty"`
	ExpectedGPUs int           `json:"expectedGPUs,omitempty"`
	GPUDevices   string        `json:"gpuDevices"`
	GPUs         []host.GPU    `json:"gpus,omitempty"`
	Status       string        `json:"status"` // Running, Passed, Failed, Canceled
	StartedAt    time.Time     `json:"startedAt"`
	FinishedAt   *time.Time    `json:"finishedAt,omitempty"`
	OutputDir    string        `json:"outputDir"`
	Stages       []StageResult `json:"stages"`
}

// EventKind categorizes live execution callbacks.
type EventKind string

const (
	EventStageState EventKind = "stage-state"
	EventLogLine    EventKind = "log-line"
	EventStageDone  EventKind = "stage-done"
	EventRunDone    EventKind = "run-done"
)

// Event delivers real-time progress to the TUI or plain console reporter.
type Event struct {
	Kind       EventKind
	StageIndex int
	StageName  string
	State      StageState
	Line       string
	Result     *StageResult
	Summary    *Summary
}

// Options controls a local single-node certification run.
type Options struct {
	Suite           *suite.CompiledSuite
	Engine          engine.Engine
	Inventory       *host.Inventory
	GPUType         string
	ExplicitGPUsSet bool
	GPUDevices      string
	OutputDir       string
	PullAlways      bool
	Force           bool
	OnEvent         func(Event)
}

// Run executes every stage in opts.Suite sequentially (honoring dependsOn
// conditions), writes artifacts into opts.OutputDir, and returns the final
// Summary.
func Run(ctx context.Context, opts Options) (*Summary, error) {
	if opts.Suite == nil {
		return nil, fmt.Errorf("suite is required")
	}

	if opts.Engine == nil {
		return nil, fmt.Errorf("container engine is required")
	}

	now := time.Now().UTC()
	runID := fmt.Sprintf("certify-%s", now.Format("20060102-150405"))

	outDir := opts.OutputDir
	if outDir == "" {
		outDir = filepath.Join(".", runID)
	}

	absOut, err := filepath.Abs(outDir)
	if err == nil {
		outDir = absOut
	}

	logsDir := filepath.Join(outDir, "logs")
	resultsRoot := filepath.Join(outDir, "results")

	for _, dir := range []string{outDir, logsDir, resultsRoot} {
		if mkErr := os.MkdirAll(dir, 0o755); mkErr != nil {
			return nil, fmt.Errorf("create output directory %s: %w", dir, mkErr)
		}
	}

	scriptsDir := opts.Suite.ScriptsDir
	if scriptsDir == "" {
		scriptsDir = filepath.Join(outDir, "scripts")
		if extErr := suites.ExtractScripts(scriptsDir); extErr != nil {
			return nil, fmt.Errorf("extract embedded scripts: %w", extErr)
		}
	}

	hostname := "localhost"

	var selectedGPUs []host.GPU

	if opts.Inventory != nil {
		hostname = cmp.Or(opts.Inventory.Hostname, hostname)

		sel, selErr := opts.Inventory.SelectedGPUs(opts.GPUDevices)
		if selErr != nil {
			return nil, selErr
		}

		selectedGPUs = sel

		// P0 safety: dcgm-level4 can connect to a host-wide DCGM daemon that
		// ignores container device visibility; reject partial GPU subsets unless --force.
		isSubset := !opts.Force && len(opts.Inventory.GPUs) > 0 && len(selectedGPUs) < len(opts.Inventory.GPUs)
		if isSubset {
			for _, st := range opts.Suite.Stages {
				if st.Script == "dcgm-level4.sh" {
					return nil, fmt.Errorf("stage %q cannot safely run on a GPU subset (%s of %d GPUs) because DCGM hostengine may target unselected GPUs; run on all GPUs or pass --force",
						st.Name, opts.GPUDevices, len(opts.Inventory.GPUs))
				}
			}
		}
	}

	summary := &Summary{
		RunID:        runID,
		Mode:         "single-node",
		SoakMode:     opts.Suite.SoakMode,
		Partial:      len(opts.Suite.StageFilter) > 0,
		StageFilter:  opts.Suite.StageFilter,
		SuiteName:    opts.Suite.Name,
		Source:       opts.Suite.Source,
		Hostname:     hostname,
		Engine:       opts.Engine.Name(),
		GPUType:      cmp.Or(opts.GPUType, opts.Suite.GPUType),
		ExpectedGPUs: opts.Suite.ExpectedGPUs,
		GPUDevices:   cmp.Or(opts.GPUDevices, "all"),
		GPUs:         selectedGPUs,
		Status:       "Running",
		StartedAt:    now,
		OutputDir:    outDir,
		Stages:       make([]StageResult, len(opts.Suite.Stages)),
	}

	for i, st := range opts.Suite.Stages {
		summary.Stages[i] = StageResult{
			Name:        st.Name,
			Phase:       st.Phase,
			DisplayName: st.DisplayName,
			Image:       st.Image,
			State:       StatePending,
			Optional:    st.Optional,
			LogFile:     filepath.Join(logsDir, st.Name+".log"),
		}
	}

	if err := WriteSummary(outDir, summary); err != nil {
		return nil, err
	}

	emit := func(ev Event) {
		if ev.Kind == EventStageState && ev.StageIndex >= 0 && ev.StageIndex < len(summary.Stages) {
			summary.Stages[ev.StageIndex].State = ev.State
			if summary.Stages[ev.StageIndex].StartedAt == nil {
				started := time.Now().UTC()
				summary.Stages[ev.StageIndex].StartedAt = &started
			}

			_ = WriteSummary(outDir, summary) //nolint:errcheck // best-effort live status persistence for detached runs
		}

		if opts.OnEvent != nil {
			opts.OnEvent(ev)
		}
	}

	stateByName := make(map[string]StageState, len(opts.Suite.Stages))
	pulledImages := make(map[string]bool)

	skipStage := func(i int, name, reason string) {
		summary.Stages[i].State = StateSkipped
		summary.Stages[i].Reason = reason
		stateByName[name] = StateSkipped
		_ = WriteSummary(outDir, summary) //nolint:errcheck // best-effort progress persistence
		emit(Event{Kind: EventStageDone, StageIndex: i, StageName: name, State: StateSkipped, Result: &summary.Stages[i]})
	}

	for i, st := range opts.Suite.Stages {
		if ctx.Err() != nil {
			skipStage(i, st.Name, "Canceled")

			continue
		}

		if skipReason := checkDependencies(st.DependsOn, stateByName); skipReason != "" {
			skipStage(i, st.Name, skipReason)

			continue
		}

		res := executeStage(ctx, i, st, runID, hostname, scriptsDir, resultsRoot, logsDir, selectedGPUs, opts, pulledImages, emit)
		summary.Stages[i] = res
		stateByName[st.Name] = res.State

		if wErr := WriteSummary(outDir, summary); wErr != nil {
			return summary, wErr
		}

		emit(Event{Kind: EventStageDone, StageIndex: i, StageName: st.Name, State: res.State, Result: &summary.Stages[i]})
	}

	finished := time.Now().UTC()
	summary.FinishedAt = &finished
	summary.Status = computeOverallStatus(ctx, summary.Stages)

	if err := WriteSummary(outDir, summary); err != nil {
		return summary, err
	}

	emit(Event{Kind: EventRunDone, Summary: summary})

	return summary, nil
}

func executeStage(
	ctx context.Context,
	index int,
	st suite.CompiledStage,
	runID, hostname, scriptsDir, resultsRoot, logsDir string,
	selectedGPUs []host.GPU,
	opts Options,
	pulledImages map[string]bool,
	emit func(Event),
) StageResult {
	started := time.Now().UTC()
	logPath := filepath.Join(logsDir, st.Name+".log")
	stageResultsDir := filepath.Join(resultsRoot, st.Name)

	res := StageResult{
		Name:        st.Name,
		Phase:       st.Phase,
		DisplayName: st.DisplayName,
		Image:       st.Image,
		State:       StatePending,
		Optional:    st.Optional,
		StartedAt:   &started,
		LogFile:     logPath,
	}

	// Clear any prior stage results so reusing --output-dir can never certify stale files.
	if err := os.RemoveAll(stageResultsDir); err != nil {
		return failStageError(res, fmt.Sprintf("reset results dir: %v", err))
	}

	if err := os.MkdirAll(stageResultsDir, 0o755); err != nil {
		return failStageError(res, fmt.Sprintf("create results dir: %v", err))
	}

	logFile, err := os.Create(logPath)
	if err != nil {
		return failStageError(res, fmt.Sprintf("create log file: %v", err))
	}

	defer func() {
		_ = logFile.Close() //nolint:errcheck // best-effort close of stage log file
	}()

	lw := newLineEmitter(logFile, func(line string) {
		emit(Event{Kind: EventLogLine, StageIndex: index, StageName: st.Name, Line: line})
	})

	// 1. Ensure image is available locally (pull if missing or --pull-always).
	needPull := opts.PullAlways
	if !needPull && !pulledImages[st.Image] {
		has, hasErr := opts.Engine.HasImage(ctx, st.Image)
		needPull = hasErr != nil || !has
	}

	if needPull {
		res.State = StatePulling
		emit(Event{Kind: EventStageState, StageIndex: index, StageName: st.Name, State: StatePulling})
		lw.EmitSystem(fmt.Sprintf("pulling image %s via %s...", st.Image, opts.Engine.Name()))

		if pullErr := opts.Engine.PullImage(ctx, st.Image, lw); pullErr != nil {
			lw.Flush()

			return failStageError(res, fmt.Sprintf("pull image failed: %v", pullErr))
		}
	} else {
		lw.EmitSystem(fmt.Sprintf("using cached image %s", st.Image))
	}

	pulledImages[st.Image] = true

	// 2. Run container with stage timeout.
	res.State = StateRunning
	emit(Event{Kind: EventStageState, StageIndex: index, StageName: st.Name, State: StateRunning})

	stageCtx := ctx

	var cancel context.CancelFunc

	if st.Timeout > 0 {
		stageCtx, cancel = context.WithTimeout(ctx, st.Timeout)
		defer cancel()
	}

	env := maps.Clone(st.Env)
	if env == nil {
		env = make(map[string]string)
	}

	env["CERTIFICATION_RESULTS_DIR"] = "/results"
	env["CERTIFICATION_RUN_NAME"] = runID

	if _, exists := env["CERTIFICATION_STAGE_NAME"]; !exists {
		env["CERTIFICATION_STAGE_NAME"] = st.Name
	}

	env["CERTIFICATION_NODE_NAME"] = hostname
	env["CERTIFICATION_PARTICIPANT_INDEX"] = "0"
	env["CERTIFICATION_PARTICIPANT_COUNT"] = "1"
	env["CERTIFICATION_PARTICIPANT_ROLE"] = "Candidate"

	gpuCount := st.GPUs
	stageGPUDevices := cmp.Or(opts.GPUDevices, "all")

	if st.GPUs == 1 {
		// Single-device stages (e.g. r16-gpu-one-device) must only expose one GPU.
		if len(selectedGPUs) > 0 {
			stageGPUDevices = fmt.Sprintf("%d", selectedGPUs[0].Index)
		} else if !strings.EqualFold(stageGPUDevices, "all") {
			if first, _, ok := strings.Cut(stageGPUDevices, ","); ok {
				stageGPUDevices = strings.TrimSpace(first)
			}
		} else {
			stageGPUDevices = "0"
		}
	} else if !opts.ExplicitGPUsSet && len(selectedGPUs) > 0 && st.GPUs > 0 {
		// When --gpus was not explicitly pinned, align expected GPU count with
		// the selected host GPUs (e.g. 4 GPUs on GB200 or a 2-GPU subset).
		gpuCount = len(selectedGPUs)
	}

	if gpuCount > 0 {
		if _, exists := env["EXPECTED_GPU_COUNT"]; !exists {
			env["EXPECTED_GPU_COUNT"] = fmt.Sprintf("%d", gpuCount)
		}
	}

	// Privileged containers expose all host /dev/nvidia* devices in bare ctr,
	// so when targeting a GPU subset (--gpu-devices 2,3), pin CUDA_VISIBLE_DEVICES
	// and remap GPU_DEVICES / HEALTH_LINKS_JSON keys to the actual selected host
	// GPU indices so unselected/busy GPUs are never queried or touched.
	if st.Security.Privileged && !strings.EqualFold(stageGPUDevices, "all") && len(selectedGPUs) > 0 {
		idxList := make([]string, len(selectedGPUs))
		uuidList := make([]string, len(selectedGPUs))

		for j, g := range selectedGPUs {
			idxList[j] = fmt.Sprintf("%d", g.Index)
			uuidList[j] = g.UUID
		}

		env["CUDA_VISIBLE_DEVICES"] = strings.Join(uuidList, ",")
		env["GPU_DEVICES"] = strings.Join(idxList, ",")

		if rawLinks, exists := env["HEALTH_LINKS_JSON"]; exists {
			if remapped, ok := remapHealthLinksKeys(rawLinks, idxList); ok {
				env["HEALTH_LINKS_JSON"] = remapped
			}
		}
	}

	mounts := []engine.Mount{
		{Source: scriptsDir, Target: "/certification/scripts", ReadOnly: true},
		{Source: stageResultsDir, Target: "/results", ReadOnly: false},
	}

	for _, hp := range st.Security.HostPaths {
		src := hp.Path
		if !hp.ReadOnly {
			if mkErr := os.MkdirAll(src, 0o755); mkErr != nil {
				// Fall back to a stage-local writable dir when host path isn't writable.
				fallback := filepath.Join(stageResultsDir, "hostpath-"+filepath.Base(src))
				if fbErr := os.MkdirAll(fallback, 0o755); fbErr == nil {
					src = fallback
				}
			}
		}

		mounts = append(mounts, engine.Mount{
			Source:   src,
			Target:   hp.MountPath,
			ReadOnly: hp.ReadOnly,
		})
	}

	containerID := fmt.Sprintf("%s-%s-%d", runID, st.Name, time.Now().UnixNano()%100000)

	spec := engine.RunSpec{
		ContainerID: containerID,
		Image:       st.Image,
		Command:     st.Command,
		Args:        st.Args,
		Env:         env,
		Mounts:      mounts,
		GPUs:        gpuCount,
		GPUDevices:  stageGPUDevices,
		Privileged:  st.Security.Privileged,
		HostNetwork: st.Security.HostNetwork,
		IPCLock:     st.Security.IPCLock,
	}

	// Tail any log files written inside stageResultsDir (/results/audit-*/*.log,
	// /results/artifacts/*.log, /results/*.log) while the container runs so quiet
	// scripts still stream live progress into the TUI.
	tailCtx, stopTail := context.WithCancel(stageCtx)
	tailDone := startResultsTailer(tailCtx, stageResultsDir, func(line string) {
		emit(Event{Kind: EventLogLine, StageIndex: index, StageName: st.Name, Line: line})
	})

	exitCode, runErr := opts.Engine.RunContainer(stageCtx, spec, lw)
	lw.Flush()
	stopTail()
	<-tailDone

	finished := time.Now().UTC()
	res.FinishedAt = &finished
	res.DurationSecs = finished.Sub(started).Seconds()
	res.ExitCode = &exitCode

	// 3. Collect canonical /results artifacts (verdict, reason, measurements.json or measurements.txt).
	res.Verdict = readTrimmed(filepath.Join(stageResultsDir, "verdict"))
	res.Reason = readTrimmed(filepath.Join(stageResultsDir, "reason"))

	if rawMeas, rErr := os.ReadFile(filepath.Join(stageResultsDir, "measurements.json")); rErr == nil {
		if parsed, pErr := suite.ParseMeasurements(rawMeas); pErr == nil {
			res.Measurements = parsed
		}
	} else if rawTxt, rErr := os.ReadFile(filepath.Join(stageResultsDir, "measurements.txt")); rErr == nil {
		if parsed := parseMeasurementsText(st.Name, st.Env["NCCL_MESSAGE_SIZES_BYTES"], rawTxt); len(parsed) > 0 {
			res.Measurements = parsed
		}
	}

	if res.Measurements == nil {
		res.Measurements = map[string]any{}
	}

	if _, has := res.Measurements["scriptResult"]; !has && res.Verdict != "" {
		res.Measurements["scriptResult"] = res.Verdict
	}

	// 4. Evaluate ALL declared typed assertions fail-closed (missing metrics fail
	// loudly instead of being silently skipped).
	if runErr != nil && errors.Is(stageCtx.Err(), context.DeadlineExceeded) {
		res.State = StateError
		res.Reason = cmp.Or(res.Reason, "StageTimedOut")

		return res
	}

	if runErr != nil && errors.Is(ctx.Err(), context.Canceled) {
		res.State = StateError
		res.Reason = "Canceled"

		return res
	}

	if len(st.Assertions) > 0 {
		res.Assertions = suite.EvaluateAssertions(st.Assertions, res.Measurements)
	}

	allAssertionsPass := true

	for _, a := range res.Assertions {
		if !a.Passed {
			allAssertionsPass = false

			break
		}
	}

	switch {
	case strings.EqualFold(res.Verdict, "Inconclusive"):
		res.State = StateError
		res.Reason = cmp.Or(res.Reason, "Inconclusive")
	case strings.EqualFold(res.Verdict, "Fail"):
		res.State = StateFailed
		res.Reason = cmp.Or(res.Reason, "ScriptFailed")
	case exitCode != 0:
		res.State = StateFailed
		res.Reason = cmp.Or(res.Reason, fmt.Sprintf("ExitCode%d", exitCode))
	case !allAssertionsPass:
		res.State = StateFailed
		res.Reason = cmp.Or(res.Reason, "AssertionFailed")
	case runErr != nil:
		res.State = StateError
		res.Reason = cmp.Or(res.Reason, runErr.Error())
	default:
		res.State = StatePassed
		res.Verdict = cmp.Or(res.Verdict, "Pass")
		res.Reason = cmp.Or(res.Reason, "Passed")
	}

	return res
}

func failStageError(res StageResult, reason string) StageResult {
	finished := time.Now().UTC()
	res.FinishedAt = &finished

	if res.StartedAt != nil {
		res.DurationSecs = finished.Sub(*res.StartedAt).Seconds()
	}

	res.State = StateError
	res.Verdict = "Inconclusive"
	res.Reason = reason

	return res
}

func checkDependencies(deps []suite.Dependency, states map[string]StageState) string {
	for _, d := range deps {
		st, ok := states[d.Stage]
		if !ok {
			return fmt.Sprintf("dependency %s did not run", d.Stage)
		}

		switch d.Condition {
		case "Completed":
			if st == StateSkipped || st == StatePending {
				return fmt.Sprintf("dependency %s did not complete (%s)", d.Stage, st)
			}
		default: // "Succeeded"
			if st != StatePassed {
				return fmt.Sprintf("dependency %s did not pass (%s)", d.Stage, st)
			}
		}
	}

	return ""
}

func computeOverallStatus(ctx context.Context, stages []StageResult) string {
	if ctx.Err() != nil {
		return "Canceled"
	}

	for _, s := range stages {
		if s.Optional {
			continue
		}

		// Require every non-optional stage to pass (skipped required stages must not yield Passed).
		if s.State != StatePassed {
			return "Failed"
		}
	}

	return "Passed"
}

// WriteSummary atomically writes summary.json inside dir.
func WriteSummary(dir string, summary *Summary) error {
	raw, err := json.MarshalIndent(summary, "", "  ")
	if err != nil {
		return fmt.Errorf("marshal summary.json: %w", err)
	}

	raw = append(raw, '\n')
	tmp := filepath.Join(dir, ".summary.json.tmp")
	dst := filepath.Join(dir, "summary.json")

	if err := os.WriteFile(tmp, raw, 0o644); err != nil {
		return fmt.Errorf("write %s: %w", tmp, err)
	}

	if err := os.Rename(tmp, dst); err != nil {
		return fmt.Errorf("rename %s -> %s: %w", tmp, dst, err)
	}

	return nil
}

// LoadSummary reads summary.json from a run output directory (or direct file path).
func LoadSummary(path string) (*Summary, error) {
	target := path
	if info, err := os.Stat(path); err == nil && info.IsDir() {
		target = filepath.Join(path, "summary.json")
	}

	raw, err := os.ReadFile(target)
	if err != nil {
		return nil, fmt.Errorf("read %s: %w", target, err)
	}

	var s Summary
	if err := json.Unmarshal(raw, &s); err != nil {
		return nil, fmt.Errorf("parse %s: %w", target, err)
	}

	return &s, nil
}

func readTrimmed(path string) string {
	raw, err := os.ReadFile(path)
	if err != nil {
		return ""
	}

	return strings.TrimSpace(string(raw))
}

func remapHealthLinksKeys(raw string, hostIndices []string) (string, bool) {
	var parsed map[string]any
	if err := json.Unmarshal([]byte(raw), &parsed); err != nil || len(parsed) == 0 {
		return "", false
	}

	// Grab a template policy entry (prefer key "0").
	template, ok := parsed["0"]
	if !ok {
		for _, v := range parsed {
			template = v

			break
		}
	}

	remapped := make(map[string]any, len(hostIndices))
	for _, idx := range hostIndices {
		if v, exists := parsed[idx]; exists {
			remapped[idx] = v
		} else {
			remapped[idx] = template
		}
	}

	out, err := json.Marshal(remapped)
	if err != nil {
		return "", false
	}

	return string(out), true
}

func startResultsTailer(ctx context.Context, rootDir string, cb func(string)) <-chan struct{} {
	done := make(chan struct{})

	go func() {
		defer close(done)

		offsets := make(map[string]int64)

		scan := func() {
			_ = filepath.WalkDir(rootDir, func(path string, d os.DirEntry, walkErr error) error { //nolint:errcheck // best-effort live log tailing
				if walkErr != nil || d.IsDir() {
					return nil
				}

				name := d.Name()
				if !strings.HasSuffix(name, ".log") && name != "measurements.txt" {
					return nil
				}

				info, err := d.Info()
				if err != nil || info.Size() <= offsets[path] {
					return nil
				}

				f, err := os.Open(path)
				if err != nil {
					return nil
				}

				defer func() {
					_ = f.Close() //nolint:errcheck // read-only tail file close
				}()

				if _, err := f.Seek(offsets[path], io.SeekStart); err != nil {
					return nil
				}

				data, err := io.ReadAll(io.LimitReader(f, 64*1024))
				if err != nil || len(data) == 0 {
					return nil
				}

				offsets[path] += int64(len(data))

				for line := range strings.SplitSeq(strings.TrimRight(string(data), "\r\n"), "\n") {
					if trimmed := strings.TrimSpace(line); trimmed != "" {
						cb(trimmed)
					}
				}

				return nil
			})
		}

		ticker := time.NewTicker(1 * time.Second)
		defer ticker.Stop()

		for {
			select {
			case <-ctx.Done():
				scan() // final flush after container exits

				return
			case <-ticker.C:
				scan()
			}
		}
	}()

	return done
}

// parseMeasurementsText extracts canonical suite metrics from scripts that
// write JSON objects into measurements.txt (e.g. r06, r07, r08, r09, r10, r11,
// r12, r13) so all declared suite assertions evaluate fail-closed.
func parseMeasurementsText(stageName, expectedSizesCSV string, raw []byte) map[string]any {
	trimmed := strings.TrimSpace(string(raw))
	if trimmed == "" {
		return nil
	}

	if strings.HasPrefix(trimmed, "{") {
		if parsed, err := suite.ParseMeasurements([]byte(trimmed)); err == nil {
			return flattenSummaryMetrics(stageName, expectedSizesCSV, parsed)
		}
	}

	var lastParsed map[string]any

	for line := range strings.SplitSeq(trimmed, "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "{") && strings.HasSuffix(line, "}") {
			if parsed, err := suite.ParseMeasurements([]byte(line)); err == nil && len(parsed) > 0 {
				lastParsed = parsed
			}
		}
	}

	if len(lastParsed) > 0 {
		return flattenSummaryMetrics(stageName, expectedSizesCSV, lastParsed)
	}

	return nil
}

func flattenSummaryMetrics(stageName, expectedSizesCSV string, m map[string]any) map[string]any {
	out := make(map[string]any)

	for _, key := range []string{
		"visible_gpu_count", "elapsed_seconds", "iterations", "selected_backend",
		"bf16MinimumTflops", "fp8MinimumTflops", "cpuStreamMinimumMBps",
		"hbmGpuCount", "hbmMismatchCount", "hbmTestedBytesPerGpuMinimum",
	} {
		if v, ok := m[key]; ok {
			out[key] = v
		}
	}

	if xids, ok := m["selected_gpu_xids"]; ok {
		out["xidEvents"] = xids
	}

	if obs, ok := m["last_observations"].(map[string]any); ok {
		if maxECC, has := reduceMapField(obs, "ecc_uncorrected", false); has {
			out["eccUncorrectableDelta"] = maxECC
		}
	}

	if devs, ok := m["devices"].([]any); ok {
		if minTflops, has := reduceSliceField(devs, "min_tflops", true); has {
			switch {
			case strings.Contains(stageName, "bf16") || m["test"] == "gpu-gemm-bf16":
				out["bf16MinimumTflops"] = minTflops
			case strings.Contains(stageName, "fp8") || m["test"] == "gpu-gemm-fp8":
				out["fp8MinimumTflops"] = minTflops
			}
		}
	}

	if mm, ok := m["mismatched_samples"]; ok && (strings.Contains(stageName, "softmax") || m["test"] == "softmax-determinism") {
		out["softmaxErrors"] = mm
	}

	if ops, ok := m["operations"].(map[string]any); ok {
		if minMBps, has := reduceMapField(ops, "worst_mbps", true); has {
			out["cpuStreamMinimumMBps"] = minMBps
		}
	}

	if sizes, ok := m["size_results"].(map[string]any); ok {
		isNVLink := strings.Contains(stageName, "nvlink") || m["test"] == "nccl-nvlink"
		isBackend := strings.Contains(stageName, "backend") || m["test"] == "nccl-backend"
		expectedLarge := expectedLargePayloadSize(expectedSizesCSV)

		for sz, raw := range sizes {
			entry, eok := raw.(map[string]any)
			if !eok {
				continue
			}

			bw, bok := extractBusBW(entry)
			if !bok {
				continue
			}

			out["busBW_"+sz+"B_GBps"] = bw

			if sz == "33554432" {
				if isNVLink {
					out["ncclNvlink32MiBGbps"] = bw
				} else if isBackend {
					out["ncclBackend32MiBGbps"] = bw
				}
			}

			if isNVLink && sz == "34359738368" {
				out["ncclNvlink32GiBGbps"] = bw
			}

			// Fail-closed: only populate ncclBackendLargePayloadGbps when the exact
			// configured large payload size (distinct from 32 MiB) was measured.
			if isBackend && expectedLarge != "" && sz == expectedLarge {
				out["ncclBackendLargePayloadGbps"] = bw
			}
		}
	}

	if cases, ok := m["case_results"].(map[string]any); ok {
		for cName, raw := range cases {
			if entry, eok := raw.(map[string]any); eok {
				if w, wok := entry["worst"]; wok {
					out[cName] = w
				}
			}
		}
	}

	return out
}

// expectedLargePayloadSize returns the largest configured payload byte count
// greater than 32 MiB from NCCL_MESSAGE_SIZES_BYTES (e.g. "34359738368" for IB
// or "268435456" for Socket).
func expectedLargePayloadSize(csv string) string {
	const thirtyTwoMiB = 33554432

	var maxVal int64

	var maxStr string

	for tok := range strings.SplitSeq(csv, ",") {
		tok = strings.TrimSpace(tok)
		if v, err := json.Number(tok).Int64(); err == nil && v > thirtyTwoMiB && v > maxVal {
			maxVal = v
			maxStr = tok
		}
	}

	return maxStr
}

func reduceMapField(m map[string]any, field string, takeMin bool) (float64, bool) {
	var best float64

	has := false

	for _, raw := range m {
		obj, ok := raw.(map[string]any)
		if !ok {
			continue
		}

		val, vok := asFloat64(obj[field])
		if !vok {
			continue
		}

		if !has || (takeMin && val < best) || (!takeMin && val > best) {
			best = val
			has = true
		}
	}

	return best, has
}

func reduceSliceField(items []any, field string, takeMin bool) (float64, bool) {
	var best float64

	has := false

	for _, raw := range items {
		obj, ok := raw.(map[string]any)
		if !ok {
			continue
		}

		val, vok := asFloat64(obj[field])
		if !vok {
			continue
		}

		if !has || (takeMin && val < best) || (!takeMin && val > best) {
			best = val
			has = true
		}
	}

	return best, has
}

func extractBusBW(entry map[string]any) (float64, bool) {
	for _, key := range []string{"worst_busbw_gbps", "min_bus_bandwidth_gbps", "worst_bus_bandwidth_gbps"} {
		if v, ok := asFloat64(entry[key]); ok {
			return v, true
		}
	}

	return 0, false
}

func asFloat64(v any) (float64, bool) {
	switch n := v.(type) {
	case json.Number:
		f, err := n.Float64()

		return f, err == nil
	case float64:
		return n, true
	case int:
		return float64(n), true
	case int64:
		return float64(n), true
	default:
		return 0, false
	}
}

// lineEmitter tees container output into both the stage log file and line-by-line
// callbacks for the TUI/console.
type lineEmitter struct {
	mu   sync.Mutex
	file io.Writer
	buf  strings.Builder
	cb   func(string)
}

func newLineEmitter(file io.Writer, cb func(string)) *lineEmitter {
	return &lineEmitter{file: file, cb: cb}
}

func (l *lineEmitter) Write(p []byte) (int, error) {
	l.mu.Lock()
	defer l.mu.Unlock()

	if l.file != nil {
		if _, err := l.file.Write(p); err != nil {
			return 0, err
		}
	}

	scanner := bufio.NewScanner(strings.NewReader(l.buf.String() + string(p)))
	l.buf.Reset()

	// Preserve trailing partial line without newline.
	text := string(p)
	hasTrailingNewline := strings.HasSuffix(text, "\n") || strings.HasSuffix(text, "\r")

	var lines []string

	for scanner.Scan() {
		lines = append(lines, scanner.Text())
	}

	if !hasTrailingNewline && len(lines) > 0 {
		l.buf.WriteString(lines[len(lines)-1])
		lines = lines[:len(lines)-1]
	}

	for _, line := range lines {
		if l.cb != nil {
			l.cb(line)
		}
	}

	return len(p), nil
}

func (l *lineEmitter) EmitSystem(msg string) {
	l.mu.Lock()
	defer l.mu.Unlock()

	line := "[certify] " + msg
	if l.file != nil {
		_, _ = io.WriteString(l.file, line+"\n") //nolint:errcheck // best-effort diagnostic log line
	}

	if l.cb != nil {
		l.cb(line)
	}
}

func (l *lineEmitter) Flush() {
	l.mu.Lock()
	defer l.mu.Unlock()

	if l.buf.Len() > 0 {
		if l.cb != nil {
			l.cb(l.buf.String())
		}

		l.buf.Reset()
	}
}
