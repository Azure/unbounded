// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package suites_test

import (
	"os"
	"path/filepath"
	"testing"

	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/deploy/certification/suites"
)

func TestEmbeddedSuiteAndProfileContracts(t *testing.T) {
	t.Parallel()

	scriptsDir := t.TempDir()
	if err := suites.ExtractScripts(scriptsDir); err != nil {
		t.Fatalf("ExtractScripts() error = %v", err)
	}

	// 1. Every embedded suite must parse as valid YAML and reference existing, executable scripts.
	suiteNames, err := suites.List()
	if err != nil || len(suiteNames) == 0 {
		t.Fatalf("List() = (%v, %v), want non-empty suites", suiteNames, err)
	}

	type stageRef struct {
		Name   string `json:"name"`
		Script string `json:"script"`
	}

	type phaseRef struct {
		Stages []stageRef `json:"stages"`
	}

	type suiteDoc struct {
		Name   string     `json:"name"`
		Stages []stageRef `json:"stages"`
		Phases []phaseRef `json:"phases"`
	}

	for _, name := range suiteNames {
		raw, err := suites.ReadSuite(name)
		if err != nil {
			t.Fatalf("ReadSuite(%q) error = %v", name, err)
		}

		var doc suiteDoc
		if err := yaml.Unmarshal(raw, &doc); err != nil {
			t.Fatalf("suite %q invalid YAML: %v", name, err)
		}

		if doc.Name == "" {
			t.Fatalf("suite %q missing top-level name", name)
		}

		allStages := append([]stageRef{}, doc.Stages...)
		for _, p := range doc.Phases {
			allStages = append(allStages, p.Stages...)
		}

		if len(allStages) == 0 {
			t.Fatalf("suite %q defines 0 stages", name)
		}

		for _, st := range allStages {
			if st.Script == "" {
				continue
			}

			info, statErr := os.Stat(filepath.Join(scriptsDir, filepath.Base(st.Script)))
			if statErr != nil {
				t.Fatalf("suite %q stage %q references missing script %q: %v", name, st.Name, st.Script, statErr)
			}

			if info.Mode()&0o111 == 0 {
				t.Fatalf("script %q referenced by %q is not executable (mode=%v)", st.Script, name, info.Mode())
			}
		}
	}

	// 2. Every embedded profile must parse as valid YAML with name matching its filename.
	profileNames, err := suites.ListProfiles()
	if err != nil || len(profileNames) == 0 {
		t.Fatalf("ListProfiles() = (%v, %v), want non-empty profiles", profileNames, err)
	}

	type profileDoc struct {
		Name string `json:"name"`
		GPUs int    `json:"gpus"`
	}

	for _, name := range profileNames {
		raw, err := suites.ReadProfile(name)
		if err != nil {
			t.Fatalf("ReadProfile(%q) error = %v", name, err)
		}

		var doc profileDoc
		if err := yaml.Unmarshal(raw, &doc); err != nil {
			t.Fatalf("profile %q invalid YAML: %v", name, err)
		}

		if doc.Name != name {
			t.Fatalf("profile file %q declares name %q (must match filename)", name, doc.Name)
		}

		if doc.GPUs < 1 {
			t.Fatalf("profile %q must declare gpus >= 1, got %d", name, doc.GPUs)
		}
	}
}
