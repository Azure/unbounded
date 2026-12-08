// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"encoding/json"
	"fmt"
	"maps"
	"math"
	"slices"
	"sort"
	"strconv"
	"strings"
	"unicode"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
	manifests "github.com/Azure/unbounded/deploy/racer"
)

// dataplaneSetting is one entry of the generated table.
type dataplaneSetting struct {
	Name    string   `json:"name"`
	Owner   string   `json:"owner"`
	Scope   string   `json:"scope"`
	Kind    string   `json:"kind"`
	Min     string   `json:"min"`
	Max     string   `json:"max"`
	Step    string   `json:"step"`
	Values  []string `json:"values"`
	Default *string  `json:"default"`
	// EmptyUnset marks settings where "" means unset, as Kubernetes expands
	// absent field references.
	EmptyUnset bool `json:"empty_unset"`
	// OperatorSet marks Pod wiring the operator sets as explicit env, so
	// administrators must not set it.
	OperatorSet bool `json:"operator_set"`
	// Retired marks a key that is not an administrator setting: one an
	// earlier release accepted, or a hidden test-only override. A release
	// dataplane logs a warning and ignores it unless RACER_TEST_OVERRIDES=1
	// is set, and the operator drops it from racer-settings. The entry
	// carries only the name.
	Retired bool `json:"retired"`
}

// dataplaneSettings indexes the generated table in deploy/racer by name. The
// checks below apply the same per-key rules the dataplane applies at startup,
// so a value it would refuse fails the operator plan instead of rolling Pods
// into a crash loop. Rules that need the node, such as whether its CPUs can run
// RACER_MAX_THREADS, are left to the dataplane.
var dataplaneSettings = func() map[string]dataplaneSetting {
	var list []dataplaneSetting

	if err := json.Unmarshal(manifests.DataplaneSettingsJSON, &list); err != nil {
		panic(fmt.Sprintf("parse dataplane-settings.json: %v", err))
	}

	settings := make(map[string]dataplaneSetting, len(list))
	for _, setting := range list {
		settings[setting.Name] = setting
	}

	return settings
}()

// maxDataplaneValueBytes mirrors MAX_VALUE_BYTES in cmd/racer/src/config/spec.rs.
const maxDataplaneValueBytes = 4096

// checkDataplaneValue applies one setting's syntax and bounds, returning the
// rule it breaks or "" when the value is accepted.
func checkDataplaneValue(setting dataplaneSetting, value string) string {
	if value == "" {
		if setting.EmptyUnset {
			return ""
		}

		return "must not be empty"
	}

	if len(value) > maxDataplaneValueBytes || strings.IndexFunc(value, unicode.IsControl) >= 0 {
		return fmt.Sprintf("must be at most %d bytes without control characters", maxDataplaneValueBytes)
	}

	switch setting.Kind {
	case "bool":
		if value != "true" && value != "false" {
			return "must be true or false"
		}
	case "enum":
		if !slices.Contains(setting.Values, value) {
			return "must be one of " + strings.Join(setting.Values, ", ")
		}
	case "unsigned":
		minimum, maximum, step, err := unsignedBounds(setting)
		if err != nil {
			return "cannot be checked: " + err.Error()
		}

		n, valid := dataplaneDecimal(value)
		if !valid || n < minimum || n > maximum {
			return fmt.Sprintf("must be an integer from %d to %d", minimum, maximum)
		}

		if step > 1 && n%step != 0 {
			return fmt.Sprintf("must be a multiple of %d", step)
		}
	}

	return ""
}

// unsignedBounds parses an unsigned setting's bounds from the generated table.
// An empty bound means none: Min defaults to 0, Max to the uint64 maximum, and
// Step to 1.
func unsignedBounds(setting dataplaneSetting) (minimum, maximum, step uint64, err error) {
	parse := func(field, raw string, fallback uint64) (uint64, error) {
		if raw == "" {
			return fallback, nil
		}

		n, err := strconv.ParseUint(raw, 10, 64)
		if err != nil {
			return 0, fmt.Errorf("setting %s has invalid %s bound %q: %w", setting.Name, field, raw, err)
		}

		return n, nil
	}

	if minimum, err = parse("min", setting.Min, 0); err != nil {
		return 0, 0, 0, err
	}

	if maximum, err = parse("max", setting.Max, math.MaxUint64); err != nil {
		return 0, 0, 0, err
	}

	if step, err = parse("step", setting.Step, 1); err != nil {
		return 0, 0, 0, err
	}

	return minimum, maximum, step, nil
}

