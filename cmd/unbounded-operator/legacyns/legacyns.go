// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package legacyns names the namespaces earlier releases ran in, before every
// component moved to one namespace. unbounded-operator's reaper migrates what
// is left in them and then deletes them, so kubectl-unbounded refuses to
// install into one.
package legacyns

import "slices"

const (
	// Kube is where machina and metalman ran before the move to
	// unbounded-system.
	Kube = "unbounded-kube"

	// Net is where unbounded-net ran before the move.
	Net = "unbounded-net"
)

// Names lists every legacy namespace. The reaper migrates from all of them
// unless it is configured with others.
var Names = [...]string{Kube, Net}

// Is reports whether ns is a legacy namespace.
func Is(ns string) bool {
	return slices.Contains(Names[:], ns)
}
