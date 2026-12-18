// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/cmd"
	"github.com/Azure/unbounded/cmd/centerpivot/operatorapi"
)

const policies = `policies:
- name: workers
  nebraskaURL: https://example.com/v1/update
  apps:
  - name: standard
    appID: com.example.os
    defaultTrack: stable
`

func TestIndependentInstallation(t *testing.T) {
	t.Parallel()

	templates := filepath.Join("..", "..", "..", "..", "deploy", "centerpivot")

	o := options{namespace: "test-system", image: "example.com/cp:test", prefix: "updates.example.com", selector: "example.com/worker=yes"}
	for _, operations := range []bool{false, true} {
		o.operations = operations
		out := t.TempDir()
		require.NoError(t, o.render(templates, out, []byte(policies)))

		read := func(file string) []byte {
			t.Helper()

			b, err := os.ReadFile(filepath.Join(out, file))
			require.NoError(t, err)

			return b
		}

		assert.NoFileExists(t, filepath.Join(out, "00-policies.yaml"))
		require.ErrorContains(t, o.render(templates, out, []byte(policies)), "empty directory")

		var install corev1.ConfigMap
		require.NoError(t, yaml.Unmarshal(read("02-configmap.yaml"), &install))

		config := filepath.Join(out, "controller.yaml")
		require.NoError(t, os.WriteFile(config, []byte(install.Data["config.yaml"]), 0o600))
		cfg, err := cmd.LoadConfig(config)
		require.NoError(t, err)
		ctl, err := operatorapi.ReadControl(install.Data[operatorapi.ControlKey])
		require.NoError(t, err)
		assert.True(t, ctl.Enabled)
		assert.Equal(t, operations, cfg.MachineOperations)
		assert.Equal(t, []operatorapi.Source{{NebraskaURL: "https://example.com/v1/update", AppID: "com.example.os"}}, ctl.Allowed)

		policy := string(read("00-admission.yaml"))
		assert.Contains(t, policy, "https://example.com/v1/update")
		assert.Contains(t, policy, "com.example.os")
		assert.Contains(t, policy, o.prefix+"/update-request")

		rbac := string(read("01-rbac.yaml"))
		assert.Equal(t, operations, strings.Contains(rbac, `"machineoperations"`))
		assert.NotContains(t, rbac, `"sites"`)
		assert.NotContains(t, rbac, `"machineconfigurationversions"`)

		var ds appsv1.DaemonSet
		require.NoError(t, yaml.Unmarshal(read("04-node-info.yaml"), &ds))
		assert.Equal(t, cfg.NodeInfoSelector, ds.Spec.Template.Spec.NodeSelector)

		var dep appsv1.Deployment
		require.NoError(t, yaml.Unmarshal(read("03-deployment.yaml"), &dep))
		assert.Equal(t, o.image, dep.Spec.Template.Spec.Containers[0].Image)
		term := dep.Spec.Template.Spec.Affinity.NodeAffinity.RequiredDuringSchedulingIgnoredDuringExecution.NodeSelectorTerms[0].MatchExpressions[0]
		assert.Equal(t, corev1.NodeSelectorOpNotIn, term.Operator)
		assert.Equal(t, "example.com/worker", term.Key)
		assert.Equal(t, []string{"yes"}, term.Values)
	}

	require.Error(t, o.render(templates, filepath.Join(templates, "rendered"), []byte(policies)))
	o.previous = filepath.Join(t.TempDir(), "previous.json")
	require.NoError(t, os.WriteFile(o.previous, []byte(`{"enabled":true,"allowedSources":[{"nebraskaURL":"https://previous.example.com","appID":"old"}]}`), 0o600))
	out := t.TempDir()
	require.NoError(t, o.render(templates, out, []byte(policies)))
	data, err := os.ReadFile(filepath.Join(out, "02-configmap.yaml"))
	require.NoError(t, err)

	var cm corev1.ConfigMap
	require.NoError(t, yaml.Unmarshal(data, &cm))
	ctl, err := operatorapi.ReadControl(cm.Data[operatorapi.ControlKey])
	require.NoError(t, err)
	require.Len(t, ctl.Retained, 1)
	assert.Equal(t, "old", ctl.Retained[0].AppID)
	require.Len(t, ctl.Allowed, 1)
	assert.Equal(t, "com.example.os", ctl.Allowed[0].AppID)

	data, err = os.ReadFile(filepath.Join(out, "00-admission.yaml"))
	require.NoError(t, err)
	assert.Contains(t, string(data), "previous.example.com")

	o.selector = "not a selector"
	require.Error(t, o.render(templates, t.TempDir(), []byte(policies)))
}