// validateDataplaneConfig reports every racer-settings value the
// dataplane or operator would reject, sorted by key, in one error.
func validateDataplaneConfig(data map[string]string) error {
	problems := dataplaneConfigProblems(data, false)
	if len(problems) == 0 {
		return nil
	}

	return fmt.Errorf("ConfigMap %s is invalid, so the dataplane DaemonSet keeps its current configuration: %s", dataplaneConfigName, strings.Join(problems, "; "))
}

// dataplaneThreadFloor returns the smallest RACER_MAX_THREADS cap the managed
// dataplane runs with for the data's RDMA setting, and the threads it covers.
// RACER_ENABLE_RDMA defaults to auto, which reserves an RDMA owner thread on
// any node with RDMA hardware, so only an explicit false lowers the floor.
func dataplaneThreadFloor(data map[string]string, override bool) (uint64, string) {
	required, reason := uint64(minThreadsRDMA), fmt.Sprintf("including the I/O, crypto, job, Azure token, diagnostics, control plane, and RDMA owner threads (set RACER_ENABLE_RDMA=false to allow %d)", minThreads)
	if rdma, ok := data["RACER_ENABLE_RDMA"]; rdma == "false" || override && !ok {
		required, reason = minThreads, "including the I/O, crypto, job, Azure token, diagnostics, and control plane threads"
	}

	return required, reason
}

// dataplaneConfigProblems returns every RACER_* value in data the dataplane
// or operator would reject, sorted by key. Other keys are ignored. Override
// env is checked without racer-settings, so it accepts keys the dataplane
// logs and ignores, and checks RACER_MAX_THREADS against RACER_ENABLE_RDMA
// only when the override sets both. A valid cap below the managed floor is
// not rejected: the dataplane raises it at startup.
func dataplaneConfigProblems(data map[string]string, override bool) []string {
	var problems []string

	add := func(key, rule string) {
		problems = append(problems, key+" "+rule)
	}

	for key, value := range data {
		if !strings.HasPrefix(key, "RACER_") {
			continue
		}

		setting, known := dataplaneSettings[key]

		switch {
		case isRetiredSetting(key):
			add(key, "is retired and has no effect; remove it")
		case !known:
			add(key, "is not a recognized setting; unknown RACER_* variables fail dataplane startup")
		case setting.OperatorSet:
			add(key, "is set by the operator; remove it")
		default:
			if rule := checkDataplaneValue(setting, value); rule != "" {
				add(key, rule)
			}
		}
	}

	if value, ok := data[workload.ControlSeatsKey]; ok && value != "auto" {
		// The runtime accepts only the canonical decimal form, so reject
		// leading zeros, signs, and whitespace before Pods roll.
		seats, err := strconv.ParseUint(value, 10, 8)
		if err != nil || strconv.FormatUint(seats, 10) != value || seats < 1 || seats > workload.MaxControlSeats {
			add(workload.ControlSeatsKey, fmt.Sprintf("must be auto or an integer from 1 to %d", workload.MaxControlSeats))
		}
	}

	if value, ok := data["RACER_MAX_THREADS"]; ok {
		required, reason := dataplaneThreadFloor(data, override)

		// A below-floor cap is a warning, not an error: the dataplane raises
		// it to the floor at startup, so an old racer-settings cannot stall
		// the DaemonSet rollout. Non-integer values still fail.
		if _, valid := dataplaneDecimal(value); !valid {
			add("RACER_MAX_THREADS", fmt.Sprintf("must be an integer of at least %d, %s", required, reason))
		}
	}

	sort.Strings(problems)

	return problems
}

