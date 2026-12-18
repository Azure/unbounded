// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package manifests

import (
	"cmp"
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"

	"k8s.io/apimachinery/pkg/util/validation"
	"sigs.k8s.io/yaml"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const (
	ConfigAPIVersion = "certification.unbounded-cloud.io/v1alpha1"
	ConfigKind       = "CertificationManifestConfig"
)

type ManifestConfig struct {
	APIVersion               string `json:"apiVersion"`
	Kind                     string `json:"kind"`
	Namespace                string `json:"namespace,omitempty"`
	ControllerImage          string `json:"controllerImage"`
	PrometheusImage          string `json:"prometheusImage,omitempty"`
	ImagePullSecret          string `json:"imagePullSecret,omitempty"`
	Mode                     string `json:"mode,omitempty"`
	AutoCertifySuite         string `json:"autoCertifySuite,omitempty"`
	FabricCertifySuite       string `json:"fabricCertifySuite,omitempty"`
	RecurringCertifySuite    string `json:"recurringCertifySuite,omitempty"`
	RecurringCertifyInterval string `json:"recurringCertifyInterval,omitempty"`
	HoldOnFailure            bool   `json:"holdOnFailure,omitempty"`
}

func LoadConfig(path string) (ManifestConfig, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return ManifestConfig{}, fmt.Errorf("read manifest config %s: %w", path, err)
	}

	var cfg ManifestConfig
	if err := yaml.UnmarshalStrict(raw, &cfg); err != nil {
		return ManifestConfig{}, fmt.Errorf("parse manifest config %s: %w", path, err)
	}

	return cfg, nil
}

func LoadConfigFromEnv() (ManifestConfig, error) {
	env := func(key, fb string) string { return cmp.Or(strings.TrimSpace(os.Getenv(key)), fb) }
	rawHold := env("CERTIFICATION_HOLD_ON_FAILURE", "false")

	hold, err := strconv.ParseBool(rawHold)
	if err != nil {
		return ManifestConfig{}, fmt.Errorf("invalid CERTIFICATION_HOLD_ON_FAILURE %q: %w", rawHold, err)
	}

	return ManifestConfig{
		APIVersion: ConfigAPIVersion, Kind: ConfigKind,
		Namespace: env("CERTIFICATION_NAMESPACE", "certification"), ControllerImage: env("CERTIFICATION_CONTROLLER_IMAGE", ""),
		PrometheusImage: env("CERTIFICATION_PROMETHEUS_IMAGE", ""), ImagePullSecret: env("CERTIFICATION_IMAGE_PULL_SECRET", ""),
		Mode: env("CERTIFICATION_MODE", ""), AutoCertifySuite: env("CERTIFICATION_AUTO_SUITE", ""),
		FabricCertifySuite:    env("CERTIFICATION_FABRIC_SUITE", ""),
		RecurringCertifySuite: env("CERTIFICATION_RECURRING_SUITE", ""), RecurringCertifyInterval: env("CERTIFICATION_RECURRING_INTERVAL", ""),
		HoldOnFailure: hold,
	}, nil
}

func (c ManifestConfig) Validate() error {
	ns := strings.TrimSpace(c.Namespace)
	ctrl, prom := strings.TrimSpace(c.ControllerImage), strings.TrimSpace(c.PrometheusImage)
	mode := strings.TrimSpace(c.Mode)

	auto, fabric, recurring, iv := strings.TrimSpace(c.AutoCertifySuite), strings.TrimSpace(c.FabricCertifySuite), strings.TrimSpace(c.RecurringCertifySuite), strings.TrimSpace(c.RecurringCertifyInterval)
	if c.APIVersion != "" && c.APIVersion != ConfigAPIVersion {
		return fmt.Errorf("apiVersion must be %s", ConfigAPIVersion)
	}

	if c.Kind != "" && c.Kind != ConfigKind {
		return fmt.Errorf("kind must be %s", ConfigKind)
	}

	if ns != "" {
		if errs := validation.IsDNS1123Label(ns); len(errs) > 0 {
			return fmt.Errorf("invalid namespace %q: %s", ns, strings.Join(errs, "; "))
		}
	}

	if mode != "" && mode != "burn" && mode != "continuous" {
		return fmt.Errorf("mode %q must be \"burn\" or \"continuous\"", mode)
	}

	if !certv1.IsDigestPinnedImage(ctrl) {
		return fmt.Errorf("controllerImage must be a sha256 digest-pinned image reference")
	}

	if prom != "" && !certv1.IsDigestPinnedImage(prom) {
		return fmt.Errorf("prometheusImage must be a sha256 digest-pinned image reference")
	}

	for _, s := range [4][2]string{{"autoCertifySuite", auto}, {"fabricCertifySuite", fabric}, {"recurringCertifySuite", recurring}, {"imagePullSecret", strings.TrimSpace(c.ImagePullSecret)}} {
		if s[1] != "" {
			if errs := validation.IsDNS1123Subdomain(s[1]); len(errs) > 0 {
				return fmt.Errorf("invalid %s %q: %s", s[0], s[1], strings.Join(errs, "; "))
			}
		}
	}

	if iv != "" {
		if d, err := time.ParseDuration(iv); err != nil || d <= 0 {
			return fmt.Errorf("recurringCertifyInterval %q must be a positive duration", iv)
		}
	}

	return nil
}

func (c ManifestConfig) Data() map[string]string {
	return map[string]string{
		"Namespace": cmp.Or(strings.TrimSpace(c.Namespace), "certification"), "ControllerImage": strings.TrimSpace(c.ControllerImage),
		"PrometheusImage": strings.TrimSpace(c.PrometheusImage), "ImagePullSecret": strings.TrimSpace(c.ImagePullSecret),
		"Mode": strings.TrimSpace(c.Mode), "AutoCertifySuite": strings.TrimSpace(c.AutoCertifySuite),
		"FabricCertifySuite":    strings.TrimSpace(c.FabricCertifySuite),
		"RecurringCertifySuite": strings.TrimSpace(c.RecurringCertifySuite), "RecurringCertifyInterval": strings.TrimSpace(c.RecurringCertifyInterval),
		"HoldOnFailure": strconv.FormatBool(c.HoldOnFailure),
	}
}

func StarterConfigYAML() string {
	return "apiVersion: " + ConfigAPIVersion + "\nkind: " + ConfigKind + "\nnamespace: certification\ncontrollerImage: <registry>/controller@sha256:<digest>\nmode: continuous\nautoCertifySuite: unbounded-gpu-certification-v1\nrecurringCertifySuite: unbounded-gpu-recurring-v1\nrecurringCertifyInterval: 24h\nholdOnFailure: false\n"
}
