// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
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
