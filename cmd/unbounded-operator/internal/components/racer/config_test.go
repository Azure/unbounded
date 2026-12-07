// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/unbounded-operator/confighash"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
)

func TestValidateDataplaneConfigAccepts(t *testing.T) {
	for name, data := range map[string]map[string]string{
		"empty":                      {},
		"gpu":                        {"RACER_ENABLE_GPU": "true", "RACER_NVIDIA": "cdi"},
		"booleans and enums":         {"RACER_ENABLE_RDMA": "false", "RACER_ENABLE_GPU": "auto", "RACER_NVIDIA": "off"},
		"leading zeros":              {"RACER_MAX_THREADS": "0007", "RACER_DISK_PERCENT": "050"},
		"lowest accepted cap":        {"RACER_MAX_THREADS": "3"},
		"below managed floor":        {"RACER_MAX_THREADS": "5"},
		"disk percent bounds":        {"RACER_DISK_PERCENT": "1"},
		"disk percent maximum":       {"RACER_DISK_PERCENT": "95"},
		"every setting":              {"RACER_MAX_THREADS": "8", "RACER_DISK_PERCENT": "80", "RACER_ENABLE_RDMA": "true", "RACER_ENABLE_GPU": "false", "RACER_CONTROL_SEATS": "3", "RACER_NVIDIA": "env"},
		"keys of others are ignored": {"OTHER_SETTING": "x", "DST_SEEDS": "1", "KUBERNETES_SERVICE_HOST": "x"},
	} {
		t.Run(name, func(t *testing.T) {
			require.NoError(t, validateDataplaneConfig(data))
		})
	}
}

func TestValidateDataplaneConfigRejects(t *testing.T) {
	for _, tc := range []struct{ key, value, want string }{
		{"RACER_ENABLE_GPU", "TRUE", "must be one of"},
		{"RACER_ENABLE_GPU", " auto", "must be one of"},
		{"RACER_ENABLE_GPU", "", "must not be empty"},
		{"RACER_ENABLE_RDMA", "yes", "must be one of"},
		{"RACER_NVIDIA", "on", "must be one of"},
		{"RACER_NVIDIA", "", "must not be empty"},
		{"RACER_PPROF_ENABLED", "1", "is not a recognized setting"},
		{"RACER_DISK_PERCENT", "0", "from 1 to 95"},
		{"RACER_DISK_PERCENT", "96", "from 1 to 95"},
		{"RACER_DISK_PERCENT", "50%", "from 1 to 95"},
		{"RACER_DISK_PERCENT", "", "must not be empty"},
		{"RACER_MAX_THREADS", "0", "from 3 to"},
		{"RACER_MAX_THREADS", "1", "from 3 to"},
		{"RACER_MAX_THREADS", "2", "from 3 to"},
		{"RACER_MAX_THREADS", "+3", "must be an integer"},
		{"RACER_MAX_THREADS", " 3", "must be an integer"},
		{"RACER_MAX_THREADS", "3.0", "must be an integer"},
		{"RACER_MAX_THREADS", "x", "must be an integer"},
		{"RACER_MAX_THREADS", strings.Repeat("1", 4097), "at most 4096 bytes"},
		{"RACER_CONTROL_SEATS", "17", "auto or an integer"},
		{"RACER_CONTROL_SEATS", "01", "auto or an integer"},
		{"RACER_SOMETHING_ELSE", "x", "is not a recognized setting"},
		{"RACER_CUDA", "true", "is not a recognized setting"},
		{"RACER_NAMESPACE", "other", "is set by the operator"},
		{"RACER_POD_IP", "", "is set by the operator"},
		{"RACER_OBJECT_IMAGE", "x", "is not a recognized setting"},
		{"RACER_SHARES", "4", "is not a recognized setting"},
		{"RACER_PLAINTEXT_BYTES", "268435456", "is not a recognized setting"},
		{"RACER_PEER_LISTEN", "[::]:8082", "is not a recognized setting"},
		{"RACER_SLAB_DIRECTORY", "/x", "is not a recognized setting"},
		{"RACER_SLAB_BYTES", "1073741824", "is not a recognized setting"},
		{"RACER_WARM_MAX_TTL_SECS", "0", "is not a recognized setting"},
		{"RACER_PIPES", "2", "is not a recognized setting"},
		{"RACER_OPAQUE_RELAY", "true", "is not a recognized setting"},
		{"RACER_PEER_RECEIVE_MAX", "8", "is not a recognized setting"},
		{"RACER_RDMA_BREAKER", "true", "is not a recognized setting"},
		{"RACER_RANGE_SPILL_PAGES", "4", "is not a recognized setting"},
		{"RACER_RETAINED_SEGMENT_PERCENT", "50", "is not a recognized setting"},
	} {
		t.Run(tc.key+"="+tc.value, func(t *testing.T) {
			err := validateDataplaneConfig(map[string]string{tc.key: tc.value})
			require.ErrorContains(t, err, tc.key+" ")
			require.ErrorContains(t, err, tc.want)
			require.ErrorContains(t, err, dataplaneConfigName)
		})
	}
}

