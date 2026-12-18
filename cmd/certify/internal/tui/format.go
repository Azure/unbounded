// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"cmp"
	"fmt"
	"io"
	"maps"
	"slices"
	"strings"
	"time"

	"github.com/fatih/color"

	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/cmd/certify/internal/runner"
)

// PlainReporter prints clean structured progress lines for --no-tui / non-TTY runs.
type PlainReporter struct {
	out     io.Writer
	verbose bool
}

// NewPlainReporter creates a non-interactive line reporter.
func NewPlainReporter(out io.Writer, verbose bool) *PlainReporter {
	return &PlainReporter{out: out, verbose: verbose}
}

// HandleEvent formats runner events for standard output.
func (p *PlainReporter) HandleEvent(ev runner.Event) {
	ts := time.Now().Format("15:04:05")

	switch ev.Kind {
	case runner.EventStageState:
		writeOut(p.out, fmt.Sprintf("[%s] %-24s %s\n", ts, ev.StageName, ev.State))
	case runner.EventLogLine:
		if p.verbose || strings.HasPrefix(ev.Line, "[certify]") {
			writeOut(p.out, fmt.Sprintf("[%s] %-24s %s\n", ts, ev.StageName, ev.Line))
		}
	case runner.EventStageDone:
		if ev.Result == nil {
			return
		}

		dur := formatDuration(time.Duration(ev.Result.DurationSecs * float64(time.Second)))
		writeOut(p.out, fmt.Sprintf("[%s] %-24s %-7s (%s) %s\n",
			ts, ev.Result.Name, ev.Result.State, dur, stageHeadline(*ev.Result)))
	}
}

// RenderSummary prints a concise final certification scorecard for both TUI
// post-run output and `certify status <output-dir>`.
func RenderSummary(out io.Writer, s *runner.Summary) {
	var b strings.Builder

	b.WriteString("\n")
	fmt.Fprintf(&b, "=== Single-Node GPU Pre-Certification Summary: %s ===\n", s.SuiteName)
	fmt.Fprintf(&b, "Run ID:     %s\n", s.RunID)
	fmt.Fprintf(&b, "Host:       %s\n", s.Hostname)
	fmt.Fprintf(&b, "Engine:     %s\n", s.Engine)

	gpuSpec := fmt.Sprintf("%s (%d selected)", s.GPUDevices, len(s.GPUs))
	if s.GPUType != "" {
		gpuSpec = fmt.Sprintf("%s, expected=%d, devices=%s (%d selected)", s.GPUType, s.ExpectedGPUs, s.GPUDevices, len(s.GPUs))
	}

	fmt.Fprintf(&b, "Hardware:   %s\n", gpuSpec)

	if s.SoakMode != "" {
		fmt.Fprintf(&b, "Soak Mode:  %s\n", s.SoakMode)
	}

	statusStr := colorStatus(s.Status)
	if s.Partial {
		statusStr += " (partial - selected stages only)"
	}

	fmt.Fprintf(&b, "Status:     %s\n", statusStr)
	fmt.Fprintf(&b, "Artifacts:  %s\n\n", s.OutputDir)
	fmt.Fprintf(&b, "%-24s %-8s %-8s %s\n", "STAGE", "STATE", "TIME", "RESULT")
	b.WriteString(strings.Repeat("-", 92) + "\n")

	for _, st := range s.Stages {
		dur := stageDuration(st)
		fmt.Fprintf(&b, "%-24s %-8s %-8s %s\n",
			truncate(st.Name, 24),
			st.State,
			dur,
			stageHeadline(st),
		)

		for _, a := range st.Assertions {
			if !a.Passed {
				fmt.Fprintf(&b, "   check failed: %s (%s): %s\n", a.Name, a.Metric, a.Message)
			}
		}
	}

	b.WriteString("\n")
	writeOut(out, b.String())
}

type formattedMetric struct {
	label string
	value string
}

