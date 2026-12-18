// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package suites embeds the declarative GPU certification suites, hardware
// benchmark profiles, and shell scripts so standalone binaries such as certify
// can run offline or over SSH without cloning the repository.
package suites

import (
	"embed"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
)

//go:embed *.yaml profiles/*.yaml scripts/*.sh
var FS embed.FS

// List returns the sorted short names of all embedded suites (e.g. "gpu-burnin").
func List() ([]string, error) {
	return listYAML(".")
}

// ReadSuite loads an embedded suite YAML by short name (e.g. "gpu-recurring")
// or filename (e.g. "gpu-recurring.yaml").
func ReadSuite(name string) ([]byte, error) {
	return readYAML("", name)
}

// ListProfiles returns the sorted short names of all embedded hardware
// benchmark profiles under profiles/*.yaml (e.g. "gb200", "gb200-single-tray").
func ListProfiles() ([]string, error) {
	return listYAML("profiles")
}

// ReadProfile loads an embedded hardware benchmark profile YAML by short name
// (e.g. "gb200-single-tray") or filename.
func ReadProfile(name string) ([]byte, error) {
	return readYAML("profiles", name)
}

func listYAML(dir string) ([]string, error) {
	entries, err := fs.ReadDir(FS, dir)
	if err != nil {
		return nil, fmt.Errorf("read embedded %s: %w", dir, err)
	}

	var names []string

	for _, e := range entries {
		if !e.IsDir() && strings.HasSuffix(e.Name(), ".yaml") {
			names = append(names, strings.TrimSuffix(e.Name(), ".yaml"))
		}
	}

	return names, nil
}

func readYAML(dir, name string) ([]byte, error) {
	file := strings.TrimSpace(name)
	if !strings.HasSuffix(file, ".yaml") {
		file += ".yaml"
	}

	target := file
	if dir != "" {
		target = dir + "/" + file
	}

	data, err := FS.ReadFile(target)
	if err != nil {
		return nil, fmt.Errorf("read embedded %q: %w", target, err)
	}

	return data, nil
}

// ExtractScripts writes all embedded certification scripts into destDir with
// executable permissions so they can be bind-mounted read-only into stage
// containers at /certification/scripts.
func ExtractScripts(destDir string) error {
	if err := os.MkdirAll(destDir, 0o755); err != nil {
		return fmt.Errorf("create scripts dir %s: %w", destDir, err)
	}

	entries, err := fs.ReadDir(FS, "scripts")
	if err != nil {
		return fmt.Errorf("read embedded scripts: %w", err)
	}

	for _, e := range entries {
		if e.IsDir() {
			continue
		}

		raw, err := FS.ReadFile("scripts/" + e.Name())
		if err != nil {
			return fmt.Errorf("read embedded script %s: %w", e.Name(), err)
		}

		target := filepath.Join(destDir, e.Name())
		if err := os.WriteFile(target, raw, 0o755); err != nil {
			return fmt.Errorf("write script %s: %w", target, err)
		}
	}

	return nil
}