func TestValidateDataplaneMaxThreadsRDMAOwner(t *testing.T) {
	for _, tc := range []struct {
		rdma, threads string
		warn          bool
	}{
		{"", "3", true},
		{"", "4", true},
		{"", "5", true},
		{"", "6", true},
		{"", "7", false},
		{"auto", "3", true},
		{"auto", "4", true},
		{"auto", "5", true},
		{"auto", "6", true},
		{"auto", "7", false},
		{"true", "3", true},
		{"true", "4", true},
		{"true", "5", true},
		{"true", "6", true},
		{"true", "7", false},
		{"false", "3", true},
		{"false", "4", true},
		{"false", "5", true},
		{"false", "6", false},
	} {
		t.Run(tc.rdma+"/"+tc.threads, func(t *testing.T) {
			data := map[string]string{"RACER_MAX_THREADS": tc.threads}
			if tc.rdma != "" {
				data["RACER_ENABLE_RDMA"] = tc.rdma
			}

			// A below-floor cap is accepted with a warning; the dataplane
			// raises it to the floor at startup.
			require.NoError(t, validateDataplaneConfig(data))

			warnings := dataplaneConfigWarnings(data, false)
			if !tc.warn {
				require.Empty(t, warnings)

				return
			}

			require.Len(t, warnings, 1)
			require.Contains(t, warnings[0], "RACER_MAX_THREADS")

			if tc.rdma != "false" {
				require.Contains(t, warnings[0], "RDMA owner")
			}
		})
	}
}

// TestUpgradeFromV027Settings guards the upgrade path from the latest
// release. The v0.27.0 installer left this data in racer-settings; the
// operator must accept it, migrating retired keys, so the DaemonSet rolls
// without an administrator editing the ConfigMap. Validation may warn, but
// must not error.
func TestUpgradeFromV027Settings(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("testdata", "racer-settings-v0.27.0.yaml"))
	require.NoError(t, err)

	var config corev1.ConfigMap
	require.NoError(t, yaml.Unmarshal(raw, &config))

	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	live := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), live))
	live.Data = config.Data
	require.NoError(t, env.Client.Update(t.Context(), live))

	plan, result, err := (Component{}).Plan(t.Context(), env, nil)
	require.NoError(t, err)
	require.True(t, result.Ready)

	persist(t, env, plan)

	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), live))
	require.Equal(t, confighash.Sum(live), liveDataplane(t, env).Spec.Template.Annotations[dataplaneConfigHash])
}