func formatMeasurements(m map[string]any) []formattedMetric {
	type spec struct {
		key   string
		label string
		unit  string
	}

	ordered := []spec{
		{"gpuArchitecture", "GPU Architecture", ""},
		{"observedGPUCount", "Observed GPUs", ""},
		{"coveredGPUCount", "Covered GPUs", ""},
		{"eccUncorrectableCount", "Uncorrectable ECC", ""},
		{"testCount", "DCGM Tests Run", ""},
		{"failedTestCount", "DCGM Failed Tests", ""},
		{"minAchievedTflops", "Min GEMM Throughput", " TFLOP/s"},
		{"maxAchievedTflops", "Max GEMM Throughput", " TFLOP/s"},
		{"bf16MinimumTflops", "Min BF16 GEMM", " TFLOP/s"},
		{"fp8MinimumTflops", "Min FP8 GEMM", " TFLOP/s"},
		{"softmaxErrors", "Softmax Errors", ""},
		{"xidEvents", "Xid Events", ""},
		{"eccUncorrectableDelta", "Uncorrectable ECC Delta", ""},
		{"failedGPUCount", "Failed GPUs", ""},
		{"collective", "Collective", ""},
		{"peakBusBandwidthGBps", "Peak Bus Bandwidth", " GB/s"},
		{"minimumBusBandwidthGBps", "Min Bus Bandwidth", " GB/s"},
		{"ncclNvlink32MiBGbps", "NVLink 32 MiB BusBW", " GB/s"},
		{"ncclNvlink32GiBGbps", "NVLink 32 GiB BusBW", " GB/s"},
		{"ncclBackend32MiBGbps", "Backend 32 MiB BusBW", " GB/s"},
		{"ncclBackendLargePayloadGbps", "Backend Large BusBW", " GB/s"},
		{"cpuStreamMinimumMBps", "Min CPU STREAM", " MB/s"},
		{"wrongCount", "Incorrect Values", ""},
		{"tokensPerSecond", "Training Throughput", " tok/s"},
		{"nonFiniteGradientCount", "Non-Finite Gradients", ""},
	}

	seen := make(map[string]bool)

	var out []formattedMetric

	for _, sp := range ordered {
		if v, ok := m[sp.key]; ok {
			seen[sp.key] = true
			out = append(out, formattedMetric{label: sp.label, value: fmt.Sprintf("%v%s", v, sp.unit)})
		}
	}

	for _, k := range slices.Sorted(maps.Keys(m)) {
		if seen[k] || k == "visibleDevices" || k == "coveredDevices" || k == "scriptResult" || k == "ncclExitCode" {
			continue
		}

		out = append(out, formattedMetric{label: k, value: fmt.Sprintf("%v", m[k])})
	}

	return out
}

func stageHeadline(st runner.StageResult) string {
	if st.State == runner.StateFailed || st.State == runner.StateError {
		return cmp.Or(st.Reason, string(st.State))
	}

	if st.State == runner.StatePending || st.State == runner.StateSkipped {
		return cmp.Or(st.Reason, "-")
	}

	m := st.Measurements
	switch {
	case m["peakBusBandwidthGBps"] != nil:
		return fmt.Sprintf("peak %v GB/s (min %v GB/s, wrong=%v)", m["peakBusBandwidthGBps"], m["minimumBusBandwidthGBps"], m["wrongCount"])
	case m["minAchievedTflops"] != nil:
		return fmt.Sprintf("min %v / max %v TFLOP/s (%v failed)", m["minAchievedTflops"], m["maxAchievedTflops"], m["failedGPUCount"])
	case m["eccUncorrectableCount"] != nil:
		return fmt.Sprintf("%v GPUs (%v), %v ECC errors", m["observedGPUCount"], m["gpuArchitecture"], m["eccUncorrectableCount"])
	case m["testCount"] != nil:
		return fmt.Sprintf("%v DCGM tests passed (%v GPUs)", m["testCount"], m["coveredGPUCount"])
	default:
		return cmp.Or(st.Reason, string(st.State))
	}
}

