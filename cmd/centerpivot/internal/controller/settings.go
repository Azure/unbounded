// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

type (
	Settings = rollout.Settings
	App      = rollout.App
)

const (
	grantMargin             = rollout.GrantMargin
	DefaultCheckInterval    = rollout.DefaultCheckInterval
	DefaultUpdateTimeout    = rollout.DefaultUpdateTimeout
	DefaultStatusDeadline   = rollout.DefaultStatusDeadline
	DefaultDrainDeadline    = rollout.DefaultDrainDeadline
	DefaultRestartDeadline  = rollout.DefaultRestartDeadline
	DefaultRecoveryDeadline = rollout.DefaultRecoveryDeadline
	DefaultSettleTime       = rollout.DefaultSettleTime
)

// SettingsFor returns the active rollout settings, if enabled.
func SettingsFor(site *unboundedv1alpha3.Site) (Settings, bool) {
	if !site.Spec.CenterPivotEnabled() {
		return Settings{}, false
	}

	spec := site.Spec.Components.CenterPivot

	policy := rollout.Spec{
		NebraskaURL:              spec.NebraskaURL,
		CAConfigMap:              spec.CAConfigMap,
		MaxUnavailable:           spec.MaxUnavailable,
		CheckInterval:            spec.CheckInterval,
		UpdateTimeout:            spec.UpdateTimeout,
		StatusDeadline:           spec.StatusDeadline,
		DrainDeadline:            spec.DrainDeadline,
		RestartDeadline:          spec.RestartDeadline,
		RecoveryDeadline:         spec.RecoveryDeadline,
		SettleTime:               spec.SettleTime,
		DeleteEmptyDirData:       spec.DeleteEmptyDirData,
		MovePodsWithNoController: spec.MovePodsWithNoController,
	}
	for _, app := range spec.Apps {
		policy.Apps = append(policy.Apps, App(app))
	}

	return policy.Settings(), true
}
