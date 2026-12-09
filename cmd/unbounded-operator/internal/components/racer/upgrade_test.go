// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/unbounded-operator/confighash"
)

// TestUpgradeFromV027Settings guards the v0.27.0 upgrade path. That release's
// racer-settings contains names the dataplane now retires, and may cap threads
// below the managed floor. Both must be accepted, or the operator never rolls
// the new DaemonSet.
func TestUpgradeFromV027Settings(t *testing.T) {
	t.Run("default racer-settings", func(t *testing.T) {
		data := v027DefaultSettings(t)
		require.Len(t, data, 10)
		require.NoError(t, validateDataplaneConfig(data))
		require.Equal(t, []string{
			"RACER_CHECKPOINT_BYTES is retired and ignored",
			"RACER_DISK_PAGE_ENTRIES is retired and ignored",
			"RACER_FREE_SEGMENT_RESERVE_PER_WORKER is retired and ignored",
			"RACER_METADATA_ENTRIES is retired and ignored",
			"RACER_RETAINED_SEGMENT_PERCENT is retired and ignored",
			"RACER_SEGMENT_BYTES is retired and ignored",
			"RACER_SHARES is retired and ignored",
			"RACER_SLAB_BYTES_PER_WORKER is retired and ignored",
		}, dataplaneConfigWarnings(data, false))
	})

	t.Run("below-floor thread caps", func(t *testing.T) {
		// v0.27.0 accepted 3 with RDMA off and 4 otherwise. Every one of
		// those caps must still validate and warn, with the dataplane
		// raising it to the current managed floor.
		for _, tc := range []struct{ rdma, cap string }{
			{"auto", "3"},
			{"auto", "4"},
			{"auto", "5"},
			{"auto", "6"},
			{"true", "4"},
			{"true", "5"},
			{"true", "6"},
			{"false", "3"},
			{"false", "4"},
			{"false", "5"},
		} {
			data := v027DefaultSettings(t)
			data["RACER_ENABLE_RDMA"] = tc.rdma
			data["RACER_MAX_THREADS"] = tc.cap

			require.NoError(t, validateDataplaneConfig(data), "rdma=%s cap=%s", tc.rdma, tc.cap)

			warnings := dataplaneConfigWarnings(data, false)

			floor, reason := "7", "including the I/O, crypto, job, Azure token, diagnostics, control plane, and RDMA owner threads (set RACER_ENABLE_RDMA=false to allow 6)"
			if tc.rdma == "false" {
				floor, reason = "6", "including the I/O, crypto, job, Azure token, diagnostics, and control plane threads"
			}

			require.Contains(t, warnings, "RACER_MAX_THREADS="+tc.cap+" is below the managed minimum "+floor+", "+reason+"; the dataplane raises it at startup")
		}
	})

	t.Run("every v0.27.0 setting name", func(t *testing.T) {
		names := v027SettingNames(t)
		require.Len(t, names, 126)

		data := make(map[string]string, len(names))

		for _, name := range names {
			setting, accepted := dataplaneSettings[name]
			if !accepted {
				// Every name the old table accepted must be either current or
				// explicitly retired, never unknown.
				require.True(t, retiredDataplaneSettings[name], "%s is neither accepted nor retired", name)
			}

			if accepted && setting.OperatorSet {
				// Pod wiring is set by the operator, not racer-settings.
				continue
			}

			data[name] = v027SettingValue(name)
		}

		require.NoError(t, validateDataplaneConfig(data))

		warnings := dataplaneConfigWarnings(data, false)
		for name := range data {
			if retiredDataplaneSettings[name] {
				require.Contains(t, warnings, name+" is retired and ignored")
			} else {
				require.NotContains(t, warnings, name+" is retired and ignored")
			}
		}
	})

	t.Run("install plan", func(t *testing.T) {
		env := testEnv(t, cacheObject("cache"))
		initialize(t, env)

		live := &corev1.ConfigMap{}
		require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), live))
		live.Data = v027DefaultSettings(t)
		require.NoError(t, env.Client.Update(t.Context(), live))

		plan, result, err := (Component{}).Plan(t.Context(), env, nil)
		require.NoError(t, err)
		require.True(t, result.Ready)
		dataplaneOp(t, plan)

		persist(t, env, plan)

		require.NoError(t, env.Client.Get(t.Context(), objectKey(env, dataplaneConfigName), live))
		require.Equal(t, confighash.Sum(live), liveDataplane(t, env).Spec.Template.Annotations[dataplaneConfigHash])
	})
}

