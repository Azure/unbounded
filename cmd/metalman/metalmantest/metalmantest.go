// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package metalmantest gives other components' tests access to metalman's
// command-line flags. The operator uses it to check that documented override
// examples pass only flags metalman accepts.
package metalmantest

import (
	"github.com/spf13/cobra"

	"github.com/Azure/unbounded/cmd/metalman/internal/commands"
)

// ServePXECommand returns the serve-pxe command, which the metalman container
// runs. Its flags are the ones extraArgs can set.
func ServePXECommand() *cobra.Command {
	return commands.ServePXECmd()
}
