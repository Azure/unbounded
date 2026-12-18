// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"io"

	"github.com/spf13/cobra"
	"k8s.io/cli-runtime/pkg/genericclioptions"
)

func Command() *cobra.Command {
	configFlags := genericclioptions.NewConfigFlags(true)
	cmd := &cobra.Command{Use: "certification", Short: "Operate Unbounded Certification certification suites and manifests"}
	configFlags.AddFlags(cmd.PersistentFlags())
	schemaCmd := &cobra.Command{Use: "schema", Short: "Print the JSON Schema for suite.yaml", Args: cobra.NoArgs, RunE: func(cmd *cobra.Command, _ []string) error {
		_, err := io.WriteString(cmd.OutOrStdout(), suiteConfigJSONSchema)
		return err
	}}
	cmd.AddCommand(newSuiteApplyCommand(configFlags), newSuiteExportCommand(configFlags), schemaCmd, newStatusCommand(configFlags), newManifestsCommand())

	return cmd
}
