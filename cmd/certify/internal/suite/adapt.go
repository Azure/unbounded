// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package suite

import (
	"encoding/json"
	"math/big"
	"strconv"
	"strings"

	"github.com/Azure/unbounded/cmd/certify/internal/host"
)

// IsThermalSoakStage reports whether a stage is a long-running thermal or
// power burn-in soak (skipped in default --soak=presoak mode and enabled with
// --soak=full).
func IsThermalSoakStage(name string) bool {
	switch name {
	case "dcgm-level4", "readiness-dcgm-level4", "cutlass-gemm", "r15-gpu-burn":
		return true
	default:
		return false
	}
}

func isSingleGPUStage(st StageConfig) bool {
	if st.GPUs != nil && *st.GPUs == 1 {
		return true
	}

	one := big.NewRat(1, 1)

	for _, a := range st.Assertions {
		if a.Metric == "visibleGpuCount" && a.Operator == "Range" {
			minRat, err1 := toRat(a.Minimum)
			maxRat, err2 := toRat(a.Maximum)

			if err1 == nil && err2 == nil && minRat.Cmp(one) == 0 && maxRat.Cmp(one) == 0 {
				return true
			}
		}
	}

	return false
}

func resolveProfile(opts LoadOptions) *host.GPUProfile {
	if opts.Profile != nil {
		return opts.Profile
	}

	if opts.GPUType != "" && opts.GPUType != "auto" {
		if p, err := host.LookupProfile(opts.GPUType); err == nil {
			return &p
		}
	}

	return nil
}

// adaptStageForHardware applies the resolved declarative GPUProfile (hardware
// links, CPU/NUMA topology, NCCL backend settings, and benchmark thresholds)
// to each compiled stage.
func adaptStageForHardware(
	st StageConfig,
	gpus int,
	env map[string]string,
	assertions []AssertionConfig,
	prof *host.GPUProfile,
	opts LoadOptions,
) (int, []AssertionConfig) {
	singleGPU := isSingleGPUStage(st)
	if singleGPU {
		gpus = 1
	}

	productRegex := opts.ProductRegex
	if productRegex == "" && prof != nil {
		productRegex = prof.ProductRegex
	}

	if productRegex != "" {
		if _, exists := env["EXPECTED_GPU_PRODUCT_REGEX"]; exists || st.Script == "scripts/gpu-inventory.sh" {
			env["EXPECTED_GPU_PRODUCT_REGEX"] = productRegex
		}
	}

	if opts.GPUsSet && gpus > 0 && !singleGPU {
		countStr := strconv.Itoa(gpus)
		for _, key := range []string{
			"EXPECTED_GPU_COUNT",
			"CERTIFICATION_EXPECTED_GPU_COUNT",
			"OBSERVED_GPU_ALLOCATABLE",
			"OBSERVED_GPU_CAPACITY",
			"TENSOR_PARALLEL_SIZE",
		} {
			setIfPresent(env, key, countStr)
		}

		setIfPresent(env, "GPU_DEVICES", contiguousDeviceList(gpus))
		setIfPresent(env, "EXPECTED_GPU_INDICES_JSON", "["+contiguousDeviceList(gpus)+"]")
		transformJSONEnv(env, "HEALTH_LINKS_JSON", func(m map[string]any) map[string]any {
			return adaptHealthLinks(m, gpus, prof)
		})
	}

	if prof != nil {
		applyProfileEnv(env, gpus, prof, opts.GPUsSet)
	}

	if opts.SoakMode != "" {
		applySustainedIterations(st.Name, env)
	}

	if len(assertions) > 0 {
		assertions = applyProfileAssertions(assertions, gpus, singleGPU, opts.GPUsSet, prof)
	}

	return gpus, assertions
}