// dataplaneConfigWarnings returns the below-floor settings the dataplane
// raises to its own minimum at startup, sorted by key. They do not fail
// reconciliation. Override env is checked with the same rules as
// dataplaneConfigProblems.
func dataplaneConfigWarnings(data map[string]string, override bool) []string {
	var warnings []string

	if value, ok := data["RACER_MAX_THREADS"]; ok {
		required, reason := dataplaneThreadFloor(data, override)
		setting := dataplaneSettings["RACER_MAX_THREADS"]

		// Invalid values are reported as problems, not warnings.
		if threads, valid := dataplaneDecimal(value); valid && checkDataplaneValue(setting, value) == "" && threads < required {
			warnings = append(warnings, fmt.Sprintf("RACER_MAX_THREADS=%d is below the managed minimum %d, %s; the dataplane raises it at startup", threads, required, reason))
		}
	}

	sort.Strings(warnings)

	return warnings
}

// dataplaneDecimal mirrors the dataplane's text and decimal rules: nonempty,
// at most 4096 bytes, no control characters, ASCII digits only, and within
// the u64 range.
func dataplaneDecimal(value string) (uint64, bool) {
	if value == "" || len(value) > 4096 || strings.IndexFunc(value, func(r rune) bool { return r < '0' || r > '9' || unicode.IsControl(r) }) >= 0 {
		return 0, false
	}

	trimmed := strings.TrimLeft(value, "0")
	if trimmed == "" {
		return 0, true
	}

	n, err := strconv.ParseUint(trimmed, 10, 64)

	return n, err == nil
}

// earlierRetiredSettings lists retired keys that an administrator or an
// earlier template may have left in racer-settings and that the generated
// table may not name: keys earlier releases renamed or retired, the
// RACER_WARM_* keys earlier templates seeded but no released dataplane read,
// and the settings of features removed from the dataplane.
var earlierRetiredSettings = []string{
	"RACER_SLAB_BYTES",
	"RACER_FREE_SEGMENT_RESERVE",
	"RACER_ACTIVE_PATH_SEARCHES",
	"RACER_CONNECTIONS_PER_NEIGHBOR",
	"RACER_ORIGIN_CONNECTIONS_PER_CACHE",
	"RACER_SEND_CRC_PAIR",
	"RACER_TRUST_BUNDLE",
	"RACER_SERVICE_ACCOUNT_TOKEN",
	"RACER_API_CA",
	"RACER_API_TOKEN",
	"RACER_PEER_PORT",

	"RACER_WARM_MAX_TTL_SECS",
	"RACER_WARM_FILL_TIMEOUT_SECS",
	"RACER_WARM_MAX_JOBS",
	"RACER_WARM_WINDOW_PAGES",

	"RACER_SHARES",
	"RACER_PIPES",
	"RACER_PIPES_PER_WORKER",
	"RACER_OPAQUE_RELAY",
	"RACER_PEER_RECEIVE_MAX",
	"RACER_PEER_RECEIVE_QUEUE_MAX",
	"RACER_PEER_RECEIVE_WAIT_MS",
	"RACER_RDMA_BREAKER",
	"RACER_RDMA_BREAKER_COOLDOWN_MS",
	"RACER_RDMA_BREAKER_MAX_COOLDOWN_MS",
	"RACER_RANGE_SPILL_PAGES",
	"RACER_RETAINED_SEGMENT_PERCENT",
}

// isRetiredSetting reports whether key is a RACER_* key that an earlier
// release accepted and the current dataplane ignores.
func isRetiredSetting(key string) bool {
	return dataplaneSettings[key].Retired || slices.Contains(earlierRetiredSettings, key)
}

// migrateRetiredSettings returns data without retired keys, and whether it
// dropped any. The input is not modified. Retired settings are sized
// automatically or fixed now, so no value carries over to another key.
func migrateRetiredSettings(data map[string]string) (map[string]string, bool) {
	var out map[string]string

	for key := range data {
		if !isRetiredSetting(key) {
			continue
		}

		if out == nil {
			out = maps.Clone(data)
		}

		delete(out, key)
	}

	if out == nil {
		return data, false
	}

	return out, true
}
