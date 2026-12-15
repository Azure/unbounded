// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package crds names the CRDs unbounded-operator installs when it starts, and
// how long that may take. kubectl-unbounded's install command checks these
// CRDs, and the operator chart's startup probe has to outlast the bootstrap.
// The bootstrap itself is private to the operator.
package crds

import "time"

// BootstrapTimeout bounds the complete CRD bootstrap, including manifest
// applies and waiting for every CRD to be served by the apiserver. The operator
// health server only binds after bootstrap, so the startupProbe budget in the
// operator's Helm chart must exceed this timeout.
const BootstrapTimeout = 4 * time.Minute

// Names is the complete set of CRDs owned and bootstrapped by the
// unbounded-operator.
var Names = [...]string{
	"machines.unbounded-cloud.io",
	"machineoperations.unbounded-cloud.io",
	"sites.unbounded-cloud.io",
	"machineconfigurations.unbounded-cloud.io",
	"machineoperationcredentials.unbounded-cloud.io",
	"machineconfigurationversions.unbounded-cloud.io",
	"machineclasses.unbounded-cloud.io",
	"machineallocations.unbounded-cloud.io",
	"sitenodeslices.net.unbounded-cloud.io",
	"gatewaypools.net.unbounded-cloud.io",
	"gatewaypoolnodes.net.unbounded-cloud.io",
	"sitegatewaypoolassignments.net.unbounded-cloud.io",
	"sitepeerings.net.unbounded-cloud.io",
	"gatewaypoolpeerings.net.unbounded-cloud.io",
	"clustercaches.racer.unbounded-cloud.io",
	"clustercacheprefills.racer.unbounded-cloud.io",
}
