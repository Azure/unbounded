// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package report renders single-node GPU pre-certification results into a
// structured Markdown report grouped by the AKS certification report
// categories (GPU Hardware, Networking & Backend, CPU / Host, Provider Storage,
// and Multi-Node / Cluster Scope).
package report

import (
	"cmp"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/Azure/unbounded/cmd/certify/internal/runner"
)

// CategoryID identifies a canonical AKS certification report category.
type CategoryID string

const (
	CatGPUInventory    CategoryID = "gpu-inventory"
	CatGPUComputeMem   CategoryID = "gpu-compute-memory"
	CatGPUInterconnect CategoryID = "gpu-interconnect"
	CatNetworking      CategoryID = "networking"
	CatGPUBurnHealth   CategoryID = "gpu-burn-health"
	CatCPUHost         CategoryID = "cpu-host"
	CatProviderStorage CategoryID = "provider-storage"
)

type categorySpec struct {
	id          CategoryID
	title       string
	description string
	notRunNote  string
}

var categories = []categorySpec{
	{
		id:          CatGPUInventory,
		title:       "GPU Hardware - Inventory & Runtime Delivery",
		description: "GPU count, SKU identity, driver consistency, single-device isolation, and MPI/CUDA runtime delivery.",
		notRunNote:  "Not included in this suite.",
	},
	{
		id:          CatGPUComputeMem,
		title:       "GPU Hardware - Compute & Memory",
		description: "BF16/FP8 TensorCore GEMM throughput and correctness, softmax determinism, and dedicated HBM write/read integrity.",
		notRunNote:  "Not included in this suite.",
	},
	{
		id:          CatGPUInterconnect,
		title:       "GPU Hardware - Intra-Node Interconnect",
		description: "NVBandwidth (H2D/D2H/D2D) and local intra-node NVLink NCCL collective sweeps with correctness validation.",
		notRunNote:  "Not included in this suite.",
	},
	{
		id:          CatNetworking,
		title:       "Networking & Backend Transport",
		description: "Non-P2P backend transport collectives (Socket/IB) and loopback transport verification.",
		notRunNote:  "Not included in this suite.",
	},
	{
		id:          CatGPUBurnHealth,
		title:       "GPU Hardware - Burn-In, Health & Telemetry",
		description: "ECC, NVLink/C2C link health, kernel Xid checks, DCGM telemetry/Level 4 stress, and sustained power/thermal burn.",
		notRunNote:  "Long-running burn-in soaks skipped in presoak mode (pass `--soak full` to enable `r15-gpu-burn`, `dcgm-level4`, and `cutlass-gemm`).",
	},
	{
		id:          CatCPUHost,
		title:       "CPU / Host",
		description: "Host CPU/NUMA memory bandwidth (STREAM) and host memory validation.",
		notRunNote:  "Not included in this suite.",
	},
	{
		id:          CatProviderStorage,
		title:       "Provider Storage & Model Workloads",
		description: "Node-local NVMe scratch throughput/contract (`fio`), vLLM serving, and training burn-in.",
		notRunNote:  "Not run (storage and model stages require `--enable certification-storage`).",
	},
}

// CategoryForStage maps a certification stage name to its AKS certification
// report category.
func CategoryForStage(stageName string) CategoryID {
	switch stageName {
	case "gpu-inventory", "r01-hardware-preflight", "r02-gpu-identity",
		"r03-gpu-identity-mpi", "r04-gpu-full-node", "r05-gpu-full-node-mpi",
		"r16-gpu-one-device":
		return CatGPUInventory
	case "r07-gpu-gemm-bf16", "r08-gpu-gemm-fp8", "r09-softmax-determinism",
		"r21-hbm-correctness", "cutlass-gemm":
		return CatGPUComputeMem
	case "r10-nvbandwidth", "r11-nccl-nvlink", "nccl-quick-all-reduce",
		"nccl-all-reduce", "nccl-all-gather", "nccl-alltoall",
		"readiness-nccl-all-gather", "readiness-nccl-all-to-all":
		return CatGPUInterconnect
	case "r12-nccl-backend", "nccl-loopback", "fabric-link-check":
		return CatNetworking
	case "r06-gpu-health", "r15-gpu-burn", "r18-dcgm-telemetry",
		"dcgm-level4", "readiness-dcgm-level4":
		return CatGPUBurnHealth
	case "r13-cpu-stream":
		return CatCPUHost
	case "r14-fio-storage", "r17-scratch-contract", "r19-qwen38-flash-vllm",
		"r20-deepseek-v41-flash-vllm", "nemotron5-8b", "readiness-nemotron-5-8b":
		return CatProviderStorage
	default:
		return CatGPUInventory
	}
}

