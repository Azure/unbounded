// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package release

import (
	"fmt"
	"os"
	"strings"
	"testing"

	"gopkg.in/yaml.v3"
)

func TestPublishRequiresResolvedRelease(t *testing.T) {
	t.Parallel()

	data, err := os.ReadFile("../../.github/workflows/release-upgrade.yaml")
	if err != nil {
		t.Fatal(err)
	}

	var workflow struct {
		Jobs map[string]struct {
			If string `yaml:"if"`
		} `yaml:"jobs"`
	}
	if err := yaml.Unmarshal(data, &workflow); err != nil {
		t.Fatal(err)
	}

	condition := workflow.Jobs["publish"].If
	if !strings.Contains(condition, "needs.resolve.result == 'success'") {
		t.Fatalf("publish condition can run without a resolved release:\n%s", condition)
	}
}

type workflowJob struct {
	Uses        string            `yaml:"uses"`
	If          string            `yaml:"if"`
	Needs       any               `yaml:"needs"`
	Permissions map[string]string `yaml:"permissions"`
	Environment any               `yaml:"environment"`
	Steps       []struct {
		ID   string            `yaml:"id"`
		If   string            `yaml:"if"`
		Uses string            `yaml:"uses"`
		Run  string            `yaml:"run"`
		With map[string]string `yaml:"with"`
	} `yaml:"steps"`
}

func TestReleaseRequiresCompatibilityEvenWithoutSoak(t *testing.T) {
	t.Parallel()

	data, err := os.ReadFile("../../.github/workflows/release-upgrade.yaml")
	if err != nil {
		t.Fatal(err)
	}

	var wf struct {
		Jobs map[string]workflowJob `yaml:"jobs"`
	}
	if err := yaml.Unmarshal(data, &wf); err != nil {
		t.Fatal(err)
	}

	var classify string
	for _, step := range wf.Jobs["verify"].Steps {
		if step.ID == "classify" {
			classify = step.Run
		}
	}
	before, after, guarded := strings.Cut(classify, `if [[ "$mode" == draft && "$GITHUB_REF" != refs/heads/main ]]; then`)
	if !guarded || !strings.Contains(before, "compatibility.py mode") ||
		!strings.Contains(after, "::error::") || !strings.Contains(after, "exit 1") ||
		!strings.Contains(after, `echo "mode=$mode"`) {
		t.Error("reject non-main drafts before exposing mode, without restricting published rollback or maintenance tags")
	}

	gate := wf.Jobs["compatibility"]
	if gate.Uses != "./.github/workflows/operator-release-pair.yaml" ||
		!strings.Contains(gate.If, "needs.verify.outputs.mode == 'draft'") ||
		fmt.Sprint(gate.Needs) != "[resolve verify]" || gate.Permissions["contents"] != "read" {
		t.Error("expected read-only qualification after draft verification")
	}

	for _, name := range []string{"deploy", "publish", "publish-forced"} {
		job := wf.Jobs[name]
		guard, _, _ := strings.Cut(job.If, "||")
		if !strings.Contains(fmt.Sprint(job.Needs), "compatibility") ||
			!strings.Contains(guard, "needs.verify.outputs.mode == 'draft' &&") ||
			!strings.Contains(guard, "needs.compatibility.outputs.evidence == format('compatibility-{0}-{1}', github.run_id, github.run_attempt)") ||
			!strings.Contains(guard, "needs.compatibility.result == 'success' &&") ||
			!strings.Contains(guard, "needs.resolve.result == 'success' &&") ||
			!strings.Contains(guard, "!cancelled()") {
			t.Errorf("%s can bypass compatibility: %s", name, job.If)
		}

		var script strings.Builder
		for _, step := range job.Steps {
			script.WriteString(step.Run)
			if name == "deploy" && strings.Contains(step.Run, "verify-release-artifacts.sh") && step.If != "" {
				t.Error("redeploy must still verify artifacts")
			}
		}

		if name == "deploy" {
			for _, want := range []string{
				"github.event_name == 'workflow_dispatch'",
				"needs.verify.outputs.mode == 'redeploy'",
				"needs.compatibility.result == 'skipped'",
			} {
				if !strings.Contains(job.If, want) {
					t.Errorf("manual redeploy missing %q", want)
				}
			}

			if !strings.Contains(script.String(), "compatibility.py mode") ||
				!strings.Contains(script.String(), "verify-release-artifacts.sh") {
				t.Error("redeploy must recheck published status and signatures")
			}
		} else if strings.Contains(job.If, "redeploy") {
			t.Errorf("%s cannot republish a redeploy", name)
		}

		before, _, found := strings.Cut(script.String(), "gh release edit")
		if !strings.Contains(before, "compatibility.py revalidate") || (name != "deploy" && !found) {
			t.Errorf("%s must revalidate before use", name)
		}
	}
}

