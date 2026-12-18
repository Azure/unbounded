// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package suite

import (
	"strings"
	"testing"
)

func TestLoadAllEmbeddedSuites(t *testing.T) {
	t.Parallel()

	cases := []struct {
		name       string
		enable     []string
		wantStages int
	}{
		{name: "gpu-recurring", wantStages: 2},
		{name: "gpu-burnin", wantStages: 7},
		{name: "gpu-burnin", enable: []string{"certification-storage"}, wantStages: 8},
		{name: "gpu-fabric", wantStages: 2},
		{name: "gpu-extended", wantStages: 20},
		{name: "gpu-extended", enable: []string{"certification-storage"}, wantStages: 25},
	}

	for _, tc := range cases {
		compiled, err := Load(tc.name, LoadOptions{Enable: tc.enable})
		if err != nil {
			t.Fatalf("Load(%q, enable=%v) error = %v", tc.name, tc.enable, err)
		}

		if len(compiled.Stages) != tc.wantStages {
			t.Fatalf("Load(%q, enable=%v) stages = %d, want %d", tc.name, tc.enable, len(compiled.Stages), tc.wantStages)
		}
	}
}

func TestRegistryAndRuntimeOverrides(t *testing.T) {
	t.Parallel()

	compiled, err := Load("gpu-burnin", LoadOptions{
		Registry:    "myacr.azurecr.io/mirror",
		Runtimes:    []string{"dcgm=custom.io/dcgm@sha256:1111"},
		StageFilter: []string{"gpu-inventory,dcgm-level4"},
	})
	if err != nil {
		t.Fatalf("Load() error = %v", err)
	}

	if len(compiled.Stages) != 2 {
		t.Fatalf("expected 2 filtered stages, got %d", len(compiled.Stages))
	}

	if !strings.HasPrefix(compiled.Stages[0].Image, "myacr.azurecr.io/mirror/nvidia/pytorch@sha256:") {
		t.Fatalf("unexpected rewritten pytorch image: %s", compiled.Stages[0].Image)
	}

	if compiled.Stages[1].Image != "custom.io/dcgm@sha256:1111" {
		t.Fatalf("unexpected overridden dcgm image: %s", compiled.Stages[1].Image)
	}
}

func TestGPUTypeProfileAndSingleNodeScope(t *testing.T) {
	t.Parallel()

	gb200, err := Load("gpu-burnin", LoadOptions{
		GPUType:      "gb200",
		ProductRegex: "GB200",
		GPUs:         4,
		GPUsSet:      true,
	})
	if err != nil {
		t.Fatalf("Load(gpu-burnin, gb200/4) error = %v", err)
	}

	if !gb200.IsSingleNode() || gb200.ExpectedGPUs != 4 || gb200.GPUType != "gb200" {
		t.Fatalf("unexpected gb200 compiled metadata: %+v", gb200)
	}

	if gb200.Stages[0].GPUs != 4 || gb200.Stages[0].Env["EXPECTED_GPU_PRODUCT_REGEX"] != "GB200" {
		t.Fatalf("expected stage 0 to pin 4 GB200 GPUs, got gpus=%d env=%v", gb200.Stages[0].GPUs, gb200.Stages[0].Env)
	}

	fabric, err := Load("gpu-fabric", LoadOptions{})
	if err != nil {
		t.Fatalf("Load(gpu-fabric) error = %v", err)
	}

	if fabric.IsSingleNode() {
		t.Fatalf("expected gpu-fabric to be marked multi-node (participants=%d)", fabric.Participants)
	}
}

