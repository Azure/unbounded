// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package machina

import (
	"fmt"
	"os"

	"github.com/spf13/cobra"

	"github.com/Azure/unbounded/cmd/machina/internal/controller"
	"github.com/Azure/unbounded/internal/version"
)

func Run() {
	root := &cobra.Command{
		Use:   "machina",
		Short: "machina machine controller",
	}

	root.AddCommand(controller.NewCommand())
	root.AddCommand(version.Command())

	if err := root.Execute(); err != nil {
		fmt.Printf("error: %v\n", err)
		os.Exit(1)
	}
}