// v027DefaultSettings reads the testdata copy of the v0.27.0 template data.
func v027DefaultSettings(t *testing.T) map[string]string {
	t.Helper()

	raw, err := os.ReadFile(filepath.Join("testdata", "racer-settings-v0.27.0.yaml"))
	require.NoError(t, err)

	config := &corev1.ConfigMap{}
	require.NoError(t, yaml.Unmarshal(raw, config))
	require.Equal(t, dataplaneConfigName, config.Name)

	return config.Data
}

// v027SettingNames lists every name in the v0.27.0 dataplane settings table.
func v027SettingNames(t *testing.T) []string {
	t.Helper()

	var names []string

	for line := range strings.Lines(strings.TrimSpace(v027SettingNamesText)) {
		if name := strings.TrimSpace(line); name != "" {
			names = append(names, name)
		}
	}

	return names
}

// v027SettingValue returns a value the current table accepts for an old name
// that is still an administrator setting. Retired names ignore their value.
func v027SettingValue(name string) string {
	switch name {
	case "RACER_MAX_THREADS":
		return "8"
	case "RACER_ENABLE_RDMA", "RACER_ENABLE_GPU", "RACER_CONTROL_SEATS":
		return "auto"
	case "RACER_NVIDIA":
		return "env"
	default:
		return "1"
	}
}