func applyProfileEnv(env map[string]string, gpus int, prof *host.GPUProfile, gpusSet bool) {
	if prof.Links.C2CMode != "" {
		setIfPresent(env, "GPU_HEALTH_C2C_MODE", prof.Links.C2CMode)

		if prof.Links.C2CMode == "required" {
			transformJSONEnv(env, "HEALTH_LIMITS_JSON", func(m map[string]any) map[string]any {
				m["max_c2c_total"] = "0"
				m["max_c2c_delta"] = "0"

				return m
			})
		}
	}

	if prof.Type != "b200" || (gpusSet && gpus != 8) {
		transformJSONEnv(env, "EXPECTED_HARDWARE_JSON", func(hw map[string]any) map[string]any {
			return adaptExpectedHardware(hw, gpus, prof)
		})
	}

	if prof.CPU.ModelRegex != "" {
		setIfPresent(env, "EXPECTED_CPU_MODEL_REGEX", prof.CPU.ModelRegex)
	}

	if prof.CPU.OnlineCount > 0 {
		setIfPresent(env, "EXPECTED_ONLINE_CPU_COUNT", strconv.Itoa(prof.CPU.OnlineCount))
	}

	if prof.CPU.NUMANodes > 0 {
		setIfPresent(env, "EXPECTED_NUMA_NODE_COUNT", strconv.Itoa(prof.CPU.NUMANodes))
	}

	if prof.Benchmarks.HBMMinBytesPerGPU > 0 {
		setIfPresent(env, "HBM_MINIMUM_TESTED_BYTES_PER_GPU", strconv.FormatInt(prof.Benchmarks.HBMMinBytesPerGPU, 10))
	}

	// Update readiness NCCL per-size floors when present so single-tray NV2 profiles
	// enforce the profile's actual NVLink floors instead of hardcoded B200 NV18 floors.
	if _, hasFloors := env["NCCL_MIN_BUS_BANDWIDTH_GBPS_JSON"]; hasFloors && prof.Benchmarks.NVLink32MiBMinGBps > 0 {
		if raw, err := json.Marshal(map[string]float64{
			"33554432":    prof.Benchmarks.NVLink32MiBMinGBps,
			"34359738368": prof.Benchmarks.NVLink32GiBMinGBps,
		}); err == nil {
			env["NCCL_MIN_BUS_BANDWIDTH_GBPS_JSON"] = string(raw)
		}
	}

	if prof.NCCLBackend != nil && env["NCCL_BACKEND"] != "" {
		if prof.NCCLBackend.Backend != "" {
			env["NCCL_BACKEND"] = prof.NCCLBackend.Backend
		}

		if prof.NCCLBackend.SocketInterface != "" {
			env["NCCL_SOCKET_INTERFACE"] = prof.NCCLBackend.SocketInterface
		}

		if prof.NCCLBackend.Backend == "Socket" {
			delete(env, "NCCL_IB_HCAS")
		} else if prof.NCCLBackend.IBHCAs != "" {
			env["NCCL_IB_HCAS"] = prof.NCCLBackend.IBHCAs
		}

		if prof.NCCLBackend.MessageSizesBytes != "" {
			env["NCCL_MESSAGE_SIZES_BYTES"] = prof.NCCLBackend.MessageSizesBytes
		}
	}
}

func applyProfileAssertions(
	assertions []AssertionConfig,
	gpus int,
	singleGPU, gpusSet bool,
	prof *host.GPUProfile,
) []AssertionConfig {
	out := make([]AssertionConfig, len(assertions))
	copy(out, assertions)

	var floors map[string]any

	if prof != nil {
		b := prof.Benchmarks
		floors = map[string]any{
			"bf16MinimumTflops":           b.BF16MinTflops,
			"fp8MinimumTflops":            b.FP8MinTflops,
			"ncclNvlink32MiBGbps":         b.NVLink32MiBMinGBps,
			"ncclNvlink32GiBGbps":         b.NVLink32GiBMinGBps,
			"ncclBackend32MiBGbps":        b.Backend32MiBMinGBps,
			"ncclBackendLargePayloadGbps": b.BackendLargePayloadMinGBps,
			"cpuStreamMinimumMBps":        b.CPUStreamMinMBps,
			"hbmTestedBytesPerGpuMinimum": b.HBMMinBytesPerGPU,
		}
	}

	for i := range out {
		switch out[i].Metric {
		case "hbmGpuCount", "observedGPUCount", "coveredGPUCount", "observedGpuCount", "activeGpuCount", "worldSize":
			if gpusSet && gpus > 0 && !singleGPU {
				switch out[i].Operator {
				case "Range":
					out[i].Minimum = gpus
					out[i].Maximum = gpus
				case "Equals", "Minimum":
					out[i].Expected = gpus
				}
			}
		default:
			if v, ok := floors[out[i].Metric]; ok && isPositiveNumber(v) {
				out[i].Expected = v
			}
		}
	}

	return out
}

func isPositiveNumber(v any) bool {
	switch n := v.(type) {
	case float64:
		return n > 0
	case int64:
		return n > 0
	default:
		return false
	}
}