func TestCompatibilityDocsOnlyAfterPublication(t *testing.T) {
	t.Parallel()

	var wf struct {
		Jobs        map[string]workflowJob `yaml:"jobs"`
		Permissions map[string]string      `yaml:"permissions"`
	}
	data, err := os.ReadFile("../../.github/workflows/release-upgrade.yaml")
	if err != nil {
		t.Fatal(err)
	}
	if err := yaml.Unmarshal(data, &wf); err != nil {
		t.Fatal(err)
	}

	job := wf.Jobs["compatibility-docs"]
	if fmt.Sprint(job.Needs) != "[resolve verify compatibility publish publish-forced]" ||
		fmt.Sprint(job.Permissions) != "map[contents:write pull-requests:write]" {
		t.Error("missing isolated post-publication job")
	}
	for _, guard := range []string{
		"!cancelled()", "github.repository == 'Azure/unbounded'", "github.ref == 'refs/heads/main'",
		"needs.verify.outputs.mode == 'draft'", "needs.compatibility.result == 'success'",
		"(needs.publish.result == 'success' || needs.publish-forced.result == 'success')",
	} {
		if !strings.Contains(job.If, guard) {
			t.Errorf("missing docs guard %q", guard)
		}
	}
	if strings.Contains(job.If, "run_attempt") || strings.Contains(job.If, "latest") {
		t.Error("docs must allow independent retry and non-latest releases")
	}

	var checkout, download, propose bool
	for _, step := range job.Steps {
		switch {
		case strings.HasPrefix(step.Uses, "actions/checkout@"):
			checkout = step.With["ref"] == "refs/heads/main" && step.With["persist-credentials"] == "false"
		case strings.HasPrefix(step.Uses, "actions/download-artifact@"):
			download = step.With["name"] == "${{ needs.compatibility.outputs.evidence }}"
		case strings.Contains(step.Run, "compatibility_docs.py"):
			propose = checkout && download && strings.Contains(step.Run, "--propose")
		case strings.Contains(step.Run, "gh release"):
			t.Error("docs retry must not republish")
		}
	}
	if !propose {
		t.Error("proposal must use trusted main and the original gate artifact")
	}

	data, err = os.ReadFile("../../.github/workflows/operator-release-pair.yaml")
	if err != nil {
		t.Fatal(err)
	}
	wf.Jobs = nil
	if err := yaml.Unmarshal(data, &wf); err != nil {
		t.Fatal(err)
	}
	if fmt.Sprint(wf.Permissions) != "map[actions:read contents:read]" {
		t.Error("rehearsal must be read-only")
	}
	preview := false
	for name, task := range wf.Jobs {
		if strings.Contains(fmt.Sprint(task.Permissions), "write") {
			t.Errorf("write permission in %s", name)
		}
		for _, step := range task.Steps {
			if strings.Contains(step.Run, "compatibility_docs.py") {
				preview = name == "aggregate" && strings.Contains(step.Run, "GITHUB_STEP_SUMMARY")
				if strings.Contains(step.Run, "--propose") {
					t.Error("rehearsal must never propose docs")
				}
			}
		}
	}
	if !preview {
		t.Error("missing compatibility summary preview")
	}
}

func TestReleaseUpgradeDeploysLatestDocs(t *testing.T) {
	t.Parallel()

	if _, err := os.Stat("../../.github/workflows/docs.yaml"); !os.IsNotExist(err) {
		t.Fatalf("standalone docs workflow must not exist: %v", err)
	}

	data, err := os.ReadFile("../../.github/workflows/release-upgrade.yaml")
	if err != nil {
		t.Fatal(err)
	}

	var wf struct {
		Jobs map[string]workflowJob `yaml:"jobs"`
	}
	if err := yaml.Unmarshal(data, &wf); err != nil {
		t.Fatal(err)
	}

	docs := wf.Jobs["docs"]
	if fmt.Sprint(docs.Needs) != "[resolve publish publish-forced]" {
		t.Fatalf("docs needs = %v", docs.Needs)
	}

	for _, want := range []string{
		"needs.resolve.result == 'success'",
		"needs.resolve.outputs.latest == 'true'",
		"needs.publish.result == 'success' || needs.publish-forced.result == 'success'",
	} {
		if !strings.Contains(docs.If, want) {
			t.Errorf("docs condition missing %q:\n%s", want, docs.If)
		}
	}

	if fmt.Sprint(docs.Permissions) != "map[contents:read id-token:write pages:write]" {
		t.Errorf("docs permissions = %v", docs.Permissions)
	}

	if fmt.Sprint(docs.Environment) != "map[name:github-pages url:${{ steps.deployment.outputs.page_url }}]" {
		t.Errorf("docs environment = %v", docs.Environment)
	}

	var uses []string

	for _, s := range docs.Steps {
		if strings.Contains(s.Run, "gh workflow") {
			t.Errorf("docs must not dispatch another workflow: %q", s.Run)
		}

		if s.Uses == "" {
			continue
		}

		if !strings.HasPrefix(s.Uses, "actions/") {
			t.Errorf("docs uses non-official action %q", s.Uses)
		}

		name, _, _ := strings.Cut(s.Uses, "@")
		uses = append(uses, name)

		switch name {
		case "actions/checkout":
			if s.With["ref"] != "refs/tags/${{ needs.resolve.outputs.tag }}" {
				t.Errorf("checkout must use the release tag, got %q", s.With["ref"])
			}
		case "actions/upload-pages-artifact":
			if s.With["path"] != "docs/public" {
				t.Errorf("pages artifact path = %q", s.With["path"])
			}
		case "actions/deploy-pages":
			if s.ID != "deployment" {
				t.Errorf("deploy-pages id = %q", s.ID)
			}
		}
	}

	if fmt.Sprint(uses) != "[actions/checkout actions/upload-pages-artifact actions/deploy-pages]" {
		t.Errorf("docs actions = %v, want checkout, upload, deploy in order", uses)
	}
}