// A below-floor RACER_MAX_THREADS must not fail the plan: the operator warns
// and the dataplane raises the cap to its managed floor at startup.
func TestBelowFloorMaxThreadsConverges(t *testing.T) {
	for _, tc := range []struct {
		name    string
		data    map[string]string
		warning bool
	}{
		{"rdma auto raises three", map[string]string{"RACER_MAX_THREADS": "3"}, true},
		{"rdma auto raises four", map[string]string{"RACER_MAX_THREADS": "4"}, true},
		{"rdma auto raises five", map[string]string{"RACER_MAX_THREADS": "5"}, true},
		{"rdma auto raises six", map[string]string{"RACER_MAX_THREADS": "6"}, true},
		{"rdma auto accepts seven", map[string]string{"RACER_MAX_THREADS": "7"}, false},
		{"rdma true raises three", map[string]string{"RACER_MAX_THREADS": "3", "RACER_ENABLE_RDMA": "true"}, true},
		{"rdma true raises four", map[string]string{"RACER_MAX_THREADS": "4", "RACER_ENABLE_RDMA": "true"}, true},
		{"rdma true raises five", map[string]string{"RACER_MAX_THREADS": "5", "RACER_ENABLE_RDMA": "true"}, true},
		{"rdma true raises six", map[string]string{"RACER_MAX_THREADS": "6", "RACER_ENABLE_RDMA": "true"}, true},
		{"rdma true accepts seven", map[string]string{"RACER_MAX_THREADS": "7", "RACER_ENABLE_RDMA": "true"}, false},
		{"rdma false raises three", map[string]string{"RACER_MAX_THREADS": "3", "RACER_ENABLE_RDMA": "false"}, true},
		{"rdma false raises four", map[string]string{"RACER_MAX_THREADS": "4", "RACER_ENABLE_RDMA": "false"}, true},
		{"rdma false raises five", map[string]string{"RACER_MAX_THREADS": "5", "RACER_ENABLE_RDMA": "false"}, true},
		{"rdma false accepts six", map[string]string{"RACER_MAX_THREADS": "6", "RACER_ENABLE_RDMA": "false"}, false},
		{"above floor", map[string]string{"RACER_MAX_THREADS": "8", "RACER_ENABLE_RDMA": "true"}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			env := testEnv(t, cacheObject("cache"))
			initialize(t, env)

			config := &corev1.ConfigMap{}
			require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))
			config.Data = tc.data
			require.NoError(t, env.Client.Update(t.Context(), config))

			plan, result, err := (Component{}).Plan(t.Context(), env, nil)
			require.NoError(t, err)
			require.True(t, result.Ready)
			require.Equal(t, tc.warning, strings.Contains(result.Message, "warning"), result.Message)

			if tc.warning {
				require.Contains(t, result.Message, "below the managed minimum")
				require.Contains(t, result.Message, "raises it at startup")
			}

			persist(t, env, plan)

			require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))
			require.Equal(t, confighash.Sum(config), liveDataplane(t, env).Spec.Template.Annotations[dataplaneConfigHash])
		})
	}
}

// TestV027ThreadCapsRemainValid guards the upgrade contract against the
// generated settings JSON the operator embeds. v0.27.0 accepted a cap of 3
// with RACER_ENABLE_RDMA=false and 4 otherwise; every such cap through the
// current managed floor must pass validation and be raised with a warning,
// or an old racer-settings would stall the DaemonSet rollout.
func TestV027ThreadCapsRemainValid(t *testing.T) {
	setting := dataplaneSettings["RACER_MAX_THREADS"]
	require.Equal(t, "unsigned", setting.Kind)

	for _, tc := range []struct {
		name  string
		rdma  string
		first uint64
	}{
		{"rdma unset", "", 4},
		{"rdma auto", "auto", 4},
		{"rdma true", "true", 4},
		{"rdma false", "false", 3},
	} {
		t.Run(tc.name, func(t *testing.T) {
			data := map[string]string{}
			if tc.rdma != "" {
				data["RACER_ENABLE_RDMA"] = tc.rdma
			}

			floor, _ := dataplaneThreadFloor(data, false)
			for cap := tc.first; cap <= floor; cap++ {
				value := strconv.FormatUint(cap, 10)
				data["RACER_MAX_THREADS"] = value

				require.Empty(t, checkDataplaneValue(setting, value), "cap %d", cap)
				require.NoError(t, validateDataplaneConfig(data), "cap %d", cap)

				warnings := dataplaneConfigWarnings(data, false)
				if cap == floor {
					require.Empty(t, warnings, "cap %d", cap)
					continue
				}

				require.Len(t, warnings, 1, "cap %d", cap)
				require.Contains(t, warnings[0], "below the managed minimum")
				require.Contains(t, warnings[0], "raises it at startup")
			}
		})
	}
}

