// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package certification

import (
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"

	"sigs.k8s.io/yaml"
)

func TestObservabilityBaseUsesUpstreamGPUOperatorDCGMExporter(t *testing.T) {
	t.Parallel()

	baseDir := filepath.Join("observability", "base")
	if _, err := os.Stat(filepath.Join(baseDir, "dcgm-exporter.yaml")); !os.IsNotExist(err) {
		t.Fatalf("expected duplicate dcgm-exporter.yaml to be removed, stat err = %v", err)
	}

	kustomizationBytes, err := os.ReadFile(filepath.Join(baseDir, "kustomization.yaml"))
	if err != nil {
		t.Fatalf("read kustomization.yaml: %v", err)
	}

	var kustomization struct {
		Resources []string `json:"resources"`
	}
	if err := yaml.Unmarshal(kustomizationBytes, &kustomization); err != nil {
		t.Fatalf("parse kustomization.yaml: %v", err)
	}

	for _, res := range kustomization.Resources {
		if strings.Contains(res, "dcgm-exporter") {
			t.Fatalf("observability base kustomization must not deploy a duplicate dcgm-exporter: %v", kustomization.Resources)
		}
	}

	for _, relPath := range []string{
		filepath.Join("observability", "base", "prometheus.yaml"),
		filepath.Join("observability", "overlay.example", "prometheus-config-patch.yaml"),
	} {
		raw, err := os.ReadFile(relPath)
		if err != nil {
			t.Fatalf("read %s: %v", relPath, err)
		}

		firstDoc := strings.Split(string(raw), "\n---\n")[0]

		var cm struct {
			Data map[string]string `json:"data"`
		}
		if err := yaml.Unmarshal([]byte(firstDoc), &cm); err != nil {
			t.Fatalf("parse ConfigMap in %s: %v", relPath, err)
		}

		promYAML := cm.Data["prometheus.yml"]
		if promYAML == "" {
			t.Fatalf("%s: missing data.prometheus.yml", relPath)
		}

		var promConfig struct {
			ScrapeConfigs []struct {
				JobName             string `json:"job_name"`
				KubernetesSDConfigs []struct {
					Role           string `json:"role"`
					AttachMetadata struct {
						Node bool `json:"node"`
					} `json:"attach_metadata"`
				} `json:"kubernetes_sd_configs"`
				RelabelConfigs []struct {
					SourceLabels []string `json:"source_labels"`
					Action       string   `json:"action"`
					Regex        string   `json:"regex"`
					Replacement  string   `json:"replacement"`
					TargetLabel  string   `json:"target_label"`
				} `json:"relabel_configs"`
			} `json:"scrape_configs"`
		}
		if err := yaml.Unmarshal([]byte(promYAML), &promConfig); err != nil {
			t.Fatalf("parse prometheus.yml in %s: %v", relPath, err)
		}

		var found bool

		for _, job := range promConfig.ScrapeConfigs {
			if job.JobName != "gpu-operator-dcgm-exporter" {
				continue
			}

			found = true

			if len(job.KubernetesSDConfigs) != 1 || job.KubernetesSDConfigs[0].Role != "pod" || !job.KubernetesSDConfigs[0].AttachMetadata.Node {
				t.Fatalf("%s: gpu-operator-dcgm-exporter must use cluster-wide pod SD with node metadata", relPath)
			}

			var (
				keepRegex                                          string
				hasPort9400Rewrite, hasNodeLabel, hasProviderLabel bool
			)

			for _, rule := range job.RelabelConfigs {
				if rule.Action == "keep" && len(rule.SourceLabels) == 2 &&
					rule.SourceLabels[0] == "__meta_kubernetes_pod_label_app" &&
					rule.SourceLabels[1] == "__meta_kubernetes_pod_label_app_kubernetes_io_name" {
					keepRegex = rule.Regex
				}

				if rule.TargetLabel == "__address__" && rule.Replacement == "$1:9400" {
					hasPort9400Rewrite = true
				}

				if rule.TargetLabel == "node" && len(rule.SourceLabels) == 1 && rule.SourceLabels[0] == "__meta_kubernetes_pod_node_name" {
					hasNodeLabel = true
				}

				if rule.TargetLabel == "provider" && len(rule.SourceLabels) == 1 && rule.SourceLabels[0] == "__meta_kubernetes_node_label_unbounded_cloud_io_site" {
					hasProviderLabel = true
				}
			}

			if keepRegex == "" {
				t.Fatalf("%s: gpu-operator-dcgm-exporter missing pod label keep rule", relPath)
			}

			compiled := regexp.MustCompile("^(?:" + keepRegex + ")$")
			for _, wantMatch := range []string{
				"nvidia-dcgm-exporter;",
				";dcgm-exporter",
				"nvidia-dcgm-exporter;dcgm-exporter",
			} {
				if !compiled.MatchString(wantMatch) {
					t.Fatalf("%s: keep regex %q did not match upstream pod labels %q", relPath, keepRegex, wantMatch)
				}
			}

			for _, wantSkip := range []string{
				";certification-dcgm-exporter",
				"other-app;other-name",
				";",
			} {
				if compiled.MatchString(wantSkip) {
					t.Fatalf("%s: keep regex %q unexpectedly matched %q", relPath, keepRegex, wantSkip)
				}
			}

			if !hasPort9400Rewrite || !hasNodeLabel || !hasProviderLabel {
				t.Fatalf("%s: gpu-operator-dcgm-exporter missing required relabeling (port9400=%v node=%v provider=%v)",
					relPath, hasPort9400Rewrite, hasNodeLabel, hasProviderLabel)
			}
		}

		if !found {
			t.Fatalf("%s: missing gpu-operator-dcgm-exporter scrape job", relPath)
		}
	}
}
