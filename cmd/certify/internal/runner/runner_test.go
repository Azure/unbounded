// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package runner

import (
	"context"
	"io"
	"os"
	"path/filepath"
	"testing"

	"github.com/Azure/unbounded/cmd/certify/internal/engine"
	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/cmd/certify/internal/suite"
)

type fakeEngine struct {
	cached map[string]bool
	pulled []string
	onRun  func(spec engine.RunSpec, out io.Writer) (int, error)
}

func (f *fakeEngine) Name() string { return "fake" }

func (f *fakeEngine) HasImage(_ context.Context, image string) (bool, error) {
	return f.cached[image], nil
}

func (f *fakeEngine) PullImage(_ context.Context, image string, out io.Writer) error {
	f.pulled = append(f.pulled, image)
	_, _ = io.WriteString(out, "pulled "+image+"\n")

	return nil
}

func (f *fakeEngine) RunContainer(_ context.Context, spec engine.RunSpec, out io.Writer) (int, error) {
	return f.onRun(spec, out)
}

func TestRunnerEndToEndAndSummaryPersistence(t *testing.T) {
	t.Parallel()

	compiled, err := suite.Load("gpu-recurring", suite.LoadOptions{})
	if err != nil {
		t.Fatalf("suite.Load() error = %v", err)
	}

	eng := &fakeEngine{
		cached: map[string]bool{},
		onRun: func(spec engine.RunSpec, out io.Writer) (int, error) {
			var resDir string

			for _, m := range spec.Mounts {
				if m.Target == "/results" {
					resDir = m.Source
				}
			}

			_, _ = io.WriteString(out, "running "+spec.Env["CERTIFICATION_STAGE_NAME"]+"\n")
			_ = os.WriteFile(filepath.Join(resDir, "verdict"), []byte("Pass"), 0o644)
			_ = os.WriteFile(filepath.Join(resDir, "reason"), []byte("Verified"), 0o644)
			_ = os.WriteFile(filepath.Join(resDir, "measurements.json"),
				[]byte(`{"scriptResult":"Pass","eccUncorrectableCount":0,"observedGPUCount":3,"peakBusBandwidthGBps":612.5}`), 0o644)

			return 0, nil
		},
	}

	outDir := filepath.Join(t.TempDir(), "run-out")
	inv := &host.Inventory{
		Hostname: "gb200-canary",
		GPUs: []host.GPU{
			{Index: 0, UUID: "GPU-0", Name: "NVIDIA GB200"},
			{Index: 1, UUID: "GPU-1", Name: "NVIDIA GB200"},
			{Index: 2, UUID: "GPU-2", Name: "NVIDIA GB200"},
		},
	}

	summary, err := Run(context.Background(), Options{
		Suite:      compiled,
		Engine:     eng,
		Inventory:  inv,
		GPUDevices: "0,2",
		OutputDir:  outDir,
	})
	if err != nil {
		t.Fatalf("Run() error = %v", err)
	}

	if summary.Status != "Passed" {
		t.Fatalf("summary.Status = %q, want Passed", summary.Status)
	}

	if len(eng.pulled) != 1 {
		t.Fatalf("expected 1 unique image pull across 2 stages, got %d", len(eng.pulled))
	}

	reloaded, err := LoadSummary(outDir)
	if err != nil {
		t.Fatalf("LoadSummary() error = %v", err)
	}

	if len(reloaded.Stages) != 2 || reloaded.Stages[0].State != StatePassed || reloaded.Stages[1].State != StatePassed {
		t.Fatalf("unexpected reloaded stages: %+v", reloaded.Stages)
	}
}

func TestFailClosedAssertionsOnMeasurementsText(t *testing.T) {
	t.Parallel()

	// Real r11-nccl-nvlink measurements.txt payload from a 2-link NV2 node (74.8 / 79.1 GB/s):
	// MUST FAIL under full gb200 (NV18 385.4 / 641.08 GB/s) and PASS under gb200-single-tray (40 / 60 GB/s).
	r11Payload := `{"size_results":{"33554432":{"worst_busbw_gbps":74.82},"34359738368":{"worst_busbw_gbps":79.07}},"test":"nccl-nvlink","verdict":"Pass"}`

	runWithProfile := func(gpuType string) *Summary {
		t.Helper()

		compiled, err := suite.Load("gpu-extended", suite.LoadOptions{
			GPUType:      gpuType,
			ProductRegex: ".*GB200.*",
			GPUs:         4,
			GPUsSet:      true,
			StageFilter:  []string{"r11-nccl-nvlink"},
		})
		if err != nil {
			t.Fatalf("suite.Load(%s) error = %v", gpuType, err)
		}

		eng := &fakeEngine{
			cached: map[string]bool{compiled.Stages[0].Image: true},
			onRun: func(spec engine.RunSpec, _ io.Writer) (int, error) {
				for _, m := range spec.Mounts {
					if m.Target == "/results" {
						_ = os.WriteFile(filepath.Join(m.Source, "verdict"), []byte("Pass"), 0o644)
						_ = os.WriteFile(filepath.Join(m.Source, "reason"), []byte("SelectedCollectivesPassed"), 0o644)
						_ = os.WriteFile(filepath.Join(m.Source, "measurements.txt"), []byte(r11Payload), 0o644)
					}
				}

				return 0, nil
			},
		}

		summary, err := Run(context.Background(), Options{
			Suite:      compiled,
			Engine:     eng,
			GPUDevices: "all",
			OutputDir:  filepath.Join(t.TempDir(), gpuType),
		})
		if err != nil {
			t.Fatalf("Run(%s) error = %v", gpuType, err)
		}

		return summary
	}

	fullGB200 := runWithProfile("gb200")
	if fullGB200.Status != "Failed" || fullGB200.Stages[0].State != StateFailed {
		t.Fatalf("expected 79.1 GB/s to FAIL full NV18 gb200 profile, got status=%s stage=%+v", fullGB200.Status, fullGB200.Stages[0])
	}

	singleTray := runWithProfile("gb200-single-tray")
	if singleTray.Status != "Passed" || singleTray.Stages[0].State != StatePassed {
		t.Fatalf("expected 79.1 GB/s to PASS gb200-single-tray profile, got status=%s stage=%+v", singleTray.Status, singleTray.Stages[0])
	}
}

