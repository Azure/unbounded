// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package manifests

import (
	"os"
	"path/filepath"
	"testing"
)

const testDigestImage = "example.invalid/controller@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

func TestManifestConfigValidateAndRender(t *testing.T) {
	t.Parallel()

	cfg := ManifestConfig{
		APIVersion:       ConfigAPIVersion,
		Kind:             ConfigKind,
		Namespace:        "signal-test",
		ControllerImage:  testDigestImage,
		AutoCertifySuite: "gpu-burnin-v1",
	}
	if err := cfg.Validate(); err != nil {
		t.Fatalf("valid config rejected: %v", err)
	}

	bad := cfg

	bad.ControllerImage = "example.invalid/controller:latest"
	if err := bad.Validate(); err == nil {
		t.Fatal("expected mutable image rejection")
	}

	outDir := t.TempDir()

	files, err := Render(Config{
		TemplatesDir: filepath.Join("..", "..", "..", "deploy", "certification"),
		CRDDir:       filepath.Join("..", "..", "..", "deploy", "certification", "crd"),
		OutputDir:    outDir,
		Data:         cfg.Data(),
	})
	if err != nil {
		t.Fatalf("Render: %v", err)
	}

	if len(files) < 5 {
		t.Fatalf("expected rendered manifests + CRDs, got %v", files)
	}

	if _, err := os.Stat(filepath.Join(outDir, "crd", "certification.unbounded-cloud.io_certificationsuites.yaml")); err != nil {
		t.Fatalf("missing CertificationSuite CRD: %v", err)
	}

	if _, err := os.Stat(filepath.Join(outDir, "crd", "certification.unbounded-cloud.io_certificationruns.yaml")); err != nil {
		t.Fatalf("missing CertificationRun CRD: %v", err)
	}
}

func TestManifestConfigValidationAndRenderSafety(t *testing.T) {
	t.Run("invalid namespace and interval", func(t *testing.T) {
		badNS := ManifestConfig{Namespace: "INVALID_NS", ControllerImage: testDigestImage}
		if err := badNS.Validate(); err == nil {
			t.Fatal("expected invalid namespace rejection")
		}

		badInterval := ManifestConfig{Namespace: "signal-ns", ControllerImage: testDigestImage, RecurringCertifyInterval: "-1h"}
		if err := badInterval.Validate(); err == nil {
			t.Fatal("expected negative recurringCertifyInterval rejection")
		}

		badInterval2 := ManifestConfig{Namespace: "signal-ns", ControllerImage: testDigestImage, RecurringCertifyInterval: "notaduration"}
		if err := badInterval2.Validate(); err == nil {
			t.Fatal("expected malformed recurringCertifyInterval rejection")
		}
	})

	t.Run("env holdOnFailure validation", func(t *testing.T) {
		t.Setenv("CERTIFICATION_CONTROLLER_IMAGE", testDigestImage)
		t.Setenv("CERTIFICATION_HOLD_ON_FAILURE", "definitely-not-bool")

		if _, err := LoadConfigFromEnv(); err == nil {
			t.Fatal("expected invalid CERTIFICATION_HOLD_ON_FAILURE rejection")
		}
	})

	t.Run("rejects unsafe output dirs and preserves existing output on render error", func(t *testing.T) {
		templatesDir := filepath.Join("..", "..", "..", "deploy", "certification")

		crdDir := filepath.Join("..", "..", "..", "deploy", "certification", "crd")
		for _, unsafe := range []string{".", "/", templatesDir, crdDir, filepath.Join(crdDir, "sub")} {
			if _, err := Render(Config{
				TemplatesDir: templatesDir,
				CRDDir:       crdDir,
				OutputDir:    unsafe,
				Data:         map[string]string{"ControllerImage": testDigestImage},
			}); err == nil {
				t.Fatalf("expected error for unsafe OutputDir %q", unsafe)
			}
		}

		outDir := t.TempDir()

		sentinel := filepath.Join(outDir, "keep.txt")
		if err := os.WriteFile(sentinel, []byte("keep"), 0o644); err != nil {
			t.Fatal(err)
		}
		// Empty ControllerImage fails template rendering; existing outDir must not be wiped.
		if _, err := Render(Config{
			TemplatesDir: templatesDir,
			CRDDir:       crdDir,
			OutputDir:    outDir,
			Data:         map[string]string{},
		}); err == nil {
			t.Fatal("expected render error with empty ControllerImage")
		}

		if _, err := os.Stat(sentinel); err != nil {
			t.Fatalf("existing output directory was wiped on failed render: %v", err)
		}

		if _, err := Render(Config{
			TemplatesDir: templatesDir,
			CRDDir:       crdDir,
			OutputDir:    filepath.Join("..", "escape-dir"),
			Data:         map[string]string{"ControllerImage": testDigestImage},
		}); err == nil {
			t.Fatal("expected error for .. traversal OutputDir")
		}

		if err := (ManifestConfig{ControllerImage: testDigestImage, AutoCertifySuite: "BAD_SUITE!"}).Validate(); err == nil {
			t.Fatal("expected invalid AutoCertifySuite rejection")
		}

		if err := (ManifestConfig{ControllerImage: testDigestImage, RecurringCertifySuite: "BAD_SUITE!"}).Validate(); err == nil {
			t.Fatal("expected invalid RecurringCertifySuite rejection")
		}

		if err := (ManifestConfig{ControllerImage: testDigestImage, FabricCertifySuite: "BAD_SUITE!"}).Validate(); err == nil {
			t.Fatal("expected invalid FabricCertifySuite rejection")
		}

		if err := (ManifestConfig{ControllerImage: testDigestImage, Mode: "invalid"}).Validate(); err == nil {
			t.Fatal("expected invalid Mode rejection")
		}

		for _, m := range []string{"burn", "continuous"} {
			if err := (ManifestConfig{ControllerImage: testDigestImage, Mode: m, FabricCertifySuite: "fabric-v1"}).Validate(); err != nil {
				t.Fatalf("expected valid Mode %q, got %v", m, err)
			}
		}
	})

	t.Run("Render rolls back backup directory if final rename fails", func(t *testing.T) {
		templatesDir := filepath.Join("..", "..", "..", "deploy", "certification")
		crdDir := filepath.Join("..", "..", "..", "deploy", "certification", "crd")

		outDir := filepath.Join(t.TempDir(), "rendered")
		if err := os.MkdirAll(outDir, 0o755); err != nil {
			t.Fatal(err)
		}

		sentinel := filepath.Join(outDir, "original.yaml")
		if err := os.WriteFile(sentinel, []byte("original"), 0o644); err != nil {
			t.Fatal(err)
		}

		origRename := renamePath

		t.Cleanup(func() { renamePath = origRename })

		calls := 0
		renamePath = func(oldpath, newpath string) error {
			calls++
			if calls == 2 { // fail stageDir -> absOut after absOut -> backupDir succeeded
				return os.ErrPermission
			}

			return os.Rename(oldpath, newpath)
		}

		if _, err := Render(Config{
			TemplatesDir: templatesDir,
			CRDDir:       crdDir,
			OutputDir:    outDir,
			Data:         map[string]string{"ControllerImage": testDigestImage},
		}); err == nil {
			t.Fatal("expected error when final rename fails")
		}

		got, err := os.ReadFile(sentinel)
		if err != nil || string(got) != "original" {
			t.Fatalf("expected backup rolled back cleanly, got %q err=%v", got, err)
		}
	})
}
