// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package host inspects local GPU inventory and active compute workloads so
// certify can auto-configure GPU counts and guard against colliding with live
// jobs on shared nodes.
package host

import (
	"context"
	"encoding/csv"
	"fmt"
	"os"
	"os/exec"
	"slices"
	"strconv"
	"strings"
	"time"
)

// GPU describes a single NVIDIA GPU reported by nvidia-smi.
type GPU struct {
	Index      int    `json:"index"`
	UUID       string `json:"uuid"`
	Name       string `json:"name"`
	Driver     string `json:"driver"`
	MemUsedMiB int    `json:"memUsedMiB"`
	MemTotMiB  int    `json:"memTotalMiB"`
}

// ComputeApp describes an active GPU compute process.
type ComputeApp struct {
	GPUUUID     string `json:"gpuUUID"`
	GPUIndex    int    `json:"gpuIndex"`
	PID         int    `json:"pid"`
	ProcessName string `json:"processName"`
	UsedMemMiB  int    `json:"usedMemMiB"`
}

// Inventory summarizes the local machine's NVIDIA GPU state.
type Inventory struct {
	Hostname    string       `json:"hostname"`
	NvidiaSMI   string       `json:"nvidiaSMI,omitempty"`
	GPUs        []GPU        `json:"gpus"`
	Apps        []ComputeApp `json:"activeApps,omitempty"`
	AppsChecked bool         `json:"-"`
}

var nvidiaSMISearchPaths = []string{
	"/run/host-nvidia-bin/nvidia-smi",
	"/run/nvidia/driver/usr/bin/nvidia-smi",
	"/usr/local/nvidia/bin/nvidia-smi",
	"/usr/bin/nvidia-smi",
}

// FindNvidiaSMI locates nvidia-smi in PATH or well-known GPU Operator / host
// driver paths.
func FindNvidiaSMI() string {
	if p, err := exec.LookPath("nvidia-smi"); err == nil {
		return p
	}

	for _, p := range nvidiaSMISearchPaths {
		if info, err := os.Stat(p); err == nil && !info.IsDir() {
			return p
		}
	}

	return ""
}

// Detect queries local hostname, NVIDIA GPUs, and active compute processes.
func Detect(ctx context.Context) (*Inventory, error) {
	hostname, err := os.Hostname()
	if err != nil {
		hostname = "localhost"
	}

	inv := &Inventory{
		Hostname:  hostname,
		NvidiaSMI: FindNvidiaSMI(),
	}

	if inv.NvidiaSMI == "" {
		return inv, fmt.Errorf("nvidia-smi not found in PATH or standard driver paths")
	}

	qctx, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()

	gpuOut, err := runNvidiaSMI(qctx, inv.NvidiaSMI,
		"--query-gpu=index,uuid,name,driver_version,memory.used,memory.total",
		"--format=csv,noheader,nounits",
	)
	if err != nil {
		return inv, fmt.Errorf("query GPUs via %s: %w", inv.NvidiaSMI, err)
	}

	inv.GPUs = ParseGPUCSV(gpuOut)

	appOut, appErr := runNvidiaSMI(qctx, inv.NvidiaSMI,
		"--query-compute-apps=gpu_uuid,pid,process_name,used_gpu_memory",
		"--format=csv,noheader,nounits",
	)
	if appErr != nil {
		return inv, fmt.Errorf("query active GPU compute processes via %s: %w", inv.NvidiaSMI, appErr)
	}

	inv.Apps = ParseComputeAppsCSV(appOut, inv.GPUs)
	inv.AppsChecked = true

	return inv, nil
}

func runNvidiaSMI(ctx context.Context, bin string, args ...string) (string, error) {
	cmd := exec.CommandContext(ctx, bin, args...)
	if strings.HasPrefix(bin, "/run/nvidia/driver/") {
		cmd.Env = append(os.Environ(),
			"LD_LIBRARY_PATH=/run/nvidia/driver/usr/lib/aarch64-linux-gnu:/run/nvidia/driver/usr/lib/x86_64-linux-gnu:/run/nvidia/driver/usr/lib64",
		)
	}

	out, err := cmd.CombinedOutput()
	if err != nil {
		return "", fmt.Errorf("%w: %s", err, strings.TrimSpace(string(out)))
	}

	return string(out), nil
}

