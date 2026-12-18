// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package certification

import (
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	appsv1 "k8s.io/api/apps/v1"
	apiextensionsv1 "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/v1"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/certification/manifests"
)

const (
	testControllerImage = "example.invalid/controller@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	testPrometheusImage = "example.invalid/prometheus@sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
)

func TestRenderedControllerDeploymentAndRBAC(t *testing.T) {
	t.Parallel()

	out := t.TempDir()

	files, err := manifests.Render(manifests.Config{
		TemplatesDir: ".",
		CRDDir:       "crd",
		OutputDir:    out,
		Data: map[string]string{
			"Namespace":                "signal-ns",
			"ControllerImage":          testControllerImage,
			"ImagePullSecret":          "registry-pull",
			"Mode":                     "burn",
			"AutoCertifySuite":         "burnin-v1",
			"FabricCertifySuite":       "fabric-v1",
			"RecurringCertifySuite":    "recurring-v1",
			"RecurringCertifyInterval": "12h",
			"HoldOnFailure":            "true",
		},
	})
	if err != nil {
		t.Fatalf("render: %v", err)
	}

	// Prometheus skipped when PrometheusImage is empty, but metrics Service is always rendered.
	if slices.Contains(files, "13-prometheus.yaml") {
		t.Fatalf("expected 13-prometheus.yaml omitted when PrometheusImage empty: %v", files)
	}

	if !slices.Contains(files, "07-metrics-service.yaml") {
		t.Fatalf("expected unconditional 07-metrics-service.yaml in rendered files: %v", files)
	}

	rawSA, err := os.ReadFile(filepath.Join(out, "01-serviceaccounts.yaml"))
	if err != nil {
		t.Fatal(err)
	}

	if strings.Count(string(rawSA), "name: registry-pull") != 2 {
		t.Fatalf("expected imagePullSecret on both service accounts:\n%s", rawSA)
	}

	rawDeploy, err := os.ReadFile(filepath.Join(out, "06-deployment.yaml"))
	if err != nil {
		t.Fatal(err)
	}

	var deploy appsv1.Deployment
	if err := yaml.Unmarshal(rawDeploy, &deploy); err != nil {
		t.Fatal(err)
	}
	// Controller deployment must not tolerate unschedulable or hardcode amd64.
	if len(deploy.Spec.Template.Spec.Tolerations) != 0 {
		t.Fatalf("controller deployment should not tolerate unschedulable nodes: %#v", deploy.Spec.Template.Spec.Tolerations)
	}

	if _, hasArch := deploy.Spec.Template.Spec.NodeSelector["kubernetes.io/arch"]; hasArch {
		t.Fatalf("controller deployment should not hardcode kubernetes.io/arch: %v", deploy.Spec.Template.Spec.NodeSelector)
	}

	args := deploy.Spec.Template.Spec.Containers[0].Args
	for _, want := range []string{
		"--namespace=signal-ns",
		"--workflow-service-account=certification-workflow",
		"--mode=burn",
		"--auto-certify-suite=burnin-v1",
		"--fabric-certify-suite=fabric-v1",
		"--recurring-certify-suite=recurring-v1",
		"--recurring-certify-interval=12h",
		"--hold-on-failure=true",
	} {
		if !slices.Contains(args, want) {
			t.Fatalf("missing controller arg %q in %v", want, args)
		}
	}

	rawRBAC, err := os.ReadFile(filepath.Join(out, "02-rbac.yaml"))
	if err != nil {
		t.Fatal(err)
	}

	for _, want := range []string{"certificationsuites", "certificationruns", "workflows", "workflowtaskresults"} {
		if !strings.Contains(string(rawRBAC), want) {
			t.Fatalf("RBAC missing %q", want)
		}
	}
}