func setIfPresent(env map[string]string, key, val string) {
	if _, ok := env[key]; ok {
		env[key] = val
	}
}

func transformJSONEnv(env map[string]string, key string, fn func(map[string]any) map[string]any) {
	raw, exists := env[key]
	if !exists {
		return
	}

	var parsed map[string]any
	if err := json.Unmarshal([]byte(raw), &parsed); err != nil {
		return
	}

	if out, err := json.Marshal(fn(parsed)); err == nil {
		env[key] = string(out)
	}
}

func contiguousDeviceList(n int) string {
	parts := make([]string, n)
	for i := range n {
		parts[i] = strconv.Itoa(i)
	}

	return strings.Join(parts, ",")
}

func adaptHealthLinks(parsed map[string]any, gpus int, prof *host.GPUProfile) map[string]any {
	kept := make(map[string]any, gpus)
	for i := range gpus {
		key := strconv.Itoa(i)
		v, ok := parsed[key]

		if !ok {
			continue
		}

		if prof != nil {
			if gpuMap, gok := v.(map[string]any); gok {
				if len(prof.Links.NVLinkIndices) > 0 {
					if nvl, nok := gpuMap["nvlink"].(map[string]any); nok {
						nvl["links"] = prof.Links.NVLinkIndices
					}
				}

				if prof.Links.C2CMode == "required" && len(prof.Links.C2CIndices) > 0 {
					gpuMap["c2c"] = map[string]any{
						"links":                prof.Links.C2CIndices,
						"expected_state":       "Active",
						"error_counters":       []string{"Error Interrupt Count", "Error Replay Count", "Error Back-to-Back Replay Count"},
						"observation_counters": []string{},
					}
				}
			}
		}

		kept[key] = v
	}

	return kept
}

func adaptExpectedHardware(hw map[string]any, gpus int, prof *host.GPUProfile) map[string]any {
	if gpuObj, ok := hw["gpu"].(map[string]any); ok {
		if gpus > 0 {
			gpuObj["count"] = gpus
		}

		if prof.ProductRegex != "" {
			gpuObj["product_regex"] = prof.ProductRegex
		}

		if prof.Type != "b200" {
			gpuObj["vbios_regex"] = ".*"
		}
	}

	if prof.Type != "b200" {
		if cpuObj, ok := hw["cpu"].(map[string]any); ok {
			if prof.CPU.ModelRegex != "" {
				cpuObj["model_regex"] = prof.CPU.ModelRegex
			}

			if prof.CPU.OnlineCount > 0 {
				cpuObj["online_count"] = prof.CPU.OnlineCount
			}

			if prof.CPU.NUMANodes > 0 {
				cpuObj["numa_nodes"] = prof.CPU.NUMANodes
			}
		}

		if prof.CPU.MemoryMinMiB > 0 {
			hw["memory_min_mib"] = prof.CPU.MemoryMinMiB
		}

		hw["nics"] = []any{}
		hw["fabric"] = []any{}
		hw["nvme"] = []any{}
	}

	return hw
}

func applySustainedIterations(stageName string, env map[string]string) {
	switch stageName {
	case "r07-gpu-gemm-bf16", "r08-gpu-gemm-fp8":
		env["ITERATIONS"] = "4"
		env["DURATION_SECONDS"] = "300"
	case "r09-softmax-determinism":
		env["ITERATIONS"] = "8"
		env["DURATION_SECONDS"] = "240"
	case "r10-nvbandwidth":
		env["ITERATIONS"] = "3"
		env["NVBANDWIDTH_SAMPLES"] = "10"
		env["DURATION_SECONDS"] = "420"
	case "r11-nccl-nvlink":
		env["ITERATIONS"] = "3"
		env["NCCL_TEST_ITERATIONS"] = "15"
		env["DURATION_SECONDS"] = "480"
	case "r12-nccl-backend":
		env["ITERATIONS"] = "3"
		env["NCCL_TEST_ITERATIONS"] = "15"
		env["DURATION_SECONDS"] = "420"
	case "r13-cpu-stream":
		env["STREAM_ITERATIONS"] = "5"
	case "r21-hbm-correctness":
		env["HBM_ITERATIONS"] = "5"
	case "nccl-all-reduce", "nccl-all-gather", "nccl-alltoall", "nccl-loopback", "readiness-nccl-all-gather", "readiness-nccl-all-to-all":
		env["NCCL_NUM_CYCLES"] = "3"
	}
}
