// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package host

import (
	"cmp"
	"fmt"
	"os"
	"slices"
	"strings"

	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/deploy/certification/suites"
)

// CPUProfile describes expected host CPU, NUMA, and RAM minimums.
type CPUProfile struct {
	OnlineCount  int    `json:"onlineCount,omitempty"`
	NUMANodes    int    `json:"numaNodes,omitempty"`
	ModelRegex   string `json:"modelRegex,omitempty"`
	MemoryMinMiB int64  `json:"memoryMinMiB,omitempty"`
}

// LinkProfile describes expected NVLink and Grace C2C topology for a GPU SKU.
type LinkProfile struct {
	NVLinkIndices []int  `json:"nvlinkIndices,omitempty"`
	C2CMode       string `json:"c2cMode,omitempty"` // "required" or "disabled"
	C2CIndices    []int  `json:"c2cIndices,omitempty"`
}

// NCCLBackendProfile configures the r12-nccl-backend transport expectations.
type NCCLBackendProfile struct {
	Backend           string `json:"backend,omitempty"` // "IB" or "Socket"
	SocketInterface   string `json:"socketInterface,omitempty"`
	IBHCAs            string `json:"ibHCAs,omitempty"`
	MessageSizesBytes string `json:"messageSizesBytes,omitempty"`
}

// BenchmarkThresholds defines the fail-closed numeric certification gates for
// a GPU hardware configuration.
type BenchmarkThresholds struct {
	BF16MinTflops              float64 `json:"bf16MinTflops,omitempty"`
	FP8MinTflops               float64 `json:"fp8MinTflops,omitempty"`
	NVLink32MiBMinGBps         float64 `json:"nvlink32MiBMinGBps,omitempty"`
	NVLink32GiBMinGBps         float64 `json:"nvlink32GiBMinGBps,omitempty"`
	Backend32MiBMinGBps        float64 `json:"backend32MiBMinGBps,omitempty"`
	BackendLargePayloadMinGBps float64 `json:"backendLargePayloadMinGBps,omitempty"`
	CPUStreamMinMBps           float64 `json:"cpuStreamMinMBps,omitempty"`
	HBMMinBytesPerGPU          int64   `json:"hbmMinBytesPerGPU,omitempty"`
}

// GPUProfile describes a declarative single-node GPU hardware & benchmark
// configuration loaded from deploy/certification/suites/profiles/*.yaml or a
// user-supplied YAML file (--profile / --gpu-type).
type GPUProfile struct {
	Type         string              `json:"name"`
	DisplayName  string              `json:"displayName"`
	DefaultGPUs  int                 `json:"gpus"`
	HostArch     string              `json:"hostArch"`
	ProductToken string              `json:"productToken"`
	ProductRegex string              `json:"productRegex"`
	Interconnect string              `json:"interconnect"`
	Source       string              `json:"source,omitempty"`
	CPU          CPUProfile          `json:"cpu,omitempty"`
	Links        LinkProfile         `json:"links,omitempty"`
	NCCLBackend  *NCCLBackendProfile `json:"ncclBackend,omitempty"`
	Benchmarks   BenchmarkThresholds `json:"benchmarks,omitempty"`
}

var preferredProfileOrder = []string{
	"gb300",
	"gb200",
	"gb200-single-tray",
	"b300",
	"b200",
	"h200",
	"h100",
}

// Profiles holds all embedded hardware benchmark profiles in display order.
var Profiles = mustLoadEmbeddedProfiles()

func mustLoadEmbeddedProfiles() []GPUProfile {
	names, err := suites.ListProfiles()
	if err != nil {
		panic(err)
	}

	rank := make(map[string]int, len(preferredProfileOrder))
	for i, n := range preferredProfileOrder {
		rank[n] = i
	}

	ordered := slices.Clone(names)
	rankOf := func(n string) int {
		if r, ok := rank[n]; ok {
			return r
		}

		return 999
	}

	slices.SortFunc(ordered, func(a, b string) int {
		if c := cmp.Compare(rankOf(a), rankOf(b)); c != 0 {
			return c
		}

		return cmp.Compare(a, b)
	})

	out := make([]GPUProfile, 0, len(ordered))

	for _, name := range ordered {
		raw, rErr := suites.ReadProfile(name)
		if rErr != nil {
			panic(rErr)
		}

		p, pErr := parseProfileYAML(raw, "embedded:profiles/"+name+".yaml")
		if pErr != nil {
			panic(pErr)
		}

		out = append(out, p)
	}

	return out
}

func parseProfileYAML(raw []byte, source string) (GPUProfile, error) {
	var p GPUProfile
	if err := yaml.Unmarshal(raw, &p); err != nil {
		return GPUProfile{}, fmt.Errorf("parse profile %s: %w", source, err)
	}

	if p.Type == "" {
		return GPUProfile{}, fmt.Errorf("profile %s: name is required", source)
	}

	p.Source = source

	return p, nil
}

// SupportedGPUTypes returns the canonical list of embedded profile names.
func SupportedGPUTypes() []string {
	out := make([]string, len(Profiles))
	for i, p := range Profiles {
		out[i] = p.Type
	}

	return out
}

// LookupProfile resolves an embedded profile name (case-insensitive) OR loads
// a custom hardware benchmark YAML file path.
func LookupProfile(ref string) (GPUProfile, error) {
	trimmed := strings.TrimSpace(ref)
	if trimmed == "" {
		return GPUProfile{}, fmt.Errorf("profile name or file path is required")
	}

	if info, err := os.Stat(trimmed); err == nil && !info.IsDir() {
		raw, rErr := os.ReadFile(trimmed)
		if rErr != nil {
			return GPUProfile{}, fmt.Errorf("read profile file %s: %w", trimmed, rErr)
		}

		return parseProfileYAML(raw, trimmed)
	}

	norm := strings.ToLower(trimmed)
	for _, p := range Profiles {
		if p.Type == norm {
			return p, nil
		}
	}

	return GPUProfile{}, fmt.Errorf("unknown hardware profile %q (available: %s, or pass a profile YAML file path)",
		ref, strings.Join(SupportedGPUTypes(), ", "))
}

// DetectProfile infers the GPUProfile from detected host GPU product names.
func (inv *Inventory) DetectProfile() (GPUProfile, bool) {
	if inv == nil || len(inv.GPUs) == 0 {
		return GPUProfile{}, false
	}

	upper := strings.ToUpper(inv.GPUs[0].Name)
	for _, p := range Profiles {
		if p.ProductToken != "" && strings.Contains(upper, strings.ToUpper(p.ProductToken)) {
			return p, true
		}
	}

	return GPUProfile{}, false
}