func TestRenderedPrometheusWhenImageProvided(t *testing.T) {
	t.Parallel()

	out := t.TempDir()

	_, err := manifests.Render(manifests.Config{
		TemplatesDir: ".",
		OutputDir:    out,
		Data: map[string]string{
			"Namespace":       "signal-ns",
			"ControllerImage": testControllerImage,
			"PrometheusImage": testPrometheusImage,
			"ImagePullSecret": "registry-pull",
		},
	})
	if err != nil {
		t.Fatalf("render: %v", err)
	}

	raw, err := os.ReadFile(filepath.Join(out, "13-prometheus.yaml"))
	if err != nil {
		t.Fatal(err)
	}

	text := string(raw)
	if !strings.Contains(text, "certification-controller-metrics.signal-ns.svc:8080") {
		t.Fatalf("prometheus config missing controller target")
	}

	if !strings.Contains(text, "name: registry-pull") {
		t.Fatalf("prometheus service account missing imagePullSecret")
	}

	if strings.Contains(text, "certification-prometheus-pod-discovery") || strings.Contains(text, "automountServiceAccountToken: true") {
		t.Fatalf("prometheus template should not include unused pods discovery RBAC or automountServiceAccountToken: true")
	}

	if !strings.Contains(text, "automountServiceAccountToken: false") {
		t.Fatalf("prometheus template must set automountServiceAccountToken: false")
	}
}

func TestRenderRejectsMutableAndEmptyImages(t *testing.T) {
	t.Parallel()

	if _, err := manifests.RenderTemplates(".", t.TempDir(), map[string]string{}); err == nil {
		t.Fatal("expected empty controller image rejection (fail closed)")
	}

	if _, err := manifests.RenderTemplates(".", t.TempDir(), map[string]string{
		"ControllerImage": "example.invalid/controller:latest",
	}); err == nil {
		t.Fatal("expected mutable controller image rejection")
	}

	if _, err := manifests.RenderTemplates(".", t.TempDir(), map[string]string{
		"ControllerImage": testControllerImage,
		"PrometheusImage": "mcr.microsoft.com/oss/v2/prometheus/prometheus:latest",
	}); err == nil {
		t.Fatal("expected mutable prometheus image rejection")
	}
}

func TestGeneratedCRDSetHasOnlySuiteAndRun(t *testing.T) {
	t.Parallel()

	want := []string{
		"certification.unbounded-cloud.io_certificationruns.yaml",
		"certification.unbounded-cloud.io_certificationsuites.yaml",
	}

	entries, err := os.ReadDir("crd")
	if err != nil {
		t.Fatal(err)
	}

	var got []string

	for _, e := range entries {
		if !e.IsDir() && strings.HasSuffix(e.Name(), ".yaml") {
			got = append(got, e.Name())
		}
	}

	slices.Sort(got)

	if !slices.Equal(got, want) {
		t.Fatalf("CRDs = %v, want %v", got, want)
	}

	for _, name := range got {
		raw, err := os.ReadFile(filepath.Join("crd", name))
		if err != nil {
			t.Fatal(err)
		}

		var crd apiextensionsv1.CustomResourceDefinition
		if err := yaml.Unmarshal(raw, &crd); err != nil {
			t.Fatal(err)
		}

		if len(crd.Spec.Versions) != 1 || crd.Spec.Versions[0].Schema == nil || crd.Spec.Versions[0].Schema.OpenAPIV3Schema == nil {
			t.Fatalf("%s is not a valid structural v1 CRD", name)
		}

		if crd.Spec.Names.Kind == "CertificationSuite" && !slices.Equal(crd.Spec.Names.ShortNames, []string{"csuite"}) {
			t.Fatalf("CertificationSuite shortNames = %v, want [csuite]", crd.Spec.Names.ShortNames)
		}

		if crd.Spec.Names.Kind == "CertificationRun" && !slices.Equal(crd.Spec.Names.ShortNames, []string{"crun"}) {
			t.Fatalf("CertificationRun shortNames = %v, want [crun]", crd.Spec.Names.ShortNames)
		}
	}
}