func TestExtendedSuiteAdaptsCleanlyTo4xGB200(t *testing.T) {
	t.Parallel()

	ext, err := Load("gpu-extended", LoadOptions{
		GPUType:      "gb200",
		ProductRegex: "GB200",
		GPUs:         4,
		GPUsSet:      true,
	})
	if err != nil {
		t.Fatalf("Load(gpu-extended, gb200/4) error = %v", err)
	}

	if len(ext.Stages) != 20 {
		t.Fatalf("expected 20 non-storage stages, got %d", len(ext.Stages))
	}

	byName := make(map[string]CompiledStage, len(ext.Stages))
	for _, st := range ext.Stages {
		byName[st.Name] = st

		if st.Name == "r16-gpu-one-device" {
			if st.GPUs != 1 {
				t.Fatalf("r16-gpu-one-device gpus = %d, want 1", st.GPUs)
			}
		} else if st.GPUs != 4 {
			t.Fatalf("stage %s gpus = %d, want 4", st.Name, st.GPUs)
		}

		if rx, ok := st.Env["EXPECTED_GPU_PRODUCT_REGEX"]; ok && rx != "GB200" {
			t.Fatalf("stage %s EXPECTED_GPU_PRODUCT_REGEX = %q, want GB200", st.Name, rx)
		}

		if cnt, ok := st.Env["EXPECTED_GPU_COUNT"]; ok && cnt != "4" {
			t.Fatalf("stage %s EXPECTED_GPU_COUNT = %q, want 4", st.Name, cnt)
		}

		if devs, ok := st.Env["GPU_DEVICES"]; ok && devs != "0,1,2,3" {
			t.Fatalf("stage %s GPU_DEVICES = %q, want 0,1,2,3", st.Name, devs)
		}

		if idxs, ok := st.Env["EXPECTED_GPU_INDICES_JSON"]; ok && idxs != "[0,1,2,3]" {
			t.Fatalf("stage %s EXPECTED_GPU_INDICES_JSON = %q, want [0,1,2,3]", st.Name, idxs)
		}
	}

	if got := byName["r13-cpu-stream"].Env["EXPECTED_ONLINE_CPU_COUNT"]; got != "144" {
		t.Fatalf("r13-cpu-stream EXPECTED_ONLINE_CPU_COUNT = %q, want 144", got)
	}

	if hw := byName["r01-hardware-preflight"].Env["EXPECTED_HARDWARE_JSON"]; strings.Contains(hw, "^NVIDIA B200$") || !strings.Contains(hw, `"count":4`) || !strings.Contains(hw, `"product_regex":".*GB200.*"`) {
		t.Fatalf("r01-hardware-preflight EXPECTED_HARDWARE_JSON not adapted to 4x GB200: %s", hw)
	}

	// Full NVL72 gb200 keeps all 18 NVLinks and full NV18 thresholds (385.4 / 641.08 GB/s);
	// single-tray NV2 is explicitly opted into via gb200-single-tray.
	if links := byName["r06-gpu-health"].Env["HEALTH_LINKS_JSON"]; strings.Contains(links, `"4":`) || !strings.Contains(links, `"c2c":`) || !strings.Contains(links, "17") {
		t.Fatalf("full gb200 r06-gpu-health HEALTH_LINKS_JSON should keep 18 NVLinks + Grace C2C: %s", links)
	}

	stExt, err := Load("gpu-extended", LoadOptions{
		GPUType:      "gb200-single-tray",
		ProductRegex: ".*GB200.*",
		GPUs:         4,
		GPUsSet:      true,
	})
	if err != nil {
		t.Fatalf("Load(gb200-single-tray) error = %v", err)
	}

	for _, st := range stExt.Stages {
		if st.Name == "r06-gpu-health" {
			if links := st.Env["HEALTH_LINKS_JSON"]; !strings.Contains(links, `"links":[0,1]`) {
				t.Fatalf("gb200-single-tray r06 HEALTH_LINKS_JSON should expect NV2 [0,1]: %s", links)
			}
		}

		if st.Name == "r11-nccl-nvlink" {
			for _, a := range st.Assertions {
				if a.Metric == "ncclNvlink32GiBGbps" && a.Expected != 60.0 {
					t.Fatalf("gb200-single-tray r11 32GiB floor = %v, want 60.0", a.Expected)
				}
			}
		}
	}

	if r12 := byName["r12-nccl-backend"]; r12.Env["NCCL_BACKEND"] != "Socket" || r12.Env["NCCL_SOCKET_INTERFACE"] != "lo" || r12.Env["NCCL_IB_HCAS"] != "" {
		t.Fatalf("r12-nccl-backend not adapted cleanly for GB200: %+v", r12.Env)
	}

	// Verify GPU-count assertion on r21 scaled to [4, 4] while metric-family count on r18 stayed [8, 8].
	for _, a := range byName["r21-hbm-correctness"].Assertions {
		if a.Metric == "hbmGpuCount" && (a.Minimum != 4 || a.Maximum != 4) {
			t.Fatalf("r21 hbmGpuCount assertion = %+v, want [4, 4]", a)
		}
	}

	for _, a := range byName["r18-dcgm-telemetry"].Assertions {
		if a.Metric == "completeMetricFamilies" {
			minRat, _ := toRat(a.Minimum)
			maxRat, _ := toRat(a.Maximum)

			if minRat.Num().Int64() != 8 || maxRat.Num().Int64() != 8 {
				t.Fatalf("r18 completeMetricFamilies should stay [8, 8], got %+v", a)
			}
		}
	}
}

