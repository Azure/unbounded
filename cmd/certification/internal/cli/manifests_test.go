// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestManifestsInitAndRender(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	cfgPath := filepath.Join(dir, "certification-manifests.yaml")

	cmd := newManifestsCommand()

	var buf bytes.Buffer
	cmd.SetOut(&buf)
	cmd.SetArgs([]string{"init", "--output", cfgPath})

	if err := cmd.Execute(); err != nil {
		t.Fatalf("init: %v", err)
	}

	raw, err := os.ReadFile(cfgPath)
	if err != nil {
		t.Fatal(err)
	}

	content := strings.ReplaceAll(
		string(raw),
		"<registry>/controller@sha256:<digest>",
		"example.invalid/controller@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
	)
	if err := os.WriteFile(cfgPath, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}

	outDir := filepath.Join(dir, "rendered")
	cmd2 := newManifestsCommand()

	buf.Reset()
	cmd2.SetOut(&buf)
	cmd2.SetArgs([]string{
		"render",
		"--templates-dir", filepath.Join("..", "..", "..", "..", "deploy", "certification"),
		"--crd-dir", filepath.Join("..", "..", "..", "..", "deploy", "certification", "crd"),
		"--output", outDir,
		"--config", cfgPath,
	})

	if err := cmd2.Execute(); err != nil {
		t.Fatalf("render: %v", err)
	}

	if !strings.Contains(buf.String(), "06-deployment.yaml") {
		t.Fatalf("unexpected render output: %s", buf.String())
	}

	// init refuses to overwrite without --force, succeeds with --force.
	cmdOverwrite := newManifestsCommand()
	cmdOverwrite.SetArgs([]string{"init", "--output", cfgPath})

	if err := cmdOverwrite.Execute(); err == nil {
		t.Fatal("expected init to refuse overwriting existing file without --force")
	}

	cmdForce := newManifestsCommand()
	cmdForce.SetOut(&buf)
	cmdForce.SetArgs([]string{"init", "--output", cfgPath, "--force"})

	if err := cmdForce.Execute(); err != nil {
		t.Fatalf("init --force failed: %v", err)
	}
}

func TestManifestsRenderEnvModeValidates(t *testing.T) {
	t.Setenv("CERTIFICATION_CONTROLLER_IMAGE", "not-a-digest:latest")

	cmd := newManifestsCommand()
	cmd.SetArgs([]string{
		"render",
		"--templates-dir", filepath.Join("..", "..", "..", "..", "deploy", "certification"),
		"--crd-dir", filepath.Join("..", "..", "..", "..", "deploy", "certification", "crd"),
		"--output", filepath.Join(t.TempDir(), "out"),
	})

	if err := cmd.Execute(); err == nil {
		t.Fatal("expected env-var render mode to reject mutable CERTIFICATION_CONTROLLER_IMAGE via ManifestConfig.Validate()")
	}
}