// RenderMarkdown formats s as a GitHub-flavored Markdown certification report
// grouped by the AKS certification report categories.
func RenderMarkdown(s *runner.Summary) string {
	var b strings.Builder

	b.WriteString("# Single-Node GPU Pre-Certification Report\n\n")

	totalDur := "-"
	if s.FinishedAt != nil {
		totalDur = formatDuration(s.FinishedAt.Sub(s.StartedAt))
	}

	gpuDesc := fmt.Sprintf("%s (%d selected)", cmp.Or(s.GPUDevices, "all"), len(s.GPUs))
	if s.GPUType != "" {
		gpuDesc = fmt.Sprintf("`%s` (%d expected, devices `%s`)", s.GPUType, s.ExpectedGPUs, cmp.Or(s.GPUDevices, "all"))
	}

	verdict := strings.ToUpper(cmp.Or(s.Status, "Unknown"))
	if s.Partial {
		verdict += " (Partial - selected stages only)"
	}

	b.WriteString("## Executive Summary\n\n")
	b.WriteString("| Field | Value |\n")
	b.WriteString("| --- | --- |\n")
	fmt.Fprintf(&b, "| **Overall Verdict** | **%s** |\n", verdict)
	fmt.Fprintf(&b, "| **Run ID** | `%s` |\n", s.RunID)
	fmt.Fprintf(&b, "| **Suite** | `%s` (`%s`) |\n", s.SuiteName, s.Source)

	if len(s.StageFilter) > 0 {
		fmt.Fprintf(&b, "| **Stage Filter** | `%s` |\n", strings.Join(s.StageFilter, ", "))
	}

	fmt.Fprintf(&b, "| **Scope** | Single-Node GPU Pre-Certification (`%s`) |\n", cmp.Or(s.SoakMode, "presoak"))
	fmt.Fprintf(&b, "| **Host** | `%s` |\n", s.Hostname)
	fmt.Fprintf(&b, "| **GPU Hardware** | %s |\n", gpuDesc)
	fmt.Fprintf(&b, "| **Container Engine** | `%s` |\n", s.Engine)
	fmt.Fprintf(&b, "| **Started (UTC)** | `%s` |\n", s.StartedAt.UTC().Format(time.RFC3339))

	if s.FinishedAt != nil {
		fmt.Fprintf(&b, "| **Finished (UTC)** | `%s` (%s) |\n", s.FinishedAt.UTC().Format(time.RFC3339), totalDur)
	}

	fmt.Fprintf(&b, "| **Artifacts Directory** | `%s` |\n\n", s.OutputDir)

	if len(s.GPUs) > 0 {
		b.WriteString("### Detected GPU Hardware\n\n")
		b.WriteString("| Index | Model | UUID | Driver | Total VRAM |\n")
		b.WriteString("| --- | --- | --- | --- | --- |\n")

		for _, g := range s.GPUs {
			fmt.Fprintf(&b, "| %d | %s | `%s` | `%s` | %d MiB |\n", g.Index, g.Name, g.UUID, g.Driver, g.MemTotMiB)
		}

		b.WriteString("\n")
	}

	byCat := make(map[CategoryID][]runner.StageResult, len(categories))

	for _, st := range s.Stages {
		cat := CategoryForStage(st.Name)
		byCat[cat] = append(byCat[cat], st)
	}

	// Category rollup table matching AKS certification report sections.
	b.WriteString("## Category Rollup\n\n")
	b.WriteString("| Category | Passed | Failed / Error | Skipped | Status |\n")
	b.WriteString("| --- | ---: | ---: | ---: | --- |\n")

	for _, cat := range categories {
		stages := byCat[cat.id]
		if len(stages) == 0 {
			fmt.Fprintf(&b, "| %s | 0 | 0 | 0 | Not Run |\n", cat.title)

			continue
		}

		passed, failed, skipped := countStates(stages)
		status := "PASS"

		switch {
		case failed > 0:
			status = "FAIL"
		case passed == 0 && skipped > 0:
			status = "SKIPPED"
		case passed+failed+skipped < len(stages):
			status = "RUNNING"
		}

		fmt.Fprintf(&b, "| %s | %d | %d | %d | **%s** |\n", cat.title, passed, failed, skipped, status)
	}

	b.WriteString("| Multi-Node GPU Fabric & Cluster Integrations | - | - | - | Out of Scope (Single-Node) |\n\n")

	// Detailed per-category sections.
	b.WriteString("## Detailed Results by Category\n\n")

	for _, cat := range categories {
		fmt.Fprintf(&b, "### %s\n\n", cat.title)
		fmt.Fprintf(&b, "%s\n\n", cat.description)

		stages := byCat[cat.id]
		if len(stages) == 0 {
			fmt.Fprintf(&b, "_%s_\n\n", cat.notRunNote)

			continue
		}

		b.WriteString("| Stage | Status | Duration | Reason | Key Measurements |\n")
		b.WriteString("| --- | --- | ---: | --- | --- |\n")

		for _, st := range stages {
			dur := formatDuration(time.Duration(st.DurationSecs * float64(time.Second)))
			if st.DurationSecs <= 0 {
				dur = "-"
			}

			fmt.Fprintf(&b, "| `%s` | %s | %s | %s | %s |\n",
				st.Name,
				markdownState(st.State),
				dur,
				escapeCell(cmp.Or(st.Reason, "-")),
				escapeCell(compactMeasurements(st.Measurements)),
			)
		}

		b.WriteString("\n")

		// Surface failed assertions explicitly under the relevant category.
		failedAny := false

		for _, st := range stages {
			for _, a := range st.Assertions {
				if !a.Passed {
					fmt.Fprintf(&b, "- **Assertion failed** in `%s` (`%s` on `%s`): %s\n", st.Name, a.Name, a.Metric, a.Message)

					failedAny = true
				}
			}
		}

		if failedAny {
			b.WriteString("\n")
		}
	}

	b.WriteString("### Multi-Node GPU Fabric & Cluster Integrations\n\n")
	b.WriteString("_Out of scope for single-node pre-certification (`certify`). Cross-node RDMA/IMEX fabric qualification (`gpu-fabric.yaml`), Kubernetes Pod networking/isolation, and cluster/ACR integrations are validated after node admission._\n")

	return b.String()
}