func TestStaleOutputDirAndMissingLargePayloadFailClosed(t *testing.T) {
	t.Parallel()

	// 1. Reusing --output-dir must clear prior results so a silent run cannot pass on stale artifacts.
	compiled, err := suite.Load("gpu-recurring", suite.LoadOptions{StageFilter: []string{"gpu-inventory"}})
	if err != nil {
		t.Fatalf("suite.Load() error = %v", err)
	}

	outDir := filepath.Join(t.TempDir(), "reused")
	writeArtifacts := true

	eng := &fakeEngine{
		cached: map[string]bool{compiled.Stages[0].Image: true},
		onRun: func(spec engine.RunSpec, _ io.Writer) (int, error) {
			if writeArtifacts {
				for _, m := range spec.Mounts {
					if m.Target == "/results" {
						_ = os.WriteFile(filepath.Join(m.Source, "verdict"), []byte("Pass"), 0o644)
						_ = os.WriteFile(filepath.Join(m.Source, "measurements.json"),
							[]byte(`{"scriptResult":"Pass","eccUncorrectableCount":0}`), 0o644)
					}
				}
			}

			return 0, nil
		},
	}

	first, err := Run(context.Background(), Options{Suite: compiled, Engine: eng, OutputDir: outDir})
	if err != nil || first.Status != "Passed" || !first.Partial {
		t.Fatalf("first run = (%+v, %v), want Passed + Partial", first, err)
	}

	writeArtifacts = false

	second, err := Run(context.Background(), Options{Suite: compiled, Engine: eng, OutputDir: outDir})
	if err != nil {
		t.Fatalf("second run error = %v", err)
	}

	if second.Status != "Failed" {
		t.Fatalf("reused output-dir certified stale artifacts: got status=%s", second.Status)
	}

	// 2. r12-nccl-backend with ONLY 32 MiB measured must NOT satisfy ncclBackendLargePayloadGbps.
	r12Compiled, err := suite.Load("gpu-extended", suite.LoadOptions{
		GPUType:     "gb200-single-tray",
		GPUs:        4,
		GPUsSet:     true,
		StageFilter: []string{"r12-nccl-backend"},
	})
	if err != nil {
		t.Fatalf("suite.Load(r12) error = %v", err)
	}

	r12Eng := &fakeEngine{
		cached: map[string]bool{r12Compiled.Stages[0].Image: true},
		onRun: func(spec engine.RunSpec, _ io.Writer) (int, error) {
			for _, m := range spec.Mounts {
				if m.Target == "/results" {
					_ = os.WriteFile(filepath.Join(m.Source, "verdict"), []byte("Pass"), 0o644)
					_ = os.WriteFile(filepath.Join(m.Source, "measurements.txt"),
						[]byte(`{"size_results":{"33554432":{"worst_busbw_gbps":5.0}},"test":"nccl-backend","verdict":"Pass"}`), 0o644)
				}
			}

			return 0, nil
		},
	}

	r12Res, err := Run(context.Background(), Options{Suite: r12Compiled, Engine: r12Eng, OutputDir: filepath.Join(t.TempDir(), "r12")})
	if err != nil {
		t.Fatalf("Run(r12) error = %v", err)
	}

	if r12Res.Status != "Failed" {
		t.Fatalf("expected missing large payload to FAIL r12, got %+v", r12Res.Stages[0])
	}

	// 3. dcgm-level4 on partial GPU subset must be rejected unless Force is true.
	dcgmCompiled, err := suite.Load("gpu-burnin", suite.LoadOptions{SoakMode: suite.SoakFull, StageFilter: []string{"dcgm-level4"}})
	if err != nil {
		t.Fatalf("suite.Load(dcgm) error = %v", err)
	}

	inv := &host.Inventory{
		Hostname: "gb200-node",
		GPUs:     []host.GPU{{Index: 0, UUID: "GPU-0"}, {Index: 1, UUID: "GPU-1"}, {Index: 2, UUID: "GPU-2"}, {Index: 3, UUID: "GPU-3"}},
	}

	if _, err := Run(context.Background(), Options{
		Suite:      dcgmCompiled,
		Engine:     eng,
		Inventory:  inv,
		GPUDevices: "2,3",
		OutputDir:  filepath.Join(t.TempDir(), "dcgm-sub"),
	}); err == nil {
		t.Fatalf("expected dcgm-level4 on partial GPU subset to be rejected without --force")
	}

	// 4. Required skipped stage must yield Failed (never Passed).
	if got := computeOverallStatus(context.Background(), []StageResult{
		{Name: "a", State: StatePassed},
		{Name: "b", State: StateSkipped},
	}); got != "Failed" {
		t.Fatalf("computeOverallStatus(required skipped) = %q, want Failed", got)
	}
}