func stageDescription(name string) string {
	switch name {
	case "gpu-inventory":
		return "Verifies visible GPU count, SKU model, driver consistency, and zero uncorrectable ECC errors."
	case "dcgm-level4", "readiness-dcgm-level4":
		return "Runs NVIDIA DCGM Level 4 stress diagnostics (memory, power, thermal, PCIe, and NVLink)."
	case "cutlass-gemm":
		return "Sustained concurrent per-GPU GEMM compute soak checking for thermal/clock throttling."
	case "nccl-quick-all-reduce":
		return "Quick intra-node NVLink all-reduce sanity check (8 B to 256 MiB) with data validation."
	case "nccl-all-reduce":
		return "Full intra-node NVLink all-reduce bandwidth sweep (8 B to 16 GiB) with correctness check."
	case "nccl-all-gather", "readiness-nccl-all-gather":
		return "Full intra-node NVLink all-gather bandwidth sweep (8 B to 16 GiB)."
	case "nccl-alltoall", "readiness-nccl-all-to-all":
		return "Full intra-node NVLink all-to-all (MoE expert-parallel pattern) sweep (8 B to 16 GiB)."
	case "nccl-loopback":
		return "Host/PCIe/socket fallback path check with NVLink P2P and shared memory disabled."
	case "nemotron5-8b", "readiness-nemotron-5-8b":
		return "End-to-end Nemotron-5 8B training burn-in verifying throughput and finite gradients."
	case "r01-hardware-preflight":
		return "Snapshots GPU, CPU/NUMA, and host memory inventory against the target hardware profile."
	case "r02-gpu-identity":
		return "Verifies GPU count, SKU identity, and driver consistency across visible devices."
	case "r03-gpu-identity-mpi":
		return "Validates per-rank GPU identity delivery under MPI multi-process launch."
	case "r04-gpu-full-node":
		return "Exercises full-node CUDA allocation and compute sanity across all selected GPUs."
	case "r05-gpu-full-node-mpi":
		return "Exercises full-node multi-rank MPI CUDA workload launch across all selected GPUs."
	case "r06-gpu-health":
		return "Audits ECC error counters, active NVLink and Grace C2C links, clocks, power, and kernel Xids."
	case "r07-gpu-gemm-bf16":
		return "Multi-iteration BF16 TensorCore GEMM throughput and numerical correctness check."
	case "r08-gpu-gemm-fp8":
		return "Multi-iteration FP8 TensorCore GEMM throughput and numerical correctness check."
	case "r09-softmax-determinism":
		return "Repeats GPU softmax kernels across iterations to detect bit-level nondeterminism or silent corruption."
	case "r10-nvbandwidth":
		return "Measures H2D, D2H, and peer D2D memcpy bandwidth and latency across every GPU pair."
	case "r11-nccl-nvlink":
		return "Sustained multi-iteration intra-node NVLink P2P all-reduce sweep (32 MiB and 32 GiB)."
	case "r12-nccl-backend":
		return "Sustained multi-iteration NCCL network/socket backend all-reduce sweep."
	case "r13-cpu-stream":
		return "Measures host CPU/NUMA memory bandwidth (Copy, Scale, Add, Triad) via STREAM."
	case "r15-gpu-burn":
		return "Long-running full-power multi-GPU compute burn with continuous thermal, power, ECC, and Xid monitoring."
	case "r16-gpu-one-device":
		return "Verifies single-GPU container isolation and CUDA initialization on one device."
	case "r18-dcgm-telemetry":
		return "Scrapes the node DCGM exporter endpoint and validates all 8 required GPU metric families."
	case "r21-hbm-correctness":
		return "Multi-iteration full-HBM write/readback pattern integrity sweep (~80% VRAM per GPU)."
	default:
		return ""
	}
}

func meaningfulLogLines(logs []string) []string {
	var out []string

	for _, raw := range logs {
		s := strings.TrimSpace(sanitizeLine(raw))
		if s == "" {
			continue
		}

		// Skip noisy ctr pull progress trees and wide nccl-tests numeric table rows.
		if strings.Contains(s, "├──") || strings.Contains(s, "└──") || strings.Contains(s, "+++") || strings.Contains(s, "----") {
			continue
		}

		if strings.HasPrefix(s, "#") && (strings.Contains(s, "out-of-place") || strings.Contains(s, "(elements)") || s == "#") {
			continue
		}

		// Skip pure numeric nccl-tests data rows (start with byte count + float/uint8)
		fields := strings.Fields(s)
		if len(fields) >= 5 && isDigits(fields[0]) && isDigits(fields[1]) {
			continue
		}

		out = append(out, s)
	}

	return out
}

func isDigits(s string) bool {
	if s == "" {
		return false
	}

	for _, r := range s {
		if r < '0' || r > '9' {
			return false
		}
	}

	return true
}