// WriteMarkdown atomically writes report.md inside dir and returns its path.
func WriteMarkdown(dir string, s *runner.Summary) (string, error) {
	content := RenderMarkdown(s)
	tmp := filepath.Join(dir, ".report.md.tmp")
	dst := filepath.Join(dir, "report.md")

	if err := os.WriteFile(tmp, []byte(content), 0o644); err != nil {
		return "", fmt.Errorf("write %s: %w", tmp, err)
	}

	if err := os.Rename(tmp, dst); err != nil {
		return "", fmt.Errorf("rename %s -> %s: %w", tmp, dst, err)
	}

	return dst, nil
}

func countStates(stages []runner.StageResult) (passed, failed, skipped int) {
	for _, st := range stages {
		switch st.State {
		case runner.StatePassed:
			passed++
		case runner.StateFailed, runner.StateError:
			failed++
		case runner.StateSkipped:
			skipped++
		}
	}

	return passed, failed, skipped
}

func markdownState(st runner.StageState) string {
	switch st {
	case runner.StatePassed:
		return "PASS"
	case runner.StateFailed:
		return "**FAIL**"
	case runner.StateError:
		return "**ERROR**"
	case runner.StateSkipped:
		return "SKIP"
	default:
		return string(st)
	}
}

func compactMeasurements(m map[string]any) string {
	if len(m) == 0 {
		return "-"
	}

	var parts []string

	for _, k := range slices.Sorted(maps.Keys(m)) {
		if k == "scriptResult" || k == "visibleDevices" || k == "coveredDevices" || k == "ncclExitCode" {
			continue
		}

		parts = append(parts, fmt.Sprintf("%s=%v", k, m[k]))
	}

	if len(parts) == 0 {
		return "-"
	}

	return strings.Join(parts, ", ")
}

func escapeCell(s string) string {
	s = strings.ReplaceAll(s, "|", "\\|")
	s = strings.ReplaceAll(s, "\n", " ")

	return s
}

func formatDuration(d time.Duration) string {
	if d < 0 {
		return "-"
	}

	if d < time.Minute {
		return fmt.Sprintf("%.1fs", d.Seconds())
	}

	d = d.Round(time.Second)
	h := int(d / time.Hour)
	m := int((d % time.Hour) / time.Minute)
	s := int((d % time.Minute) / time.Second)

	if h > 0 {
		return fmt.Sprintf("%dh%02dm", h, m)
	}

	return fmt.Sprintf("%dm%02ds", m, s)
}
