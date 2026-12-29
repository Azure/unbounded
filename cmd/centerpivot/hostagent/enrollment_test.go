// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package hostagent

import (
	"testing"

	"github.com/stretchr/testify/assert"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
)

func TestEnrollmentAtWorkerStart(t *testing.T) {
	t.Parallel()

	gs := &goalstates.NodeStart{}
	assert.False(t, tridentConfig(gs).Enabled)
	gs.Kubelet.NodeLabels = map[string]string{names.ManagedLabel: "true", names.PausedLabel: "true"}
	cfg := tridentConfig(gs)
	assert.True(t, cfg.Enabled, "pausing new checks must not interrupt an update")
	assert.Equal(t, "centerpivot.unbounded-cloud.io", cfg.AnnotationPrefix)

	gs.Kubelet.NodeLabels[names.ManagedLabel] = "false"
	assert.False(t, tridentConfig(gs).Enabled)
}
