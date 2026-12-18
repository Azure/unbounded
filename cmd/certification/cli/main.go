// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"fmt"
	"os"

	"github.com/Azure/unbounded/cmd/certification/internal/cli"
	"github.com/Azure/unbounded/internal/version"
)

func main() {
	cmd := cli.Command()
	cmd.Version = version.Version + " (commit: " + version.GitCommit + ")"

	cmd.CompletionOptions.DisableDefaultCmd = true
	if err := cmd.Execute(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
