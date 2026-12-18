// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package rollout

import (
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

const policyYAML = `policies:
- name: workers
  nebraskaURL: https://updates.example.com/v1/update
  apps:
  - name: standard
    appID: com.example.os
    defaultTrack: pin-202606.29.0+standard
  maxUnavailable: 1
  checkInterval: 20m
  movePodsWithNoController: true
`

func sourcesFor(data []byte) ([]Source, error) {
	d, err := Decode(data)
	if err != nil {
		return nil, err
	}

	return d.Sources()
}

func TestPolicyFile(t *testing.T) {
	t.Parallel()

	sources, err := sourcesFor([]byte(policyYAML))
	require.NoError(t, err)
	assert.Equal(t, []Source{{"https://updates.example.com/v1/update", "com.example.os"}}, sources)

	entries, err := Decode([]byte(policyYAML))
	require.NoError(t, err)

	s := entries.Policies["workers"].Settings
	assert.Equal(t, 20*time.Minute, s.CheckInterval)
	assert.Equal(t, DefaultRestartDeadline, s.RestartDeadline)
	assert.True(t, s.Drain.Force)
	assert.Equal(t, 1, s.Slots(5000))

	for _, bad := range []string{
		"", "policies: null", "policies: [", policyYAML + "---\npolicies: []", policyYAML + "  unsupported: true\n", policyYAML + "  enabled: true\n",
		policyYAML + "  checkInterval: 1h\n", strings.ReplaceAll(policyYAML, "20m", "0s"),
		strings.ReplaceAll(policyYAML, "https:", "http:"), strings.ReplaceAll(policyYAML, "workers", "BAD"),
		strings.ReplaceAll(policyYAML, "maxUnavailable: 1", "maxUnavailable: 101%"),
		strings.ReplaceAll(policyYAML, "standard", "BAD"), strings.ReplaceAll(policyYAML, "com.example.os", `""`),
		policyYAML + "  updateTimeout: 10m\n", policyYAML + "  caConfigMap: invalid/name\n",
		policyYAML + strings.TrimPrefix(policyYAML, "policies:\n"),
		strings.ReplaceAll(policyYAML, "  maxUnavailable", "  - name: standard\n    appID: other\n  maxUnavailable"),
	} {
		_, err := sourcesFor([]byte(bad))
		require.Error(t, err, bad)
	}
}

func TestValidationIsolatesPolicies(t *testing.T) {
	t.Parallel()

	second := strings.ReplaceAll(strings.TrimPrefix(policyYAML, "policies:\n"), "workers", "second")
	for _, suffix := range []string{"  updateTimeout: 1h\n", "  statusDeadline: 2000000h\n", "  recoveryDeadline: -1m\n"} {
		doc, err := Decode([]byte(policyYAML + second + suffix))
		require.NoError(t, err)
		sources, err := doc.Sources()
		require.ErrorContains(t, err, "second")
		require.Len(t, sources, 1)
		assert.NoError(t, doc.Policies["workers"].Invalid)
	}

	doc, err := Decode([]byte(policyYAML + second + "  restartDeadline: 30m\n"))
	require.NoError(t, err)
	assert.Equal(t, doc.Policies["workers"].Revision, doc.Policies["second"].Revision, "explicit defaults are equivalent")
	sources, err := doc.Sources()
	require.NoError(t, err)
	assert.Len(t, sources, 1)
}

func TestStrictPermissions(t *testing.T) {
	t.Parallel()

	settings := Spec{NebraskaURL: "https://example.com"}.Settings()
	settings.StatusDeadline = -time.Hour
	require.ErrorContains(t, settings.Validate(), "positive")

	_, err := Decode([]byte(policyYAML + "  NebraskaURL: https://example.com\n"))
	require.ErrorContains(t, err, "NebraskaURL")

	s := Source{NebraskaURL: "https://example.com", AppID: "os"}

	require.NoError(t, ValidateSources(nil))
	require.NoError(t, ValidateSources([]Source{s}))

	for _, other := range []Source{s, {"https://:443", "os"}, {"https://user@example.com", "os"}, {"https://example.com", " other"}} {
		require.Error(t, ValidateSources([]Source{s, other}))
	}
}

func TestGlobalStop(t *testing.T) {
	t.Parallel()

	for _, value := range []string{"null", `"true"`, "1"} {
		_, err := Decode([]byte("emergencyStop: " + value + "\n" + policyYAML))
		require.Error(t, err)
	}

	doc, err := Decode([]byte("emergencyStop: true"))
	require.NoError(t, err)
	assert.True(t, doc.EmergencyStop)

	_, err = Decode([]byte(policyYAML + "  emergencyStop: true\n"))
	require.Error(t, err)
}

func TestUnavailableBudget(t *testing.T) {
	t.Parallel()

	for _, v := range []string{"-2147483649", "2147483648", `"2"`, "1.5", "true", "-1%", "+1%", "01%", "1.5%", "101%", `"10% "`} {
		_, err := sourcesFor([]byte(strings.ReplaceAll(policyYAML, "maxUnavailable: 1", "maxUnavailable: "+v)))
		require.Error(t, err, v)
	}

	for _, v := range []string{"-2147483648", "-1", "0", "2147483647", "0%", "1%", "100%"} {
		_, err := sourcesFor([]byte(strings.ReplaceAll(policyYAML, "maxUnavailable: 1", "maxUnavailable: "+v)))
		require.NoError(t, err, v)
	}
}
