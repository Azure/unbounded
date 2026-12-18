// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package report

import (
	"os"
	"strings"
	"testing"
	"time"

	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/cmd/certify/internal/runner"
	"github.com/Azure/unbounded/cmd/certify/internal/suite"
)

func TestRenderAndWriteMarkdownReport(t *testing.T) {
	t.Parallel()

	start := time.Date(2026, 12, 17, 20, 0, 0, 0, time.UTC)
	end := start.Add(8*time.Minute + 12*time.Second)

	summary := &runner.Summary{
		RunID:        "certify-20261217-200000",
		Mode:         "single-node",
		SoakMode:     suite.SoakPresoak,
		SuiteName:    "unbounded-gpu-extended-v1",
		Source:       "embedded:gpu-extended",
		Hostname:     "gb200-test-01",
		Engine:       "ctr (k8s.io)",
		GPUType:      "gb200",
		ExpectedGPUs: 4,
		GPUDevices:   "all",
		Status:       "Passed",
		StartedAt:    start,
		FinishedAt:   &end,
		OutputDir:    t.TempDir(),
		GPUs: []host.GPU{
			{Index: 0, UUID: "GPU-0", Name: "NVIDIA GB200", Driver: "580.95.05", MemTotMiB: 189471},
		},
		Stages: []runner.StageResult{
			{Name: "r01-hardware-preflight", State: runner.StatePassed, Reason: "DeclaredInventoryMatched", DurationSecs: 1.4},
			{Name: "r07-gpu-gemm-bf16", State: runner.StatePassed, Reason: "GemmPassed", DurationSecs: 40.0, Measurements: map[string]any{"bf16MinimumTflops": 1410.5}},
			{Name: "r11-nccl-nvlink", State: runner.StatePassed, Reason: "SelectedCollectivesPassed", DurationSecs: 73.0, Measurements: map[string]any{"peakBusBandwidthGBps": 76.5}},
			{Name: "r12-nccl-backend", State: runner.StatePassed, Reason: "SelectedCollectivesPassed", DurationSecs: 20.9},
			{Name: "r06-gpu-health", State: runner.StatePassed, Reason: "DeclaredGPUHealthChecked", DurationSecs: 1.6},
			{Name: "r13-cpu-stream", State: runner.StatePassed, Reason: "StreamPassed", DurationSecs: 11.5},
		},
	}

	path, err := WriteMarkdown(summary.OutputDir, summary)
	if err != nil {
		t.Fatalf("WriteMarkdown() error = %v", err)
	}

	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read report.md: %v", err)
	}

	md := string(raw)

	for _, want := range []string{
		"# Single-Node GPU Pre-Certification Report",
		"## Executive Summary",
		"## Category Rollup",
		"### GPU Hardware - Inventory & Runtime Delivery",
		"### GPU Hardware - Compute & Memory",
		"### GPU Hardware - Intra-Node Interconnect",
		"### Networking & Backend Transport",
		"### GPU Hardware - Burn-In, Health & Telemetry",
		"### CPU / Host",
		"### Provider Storage & Model Workloads",
		"### Multi-Node GPU Fabric & Cluster Integrations",
		"`r11-nccl-nvlink`",
		"peakBusBandwidthGBps=76.5",
	} {
		if !strings.Contains(md, want) {
			t.Fatalf("report.md missing %q", want)
		}
	}
}