func wrapText(s string, maxW int) []string {
	if maxW <= 8 || len(s) <= maxW {
		return []string{s}
	}

	words := strings.Fields(s)

	var lines []string

	var cur strings.Builder

	for _, word := range words {
		if cur.Len() > 0 && cur.Len()+1+len(word) > maxW {
			lines = append(lines, cur.String())
			cur.Reset()
		}

		if cur.Len() > 0 {
			cur.WriteByte(' ')
		}

		cur.WriteString(word)
	}

	if cur.Len() > 0 {
		lines = append(lines, cur.String())
	}

	return lines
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

func writeBoxLine(b *strings.Builder, s string) {
	b.WriteString("\x1b[2K")
	b.WriteString(s)
	b.WriteString("\r\n")
}

func writeLastLine(b *strings.Builder, s string) {
	b.WriteString("\x1b[2K")
	b.WriteString(s)
}

func shortGPUName(name string) string {
	return strings.TrimSpace(strings.TrimPrefix(name, "NVIDIA "))
}

func shortProc(name string) string {
	if i := strings.Index(name, "::"); i > 0 {
		return name[:i]
	}

	return name
}

func colorStatus(status string) string {
	switch status {
	case "Passed":
		return color.New(color.Bold, color.FgGreen).Sprint("PASSED")
	case "Failed":
		return color.New(color.Bold, color.FgRed).Sprint("FAILED")
	case "Running":
		return color.New(color.Bold, color.FgCyan).Sprint("RUNNING")
	default:
		return color.New(color.Bold, color.FgYellow).Sprint(strings.ToUpper(status))
	}
}

func stateText(st runner.StageState) string {
	switch st {
	case runner.StatePassed:
		return color.New(color.Bold, color.FgGreen).Sprint("PASSED")
	case runner.StateFailed:
		return color.New(color.Bold, color.FgRed).Sprint("FAILED")
	case runner.StateError:
		return color.New(color.Bold, color.FgYellow).Sprint("ERROR")
	case runner.StateRunning, runner.StatePulling:
		return color.New(color.Bold, color.FgCyan).Sprint(strings.ToUpper(string(st)))
	default:
		return color.New(color.FgHiBlack).Sprint(strings.ToUpper(string(st)))
	}
}

func stateBadge(st runner.StageState, spinner string) string {
	switch st {
	case runner.StatePassed:
		return color.New(color.Bold, color.FgGreen).Sprint("PASS")
	case runner.StateFailed:
		return color.New(color.Bold, color.FgRed).Sprint("FAIL")
	case runner.StateError:
		return color.New(color.Bold, color.FgYellow).Sprint("ERR ")
	case runner.StateSkipped:
		return color.New(color.FgHiBlack).Sprint("SKIP")
	case runner.StatePulling:
		return color.New(color.Bold, color.FgMagenta).Sprint(spinner + "PUL")
	case runner.StateRunning:
		return color.New(color.Bold, color.FgCyan).Sprint(spinner + "RUN")
	default:
		return color.New(color.FgHiBlack).Sprint("WAIT")
	}
}

func isTerminalState(st runner.StageState) bool {
	return st == runner.StatePassed || st == runner.StateFailed || st == runner.StateError || st == runner.StateSkipped
}

func stageDuration(st runner.StageResult) string {
	if st.DurationSecs > 0 {
		return formatDuration(time.Duration(st.DurationSecs * float64(time.Second)))
	}

	if st.StartedAt != nil && !isTerminalState(st.State) {
		return formatDuration(time.Since(*st.StartedAt))
	}

	return "-"
}

func hostSummary(inv *host.Inventory) string {
	if inv == nil || inv.Hostname == "" {
		return "localhost"
	}

	return inv.Hostname
}

func gpuSummary(inv *host.Inventory, gpuType, devices string) string {
	label := gpuType
	if label == "" || strings.EqualFold(label, "auto") {
		if inv != nil && len(inv.GPUs) > 0 {
			label = shortGPUName(inv.GPUs[0].Name)
		} else {
			label = "GPU"
		}
	}

	if inv == nil || len(inv.GPUs) == 0 {
		return label
	}

	sel, err := inv.SelectedGPUs(devices)
	if err != nil || len(sel) == 0 {
		return fmt.Sprintf("%dx %s", len(inv.GPUs), label)
	}

	if len(sel) == len(inv.GPUs) {
		return fmt.Sprintf("%dx %s", len(sel), label)
	}

	return fmt.Sprintf("%d/%dx %s [%s]", len(sel), len(inv.GPUs), label, devices)
}

func shortImage(img string) string {
	if repo, digest, ok := strings.Cut(img, "@sha256:"); ok && len(digest) > 12 {
		return repo + "@sha256:" + digest[:12] + "..."
	}

	return img
}

func truncate(s string, maxLen int) string {
	if maxLen <= 3 {
		return s
	}

	r := []rune(s)
	if len(r) <= maxLen {
		return s
	}

	return string(r[:maxLen-1]) + "…"
}

func truncateANSI(s string, maxW int) string {
	if maxW <= 0 || visibleWidth(s) <= maxW {
		return s
	}

	var b strings.Builder

	vis := 0
	inEsc := false

	for _, r := range s {
		if inEsc {
			b.WriteRune(r)

			if r == 'm' {
				inEsc = false
			}

			continue
		}

		if r == '\x1b' {
			inEsc = true

			b.WriteRune(r)

			continue
		}

		if vis >= maxW-1 {
			b.WriteString("…\x1b[0m")

			break
		}

		b.WriteRune(r)

		vis++
	}

	return b.String()
}

func sanitizeLine(s string) string {
	s = strings.ReplaceAll(s, "\r", "")
	s = strings.ReplaceAll(s, "\t", "  ")

	return s
}

func padRightANSI(s string, width int) string {
	visible := visibleWidth(s)
	if visible >= width {
		return s
	}

	return s + strings.Repeat(" ", width-visible)
}

func visibleWidth(s string) int {
	n := 0
	inEsc := false

	for _, r := range s {
		if inEsc {
			if r == 'm' {
				inEsc = false
			}

			continue
		}

		if r == '\x1b' {
			inEsc = true

			continue
		}

		n++
	}

	return n
}
