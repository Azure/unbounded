// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operator

import (
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/components/machina"
	netcomponent "github.com/Azure/unbounded/cmd/unbounded-operator/internal/components/net"
)

// The legacy reaper (migrate.go) verifies component rollout by comparing the
// pod-template config-hash annotations the components stamp, and migrates the
// machina config using the same endpoint-merge logic. These aliases keep that
// single source of truth in the component packages while the reaper references
// the historical operator-local names.
const (
	netConfigHashAnnotation     = netcomponent.ConfigHashAnnotation
	machinaConfigHashAnnotation = machina.ConfigHashAnnotation
)

// setMachinaAPIServerEndpoint forwards to the machina component's endpoint merge
// so the reaper and the component write machina config identically.
func setMachinaAPIServerEndpoint(config, endpoint string) (string, error) {
	return machina.SetAPIServerEndpoint(config, endpoint)
}
