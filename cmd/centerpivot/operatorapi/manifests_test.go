// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operatorapi

import (
	"io/fs"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	centerpivotmanifests "github.com/Azure/unbounded/deploy/centerpivot"
)

// TestNodeInfoReadsTheAgentsVersionKey checks that the node-info DaemonSet
// publishes the version from the os-release key the host agent tells
// trident-acl-agent to report. With two keys, centerpivot would check
// Nebraska with one version while the agent reports another.
func TestNodeInfoReadsTheAgentsVersionKey(t *testing.T) {
	t.Parallel()

	data, err := fs.ReadFile(centerpivotmanifests.Manifests, "04-node-info.yaml")
	require.NoError(t, err)

	daemonSet := &appsv1.DaemonSet{}
	require.NoError(t, yaml.Unmarshal(data, daemonSet))
	require.Len(t, daemonSet.Spec.Template.Spec.Containers, 1)

	assert.Contains(t, daemonSet.Spec.Template.Spec.Containers[0].Args, "--version-key="+names.VersionKey)
}