// ParseGPUCSV parses `nvidia-smi --query-gpu=index,uuid,name,driver_version,memory.used,memory.total --format=csv,noheader,nounits`.
func ParseGPUCSV(raw string) []GPU {
	var gpus []GPU

	for line := range strings.SplitSeq(raw, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}

		rec, err := csv.NewReader(strings.NewReader(line)).Read()
		if err != nil || len(rec) < 6 {
			continue
		}

		idx, err := strconv.Atoi(strings.TrimSpace(rec[0]))
		if err != nil {
			continue
		}

		used, _ := strconv.Atoi(strings.TrimSpace(rec[4]))  //nolint:errcheck // N/A or non-integer memory fields default to 0
		total, _ := strconv.Atoi(strings.TrimSpace(rec[5])) //nolint:errcheck // N/A or non-integer memory fields default to 0

		gpus = append(gpus, GPU{
			Index:      idx,
			UUID:       strings.TrimSpace(rec[1]),
			Name:       strings.TrimSpace(rec[2]),
			Driver:     strings.TrimSpace(rec[3]),
			MemUsedMiB: used,
			MemTotMiB:  total,
		})
	}

	return gpus
}

// ParseComputeAppsCSV parses `nvidia-smi --query-compute-apps=gpu_uuid,pid,process_name,used_gpu_memory --format=csv,noheader,nounits`.
func ParseComputeAppsCSV(raw string, gpus []GPU) []ComputeApp {
	uuidToIdx := make(map[string]int, len(gpus))
	for _, g := range gpus {
		uuidToIdx[g.UUID] = g.Index
	}

	var apps []ComputeApp

	for line := range strings.SplitSeq(raw, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}

		rec, err := csv.NewReader(strings.NewReader(line)).Read()
		if err != nil || len(rec) < 4 {
			continue
		}

		pid, err := strconv.Atoi(strings.TrimSpace(rec[1]))
		if err != nil {
			continue
		}

		uuid := strings.TrimSpace(rec[0])

		idx, ok := uuidToIdx[uuid]
		if !ok {
			idx = -1
		}

		used, _ := strconv.Atoi(strings.TrimSpace(rec[3])) //nolint:errcheck // N/A or non-integer memory fields default to 0

		apps = append(apps, ComputeApp{
			GPUUUID:     uuid,
			GPUIndex:    idx,
			PID:         pid,
			ProcessName: strings.TrimSpace(rec[2]),
			UsedMemMiB:  used,
		})
	}

	return apps
}

// SelectedGPUs resolves a --gpu-devices spec ("all", "", or comma-separated
// indices/UUIDs such as "0,2,3") against detected GPUs.
func (inv *Inventory) SelectedGPUs(spec string) ([]GPU, error) {
	spec = strings.TrimSpace(spec)
	if spec == "" || strings.EqualFold(spec, "all") {
		return slices.Clone(inv.GPUs), nil
	}

	if len(inv.GPUs) == 0 {
		return nil, fmt.Errorf("requested GPU devices %q but 0 GPUs were detected on host", spec)
	}

	byIdx := make(map[string]GPU, len(inv.GPUs))
	byUUID := make(map[string]GPU, len(inv.GPUs))

	for _, g := range inv.GPUs {
		byIdx[strconv.Itoa(g.Index)] = g
		byUUID[g.UUID] = g
	}

	var selected []GPU

	seen := make(map[string]bool)

	for tok := range strings.SplitSeq(spec, ",") {
		tok = strings.TrimSpace(tok)
		if tok == "" {
			continue
		}

		g, ok := byIdx[tok]
		if !ok {
			g, ok = byUUID[tok]
		}

		if !ok {
			return nil, fmt.Errorf("requested GPU device %q not found on host (%d GPUs detected)", tok, len(inv.GPUs))
		}

		if !seen[g.UUID] {
			seen[g.UUID] = true
			selected = append(selected, g)
		}
	}

	return selected, nil
}

// BusyAppsForSelection returns any active compute processes currently occupying
// one of the selected GPUs.
func (inv *Inventory) BusyAppsForSelection(spec string) ([]ComputeApp, error) {
	selected, err := inv.SelectedGPUs(spec)
	if err != nil {
		return nil, err
	}

	selectedUUIDs := make(map[string]bool, len(selected))
	for _, g := range selected {
		selectedUUIDs[g.UUID] = true
	}

	var conflicts []ComputeApp

	for _, app := range inv.Apps {
		if selectedUUIDs[app.GPUUUID] {
			conflicts = append(conflicts, app)
		}
	}

	return conflicts, nil
}