const v027SettingNamesText = `RACER_ACTIVE_PATH_SEARCHES_PER_WORKER
RACER_ADMISSION_HISTORY_BYTES
RACER_ADMISSION_MODE
RACER_ADMISSION_PERIOD_SECS
RACER_ALLOW_SMT
RACER_AZURE_AUTHORITY_HOST
RACER_AZURE_FEDERATED_TOKEN_FILE
RACER_CACHED_PATHS
RACER_CACHED_PATHS_PER_WORKER
RACER_CACHE_ORIGIN_CONNECTIONS_PER_WORKER
RACER_CHECKPOINT_BYTES
RACER_CIPHERTEXT_BYTES
RACER_CIPHERTEXT_BYTES_PER_WORKER
RACER_CLIENT_CONNECTIONS
RACER_CLIENT_CONNECTIONS_PER_WORKER
RACER_CLUSTER_ID
RACER_CONTROL_ENDPOINT
RACER_CONTROL_LISTEN
RACER_CONTROL_SEATS
RACER_CONTROL_TOKEN
RACER_CONTROL_TRUST_BUNDLE
RACER_CRYPTO_HELPERS
RACER_DAEMONSET
RACER_DEVICE_BUSY_WAIT_SECS
RACER_DEVICE_DIRECTORY
RACER_DIAGNOSTICS_LISTEN
RACER_DIRTY_BYTES
RACER_DIRTY_BYTES_PER_WORKER
RACER_DISK_PAGE_ENTRIES
RACER_ENABLE_GPU
RACER_ENABLE_RDMA
RACER_FLIGHTS
RACER_FLIGHTS_PER_WORKER
RACER_FREE_SEGMENT_RESERVE_PER_WORKER
RACER_GPU_LANDING_BYTES
RACER_GPU_PCI_P2PDMA
RACER_GPU_PEER
RACER_GPU_STAGING_BYTES
RACER_HEADER_BYTES
RACER_IDENTITY_DIRECTORY
RACER_IO_WORKERS
RACER_KUBE_API_CA
RACER_KUBE_API_TOKEN
RACER_MAX_THREADS
RACER_MEMORY_PRESSURE
RACER_METADATA_ENTRIES
RACER_METADATA_ENTRIES_PER_WORKER
RACER_NAMESPACE
RACER_NEIGHBOR_CONNECTIONS_PER_WORKER
RACER_NODE_NAME
RACER_NVIDIA
RACER_OBJECT_IMAGE
RACER_OPAQUE_RELAY
RACER_ORIGIN_TRUST_BUNDLE
RACER_OUTBOUND_CONNECTIONS
RACER_OUTBOUND_CONNECTIONS_PER_WORKER
RACER_PAGE_BYTES
RACER_PAGE_HEDGE_BYTES
RACER_PAGE_HEDGE_DELAY_MS
RACER_PAGE_HEDGE_SLOTS
RACER_PATH_CACHE_BYTES
RACER_PATH_CACHE_BYTES_PER_WORKER
RACER_PEER_ADMISSION_RECOVERY_MS
RACER_PEER_ATTEMPT_TIMEOUT_MS
RACER_PEER_CONNECTIONS
RACER_PEER_CONNECTIONS_PER_WORKER
RACER_PEER_INFLIGHT_MAX
RACER_PEER_LISTEN
RACER_PEER_PER_NEIGHBOR_MAX
RACER_PEER_RECEIVE_MAX
RACER_PEER_RECEIVE_QUEUE_MAX
RACER_PEER_RECEIVE_WAIT_MS
RACER_PEER_TCP_NODELAY
RACER_PIPES
RACER_PIPES_PER_WORKER
RACER_PLACEMENT_CACHE_BYTES
RACER_PLACEMENT_CACHE_BYTES_PER_WORKER
RACER_PLAINTEXT_BYTES
RACER_PLAINTEXT_BYTES_PER_WORKER
RACER_POD_IP
RACER_POD_IPS
RACER_POD_NAME
RACER_POD_UID
RACER_PPROF_ENABLED
RACER_PREFETCH_CONCURRENT_FILLS
RACER_PREFETCH_DEFAULT_PENDING_BYTES
RACER_PREFETCH_MAX_ATTEMPTS
RACER_PREFETCH_MAX_BODY_BYTES
RACER_PREFETCH_MAX_PENDING_BYTES
RACER_PREFETCH_MAX_REFS
RACER_PREFETCH_MAX_TICKETS
RACER_PREFETCH_MAX_TTL_SECS
RACER_PREFETCH_MAX_WAIT_SECS
RACER_PREFETCH_NODE_PENDING_BYTES
RACER_PREFETCH_ORIGIN_BYTES_PER_SEC
RACER_PREFETCH_TICKET_RETENTION_SECS
RACER_QUEUE_ENTRIES
RACER_QUEUE_ENTRIES_PER_WORKER
RACER_RANGE_SPILL_PAGES
RACER_RANGE_WINDOW_PAGES
RACER_RDMA_BREAKER
RACER_RDMA_BREAKER_COOLDOWN_MS
RACER_RDMA_BREAKER_MAX_COOLDOWN_MS
RACER_RDMA_CM_PORT
RACER_RDMA_PAGE_TIMEOUT_MS
RACER_READER_STALL_TIMEOUT_MS
RACER_REGISTERED_BYTES
RACER_REGISTERED_BYTES_PER_WORKER
RACER_RELAY_TRANSFERS
RACER_RELAY_TRANSFERS_PER_WORKER
RACER_REPLICA_SELECTION
RACER_REQUEST_CONTEXT_BYTES
RACER_REQUEST_CONTEXT_BYTES_PER_WORKER
RACER_REQUEST_TIMEOUT_MS
RACER_RETAINED_PAGE_KEYS
RACER_RETAINED_SEGMENT_PERCENT
RACER_RETAINED_SNAPSHOTS
RACER_SEGMENT_BYTES
RACER_SEND_TAG_PAIR
RACER_SERVICE_ACCOUNT
RACER_SHARES
RACER_SHUTDOWN_TIMEOUT_MS
RACER_SLAB_BYTES_PER_WORKER
RACER_SLAB_DIRECTORY
RACER_WAITERS_PER_FLIGHT
RACER_WEBHOOK_LISTEN`
