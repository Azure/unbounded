// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"cmp"
	"errors"
	"fmt"
	"os"
	"path/filepath"

	"github.com/spf13/cobra"

	"github.com/Azure/unbounded/cmd/certification/manifests"
)

func newManifestsCommand() *cobra.Command {
	manifestsCmd := &cobra.Command{Use: "manifests", Short: "Initialize and render Unbounded Certification deployment manifests"}

	var (
		initOutput, configPath string
		initForce              bool
		renderCfg              manifests.Config
	)

	initCmd := &cobra.Command{
		Use: "init", Short: "Create a starter CertificationManifestConfig YAML file", Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			if err := os.MkdirAll(filepath.Dir(initOutput), 0o755); err != nil {
				return err
			}

			flags := os.O_WRONLY | os.O_CREATE | os.O_TRUNC
			if !initForce {
				flags = os.O_WRONLY | os.O_CREATE | os.O_EXCL
			}

			f, err := os.OpenFile(initOutput, flags, 0o644)
			if err != nil {
				if errors.Is(err, os.ErrExist) {
					return fmt.Errorf("%s already exists (use --force to overwrite)", initOutput)
				}

				return err
			}

			_, writeErr := f.WriteString(manifests.StarterConfigYAML())
			if closeErr := f.Close(); writeErr != nil || closeErr != nil {
				return cmp.Or(writeErr, closeErr)
			}

			_, err = fmt.Fprintf(cmd.OutOrStdout(), "wrote %s\n", initOutput)

			return err
		},
	}
	initCmd.Flags().StringVar(&initOutput, "output", "certification-manifests.yaml", "Output path for starter config")
	initCmd.Flags().BoolVar(&initForce, "force", false, "Overwrite existing output file")

	renderCmd := &cobra.Command{
		Use: "render", Short: "Render deployment manifests from config file or CERTIFICATION_* environment variables", Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			var (
				cfg manifests.ManifestConfig
				err error
			)
			if configPath != "" {
				cfg, err = manifests.LoadConfig(configPath)
			} else {
				cfg, err = manifests.LoadConfigFromEnv()
			}

			if err == nil {
				err = cfg.Validate()
			}

			if err != nil {
				return err
			}

			renderCfg.Data = cfg.Data()

			files, err := manifests.Render(renderCfg)
			if err != nil {
				return err
			}

			for _, f := range files {
				if _, err := fmt.Fprintf(cmd.OutOrStdout(), "rendered %s\n", filepath.Join(renderCfg.OutputDir, f)); err != nil {
					return err
				}
			}

			return nil
		},
	}
	f := renderCmd.Flags()
	f.StringVar(&renderCfg.TemplatesDir, "templates-dir", "deploy/certification", "Directory containing *.yaml.tmpl files")
	f.StringVar(&renderCfg.CRDDir, "crd-dir", "deploy/certification/crd", "Directory containing generated CRD YAML files")
	f.StringVar(&renderCfg.OutputDir, "output", "deploy/certification/rendered", "Output directory for rendered manifests")
	f.StringVar(&configPath, "config", "", "Path to CertificationManifestConfig YAML (defaults to CERTIFICATION_* env vars)")
	manifestsCmd.AddCommand(initCmd, renderCmd)

	return manifestsCmd
}