// Non-canonical and non-integer caps are still rejected, so a typo cannot
// silently select the dataplane's floor.
func TestInvalidMaxThreadsStillRejected(t *testing.T) {
	for _, value := range []string{"three", "+3", " 3", "3.0", "0", "1", "2"} {
		t.Run(value, func(t *testing.T) {
			env := testEnv(t, cacheObject("cache"))
			initialize(t, env)

			config := &corev1.ConfigMap{}
			require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))
			config.Data = map[string]string{"RACER_MAX_THREADS": value}
			require.NoError(t, env.Client.Update(t.Context(), config))

			_, _, err := (Component{}).Plan(t.Context(), env, nil)
			require.ErrorContains(t, err, "RACER_MAX_THREADS")
		})
	}
}

func TestValidateDataplaneConfigReportsEveryProblem(t *testing.T) {
	err := validateDataplaneConfig(map[string]string{
		"RACER_ENABLE_GPU": "maybe", "RACER_DISK_PERCENT": "100", "RACER_CONTROL_SEATS": "0",
	})
	require.ErrorContains(t, err, "RACER_ENABLE_GPU")
	require.ErrorContains(t, err, "RACER_DISK_PERCENT")
	require.ErrorContains(t, err, "RACER_CONTROL_SEATS")
}

// An invalid edit fails the plan, so the DaemonSet keeps its last good hash.
func TestInvalidDataplaneConfigKeepsDaemonSet(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	before := liveDataplane(t, env).Spec.Template.Annotations[dataplaneConfigHash]

	config := &corev1.ConfigMap{}
	require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))
	config.Data = map[string]string{"RACER_DISK_PERCENT": "96"}
	require.NoError(t, env.Client.Update(t.Context(), config))

	_, _, err := (Component{}).Plan(t.Context(), env, nil)
	require.ErrorContains(t, err, "RACER_DISK_PERCENT")
	require.Equal(t, before, liveDataplane(t, env).Spec.Template.Annotations[dataplaneConfigHash])
}

// One image serves GPU and CPU nodes, so no ConfigMap key selects another
// image. An unknown key such as RACER_CUDA, the renamed RACER_DATAPLANE_CUDA,
// fails the plan, since the dataplane would refuse it, and the image stays.
func TestDataplaneImage(t *testing.T) {
	env := testEnv(t, cacheObject("cache"))
	initialize(t, env)

	image := func() string { return liveDataplane(t, env).Spec.Template.Spec.Containers[0].Image }
	require.Equal(t, "mirror.test/unbounded/racer:v1", image())

	for _, value := range []string{"true", "false", "yes"} {
		config := &corev1.ConfigMap{}
		require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), config))
		config.Data = map[string]string{"RACER_CUDA": value}
		require.NoError(t, env.Client.Update(t.Context(), config))

		_, _, err := (Component{}).Plan(t.Context(), env, nil)
		require.ErrorContains(t, err, "RACER_CUDA is not a recognized setting")
		require.Equal(t, "mirror.test/unbounded/racer:v1", image(), "value %q", value)
	}
}