// GPUTelemetry captures a live utilization, thermal, power, memory, and clock
// sample for one GPU while a certification stage is running.
type GPUTelemetry struct {
	Index      int     `json:"index"`
	UtilPct    int     `json:"utilPct"`
	PowerW     float64 `json:"powerW"`
	PowerLimW  float64 `json:"powerLimitW"`
	TempC      int     `json:"tempC"`
	MemUsedMiB int     `json:"memUsedMiB"`
	MemTotMiB  int     `json:"memTotalMiB"`
	SMClockMHz int     `json:"smClockMHz"`
}

// SampleTelemetry queries live utilization, power, temperature, VRAM, and SM
// clock for the selected GPU indices (or all GPUs if indices is empty).
func SampleTelemetry(ctx context.Context, nvidiaSMI string, indices []int) ([]GPUTelemetry, error) {
	if nvidiaSMI == "" {
		return nil, nil
	}

	qctx, cancel := context.WithTimeout(ctx, 4*time.Second)
	defer cancel()

	args := []string{
		"--query-gpu=index,utilization.gpu,power.draw,power.limit,temperature.gpu,memory.used,memory.total,clocks.current.sm",
		"--format=csv,noheader,nounits",
	}

	if len(indices) > 0 {
		parts := make([]string, len(indices))
		for i, idx := range indices {
			parts[i] = strconv.Itoa(idx)
		}

		args = append([]string{"--id=" + strings.Join(parts, ",")}, args...)
	}

	out, err := runNvidiaSMI(qctx, nvidiaSMI, args...)
	if err != nil {
		return nil, err
	}

	return ParseTelemetryCSV(out), nil
}

// ParseTelemetryCSV parses the CSV output of SampleTelemetry.
func ParseTelemetryCSV(raw string) []GPUTelemetry {
	var samples []GPUTelemetry

	for line := range strings.SplitSeq(raw, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}

		rec, err := csv.NewReader(strings.NewReader(line)).Read()
		if err != nil || len(rec) < 8 {
			continue
		}

		idx, err := strconv.Atoi(strings.TrimSpace(rec[0]))
		if err != nil {
			continue
		}

		util, _ := strconv.Atoi(strings.TrimSpace(rec[1]))          //nolint:errcheck // N/A defaults to 0
		pwr, _ := strconv.ParseFloat(strings.TrimSpace(rec[2]), 64) //nolint:errcheck // N/A defaults to 0
		lim, _ := strconv.ParseFloat(strings.TrimSpace(rec[3]), 64) //nolint:errcheck // N/A defaults to 0
		temp, _ := strconv.Atoi(strings.TrimSpace(rec[4]))          //nolint:errcheck // N/A defaults to 0
		used, _ := strconv.Atoi(strings.TrimSpace(rec[5]))          //nolint:errcheck // N/A defaults to 0
		tot, _ := strconv.Atoi(strings.TrimSpace(rec[6]))           //nolint:errcheck // N/A defaults to 0
		clk, _ := strconv.Atoi(strings.TrimSpace(rec[7]))           //nolint:errcheck // N/A defaults to 0

		samples = append(samples, GPUTelemetry{
			Index:      idx,
			UtilPct:    util,
			PowerW:     pwr,
			PowerLimW:  lim,
			TempC:      temp,
			MemUsedMiB: used,
			MemTotMiB:  tot,
			SMClockMHz: clk,
		})
	}

	return samples
}

// IdleDeviceSpec returns a comma-separated list of GPU indices that have no
// active compute applications, useful for helpful CLI hints when some GPUs are
// busy.
func (inv *Inventory) IdleDeviceSpec() string {
	busy := make(map[string]bool, len(inv.Apps))
	for _, a := range inv.Apps {
		busy[a.GPUUUID] = true
	}

	var idle []string

	for _, g := range inv.GPUs {
		if !busy[g.UUID] {
			idle = append(idle, strconv.Itoa(g.Index))
		}
	}

	return strings.Join(idle, ",")
}