func TestSoakModesPresoakVsFull(t *testing.T) {
	t.Parallel()

	presoak, err := Load("gpu-extended", LoadOptions{
		GPUType:      "gb200",
		ProductRegex: ".*GB200.*",
		SoakMode:     SoakPresoak,
		GPUs:         4,
		GPUsSet:      true,
	})
	if err != nil {
		t.Fatalf("Load(presoak) error = %v", err)
	}

	if len(presoak.Stages) != 18 {
		t.Fatalf("expected 18 presoak stages (excluding r15-gpu-burn & readiness-dcgm-level4), got %d", len(presoak.Stages))
	}

	for _, st := range presoak.Stages {
		if IsThermalSoakStage(st.Name) {
			t.Fatalf("thermal soak stage %q should be excluded in presoak mode", st.Name)
		}

		if st.Name == "r11-nccl-nvlink" && (st.Env["ITERATIONS"] != "3" || st.Env["NCCL_TEST_ITERATIONS"] != "15") {
			t.Fatalf("expected sustained iterations on r11-nccl-nvlink, got %v", st.Env)
		}
	}

	full, err := Load("gpu-extended", LoadOptions{
		GPUType:      "gb200",
		ProductRegex: ".*GB200.*",
		SoakMode:     SoakFull,
		GPUs:         4,
		GPUsSet:      true,
	})
	if err != nil {
		t.Fatalf("Load(full) error = %v", err)
	}

	if len(full.Stages) != 20 {
		t.Fatalf("expected 20 full stages (including r15-gpu-burn & readiness-dcgm-level4), got %d", len(full.Stages))
	}

	if _, err := Load("gpu-extended", LoadOptions{Enable: []string{"nonexistent-req"}}); err == nil {
		t.Fatalf("expected unknown --enable requirement to fail")
	}

	if _, err := Load("gpu-extended", LoadOptions{SoakMode: SoakPresoak, StageFilter: []string{"r15-gpu-burn"}}); err == nil {
		t.Fatalf("expected --stage r15-gpu-burn under --soak presoak to fail with hint")
	}
}

func TestEvaluateAssertions(t *testing.T) {
	t.Parallel()

	meas, err := ParseMeasurements([]byte(`{"scriptResult":"Pass","eccUncorrectableCount":0,"peakBusBandwidthGBps":655.4,"healthy":true}`))
	if err != nil {
		t.Fatalf("ParseMeasurements() error = %v", err)
	}

	results := EvaluateAssertions([]AssertionConfig{
		{Name: "pass", Metric: "scriptResult", Operator: "StatusEquals", Expected: "Pass"},
		{Name: "ecc", Metric: "eccUncorrectableCount", Operator: "Maximum", Expected: 0},
		{Name: "bw", Metric: "peakBusBandwidthGBps", Operator: "Minimum", Expected: 500},
		{Name: "range", Metric: "peakBusBandwidthGBps", Operator: "Range", Minimum: 600, Maximum: 700},
		{Name: "bool", Metric: "healthy", Operator: "BooleanEquals", Expected: true},
		{Name: "fail-min", Metric: "peakBusBandwidthGBps", Operator: "Minimum", Expected: 900},
	}, meas)

	for i := range 5 {
		if !results[i].Passed {
			t.Fatalf("assertion %q unexpectedly failed: %s", results[i].Name, results[i].Message)
		}
	}

	if results[5].Passed {
		t.Fatalf("expected assertion %q to fail", results[5].Name)
	}
}