func TestDataplaneSettingsTableIsEmbedded(t *testing.T) {
	require.Contains(t, dataplaneSettings, workload.NVIDIAKey)
	require.Contains(t, dataplaneSettings, workload.ControlSeatsKey)
	require.Equal(t, "operator", dataplaneSettings[workload.NVIDIAKey].Owner)
	require.True(t, dataplaneSettings["RACER_POD_IP"].OperatorSet)
	require.False(t, dataplaneSettings["RACER_MAX_THREADS"].OperatorSet)
	require.NotContains(t, dataplaneSettings, "RACER_PEER_LISTEN")
	require.NotContains(t, dataplaneSettings, "RACER_SHARES")
}

// The table lists exactly the administrator settings and the wiring the
// operator sets on every Pod.
func TestDataplaneSettingsSurface(t *testing.T) {
	var settings, wiring []string

	for name, setting := range dataplaneSettings {
		switch {
		case !strings.HasPrefix(name, "RACER_"):
		case setting.OperatorSet:
			wiring = append(wiring, name)
		default:
			settings = append(settings, name)
		}
	}

	require.ElementsMatch(t, []string{
		"RACER_MAX_THREADS", "RACER_DISK_PERCENT", "RACER_ENABLE_RDMA", "RACER_ENABLE_GPU",
		"RACER_CONTROL_SEATS", "RACER_NVIDIA", "RACER_LOG",
	}, settings)

	ds, err := workload.DaemonSet(workload.DefaultConfig("custom-system", "racer:v1"))
	require.NoError(t, err)

	var podEnv []string

	for _, e := range ds.Spec.Template.Spec.Containers[0].Env {
		if strings.HasPrefix(e.Name, "RACER_") {
			podEnv = append(podEnv, e.Name)
		}
	}

	require.ElementsMatch(t, podEnv, wiring, "operator_set entries match the Pod's explicit env")
}

// Every default the dataplane would use passes the operator's checks.
func TestDataplaneSettingsDefaultsAreAccepted(t *testing.T) {
	for name, setting := range dataplaneSettings {
		if setting.Default == nil {
			continue
		}

		require.Empty(t, checkDataplaneValue(setting, *setting.Default), name)
	}
}

func TestDataplaneSettingsBoundsAndSteps(t *testing.T) {
	stepped := dataplaneSetting{Name: "RACER_TEST", Kind: "unsigned", Min: "2097152", Max: "18446744073709551615", Step: "2097152"}
	require.Empty(t, checkDataplaneValue(stepped, "4194304"))
	require.Contains(t, checkDataplaneValue(stepped, "3145728"), "multiple of 2097152")
	require.Contains(t, checkDataplaneValue(stepped, "0"), "from 2097152")

	for name, setting := range dataplaneSettings {
		if setting.Kind != "unsigned" || setting.Max == "18446744073709551615" {
			continue
		}

		maximum, err := strconv.ParseUint(setting.Max, 10, 64)
		require.NoError(t, err)
		require.NotEmpty(t, checkDataplaneValue(setting, strconv.FormatUint(maximum+1, 10)), name)
	}
}

func TestCheckDataplaneValueUnsignedBounds(t *testing.T) {
	unbounded := dataplaneSetting{Name: "RACER_TEST", Kind: "unsigned"}
	require.Empty(t, checkDataplaneValue(unbounded, "0"))
	require.Empty(t, checkDataplaneValue(unbounded, "18446744073709551615"))
	require.NotEmpty(t, checkDataplaneValue(unbounded, "x"))

	for field, setting := range map[string]dataplaneSetting{
		"min":  {Name: "RACER_TEST", Kind: "unsigned", Min: "a", Max: "10", Step: "1"},
		"max":  {Name: "RACER_TEST", Kind: "unsigned", Min: "0", Max: "-1", Step: "1"},
		"step": {Name: "RACER_TEST", Kind: "unsigned", Min: "0", Max: "10", Step: "1.5"},
	} {
		t.Run(field, func(t *testing.T) {
			rule := checkDataplaneValue(setting, "5")
			require.Contains(t, rule, "RACER_TEST")
			require.Contains(t, rule, "invalid "+field+" bound")
		})
	}
}
